//! Installer build: compresses the files to install (payload) and embeds the icon.
//!
//! Payload, read from `YANNSEE_PAYLOAD_DIR` (default: the workspace's `target\release`) and the
//! workspace root:
//!   yannsee.exe, yannsee_upscale.dll  (built first: see tools/build_installer.ps1)
//!   models\*.ysm                       (from the workspace's `models\`)
//!   LICENSE, NOTICE
//! Missing files are skipped (the installer then refuses to run with a clear message), so that
//! `cargo build --workspace` keeps working without a release build.

use std::fmt::Write as _;
use std::io::Cursor;
use std::path::{Path, PathBuf};

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("..");
    let bin_dir =
        std::env::var("YANNSEE_PAYLOAD_DIR").map(PathBuf::from).unwrap_or(root.join("target").join("release"));
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    println!("cargo:rerun-if-env-changed=YANNSEE_PAYLOAD_DIR");

    let mut files: Vec<(String, PathBuf)> = vec![
        ("yannsee.exe".into(), bin_dir.join("yannsee.exe")),
        ("yannsee_upscale.dll".into(), bin_dir.join("yannsee_upscale.dll")),
        ("LICENSE".into(), root.join("LICENSE")),
        ("NOTICE".into(), root.join("NOTICE")),
    ];
    if let Ok(entries) = std::fs::read_dir(root.join("models")) {
        let mut models: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "ysm"))
            .collect();
        models.sort();
        for m in models {
            files.push((format!("models\\{}", m.file_name().unwrap().to_string_lossy()), m));
        }
    }

    let mut code = String::from("pub static FILES: &[(&str, u64, u32, &[u8])] = &[\n");
    for (i, (name, path)) in files.iter().enumerate() {
        println!("cargo:rerun-if-changed={}", path.display());
        let Ok(data) = std::fs::read(path) else {
            println!("cargo:warning=fichier absent du paquet : {}", path.display());
            continue;
        };
        let packed = miniz_oxide::deflate::compress_to_vec(&data, 6);
        let dst = out.join(format!("payload_{i}.deflate"));
        std::fs::write(&dst, &packed).unwrap();
        writeln!(
            code,
            "    ({name:?}, {}, {:#010x}, include_bytes!({:?})),",
            data.len(),
            crc32fast::hash(&data),
            dst.display().to_string()
        )
        .unwrap();
    }
    code.push_str("];\n");
    std::fs::write(out.join("payload.rs"), code).unwrap();

    if std::env::var("TARGET").unwrap_or_default().contains("windows-msvc") {
        icon(&root.join("assets").join("icon.png"), &out);
    }
}

/// Same icon as YannSee (see the root build.rs): a .res file linked by MSVC.
fn icon(png_path: &Path, out: &Path) {
    println!("cargo:rerun-if-changed={}", png_path.display());
    let src = image::open(png_path).expect("assets/icon.png illisible").into_rgba8();
    let side = src.width().max(src.height());
    let mut square = image::RgbaImage::new(side, side);
    image::imageops::overlay(&mut square, &src, ((side - src.width()) / 2) as i64, ((side - src.height()) / 2) as i64);
    let mut images = Vec::new();
    for size in [16u32, 24, 32, 48, 64, 128, 256] {
        let resized = image::imageops::resize(&square, size, size, image::imageops::FilterType::Lanczos3);
        let mut png = Vec::new();
        resized.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        images.push((size, png));
    }
    let mut res = Vec::new();
    write_resource(&mut res, 0, 0, 0, &[]);
    for (i, (_, png)) in images.iter().enumerate() {
        write_resource(&mut res, 3, (i + 1) as u16, 0x1010, png);
    }
    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(&(images.len() as u16).to_le_bytes());
    for (i, (size, png)) in images.iter().enumerate() {
        let dim = if *size >= 256 { 0 } else { *size as u8 };
        group.extend_from_slice(&[dim, dim, 0, 0]);
        group.extend_from_slice(&1u16.to_le_bytes());
        group.extend_from_slice(&32u16.to_le_bytes());
        group.extend_from_slice(&(png.len() as u32).to_le_bytes());
        group.extend_from_slice(&((i + 1) as u16).to_le_bytes());
    }
    write_resource(&mut res, 14, 1, 0x1030, &group);
    let dst = out.join("setup_icon.res");
    std::fs::write(&dst, res).unwrap();
    println!("cargo:rustc-link-arg-bins={}", dst.display());
}

fn write_resource(out: &mut Vec<u8>, kind: u16, id: u16, flags: u16, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    out.extend_from_slice(&[0xFF, 0xFF]);
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&[0xFF, 0xFF]);
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&0x0409u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}
