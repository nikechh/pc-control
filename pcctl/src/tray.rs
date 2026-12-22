//! What the tray process and the other programs agree on: its window name, the
//! messages it takes, its sign-in entry, and the icon.

use std::path::Path;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, PostMessageW, SendMessageTimeoutW, SMTO_ABORTIFHUNG, SMTO_BLOCK, WM_APP,
};

use crate::audio::wasapi::{self, RegValue};

pub const CLASS: PCWSTR = w!("pc-control-tray");

/// Start the mirror inside the tray process, with the saved output and delay.
pub const MSG_START_MIRROR: u32 = WM_APP + 1;
/// Read the settings again and register the hotkeys. Answers a bit per hotkey (in
/// `settings::ACTIONS` order) that another program has taken.
pub const MSG_RELOAD_HOTKEYS: u32 = WM_APP + 2;
/// Let go of the hotkeys while the window records a new one.
pub const MSG_PAUSE_HOTKEYS: u32 = WM_APP + 3;
pub const MSG_EXIT: u32 = WM_APP + 4;

fn window() -> Option<HWND> {
    unsafe { FindWindowW(CLASS, PCWSTR::null()) }.ok().filter(|h| !h.is_invalid())
}

pub fn running() -> bool {
    window().is_some()
}

/// `false` if there's no tray process.
pub fn post(message: u32) -> bool {
    window().is_some_and(|h| unsafe { PostMessageW(Some(h), message, WPARAM(0), LPARAM(0)) }.is_ok())
}

/// See `MSG_RELOAD_HOTKEYS`. 0 without a tray process.
pub fn reload_hotkeys() -> usize {
    let mut answer = 0;
    if let Some(h) = window() {
        unsafe {
            SendMessageTimeoutW(h, MSG_RELOAD_HOTKEYS, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG | SMTO_BLOCK, 500, Some(&mut answer));
        }
    }
    answer
}

const AUTOSTART: RegValue<'static> =
    RegValue { key: r"Software\Microsoft\Windows\CurrentVersion\Run", name: "pc-control tray" };
/// Also start the mirror.
pub const MIRROR_FLAG: &str = "--mirror";

/// `None`: no sign-in entry. `Some(mirror)`: whether it also starts the mirror.
pub fn autostart() -> Result<Option<bool>, String> {
    let entry = wasapi::reg_get(&AUTOSTART).map_err(|e| e.to_string())?;
    Ok(entry.map(|command| command.ends_with(MIRROR_FLAG)))
}

pub fn set_autostart(tray_exe: &Path, mirror: bool) -> Result<(), String> {
    let flag = if mirror { format!(" {MIRROR_FLAG}") } else { String::new() };
    wasapi::reg_set(&AUTOSTART, &format!("\"{}\"{flag}", tray_exe.display())).map_err(|e| e.to_string())
}

pub fn remove_autostart() -> Result<(), String> {
    wasapi::reg_remove(&AUTOSTART).map(|_| ()).map_err(|e| e.to_string())
}

/// The app's icon as RGBA: a tall and two wide rounded blocks, like the device picture.
pub fn icon_rgba(size: usize) -> Vec<u8> {
    // left, top, right, bottom in 32nds, then the color
    const BLOCKS: [([f32; 4], [u8; 3]); 3] = [
        ([2.0, 2.0, 12.0, 30.0], [0x2F, 0x6B, 0xFF]),
        ([14.0, 2.0, 30.0, 15.0], [0x2B, 0xD4, 0x5A]),
        ([14.0, 17.0, 30.0, 30.0], [0x8A, 0x4C, 0xFF]),
    ];
    const RADIUS: f32 = 3.0;
    /// Samples per pixel and direction, for smooth corners.
    const N: usize = 4;
    let inside = |[l, t, r, b]: [f32; 4], x: f32, y: f32| {
        let dx = (l + RADIUS - x).max(x - (r - RADIUS)).max(0.0);
        let dy = (t + RADIUS - y).max(y - (b - RADIUS)).max(0.0);
        dx * dx + dy * dy <= RADIUS * RADIUS
    };
    let at = |pixel: usize, sample: usize| (pixel as f32 + (sample as f32 + 0.5) / N as f32) * 32.0 / size as f32;
    let mut out = Vec::with_capacity(size * size * 4);
    for y in 0..size {
        for x in 0..size {
            let covered = BLOCKS.map(|(block, _)| {
                (0..N * N).filter(|s| inside(block, at(x, s % N), at(y, s / N))).count()
            });
            let total: usize = covered.iter().sum();
            for channel in 0..3 {
                let sum: usize = BLOCKS.iter().zip(covered).map(|((_, c), n)| usize::from(c[channel]) * n).sum();
                out.push(sum.checked_div(total).unwrap_or(0) as u8);
            }
            out.push((total * 255 / (N * N)) as u8);
        }
    }
    out
}

/// The icon as one image of an .ico file: header, BGRA rows from the bottom, empty mask.
pub fn icon_image(size: usize) -> Vec<u8> {
    let rgba = icon_rgba(size);
    let mask = size.div_ceil(32) * 4 * size;
    let mut image = Vec::with_capacity(40 + rgba.len() + mask);
    // BITMAPINFOHEADER; the height counts the picture and the mask.
    for field in [40, size as u32, 2 * size as u32, 1 | 32 << 16, 0, 0, 0, 0, 0, 0] {
        image.extend_from_slice(&field.to_le_bytes());
    }
    for row in rgba.chunks_exact(size * 4).rev() {
        image.extend(row.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], p[3]]));
    }
    image.resize(image.len() + mask, 0);
    image
}
