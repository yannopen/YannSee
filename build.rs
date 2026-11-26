//! Executable icon (shown by Windows Explorer).
//!
//! Generates a Windows `.res` resource file in pure Rust from `assets/icon.png`
//! (several sizes, PNG-encoded as allowed since Windows Vista), then hands it to the
//! MSVC linker, which embeds it directly. No external tool (`rc.exe`, `windres`) and
//! no C compilation.

use std::io::Cursor;
use std::path::PathBuf;

const ICON_SIZES: &[u32] = &[16, 24, 32, 48, 64, 128, 256];
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.png");
    println!("cargo:rerun-if-changed=build.rs");

    let target = std::env::var("TARGET").unwrap_or_default();
    if !target.contains("windows-msvc") {
        return;
    }

    let src =
        image::load_from_memory(include_bytes!("assets/icon.png")).expect("assets/icon.png illisible").into_rgba8();
    // Make the icon square (transparent background) to avoid any distortion.
    let side = src.width().max(src.height());
    let mut square = image::RgbaImage::new(side, side);
    image::imageops::overlay(&mut square, &src, ((side - src.width()) / 2) as i64, ((side - src.height()) / 2) as i64);

    let mut images = Vec::new();
    for &size in ICON_SIZES {
        let resized = image::imageops::resize(&square, size, size, image::imageops::FilterType::Lanczos3);
        let mut png = Vec::new();
        resized.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).expect("encodage PNG de l'icône");
        images.push((size, png));
    }

    let mut res = Vec::new();
    // An empty leading resource: signature of a 32-bit .res file.
    write_resource(&mut res, 0, 0, 0, &[]);
    for (i, (_, png)) in images.iter().enumerate() {
        write_resource(&mut res, RT_ICON, (i + 1) as u16, 0x1010, png);
    }
    // Icon directory (GRPICONDIR) referencing the images above.
    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes()); // reserved
    group.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    group.extend_from_slice(&(images.len() as u16).to_le_bytes());
    for (i, (size, png)) in images.iter().enumerate() {
        let dim = if *size >= 256 { 0 } else { *size as u8 }; // 0 = 256
        group.extend_from_slice(&[dim, dim, 0, 0]);
        group.extend_from_slice(&1u16.to_le_bytes()); // planes
        group.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        group.extend_from_slice(&(png.len() as u32).to_le_bytes());
        group.extend_from_slice(&((i + 1) as u16).to_le_bytes());
    }
    write_resource(&mut res, RT_GROUP_ICON, 1, 0x1030, &group);

    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("yannsee_icon.res");
    std::fs::write(&out, res).expect("écriture du .res");
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

/// Appends an entry in .res format (numeric types and names).
fn write_resource(out: &mut Vec<u8>, kind: u16, id: u16, flags: u16, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // DataSize
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&[0xFF, 0xFF]);
    out.extend_from_slice(&kind.to_le_bytes()); // TYPE (ordinal)
    out.extend_from_slice(&[0xFF, 0xFF]);
    out.extend_from_slice(&id.to_le_bytes()); // NAME (ordinal)
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&flags.to_le_bytes()); // MemoryFlags
    out.extend_from_slice(&0x0409u16.to_le_bytes()); // LanguageId (en-US)
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}
