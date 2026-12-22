//! The mirror's state machine, generic over `AudioIo` so every transition is
//! tested with a scripted fake (PLAN-audio-mirror.md, "States", 9A).
//!
//! ```text
//!   startup check: names resolve (with --wait, missing devices or audio service are OK)
//!     │ typo / ambiguous / --from == --to ──────────────────────────────► Err
//!     ▼
//!   Started ─► Connect: resolve source + target, open both streams
//!                │  ok                     │ source == target (1A)  │ not found / recoverable error
//!                ▼                         ▼                        ▼
//!             Running ◄────────────── Waiting(reason) ◄─────────────┘
//!             │  │  │   retry Connect after 2 s (30 s for unexpected errors);
//!             │  │  │   one message per reason change
//!             │  │  └─ no packets 2 s but source peak > 0 ─► Waiting(source in exclusive mode)
//!             │  ├──── render made no progress for 2 s (2A) ─► Waiting(target stalled)
//!             │  ├──── recoverable error (6A) ─► reset COM objects ─► Waiting(reason)
//!             │  ├──── unexpected error: with --wait ─► reset ─► Waiting(30 s); else ─► Err
//!             │  ├──── default output changed (2 s poll, 3A) ─► Connect
//!             │  └──── no audible packets for 5 s (13A) ─► Idle (streams released)
//!             │
//!            Idle: poll the source peak meter every 100 ms
//!                  peak > 0 ─► Connect │ default output changed ─► Connect
//!
//!   stop flag (Ctrl+C, console close, `pcctl audio stop`), any state ─► Ok(stats)
//! ```
//!
//! Every wait is at most 100 ms (2A), so the stop flag is seen within ~100 ms.
//! "mirroring A -> B" is reported on the first audible packet of a session, so a
//! source in exclusive mode (open succeeds, nothing arrives) never prints it.
//! With `--wait` (autostart) the mirror never exits on its own: an error nobody
//! anticipated is logged and retried, because a hidden mirror that quietly
//! stopped would look exactly like one that works.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::drift::{Pump, Stats};
use super::{classify, match_device, AudioIo, Endpoint, Error, Event, IoError, MatchError, MirrorOpts, Side, WaitReason};

pub const TICK: Duration = Duration::from_millis(100);
pub const RETRY: Duration = Duration::from_secs(2);
/// Retry delay after an error `classify` doesn't know, with `--wait` (exit review 1A).
pub const RETRY_UNEXPECTED: Duration = Duration::from_secs(30);
pub const STALL: Duration = Duration::from_secs(2);
pub const NO_PACKETS: Duration = Duration::from_secs(2);
pub const IDLE_AFTER: Duration = Duration::from_secs(5);
pub const DEFAULT_POLL: Duration = Duration::from_secs(2);
pub const STATS_EVERY: Duration = Duration::from_secs(10);
/// Meter readings at or below this count as silence.
pub const PEAK_FLOOR: f32 = 1e-4;

struct Session {
    source: Endpoint,
    target: Endpoint,
    format: String,
    pump: Pump,
    last_packet: Duration,
    last_audible: Duration,
    last_progress: Duration,
    next_default_poll: Duration,
    /// The meter is read at most once per TICK while waiting to go idle (13A).
    next_peak_check: Duration,
    announced: bool,
}

enum State {
    Connect,
    Waiting { reason: WaitReason, retry_at: Duration },
    Running(Box<Session>),
    Idle { source: Endpoint, next_default_poll: Duration },
}

enum Resolved {
    Pair(Endpoint, Endpoint),
    Wait(WaitReason),
}

/// Run until `stop` is set (returns the counters) or a fatal error.
pub fn run<Io: AudioIo>(
    io: &mut Io,
    opts: &MirrorOpts,
    stop: &AtomicBool,
    emit: &mut dyn FnMut(&Event),
) -> Result<Stats, Error> {
    let target = check_startup(io, opts)?;
    emit(&Event::Started { to: target });
    let mut m = Mirror { io, opts, emit, last_event: None, total: Stats::default() };
    let mut state = State::Connect;
    let mut next_stats = m.io.now() + STATS_EVERY;
    loop {
        if stop.load(Ordering::SeqCst) {
            if let State::Running(s) = &state {
                m.add(s.pump.stats());
            }
            m.io.close();
            return Ok(m.total);
        }
        if opts.verbose && m.io.now() >= next_stats {
            next_stats += STATS_EVERY;
            let mut now = m.total;
            if let State::Running(s) = &state {
                add(&mut now, s.pump.stats());
            }
            (m.emit)(&Event::Stats(now));
        }
        state = match state {
            State::Connect => m.connect()?,
            State::Waiting { reason, retry_at } => {
                m.io.wait(TICK).map_err(Error::Io)?;
                if m.io.now() >= retry_at {
                    State::Connect
                } else {
                    State::Waiting { reason, retry_at }
                }
            }
            State::Running(mut s) => match m.step(&mut s) {
                Ok(None) => State::Running(s),
                Ok(Some(next)) => {
                    m.add(s.pump.stats());
                    m.io.close();
                    next
                }
                Err(e) => {
                    m.add(s.pump.stats());
                    m.fail(e, &s.source.name, &s.target.name)?
                }
            },
            State::Idle { source, next_default_poll } => m.idle(source, next_default_poll)?,
        };
    }
}

/// Startup checks that should fail loudly instead of waiting: a typo in a name,
/// an ambiguous name, or --from and --to resolving to the same device.
///
/// With `--wait` (autostart, T10) a device that isn't there yet, or an audio
/// service that isn't up yet, is waited for instead: at logon the monitor may
/// still be asleep. Ambiguous names and --from == --to still fail.
fn check_startup<Io: AudioIo>(io: &mut Io, opts: &MirrorOpts) -> Result<String, Error> {
    let endpoints = match io.endpoints() {
        Ok(e) => e,
        Err(e) if opts.wait && classify(e.code).is_some() => return Ok(opts.to.clone()),
        Err(e) => return Err(Error::Io(e)),
    };
    let find = |query: &str| match match_device(&endpoints, query) {
        Ok(e) => Ok(Some(e)),
        Err(MatchError::None { .. }) if opts.wait => Ok(None),
        Err(e) => Err(Error::Match(e)),
    };
    let target = find(&opts.to)?;
    if let Some(from) = &opts.from {
        if let (Some(source), Some(target)) = (find(from)?, target) {
            if source.id == target.id {
                return Err(Error::SameDevice(target.name.clone()));
            }
        }
    }
    Ok(target.map_or_else(|| opts.to.clone(), |t| t.name.clone()))
}

struct Mirror<'a, Io: AudioIo> {
    io: &'a mut Io,
    opts: &'a MirrorOpts,
    emit: &'a mut dyn FnMut(&Event),
    last_event: Option<Event>,
    total: Stats,
}

impl<Io: AudioIo> Mirror<'_, Io> {
    /// Report an event unless it repeats the previous one.
    fn report(&mut self, event: Event) {
        if self.last_event.as_ref() != Some(&event) {
            (self.emit)(&event);
            self.last_event = Some(event);
        }
    }

    fn add(&mut self, stats: Stats) {
        add(&mut self.total, stats);
    }

    fn waiting(&mut self, reason: WaitReason) -> State {
        self.waiting_for(reason, RETRY)
    }

    fn waiting_for(&mut self, reason: WaitReason, retry_in: Duration) -> State {
        self.report(Event::Waiting(reason.clone()));
        State::Waiting { reason, retry_at: self.io.now() + retry_in }
    }

    /// A failed call: release the streams, then wait it out (recoverable, 6A) or
    /// stop. With `--wait` (autostart) an unknown error is retried too, after 30 s
    /// (exit review 1A).
    fn fail(&mut self, e: IoError, source: &str, target: &str) -> Result<State, Error> {
        self.io.close();
        let device = match e.side {
            Side::Source => source,
            Side::Target => target,
            Side::Neither => "the audio system",
        }
        .to_string();
        match classify(e.code) {
            Some(reason) => {
                self.io.reset();
                Ok(self.waiting(WaitReason::Io { device, reason }))
            }
            None if self.opts.wait => {
                self.io.reset();
                Ok(self.waiting_for(WaitReason::Unexpected { device, error: e.to_string() }, RETRY_UNEXPECTED))
            }
            None => Err(Error::Io(e)),
        }
    }

    fn resolve(&mut self) -> Result<Resolved, IoError> {
        let endpoints = self.io.endpoints()?;
        let target = match match_device(&endpoints, &self.opts.to) {
            Ok(t) => t.clone(),
            // Gone (monitor off), or a second device with a matching name appeared:
            // either way, wait until exactly one matches again.
            Err(_) => return Ok(Resolved::Wait(WaitReason::Missing { query: self.opts.to.clone() })),
        };
        let source = match &self.opts.from {
            Some(from) => match match_device(&endpoints, from) {
                Ok(s) => s.clone(),
                Err(_) => return Ok(Resolved::Wait(WaitReason::Missing { query: from.clone() })),
            },
            None => {
                let id = self.io.default_id()?;
                match endpoints.iter().find(|e| e.id == id) {
                    Some(s) => s.clone(),
                    None => return Ok(Resolved::Wait(WaitReason::Missing { query: "the default output".into() })),
                }
            }
        };
        if source.id == target.id {
            return Ok(Resolved::Wait(WaitReason::SameDevice { name: target.name }));
        }
        Ok(Resolved::Pair(source, target))
    }

    fn connect(&mut self) -> Result<State, Error> {
        let (source, target) = match self.resolve() {
            Ok(Resolved::Pair(s, t)) => (s, t),
            Ok(Resolved::Wait(reason)) => return Ok(self.waiting(reason)),
            Err(e) => {
                let (from, to) = (self.opts.from.clone().unwrap_or("the default output".into()), self.opts.to.clone());
                return self.fail(e, &from, &to);
            }
        };
        match self.io.open(&source.id, &target.id) {
            Ok(info) => {
                let now = self.io.now();
                Ok(State::Running(Box::new(Session {
                    pump: Pump::new(info.frame_bytes, info.rate, self.opts.delay_ms),
                    format: info.format,
                    source,
                    target,
                    last_packet: now,
                    last_audible: now,
                    last_progress: now,
                    next_default_poll: now + DEFAULT_POLL,
                    next_peak_check: now,
                    announced: false,
                })))
            }
            Err(e) => self.fail(e, &source.name, &target.name),
        }
    }

    /// One wakeup while streams are open. `Some(state)` = leave Running.
    fn step(&mut self, s: &mut Session) -> Result<Option<State>, IoError> {
        self.io.wait(TICK)?;
        let (packets, audible) = self.io.read_into(&mut s.pump)?;
        let written = self.io.write_from(&mut s.pump)?;
        let now = self.io.now();
        if packets > 0 {
            s.last_packet = now;
        }
        if audible > 0 {
            s.last_audible = now;
            if !s.announced {
                s.announced = true;
                self.report(Event::Mirroring { from: s.source.name.clone(), to: s.target.name.clone(), format: s.format.clone() });
            }
        }
        if written > 0 {
            s.last_progress = now;
        }
        if now - s.last_progress >= STALL {
            return Ok(Some(self.waiting(WaitReason::TargetStalled { name: s.target.name.clone() })));
        }
        if now - s.last_packet >= NO_PACKETS && now >= s.next_peak_check {
            s.next_peak_check = now + TICK;
            if self.io.peak(&s.source.id)? > PEAK_FLOOR {
                return Ok(Some(self.waiting(WaitReason::SourceExclusive { name: s.source.name.clone() })));
            }
        }
        if now - s.last_audible >= IDLE_AFTER {
            self.report(Event::Idle);
            return Ok(Some(State::Idle { source: s.source.clone(), next_default_poll: now + DEFAULT_POLL }));
        }
        if self.opts.from.is_none() && now >= s.next_default_poll {
            s.next_default_poll = now + DEFAULT_POLL;
            if self.io.default_id()? != s.source.id {
                return Ok(Some(State::Connect));
            }
        }
        Ok(None)
    }

    fn idle(&mut self, source: Endpoint, mut next_default_poll: Duration) -> Result<State, Error> {
        match self.idle_step(&source, &mut next_default_poll) {
            Ok(Some(next)) => Ok(next),
            Ok(None) => Ok(State::Idle { source, next_default_poll }),
            Err(e) => {
                let to = self.opts.to.clone();
                self.fail(e, &source.name, &to)
            }
        }
    }

    /// One wakeup while idle (no streams open). `Some(state)` = leave Idle.
    fn idle_step(&mut self, source: &Endpoint, next_default_poll: &mut Duration) -> Result<Option<State>, IoError> {
        self.io.wait(TICK)?;
        if self.io.peak(&source.id)? > PEAK_FLOOR {
            return Ok(Some(State::Connect));
        }
        let now = self.io.now();
        if self.opts.from.is_none() && now >= *next_default_poll {
            *next_default_poll = now + DEFAULT_POLL;
            if self.io.default_id()? != source.id {
                return Ok(Some(State::Connect));
            }
        }
        Ok(None)
    }
}

fn add(total: &mut Stats, s: Stats) {
    total.glitches += s.glitches;
    total.corrections += s.corrections;
    total.underruns += s.underruns;
}
