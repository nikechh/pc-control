//! What the window and the tray share: `%APPDATA%\pc-control\ui.toml`.
//! Only the window writes it.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::Deserialize;

use crate::audio::MirrorOpts;

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Mirror output, as a device name.
    pub target: String,
    pub delay_ms: u32,
    /// Colors the devices had after each preset was last applied. A preset only
    /// names an OpenRGB profile, whose colors can't be read without loading it.
    pub colors: BTreeMap<String, Vec<String>>,
    /// Hotkeys that differ from the defaults, by action id.
    pub hotkeys: BTreeMap<String, String>,
}

/// Everything a hotkey can do: id, what the user sees, default.
pub const ACTIONS: [(&str, &str, &str); 6] = [
    ("preset1", "First preset", "Ctrl+Alt+1"),
    ("preset2", "Second preset", "Ctrl+Alt+2"),
    ("preset3", "Third preset", "Ctrl+Alt+3"),
    ("preset4", "Fourth preset", "Ctrl+Alt+4"),
    ("mirror", "Mirror on or off", "Ctrl+Alt+M"),
    ("window", "Open the window", "Ctrl+Alt+P"),
];

/// A key with Ctrl and/or Alt, as RegisterHotKey takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// Windows virtual-key code: '0'-'9', 'A'-'Z' or F1-F12.
    pub key: u8,
}

const F1: u8 = 0x70;

impl Hotkey {
    /// `None` without Ctrl or Alt: a plain letter would stop working everywhere else.
    pub fn parse(text: &str) -> Option<Self> {
        let mut hotkey = Self { ctrl: false, alt: false, shift: false, key: 0 };
        for part in text.split('+').map(str::trim) {
            match part.to_ascii_uppercase().as_str() {
                "CTRL" => hotkey.ctrl = true,
                "ALT" => hotkey.alt = true,
                "SHIFT" => hotkey.shift = true,
                _ if hotkey.key != 0 => return None,
                k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => hotkey.key = k.as_bytes()[0],
                k => match k.strip_prefix('F').and_then(|n| n.parse::<u8>().ok()) {
                    Some(n @ 1..=12) => hotkey.key = F1 + n - 1,
                    _ => return None,
                },
            }
        }
        (hotkey.key != 0 && (hotkey.ctrl || hotkey.alt)).then_some(hotkey)
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (on, name) in [(self.ctrl, "Ctrl+"), (self.alt, "Alt+"), (self.shift, "Shift+")] {
            if on {
                f.write_str(name)?;
            }
        }
        match self.key {
            F1..=0x7B => write!(f, "F{}", self.key - F1 + 1),
            key => write!(f, "{}", char::from(key)),
        }
    }
}

fn path() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join("pc-control").join("ui.toml"))
}

impl Settings {
    /// Missing or damaged files only cost the remembered values.
    pub fn load() -> Self {
        path().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| toml::from_str(&t).ok()).unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let path = path().ok_or("APPDATA isn't set")?;
        let dir = path.parent().expect("has a parent");
        let fail = |e: std::io::Error| format!("can't save {}: {e}", path.display());
        std::fs::create_dir_all(dir).map_err(fail)?;
        std::fs::write(&path, self.to_toml()).map_err(fail)
    }

    /// How the mirror runs without a window: waiting for its devices, and logging.
    pub fn mirror_opts(&self) -> MirrorOpts {
        MirrorOpts { to: self.target.clone(), delay_ms: self.delay_ms, wait: true, log: true, ..Default::default() }
    }

    /// One per action, in `ACTIONS` order. An unreadable saved one falls back to its default.
    pub fn hotkeys(&self) -> [Hotkey; ACTIONS.len()] {
        ACTIONS.map(|(id, _, default)| {
            let saved = self.hotkeys.get(id).and_then(|text| Hotkey::parse(text));
            saved.unwrap_or_else(|| Hotkey::parse(default).expect("defaults are valid"))
        })
    }

    fn to_toml(&self) -> String {
        let mut out = format!("target = {}\ndelay_ms = {}\n\n[colors]\n", quote(&self.target), self.delay_ms);
        for (name, colors) in &self.colors {
            let colors: Vec<String> = colors.iter().map(|c| quote(c)).collect();
            out.push_str(&format!("{} = [{}]\n", quote(name), colors.join(", ")));
        }
        out.push_str("\n[hotkeys]\n");
        for (id, keys) in &self.hotkeys {
            out.push_str(&format!("{} = {}\n", quote(id), quote(keys)));
        }
        out
    }
}

pub(crate) fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out + "\""
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_text_reads_back() {
        let config = Settings {
            target: "MAG \"274\" \\ (NVIDIA)\t№1".into(),
            delay_ms: 40,
            colors: [("default".to_string(), vec!["#0000FF".to_string(), "#FFFFFF".to_string()])].into(),
            hotkeys: [("mirror".to_string(), "Ctrl+Shift+F9".to_string())].into(),
        };
        assert_eq!(toml::from_str::<Settings>(&config.to_toml()).unwrap(), config);
        assert_eq!(toml::from_str::<Settings>("").unwrap(), Settings::default());
    }

    #[test]
    fn hotkeys_read_back_and_need_ctrl_or_alt() {
        for text in ["Ctrl+Alt+1", "Alt+F12", "Ctrl+Shift+M"] {
            assert_eq!(Hotkey::parse(text).unwrap().to_string(), text);
        }
        for text in ["", "M", "Shift+M", "Ctrl", "Ctrl+F13", "Ctrl+A+B", "Ctrl+$", "Ctrl+É"] {
            assert_eq!(Hotkey::parse(text), None, "{text}");
        }
        let settings = Settings { hotkeys: [("mirror".into(), "Alt+F9".into()), ("window".into(), "junk".into())].into(), ..Default::default() };
        let keys = settings.hotkeys().map(|k| k.to_string());
        assert_eq!(keys, ["Ctrl+Alt+1", "Ctrl+Alt+2", "Ctrl+Alt+3", "Ctrl+Alt+4", "Alt+F9", "Ctrl+Alt+P"]);
    }
}
