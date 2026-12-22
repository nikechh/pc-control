//! Presets: small TOML files naming what to apply, e.g.
//!
//! ```toml
//! # %APPDATA%\pc-control\presets\gaming.toml
//! [lighting.ram]
//! mode = "Direct"
//! colors = ["#FF2A3D"]          # one for all LEDs, or one per LED
//!
//! [mouse]
//! dpi = 1600
//! report_rate = 1000
//! ```
//!
//! or, for a profile made in OpenRGB itself, `openrgb_profile = "gaming"`.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::hidpp::Settings as MouseSettings;
use crate::mouse;
use crate::openrgb::{self, Change, Client, Color, Target};
use crate::report::Outcome;
use crate::settings::quote;

const TARGETS: [(&str, Target); 3] = [("ram", Target::Ram), ("gpu", Target::Gpu), ("board", Target::Board)];

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preset {
    /// Name of a profile saved in OpenRGB.
    pub openrgb_profile: Option<String>,
    /// By device: ram, gpu, board. Applied after the profile.
    #[serde(default)]
    pub lighting: BTreeMap<String, Light>,
    pub mouse: Option<mouse::Table>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Light {
    pub mode: String,
    #[serde(default)]
    pub colors: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum PresetError {
    #[error("preset name \"{0}\" may only contain letters, digits, '-' and '_' (or pass a path to a .toml file)")]
    BadName(String),
    #[error("APPDATA isn't set, so the presets folder can't be found; pass a path to the .toml file instead")]
    NoAppData,
    #[error("preset file not found: {}", .0.display())]
    NotFound(PathBuf),
    #[error("can't read {}: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{}: {message}", path.display())]
    Invalid { path: PathBuf, message: String },
    #[error("{}: the preset doesn't set anything (for example: openrgb_profile = \"default\")", .0.display())]
    Empty(PathBuf),
}

pub fn presets_dir() -> Result<PathBuf, PresetError> {
    let appdata = std::env::var_os("APPDATA").ok_or(PresetError::NoAppData)?;
    Ok(PathBuf::from(appdata).join("pc-control").join("presets"))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// A path (anything ending in `.toml` or containing a separator) is used as is;
/// a bare name maps to `<presets_dir>/<name>.toml`.
pub fn resolve_path(arg: &str) -> Result<PathBuf, PresetError> {
    if arg.ends_with(".toml") || arg.contains(['/', '\\']) {
        return Ok(PathBuf::from(arg));
    }
    if !valid_name(arg) {
        return Err(PresetError::BadName(arg.to_string()));
    }
    Ok(presets_dir()?.join(format!("{arg}.toml")))
}

/// Presets in the presets folder, "default" first. A missing folder is an empty list.
pub fn names() -> Vec<String> {
    let Ok(dir) = presets_dir() else { return Vec::new() };
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| p.extension().is_some_and(|e| e == "toml"))
        .filter_map(|p| Some(p.file_stem()?.to_str()?.to_string()))
        .collect();
    names.sort_by_key(|n| (n != "default", n.to_lowercase()));
    names
}

/// Loads the preset (a name or a path) and applies its lighting. One result per device,
/// or one without a device when it concerns all of them.
pub fn apply(client: &mut Client, name: &str) -> Vec<(Option<Target>, Outcome)> {
    let preset = match resolve_path(name).and_then(|path| load(&path)) {
        Ok(preset) => preset,
        Err(e) => return vec![(None, Outcome::Failed(e.to_string()))],
    };
    let mut results = Vec::new();
    if let Some(profile) = &preset.openrgb_profile {
        results.push((None, openrgb::apply_profile(client, profile)));
    }
    for (key, target) in TARGETS {
        if let Some(light) = preset.lighting.get(key) {
            // `parse` refused anything that isn't a color.
            let colors = light.colors.iter().filter_map(|c| Color::from_hex(c)).collect();
            let change = Change::Colors { mode: light.mode.clone(), colors };
            results.push((Some(target), openrgb::apply(client, target, &change)));
        }
    }
    results
}

/// Applies the preset's mouse settings, and keeps them for when the mouse wakes up.
/// `None` if it has none, or if it can't be read (`apply` reports that).
pub fn apply_mouse(name: &str) -> Option<Outcome> {
    let table = load(&resolve_path(name).ok()?).ok()?.mouse?;
    // `parse` refused values the mouse doesn't take.
    table.settings().ok().map(|s| mouse::set(Some(s)))
}

/// Saves the current lighting of every device found as a preset in `dir`, replacing
/// one with the same name. `mouse`: its settings, if the app is in charge of it.
pub fn save_current(client: &mut Client, dir: &Path, name: &str, mouse: Option<MouseSettings>) -> Outcome {
    try_save_current(client, dir, name, mouse).unwrap_or_else(Outcome::Failed)
}

fn try_save_current(
    client: &mut Client,
    dir: &Path,
    name: &str,
    mouse: Option<MouseSettings>,
) -> Result<Outcome, String> {
    if !valid_name(name) {
        return Err(PresetError::BadName(name.to_string()).to_string());
    }
    let controllers = client.controllers().map_err(|e| e.to_string())?;
    let mut text = String::from("# Saved by pc-control. \"colors\" holds one for all LEDs, or one per LED.\n");
    let mut saved = 0;
    for (key, target) in TARGETS {
        let found = openrgb::resolve(&controllers, target, None).ok();
        if let Some(Change::Colors { mode, colors }) = found.and_then(|i| openrgb::current(&controllers[i])) {
            let colors: Vec<_> = colors.iter().map(|c| quote(&c.to_string())).collect();
            text.push_str(&format!("\n[lighting.{key}]\nmode = {}\ncolors = [{}]\n", quote(&mode), colors.join(", ")));
            saved += 1;
        }
    }
    if saved == 0 {
        return Err("OpenRGB found no device whose lighting could be saved".into());
    }
    if let Some(settings) = mouse {
        text.push_str(&format!("\n[mouse]\n{}", mouse::to_toml(settings)));
    }
    let path = dir.join(format!("{name}.toml"));
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&path, text))
        .map_err(|e| format!("can't write {}: {e}", path.display()))?;
    Ok(Outcome::Ok(format!("saved {saved} devices as \"{name}\"")))
}

pub fn load(path: &Path) -> Result<Preset, PresetError> {
    let text = std::fs::read_to_string(path).map_err(|source| match source.kind() {
        io::ErrorKind::NotFound => PresetError::NotFound(path.to_path_buf()),
        _ => PresetError::Read { path: path.to_path_buf(), source },
    })?;
    parse(&text, path)
}

pub fn parse(text: &str, path: &Path) -> Result<Preset, PresetError> {
    let preset: Preset = toml::from_str(text)
        .map_err(|e| PresetError::Invalid { path: path.to_path_buf(), message: e.message().to_string() })?;
    let invalid = |message| Err(PresetError::Invalid { path: path.to_path_buf(), message });
    for (key, light) in &preset.lighting {
        if !TARGETS.iter().any(|(known, _)| known == key) {
            return invalid(format!("unknown device \"{key}\" (known: ram, gpu, board)"));
        }
        if let Some(bad) = light.colors.iter().find(|c| Color::from_hex(c).is_none()) {
            return invalid(format!("\"{bad}\" isn't a color (expected e.g. #FF8800)"));
        }
    }
    if let Some(Err(e)) = preset.mouse.map(mouse::Table::settings) {
        return invalid(e);
    }
    if preset.openrgb_profile.is_none() && preset.lighting.is_empty() && preset.mouse.is_none() {
        return Err(PresetError::Empty(path.to_path_buf()));
    }
    Ok(preset)
}
