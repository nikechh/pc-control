//! What the GUI remembers between runs: `%APPDATA%\pc-control\ui.toml`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Deserialize;

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Mirror output, as a device name.
    pub target: String,
    pub delay_ms: u32,
    /// Colors the devices had after each preset was last applied. A preset only
    /// names an OpenRGB profile, whose colors can't be read without loading it.
    pub colors: BTreeMap<String, Vec<String>>,
}

fn path() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join("pc-control").join("ui.toml"))
}

impl Config {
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

    fn to_toml(&self) -> String {
        let mut out = format!("target = {}\ndelay_ms = {}\n\n[colors]\n", quote(&self.target), self.delay_ms);
        for (name, colors) in &self.colors {
            let colors: Vec<String> = colors.iter().map(|c| quote(c)).collect();
            out.push_str(&format!("{} = [{}]\n", quote(name), colors.join(", ")));
        }
        out
    }
}

fn quote(s: &str) -> String {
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
        let config = Config {
            target: "MAG \"274\" \\ (NVIDIA)\t№1".into(),
            delay_ms: 40,
            colors: [("default".to_string(), vec!["#0000FF".to_string(), "#FFFFFF".to_string()])].into(),
        };
        assert_eq!(toml::from_str::<Config>(&config.to_toml()).unwrap(), config);
        assert_eq!(toml::from_str::<Config>("").unwrap(), Config::default());
    }
}
