//! Writes assets/pc-control.ico, the icon of the .exe files, from the same drawing the
//! window and the tray use. Run it from the repo root after changing that drawing:
//!
//!     cargo run -p pcctl --example make_icon

fn main() -> std::io::Result<()> {
    const SIZES: [usize; 7] = [16, 20, 24, 32, 48, 64, 128];
    let images = SIZES.map(pcctl::tray::icon_image);
    let mut file = vec![0, 0, 1, 0, SIZES.len() as u8, 0];
    let mut offset = file.len() + 16 * SIZES.len();
    for (size, image) in SIZES.iter().zip(&images) {
        file.extend([*size as u8, *size as u8, 0, 0, 1, 0, 32, 0]);
        file.extend((image.len() as u32).to_le_bytes());
        file.extend((offset as u32).to_le_bytes());
        offset += image.len();
    }
    file.extend(images.concat());
    std::fs::write("assets/pc-control.ico", file)
}
