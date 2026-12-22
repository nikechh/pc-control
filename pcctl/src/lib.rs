//! pc-control: apply lighting and peripheral settings without vendor software.

pub mod audio;
pub mod hidpp;
pub mod hyperx;
#[cfg(windows)]
pub mod mouse;
pub mod openrgb;
pub mod preset;
pub mod report;
pub mod settings;
pub mod transport;
#[cfg(windows)]
pub mod tray;
