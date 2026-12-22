//! pc-control: apply lighting and peripheral settings without vendor software.

pub mod audio;
pub mod hyperx;
pub mod openrgb;
pub mod preset;
pub mod report;
pub mod settings;
pub mod transport;
#[cfg(windows)]
pub mod tray;
