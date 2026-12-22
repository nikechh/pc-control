//! The mirror as a background process: is it running, start it hidden, stop it,
//! and its sign-in entry. Shared by `pcctl audio ...` and the GUI, so both do the
//! same thing.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use super::log::Output;
use super::{autostart_command, log, mirror, wasapi, Error, Event, MirrorOpts};

const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const START_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs the mirror in this process until `stop` is set or `pcctl audio stop` signals it.
pub fn host(opts: &MirrorOpts, stop: &'static AtomicBool, out: &mut Output) -> Result<(), String> {
    let Some(_guard) = wasapi::single_instance(wasapi::MIRROR_MUTEX).map_err(|e| e.to_string())? else {
        return Err(Error::AlreadyRunning.to_string());
    };
    wasapi::watch_stop_event(wasapi::STOP_EVENT, stop).map_err(|e| e.to_string())?;
    let mut io = wasapi::Wasapi::new().map_err(|e| e.to_string())?;
    io.boost_thread();
    let result = mirror::run(&mut io, opts, stop, &mut |event: &Event| {
        if *event == Event::Idle {
            wasapi::trim_working_set(); // exit review 14A
        }
        out.line(&event.to_string())
    });
    drop(io); // release the streams before saying so
    match result {
        Ok(stats) => {
            out.line(&format!("stopped. {}", Event::Stats(stats)));
            Ok(())
        }
        Err(e) => Err(e.to_string()),
    }
}

/// The mirror holds a named mutex until it has released its streams.
pub fn running() -> Result<bool, String> {
    wasapi::instance_exists(wasapi::MIRROR_MUTEX).map_err(|e| e.to_string())
}

/// Stops a running mirror and waits for it to end. `Ok(false)` if none was running.
pub fn stop() -> Result<bool, String> {
    if !wasapi::request_stop(wasapi::STOP_EVENT).map_err(|e| e.to_string())? {
        return Ok(false);
    }
    let start = Instant::now();
    while start.elapsed() < STOP_TIMEOUT {
        if !running()? {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err("asked the audio mirror to stop, but it's still running after 5 s".into())
}

fn conhost() -> Result<String, String> {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let path = format!(r"{root}\System32\conhost.exe");
    match Path::new(&path).exists() {
        true => Ok(path),
        false => Err(format!("{path} not found; it's needed to run the mirror without a window")),
    }
}

/// `pcctl audio mirror` without a window, waiting for devices and logging, like the
/// sign-in entry. Not started through `conhost --headless`: that exits at once,
/// without running pcctl, when its stdio is NUL (found 2026-12-22).
pub fn hidden_command(pcctl_exe: &Path, opts: &MirrorOpts) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new(pcctl_exe);
    command
        .args(["audio", "mirror"])
        .args(MirrorOpts { wait: true, log: true, verbose: false, ..opts.clone() }.to_args())
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// Starts the hidden mirror now and waits until it runs. `Ok(false)` if a mirror is
/// already running; that one is left alone.
pub fn start_hidden(pcctl_exe: &Path, opts: &MirrorOpts) -> Result<bool, String> {
    if running()? {
        return Ok(false);
    }
    let mut child = hidden_command(pcctl_exe, opts).spawn().map_err(|e| format!("starting the mirror failed: {e}"))?;
    let start = Instant::now();
    while start.elapsed() < START_TIMEOUT {
        if running()? {
            return Ok(true);
        }
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            let why = last_event().unwrap_or_else(|| "it wrote no log".into());
            return Err(format!("the mirror stopped right after starting ({status}): {why}"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err("the mirror was started but isn't running after 5 s".into())
}

/// The command Windows runs at sign-in, or `None` when autostart is off.
pub fn autostart() -> Result<Option<String>, String> {
    wasapi::reg_get(&wasapi::AUTOSTART).map_err(|e| e.to_string())
}

/// Turns autostart on and returns the stored command.
pub fn enable_autostart(pcctl_exe: &Path, opts: &MirrorOpts) -> Result<String, String> {
    let command = autostart_command(&conhost()?, &pcctl_exe.to_string_lossy(), opts);
    wasapi::reg_set(&wasapi::AUTOSTART, &command).map_err(|e| e.to_string())?;
    Ok(command)
}

/// `Ok(false)` if autostart was already off.
pub fn disable_autostart() -> Result<bool, String> {
    wasapi::reg_remove(&wasapi::AUTOSTART).map_err(|e| e.to_string())
}

/// The newest event in the mirror's log, without its timestamp.
pub fn last_event() -> Option<String> {
    last_event_in(&log::default_path().ok()?)
}

fn last_event_in(path: &PathBuf) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    // Only the tail: the log can be 256 KB and the GUI asks every few seconds.
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(2048))).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    let tail = String::from_utf8_lossy(&tail);
    let line = tail.lines().rev().find(|l| !l.trim().is_empty())?;
    // "2026-12-22 13:37:08  mirroring ..."
    Some(line.get(19..).filter(|_| line.starts_with("20")).unwrap_or(line).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looking_for_a_running_mirror_does_not_take_its_name() {
        let name = format!("Local\\pcctl-test-exists-{}", std::process::id());
        assert!(!wasapi::instance_exists(&name).unwrap());
        let guard = wasapi::single_instance(&name).unwrap().expect("nothing else holds it");
        assert!(wasapi::instance_exists(&name).unwrap());
        drop(guard);
        assert!(!wasapi::instance_exists(&name).unwrap());
    }

    #[test]
    fn last_event_is_the_newest_line_without_its_time() {
        let path = std::env::temp_dir().join(format!("pcctl-last-event-{}.log", std::process::id()));
        let filler = "2026-12-22 13:00:00  idle: nothing playing\n".repeat(200);
        std::fs::write(&path, format!("{filler}2026-12-22 13:37:08  waiting for \"MAG\" to appear\n\n")).unwrap();
        let found = last_event_in(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(found.as_deref(), Some("waiting for \"MAG\" to appear"));
        assert_eq!(last_event_in(&path), None);
    }
}
