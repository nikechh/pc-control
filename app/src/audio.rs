//! Audio mirror and headset, each on its own thread because both can block.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use pcctl::audio::{self, service, wasapi::Wasapi, AudioIo, Endpoint, MirrorOpts};
use pcctl::hyperx::{Headset, Setting, Status};
use pcctl::report::Outcome;

/// How often the open window looks at the mirror's state.
const POLL: Duration = Duration::from_secs(2);
/// Listing the outputs costs more, so it's done on every fifth look (10 s).
const FULL_EVERY: u32 = 5;

#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Refresh,
    Start(MirrorOpts),
    Stop,
    /// New target or delay: restarts the mirror if it runs, and updates the sign-in entry if it's on.
    Change(MirrorOpts),
    Autostart(Option<MirrorOpts>),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    pub outputs: Vec<Endpoint>,
    pub default_id: Option<String>,
    pub running: bool,
    /// Newest line of the mirror's log.
    pub event: Option<String>,
    pub autostart: Option<MirrorOpts>,
    pub problem: String,
}

/// The mirror is a separate pcctl.exe, installed beside this program.
fn pcctl_exe() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?.with_file_name("pcctl.exe");
    if exe.exists() { Ok(exe) } else { Err(format!("{} not found; it runs the mirror", exe.display())) }
}

fn start(opts: &MirrorOpts) -> Result<(), String> {
    service::start_hidden(&pcctl_exe()?, opts)?;
    // It takes a moment to claim its name; a wrong name makes it exit right away.
    let since = Instant::now();
    while !service::running()? {
        if since.elapsed() > Duration::from_secs(3) {
            return Err(service::last_event().unwrap_or_else(|| "the mirror didn't start".into()));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

fn execute(cmd: Cmd) -> Result<(), String> {
    match cmd {
        Cmd::Refresh => Ok(()),
        Cmd::Start(opts) => start(&opts),
        Cmd::Stop => service::stop().map(|_| ()),
        Cmd::Change(opts) => {
            if service::autostart()?.is_some() {
                service::enable_autostart(&pcctl_exe()?, &opts)?;
            }
            if service::stop()? { start(&opts) } else { Ok(()) }
        }
        Cmd::Autostart(Some(opts)) => service::enable_autostart(&pcctl_exe()?, &opts).map(|_| ()),
        Cmd::Autostart(None) => service::disable_autostart().map(|_| ()),
    }
}

fn snapshot(io: &mut Wasapi) -> Result<Snapshot, String> {
    let running = service::running()?;
    Ok(Snapshot {
        outputs: io.endpoints().map_err(|e| e.to_string())?,
        default_id: io.default_id().ok(),
        running,
        event: if running { service::last_event() } else { None },
        autostart: service::autostart()?.as_deref().and_then(audio::autostart_opts),
        problem: String::new(),
    })
}

/// Emits only when something changed, so an open window stays idle.
pub fn run(commands: Receiver<Cmd>, emit: impl Fn(Snapshot)) {
    let mut io = match Wasapi::new() {
        Ok(io) => io,
        Err(e) => return emit(Snapshot { problem: e.to_string(), ..Snapshot::default() }),
    };
    let mut last: Option<Snapshot> = None;
    let mut problem = String::new();
    let mut polls = 0;
    loop {
        let acted = match commands.recv_timeout(POLL) {
            Ok(cmd) => {
                if cmd != Cmd::Refresh {
                    problem = execute(cmd).err().unwrap_or_default();
                }
                true
            }
            Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        polls += 1;
        if let (false, Some(last), true) = (acted, &last, polls % FULL_EVERY != 0) {
            let running = service::running().unwrap_or(last.running);
            if running == last.running && (!running || service::last_event() == last.event) {
                continue;
            }
        }
        let mut now = snapshot(&mut io).unwrap_or_else(|problem| Snapshot { problem, ..Snapshot::default() });
        if now.problem.is_empty() {
            now.problem.clone_from(&problem);
        }
        // After a command, always answer: the window is waiting for it.
        if acted || last.as_ref() != Some(&now) {
            emit(now.clone());
            last = Some(now);
        }
    }
}

/// The mirror's state in one word, how serious it is (0-3), and the full reason.
pub fn describe(s: &Snapshot) -> (&'static str, i32, String) {
    if !s.running {
        return ("Off", 0, String::new());
    }
    let event = s.event.clone().unwrap_or_default();
    let (word, level) = match event.split([' ', ':']).next().unwrap_or_default() {
        "mirroring" => ("Mirroring", 1),
        "idle" => ("Idle", 0),
        "waiting" | "paused" => ("Waiting", 2),
        // Just started, or started in a terminal without --log.
        _ => return ("Running", 0, String::new()),
    };
    (word, level, event)
}

#[derive(Debug, Clone, PartialEq)]
pub enum HeadsetCmd {
    Read,
    Apply(Setting),
}

pub struct HeadsetUpdate {
    pub status: Result<Status, String>,
    /// Set when a change wasn't confirmed.
    pub problem: Option<String>,
}

pub fn run_headset(commands: Receiver<HeadsetCmd>, emit: impl Fn(HeadsetUpdate)) {
    // The headset is opened per command, so other programs can use it in between.
    for cmd in commands {
        let update = match Headset::open() {
            Ok(mut headset) => {
                let problem = match cmd {
                    HeadsetCmd::Read => None,
                    HeadsetCmd::Apply(setting) => match headset.apply(setting) {
                        Outcome::Ok(_) => None,
                        other => Some(other.detail().to_string()),
                    },
                };
                HeadsetUpdate { status: headset.status().map_err(|e| e.to_string()), problem }
            }
            Err(e) => HeadsetUpdate { status: Err(e.to_string()), problem: None },
        };
        emit(update);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcctl::audio::{Event, WaitReason};

    fn word(event: Event) -> (&'static str, i32) {
        let s = Snapshot { running: true, event: Some(event.to_string()), ..Snapshot::default() };
        let (word, level, _) = describe(&s);
        (word, level)
    }

    // The words come from pcctl's own log lines; this fails if their wording changes.
    #[test]
    fn log_lines_become_states() {
        let mirroring = Event::Mirroring { from: "A".into(), to: "B".into(), format: "f".into() };
        assert_eq!(word(mirroring), ("Mirroring", 1));
        assert_eq!(word(Event::Idle), ("Idle", 0));
        assert_eq!(word(Event::Waiting(WaitReason::Missing { query: "MAG".into() })), ("Waiting", 2));
        assert_eq!(word(Event::Waiting(WaitReason::SourceExclusive { name: "A".into() })), ("Waiting", 2));
        assert_eq!(word(Event::Waiting(WaitReason::TargetStalled { name: "A".into() })), ("Waiting", 2));
        assert_eq!(word(Event::Started { to: "B".into() }), ("Running", 0));
        assert_eq!(describe(&Snapshot::default()).0, "Off");
    }
}
