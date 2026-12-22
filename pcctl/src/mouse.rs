//! The mouse settings pc-control keeps: `%APPDATA%\pc-control\mouse.toml`. While that
//! file exists, the app is in charge of the mouse and the tray sets it again each time
//! it wakes up. Without it the mouse uses its own profile.
//!
//! Separate from ui.toml because the window, the tray and the CLI all write it.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde::Deserialize;

use crate::hidpp::{self, is_event, Mouse, Settings, HID_ID, RECEIVER_ID, REPORT_LEN};
use crate::report::Outcome;
use crate::transport::{Hid, HidId, Transport};

/// How long to wait before looking again for a receiver that isn't there.
const NO_RECEIVER: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Table {
    pub dpi: u16,
    pub report_rate: u16,
}

impl Table {
    pub fn settings(self) -> Result<Settings, String> {
        Settings { dpi: self.dpi, report_rate: self.report_rate }.check()
    }
}

pub fn to_toml(s: Settings) -> String {
    format!("dpi = {}\nreport_rate = {}\n", s.dpi, s.report_rate)
}

fn path() -> Result<PathBuf, String> {
    let appdata = std::env::var_os("APPDATA").ok_or("APPDATA isn't set")?;
    Ok(PathBuf::from(appdata).join("pc-control").join("mouse.toml"))
}

/// `Ok(None)`: the app isn't in charge of the mouse.
pub fn saved() -> Result<Option<Settings>, String> {
    load(&path()?)
}

fn load(path: &Path) -> Result<Option<Settings>, String> {
    let fail = |e: String| format!("{}: {e}", path.display());
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let table: Table = toml::from_str(&text).map_err(|e| fail(e.message().to_string()))?;
            table.settings().map(Some).map_err(fail)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(fail(e.to_string())),
    }
}

fn save(path: &Path, settings: Option<Settings>) -> Result<(), String> {
    let result = match settings {
        Some(s) => path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(path, to_toml(s))),
        None => std::fs::remove_file(path).or_else(|e| if e.kind() == ErrorKind::NotFound { Ok(()) } else { Err(e) }),
    };
    result.map_err(|e| format!("can't save {}: {e}", path.display()))
}

/// Saves the settings and sends them now; `None` gives the mouse back to its profile.
/// A sleeping mouse gets them from the tray when it wakes up.
pub fn set(settings: Option<Settings>) -> Outcome {
    if let Err(e) = settings.map_or(Ok(()), |s| s.check().map(|_| ())).and_then(|()| save(&path()?, settings)) {
        return Outcome::Failed(e);
    }
    match (Mouse::open(), settings) {
        (Ok(mut mouse), Some(s)) => mouse.apply(s),
        (Ok(mut mouse), None) => mouse.release(),
        (Err(e), _) => hidpp::outcome(e),
    }
}

/// For the tray: sets the saved settings now and whenever the mouse seems to have woken
/// up. In between, two threads only wait for a report, so this costs no CPU.
pub fn watch() {
    for id in [RECEIVER_ID, HID_ID] {
        std::thread::spawn(move || watch_collection(id));
    }
}

fn watch_collection(id: HidId) {
    loop {
        if let Ok(Some(mut receiver)) = Hid::open(id) {
            reapply();
            let mut report = [0u8; REPORT_LEN];
            while let Ok(n) = receiver.read_timeout(&mut report, Duration::MAX) {
                if is_event(&report[..n]) {
                    reapply();
                }
            }
        }
        std::thread::sleep(NO_RECEIVER);
    }
}

/// Does nothing when the mouse already has the settings, so extra calls are harmless.
fn reapply() {
    // Both threads can hear the same wake-up; one after the other, the second finds nothing to do.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock();
    if let Ok(Some(settings)) = saved() {
        // Right after waking up the mouse can miss requests.
        for _ in 0..3 {
            match Mouse::open().map(|mut m| m.apply(settings)) {
                Ok(Outcome::Ok(_)) => return,
                _ => std::thread::sleep(Duration::from_millis(300)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_saved_file_reads_back_and_its_absence_means_off() {
        let path = std::env::temp_dir().join(format!("pcctl-mouse-{}", std::process::id())).join("mouse.toml");
        assert_eq!(load(&path), Ok(None));
        let settings = Settings { dpi: 1600, report_rate: 2000 };
        save(&path, Some(settings)).unwrap();
        assert_eq!(load(&path), Ok(Some(settings)));
        std::fs::write(&path, "dpi = 1601\nreport_rate = 1000\n").unwrap();
        assert!(load(&path).unwrap_err().contains("steps of 50"));
        save(&path, None).unwrap();
        save(&path, None).unwrap();
        assert_eq!(load(&path), Ok(None));
        std::fs::remove_dir(path.parent().unwrap()).unwrap();
    }
}
