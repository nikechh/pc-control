//! Audio mirror and headset, each on its own thread because both can block.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use pcctl::audio::{self, service, wasapi::Wasapi, AudioIo, Endpoint, MirrorOpts};
use pcctl::hyperx::{Headset, Setting, Status};
use pcctl::report::Outcome;
use pcctl::tray;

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
    /// Start the mirror at sign-in; the tray icon runs it, so this turns that on too.
    Autostart(bool),
    /// Tray icon now and at every sign-in.
    Tray(bool),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    pub outputs: Vec<Endpoint>,
    pub default_id: Option<String>,
    pub running: bool,
    /// Newest line of the mirror's log.
    pub event: Option<String>,
    /// Set up with `pcctl audio autostart`, without the tray.
    pub autostart: Option<MirrorOpts>,
    /// The tray's sign-in entry, and whether it starts the mirror.
    pub tray_autostart: Option<bool>,
    pub tray: bool,
    pub problem: String,
}

/// The other programs are installed beside this one.
fn sibling(name: &str) -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?.with_file_name(name);
    if exe.exists() { Ok(exe) } else { Err(format!("{} not found", exe.display())) }
}

fn wait_until(what: &str, done: impl Fn() -> bool) -> Result<(), String> {
    let start = Instant::now();
    while !done() {
        if start.elapsed() > Duration::from_secs(5) {
            return Err(format!("{what} after 5 s"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// In the tray process if there is one (one program less), otherwise in a hidden pcctl.exe.
fn start(opts: &MirrorOpts) -> Result<(), String> {
    if tray::post(tray::MSG_START_MIRROR) {
        return wait_until("the mirror isn't running", || service::running().unwrap_or(false));
    }
    service::start_hidden(&sibling("pcctl.exe")?, opts).map(|_| ())
}

fn set_tray(on: bool, mirror: bool) -> Result<(), String> {
    if on {
        let exe = sibling("pc-control-tray.exe")?;
        tray::set_autostart(&exe, mirror)?;
        if !tray::running() {
            std::process::Command::new(&exe).spawn().map_err(|e| format!("starting the tray icon failed: {e}"))?;
        }
    } else {
        tray::remove_autostart()?;
        tray::post(tray::MSG_EXIT);
    }
    wait_until(if on { "the tray icon isn't there" } else { "the tray icon is still there" }, || tray::running() == on)
}

fn execute(cmd: Cmd) -> Result<(), String> {
    match cmd {
        Cmd::Refresh => Ok(()),
        Cmd::Start(opts) => start(&opts),
        Cmd::Stop => service::stop().map(|_| ()),
        Cmd::Change(opts) => {
            if service::autostart()?.is_some() {
                service::enable_autostart(&sibling("pcctl.exe")?, &opts)?;
            }
            if service::stop()? { start(&opts) } else { Ok(()) }
        }
        Cmd::Autostart(on) => {
            // One entry at most, or two mirrors would compete at sign-in.
            service::disable_autostart()?;
            if on || tray::autostart()?.is_some() { set_tray(true, on) } else { Ok(()) }
        }
        Cmd::Tray(on) => set_tray(on, tray::autostart()? == Some(true)),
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
        tray_autostart: tray::autostart()?,
        tray: tray::running(),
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
            let same_event = !running || service::last_event() == last.event;
            if running == last.running && same_event && tray::running() == last.tray {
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
