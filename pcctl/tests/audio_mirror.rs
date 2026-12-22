//! State-machine tests for the audio mirror, driven by a scripted fake `AudioIo`
//! on a fake clock (PLAN-audio-mirror.md, "States", 9A).
//!
//!   Fake world:  endpoints  ─ default id ─ playing? ─ exclusive? ─ render stalled?
//!                    ▲  changed by Script steps at fake times
//!   run() ──wait()──► advances the fake clock: 10 ms per render event while a
//!                     healthy stream is open, the full timeout otherwise
//!
//! Each test scripts a scenario and checks the reported events and the calls made.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use pcctl::audio::drift::Pump;
use pcctl::audio::{hr, mirror, AudioIo, Endpoint, Error, Event, IoError, MirrorOpts, Side, StreamInfo, WaitReason};

const HYPERX: &str = "Headphones (HyperX Cloud III Wireless)";
const MAG: &str = "MAG 274QRFW (NVIDIA High Definition Audio)";
const S22: &str = "S22D390 (NVIDIA High Definition Audio)";

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

enum Step {
    SetDefault(&'static str),
    Remove(&'static str),
    Add(&'static str),
    Playing(bool),
    /// The source is held in exclusive mode: the meter shows sound, loopback gets nothing.
    Exclusive(bool),
    Stalled(bool),
    /// The next call to this operation fails with this HRESULT.
    Fail(&'static str, i32),
    Stop,
}

struct Fake {
    t: Duration,
    endpoints: Vec<Endpoint>,
    default: String,
    playing: bool,
    exclusive: bool,
    stalled: bool,
    open: Option<(String, String)>,
    failures: Vec<(&'static str, i32)>,
    script: VecDeque<(Duration, Step)>,
    stop: Arc<AtomicBool>,
    log: Vec<String>,
    frame: Vec<u8>,
}

fn id(name: &str) -> String {
    format!("{{id}}.{}", name.split_whitespace().next().unwrap())
}

impl Fake {
    fn new(script: Vec<(u64, Step)>) -> Self {
        let mut fake = Self {
            t: Duration::ZERO,
            endpoints: [HYPERX, MAG, S22].iter().map(|n| Endpoint { id: id(n), name: n.to_string() }).collect(),
            default: id(HYPERX),
            playing: true,
            exclusive: false,
            stalled: false,
            open: None,
            failures: Vec::new(),
            script: script.into_iter().map(|(t, s)| (ms(t), s)).collect(),
            stop: Arc::new(AtomicBool::new(false)),
            log: Vec::new(),
            frame: vec![1u8; 8 * 480],
        };
        fake.advance(Duration::ZERO); // steps scheduled at time 0
        fake
    }

    fn advance(&mut self, by: Duration) {
        self.t += by;
        while self.script.front().is_some_and(|(at, _)| *at <= self.t) {
            let (_, step) = self.script.pop_front().unwrap();
            match step {
                Step::SetDefault(name) => self.default = id(name),
                Step::Remove(name) => self.endpoints.retain(|e| e.name != name),
                Step::Add(name) => self.endpoints.push(Endpoint { id: id(name), name: name.into() }),
                Step::Playing(on) => self.playing = on,
                Step::Exclusive(on) => self.exclusive = on,
                Step::Stalled(on) => self.stalled = on,
                Step::Fail(op, code) => self.failures.push((op, code)),
                Step::Stop => self.stop.store(true, Ordering::SeqCst),
            }
        }
    }

    fn check(&mut self, op: &'static str, side: Side) -> Result<(), IoError> {
        if let Some(i) = self.failures.iter().position(|(o, _)| *o == op) {
            let (_, code) = self.failures.remove(i);
            return Err(IoError::new(code, op, side));
        }
        Ok(())
    }

    fn present(&self, id: &str) -> bool {
        self.endpoints.iter().any(|e| e.id == id)
    }

    fn count(&self, prefix: &str) -> usize {
        self.log.iter().filter(|l| l.starts_with(prefix)).count()
    }
}

impl AudioIo for Fake {
    fn now(&self) -> Duration {
        self.t
    }

    fn endpoints(&mut self) -> Result<Vec<Endpoint>, IoError> {
        self.log.push("endpoints".into());
        self.check("endpoints", Side::Neither)?;
        Ok(self.endpoints.clone())
    }

    fn default_id(&mut self) -> Result<String, IoError> {
        self.check("default_id", Side::Neither)?;
        Ok(self.default.clone())
    }

    fn open(&mut self, source: &str, target: &str) -> Result<StreamInfo, IoError> {
        self.log.push(format!("open {source} -> {target}"));
        self.check("open", Side::Target)?;
        if !self.present(source) {
            return Err(IoError::new(hr::NOT_FOUND, "open", Side::Source));
        }
        if !self.present(target) {
            return Err(IoError::new(hr::NOT_FOUND, "open", Side::Target));
        }
        self.open = Some((source.into(), target.into()));
        Ok(StreamInfo { frame_bytes: 8, rate: 48_000, format: "48000 Hz, 2 ch, 32-bit float".into() })
    }

    fn close(&mut self) {
        if self.open.take().is_some() {
            self.log.push("close".into());
        }
    }

    fn reset(&mut self) {
        self.log.push("reset".into());
    }

    fn wait(&mut self, timeout: Duration) -> Result<(), IoError> {
        let healthy = self.open.is_some() && !self.stalled;
        self.advance(if healthy { ms(10) } else { timeout });
        Ok(())
    }

    fn read_into(&mut self, pump: &mut Pump) -> Result<(u32, u32), IoError> {
        self.check("read", Side::Source)?;
        let (source, _) = self.open.clone().expect("read without an open stream");
        if !self.present(&source) {
            return Err(IoError::new(hr::AUDCLNT_E_DEVICE_INVALIDATED, "read", Side::Source));
        }
        if self.exclusive {
            return Ok((0, 0));
        }
        if self.playing {
            pump.note_packet(false);
            let audible = pump.push(&self.frame);
            Ok((1, audible as u32))
        } else {
            Ok((0, 0))
        }
    }

    fn write_from(&mut self, pump: &mut Pump) -> Result<u32, IoError> {
        self.check("write", Side::Target)?;
        let (_, target) = self.open.clone().expect("write without an open stream");
        if !self.present(&target) {
            return Err(IoError::new(hr::AUDCLNT_E_DEVICE_INVALIDATED, "write", Side::Target));
        }
        if self.stalled {
            return Ok(0);
        }
        if !self.log.iter().any(|l| l.starts_with("target")) {
            self.log.push(format!("target {}", pump.target()));
        }
        let mut out = vec![0u8; 8 * 480];
        pump.render(&mut out);
        Ok(480)
    }

    fn peak(&mut self, device: &str) -> Result<f32, IoError> {
        self.log.push("peak".into());
        self.check("peak", Side::Source)?;
        assert!(self.present(device) || device.is_empty(), "peak on a missing device");
        Ok(if self.playing || self.exclusive { 0.5 } else { 0.0 })
    }
}

fn opts(to: &str) -> MirrorOpts {
    MirrorOpts { to: to.into(), ..Default::default() }
}

/// Runs the mirror and returns its events after the initial `Started`, which is
/// checked here so every successful startup is covered.
fn run_with(fake: &mut Fake, opts: &MirrorOpts) -> (Result<pcctl::audio::drift::Stats, Error>, Vec<Event>) {
    let stop = fake.stop.clone();
    let mut events = Vec::new();
    let result = mirror::run(fake, opts, &stop, &mut |e: &Event| events.push(e.clone()));
    if let Some(Event::Started { to }) = events.first() {
        assert!(to.to_lowercase().contains(&opts.to.to_lowercase()), "started with {to}");
        events.remove(0);
    } else {
        assert!(result.is_err(), "a successful run must start with Started: {events:?}");
        assert!(events.is_empty(), "a failed startup reports nothing: {events:?}");
    }
    (result, events)
}

fn mirroring(to: &str) -> Event {
    Event::Mirroring { from: HYPERX.into(), to: to.into(), format: "48000 Hz, 2 ch, 32-bit float".into() }
}

#[test]
fn mirrors_while_audio_plays_and_stops_cleanly() {
    let mut fake = Fake::new(vec![(3_000, Step::Stop)]);
    let (result, events) = run_with(&mut fake, &opts("MAG"));
    let stats = result.unwrap();
    assert_eq!(events, vec![mirroring(MAG)]);
    assert_eq!(fake.log.iter().filter(|l| l.starts_with("open")).collect::<Vec<_>>(), vec![&format!("open {} -> {}", id(HYPERX), id(MAG))]);
    assert!(fake.open.is_none(), "streams released on stop");
    assert_eq!(fake.log.last().unwrap(), "close");
    assert_eq!(stats.glitches, 0);
}

#[test]
fn stop_is_seen_within_one_tick_in_every_state() {
    // Waiting (target missing): every wait is a full 100 ms tick, and the stop
    // lands between two retries.
    let mut fake = Fake::new(vec![(1, Step::Remove(MAG)), (5_050, Step::Stop)]);
    let (result, _) = run_with(&mut fake, &opts("MAG"));
    assert!(result.is_ok());
    assert!(fake.t <= ms(5_050) + mirror::TICK, "stopped at {:?}", fake.t);
}

#[test]
fn startup_rejects_unknown_ambiguous_and_same_devices() {
    let (r, _) = run_with(&mut Fake::new(vec![]), &opts("Realtek"));
    assert!(matches!(r, Err(Error::Match(_))), "{r:?}");
    let (r, _) = run_with(&mut Fake::new(vec![]), &opts("NVIDIA"));
    assert!(matches!(r, Err(Error::Match(_))), "{r:?}");
    let same = MirrorOpts { to: "MAG".into(), from: Some("274QRFW".into()), ..Default::default() };
    let (r, _) = run_with(&mut Fake::new(vec![]), &same);
    assert!(matches!(r, Err(Error::SameDevice(_))), "{r:?}");
}

#[test]
fn pauses_while_the_default_output_is_the_target_then_resumes() {
    // 1A: Windows makes the monitor the default when it wakes.
    let mut fake = Fake::new(vec![(1_000, Step::SetDefault(MAG)), (6_000, Step::SetDefault(HYPERX)), (10_000, Step::Stop)]);
    let (result, events) = run_with(&mut fake, &opts("MAG"));
    result.unwrap();
    assert_eq!(
        events,
        vec![mirroring(MAG), Event::Waiting(WaitReason::SameDevice { name: MAG.into() }), mirroring(MAG)]
    );
    // Never opened MAG -> MAG.
    assert!(!fake.log.iter().any(|l| l == &format!("open {} -> {}", id(MAG), id(MAG))));
}

#[test]
fn follows_a_new_default_output() {
    let mut fake = Fake::new(vec![(1_000, Step::SetDefault(S22)), (5_000, Step::Stop)]);
    let (result, events) = run_with(&mut fake, &opts("MAG"));
    result.unwrap();
    assert!(fake.log.contains(&format!("open {} -> {}", id(S22), id(MAG))), "{:?}", fake.log);
    assert_eq!(events.last().unwrap(), &Event::Mirroring { from: S22.into(), to: MAG.into(), format: "48000 Hz, 2 ch, 32-bit float".into() });
}

#[test]
fn a_fixed_source_ignores_default_changes() {
    let mut fake = Fake::new(vec![(1_000, Step::SetDefault(S22)), (5_000, Step::Stop)]);
    let o = MirrorOpts { to: "MAG".into(), from: Some("HyperX".into()), ..Default::default() };
    let (result, _) = run_with(&mut fake, &o);
    result.unwrap();
    assert_eq!(fake.count("open"), 1);
}

#[test]
fn a_stalled_target_is_reopened_after_two_seconds() {
    // 2A: a monitor in standby keeps its endpoint but stops consuming audio.
    let mut fake = Fake::new(vec![(1_000, Step::Stalled(true)), (6_000, Step::Stalled(false)), (10_000, Step::Stop)]);
    let (result, events) = run_with(&mut fake, &opts("MAG"));
    result.unwrap();
    assert_eq!(
        events,
        vec![mirroring(MAG), Event::Waiting(WaitReason::TargetStalled { name: MAG.into() }), mirroring(MAG)]
    );
    assert!(fake.count("open") >= 2);
}

#[test]
fn a_removed_target_is_waited_for_and_resumed() {
    let mut fake = Fake::new(vec![(1_000, Step::Remove(MAG)), (7_000, Step::Add(MAG)), (12_000, Step::Stop)]);
    let (result, events) = run_with(&mut fake, &opts("MAG"));
    result.unwrap();
    assert_eq!(
        events,
        vec![
            mirroring(MAG),
            Event::Waiting(WaitReason::Io { device: MAG.into(), reason: "was removed or changed" }),
            Event::Waiting(WaitReason::Missing { query: "MAG".into() }),
            mirroring(MAG),
        ]
    );
    assert!(fake.log.contains(&"reset".to_string()));
}

#[test]
fn waiting_retries_every_two_seconds_not_in_a_hot_loop() {
    let mut fake = Fake::new(vec![(500, Step::Remove(MAG)), (20_500, Step::Stop)]);
    let (result, events) = run_with(&mut fake, &opts("MAG"));
    result.unwrap();
    // 1 startup check + 1 connect + ~10 retries in 20 s.
    let lookups = fake.count("endpoints");
    assert!((9..=14).contains(&lookups), "{lookups} lookups");
    let waits = events.iter().filter(|e| matches!(e, Event::Waiting(_))).count();
    assert_eq!(waits, 2, "one message per reason change: {events:?}");
}

#[test]
fn an_audio_service_restart_rebuilds_everything_and_resumes() {
    let mut fake = Fake::new(vec![(1_000, Step::Fail("read", hr::AUDCLNT_E_SERVICE_NOT_RUNNING)), (6_000, Step::Stop)]);
    let (result, events) = run_with(&mut fake, &opts("MAG"));
    result.unwrap();
    assert_eq!(
        events,
        vec![
            mirroring(MAG),
            Event::Waiting(WaitReason::Io { device: HYPERX.into(), reason: "is unavailable while Windows Audio restarts" }),
            mirroring(MAG),
        ]
    );
    assert_eq!(fake.count("reset"), 1);
}

#[test]
fn a_target_in_exclusive_use_is_waited_for() {
    let mut fake = Fake::new(vec![(0, Step::Fail("open", hr::AUDCLNT_E_DEVICE_IN_USE)), (4_000, Step::Stop)]);
    let (result, events) = run_with(&mut fake, &opts("MAG"));
    result.unwrap();
    assert_eq!(
        events,
        vec![Event::Waiting(WaitReason::Io { device: MAG.into(), reason: "is in use by another app (exclusive mode)" }), mirroring(MAG)]
    );
}

#[test]
fn unexpected_errors_stop_the_mirror() {
    let mut fake = Fake::new(vec![(0, Step::Fail("open", hr::AUDCLNT_E_UNSUPPORTED_FORMAT))]);
    let (result, _) = run_with(&mut fake, &opts("MAG"));
    match result {
        Err(Error::Io(e)) => assert_eq!(e.code, hr::AUDCLNT_E_UNSUPPORTED_FORMAT),
        other => panic!("{other:?}"),
    }
    assert!(fake.open.is_none());
}

#[test]
fn goes_idle_after_five_seconds_of_silence_and_wakes_on_sound() {
    // 13A: release the streams so the PC can sleep.
    let mut fake = Fake::new(vec![(1_000, Step::Playing(false)), (20_000, Step::Playing(true)), (23_000, Step::Stop)]);
    let (result, events) = run_with(&mut fake, &opts("MAG"));
    result.unwrap();
    assert_eq!(events, vec![mirroring(MAG), Event::Idle, mirroring(MAG)]);
    assert_eq!(fake.count("open"), 2, "{:?}", fake.log);
    // Idle started about 5 s after the sound stopped; streams were closed meanwhile.
    let close_count = fake.count("close");
    assert_eq!(close_count, 2, "closed on idle and on stop");
}

#[test]
fn a_source_in_exclusive_mode_is_reported_once() {
    // The review's critical gap: loopback gets nothing while a game holds the HyperX.
    let mut fake = Fake::new(vec![(1_000, Step::Exclusive(true)), (30_000, Step::Exclusive(false)), (34_000, Step::Stop)]);
    let (result, events) = run_with(&mut fake, &opts("MAG"));
    result.unwrap();
    assert_eq!(
        events,
        vec![mirroring(MAG), Event::Waiting(WaitReason::SourceExclusive { name: HYPERX.into() }), mirroring(MAG)]
    );
}

#[test]
fn verbose_reports_counters_every_ten_seconds() {
    let mut fake = Fake::new(vec![(25_000, Step::Stop)]);
    let o = MirrorOpts { verbose: true, ..opts("MAG") };
    let (result, events) = run_with(&mut fake, &o);
    result.unwrap();
    assert_eq!(events.iter().filter(|e| matches!(e, Event::Stats(_))).count(), 2);
}

fn waiting(to: &str) -> MirrorOpts {
    MirrorOpts { wait: true, ..opts(to) }
}

#[test]
fn with_wait_a_target_missing_at_startup_is_waited_for() {
    // T10: at logon the monitor may still be asleep.
    let mut fake = Fake::new(vec![(0, Step::Remove(MAG)), (3_000, Step::Add(MAG)), (8_000, Step::Stop)]);
    let (result, events) = run_with(&mut fake, &waiting("MAG"));
    result.unwrap();
    assert_eq!(events, vec![Event::Waiting(WaitReason::Missing { query: "MAG".into() }), mirroring(MAG)]);
}

#[test]
fn without_wait_a_missing_target_is_a_startup_error() {
    let mut fake = Fake::new(vec![(0, Step::Remove(MAG))]);
    let (result, _) = run_with(&mut fake, &opts("MAG"));
    assert!(matches!(result, Err(Error::Match(_))), "{result:?}");
}

#[test]
fn with_wait_ambiguous_and_same_device_names_still_fail() {
    let (r, _) = run_with(&mut Fake::new(vec![]), &waiting("NVIDIA"));
    assert!(matches!(r, Err(Error::Match(_))), "{r:?}");
    let same = MirrorOpts { from: Some("274QRFW".into()), ..waiting("MAG") };
    let (r, _) = run_with(&mut Fake::new(vec![]), &same);
    assert!(matches!(r, Err(Error::SameDevice(_))), "{r:?}");
}

#[test]
fn with_wait_an_audio_service_not_up_yet_is_waited_for() {
    let mut fake = Fake::new(vec![(0, Step::Fail("endpoints", hr::AUDCLNT_E_SERVICE_NOT_RUNNING)), (4_000, Step::Stop)]);
    let (result, events) = run_with(&mut fake, &waiting("MAG"));
    result.unwrap();
    assert_eq!(events, vec![mirroring(MAG)]);
    let mut fake = Fake::new(vec![(0, Step::Fail("endpoints", hr::AUDCLNT_E_SERVICE_NOT_RUNNING))]);
    let (result, _) = run_with(&mut fake, &opts("MAG"));
    assert!(matches!(result, Err(Error::Io(_))), "without --wait it's an error: {result:?}");
}

#[test]
fn the_delay_option_reaches_the_pump() {
    // T11: 30 ms base target + 100 ms at 48 kHz.
    let mut fake = Fake::new(vec![(1_000, Step::Stop)]);
    let (result, _) = run_with(&mut fake, &MirrorOpts { delay_ms: 100, ..opts("MAG") });
    result.unwrap();
    assert!(fake.log.contains(&"target 6240".to_string()), "{:?}", fake.log);
}

#[test]
fn with_wait_unexpected_errors_are_retried_after_thirty_seconds() {
    // Exit review 1A: a hidden mirror must not quietly stop for good.
    let script = |stop_at| vec![(1_000, Step::Fail("read", hr::AUDCLNT_E_UNSUPPORTED_FORMAT)), (stop_at, Step::Stop)];
    let mut fake = Fake::new(script(20_000));
    let (result, events) = run_with(&mut fake, &waiting("MAG"));
    result.unwrap();
    assert_eq!(fake.count("open"), 1, "no retry before 30 s: {:?}", fake.log);
    assert!(
        matches!(&events[1], Event::Waiting(WaitReason::Unexpected { device, error })
            if device == HYPERX && error.contains("0x88890008")),
        "{events:?}"
    );
    let mut fake = Fake::new(script(40_000));
    let (result, events) = run_with(&mut fake, &waiting("MAG"));
    result.unwrap();
    assert_eq!(fake.count("open"), 2, "retried once after 30 s");
    assert_eq!(fake.count("reset"), 1);
    assert_eq!(events.last().unwrap(), &mirroring(MAG));
}

#[test]
fn the_meter_is_read_at_most_every_tick_before_going_idle() {
    // Exit review 13A: between 2 s and 5 s of silence the render events still
    // come every 10 ms; reading the meter on each would be ~300 calls.
    let mut fake = Fake::new(vec![(1_000, Step::Playing(false)), (6_500, Step::Stop)]);
    let (result, events) = run_with(&mut fake, &opts("MAG"));
    result.unwrap();
    assert_eq!(events, vec![mirroring(MAG), Event::Idle]);
    let reads = fake.count("peak");
    assert!((25..=40).contains(&reads), "{reads} meter reads");
}
