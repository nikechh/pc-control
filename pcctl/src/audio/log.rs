//! Where the mirror's event lines go: the console, plus a log file with `--log`
//! (autostart has no window, T10). Moved out of main.rs so rotation is tested
//! (exit review 6A).
//!
//! ```text
//!   Output::open(Some(path))
//!     size(path) > 256 KB ─► rename to *.old.log (replacing the previous one)
//!     append ─► "YYYY-MM-DD HH:MM:SS <line>"
//!   so the two files never take more than ~512 KB.
//! ```
//!
//! Writes are best effort: a closed console (hidden mirror) or a full disk must
//! never stop the audio, so errors are ignored. `println!` would panic instead.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const ROTATE_BYTES: u64 = 256 * 1024;

/// `%LOCALAPPDATA%\pc-control\audio-mirror.log`.
pub fn default_path() -> Result<PathBuf, String> {
    let base = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA isn't set; can't place the log file")?;
    Ok(Path::new(&base).join("pc-control").join("audio-mirror.log"))
}

pub struct Output {
    file: Option<File>,
    console: bool,
    stamp: fn() -> String,
}

impl Output {
    /// Console only.
    pub fn console() -> Self {
        Self { file: None, console: true, stamp: String::new }
    }

    /// Console plus the log at `path`, rotated first if it's over `ROTATE_BYTES`.
    /// `stamp` gives the timestamp written before each log line.
    pub fn open(path: &Path, console: bool, stamp: fn() -> String) -> Result<Self, String> {
        let fail = |e: std::io::Error| format!("can't open the log {}: {e}", path.display());
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(fail)?;
        }
        if std::fs::metadata(path).is_ok_and(|m| m.len() > ROTATE_BYTES) {
            std::fs::rename(path, path.with_extension("old.log")).map_err(fail)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path).map_err(fail)?;
        Ok(Self { file: Some(file), console, stamp })
    }

    pub fn line(&mut self, text: &str) {
        if self.console {
            let _ = writeln!(std::io::stdout().lock(), "{text}");
        }
        self.log_only(text);
    }

    /// The log only (for lines the caller already shows on the console).
    pub fn log_only(&mut self, text: &str) {
        if let Some(file) = &mut self.file {
            let _ = writeln!(file, "{} {text}", (self.stamp)());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp() -> String {
        "2026-12-22 14:00:00".into()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pcctl-log-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("sub").join("audio-mirror.log")
    }

    #[test]
    fn creates_the_folder_and_appends_stamped_lines() {
        let path = scratch("append");
        for text in ["first", "second"] {
            let mut out = Output::open(&path, false, stamp).unwrap();
            out.line(text);
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "2026-12-22 14:00:00 first\n2026-12-22 14:00:00 second\n");
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn rotates_once_over_the_limit_replacing_the_old_log() {
        let path = scratch("rotate");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let old = path.with_extension("old.log");
        std::fs::write(&old, "older").unwrap();
        // At the limit: kept.
        std::fs::write(&path, vec![b'x'; ROTATE_BYTES as usize]).unwrap();
        Output::open(&path, false, stamp).unwrap().line("a");
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "older");
        // Over it: moved aside, replacing the previous old log; a fresh log starts.
        Output::open(&path, false, stamp).unwrap().line("b");
        assert_eq!(std::fs::metadata(&old).unwrap().len(), ROTATE_BYTES + "2026-12-22 14:00:00 a\n".len() as u64);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "2026-12-22 14:00:00 b\n");
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn an_unwritable_log_is_an_error_at_open() {
        // A file where the folder should be.
        let path = scratch("blocked");
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        std::fs::write(dir, "not a folder").unwrap();
        let e = Output::open(&path, false, stamp).err().unwrap();
        assert!(e.starts_with("can't open the log"), "{e}");
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
}
