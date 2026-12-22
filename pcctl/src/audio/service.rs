//! The mirror as a background process: is it running, start it hidden, stop it,
//! and its sign-in entry. Shared by `pcctl audio ...` and the GUI, so both do the
//! same thing.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{autostart_args, autostart_command, log, wasapi, MirrorOpts};

const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// The mirror holds a named mutex until it has released its streams.
pub fn running() -> Result<bool, String> {
    Ok(wasapi::single_instance(wasapi::MIRROR_MUTEX).map_err(|e| e.to_string())?.is_none())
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

/// Starts `pcctl audio mirror` without a window, exactly as the sign-in entry does.
/// `Ok(false)` if a mirror is already running; that one is left alone.
pub fn start_hidden(pcctl_exe: &Path, opts: &MirrorOpts) -> Result<bool, String> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    if running()? {
        return Ok(false);
    }
    std::process::Command::new(conhost()?)
        .args(autostart_args(&pcctl_exe.to_string_lossy(), opts))
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("starting the mirror failed: {e}"))?;
    Ok(true)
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
