//! EXIF orientation (tag 0x0112): reading (JPEG, RAF), applying it to decoded pixels,
//! and **lossless** JPEG rotation by rewriting only the orientation tag
//! (the compressed data is never touched).
//!
//! EXIF values: 1 normal, 2 mirror H, 3 180°, 4 mirror V, 5 transpose,
//! 6 rotate 90° clockwise, 7 transverse, 8 rotate 90° counter-clockwise.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use super::decoder::{DecodedImage, Pixels};

const TAG_ORIENTATION: u16 = 0x0112;
const TYPE_SHORT: u16 = 3;

// --- TIFF / EXIF reading -------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Tiff<'a> {
    data: &'a [u8],
    le: bool,
}

impl<'a> Tiff<'a> {
    fn new(data: &'a [u8]) -> Option<Self> {
        let le = match data.get(0..4)? {
            b"II*\0" => true,
            b"MM\0*" => false,
            _ => return None,
        };
        Some(Self { data, le })
    }
    fn u16(&self, off: usize) -> Option<u16> {
        let b: [u8; 2] = self.data.get(off..off + 2)?.try_into().ok()?;
        Some(if self.le { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) })
    }
    fn u32(&self, off: usize) -> Option<u32> {
        let b: [u8; 4] = self.data.get(off..off + 4)?.try_into().ok()?;
        Some(if self.le { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
    }
    fn put_u16(&self, v: u16) -> [u8; 2] {
        if self.le { v.to_le_bytes() } else { v.to_be_bytes() }
    }
    fn put_u32(&self, v: u32) -> [u8; 4] {
        if self.le { v.to_le_bytes() } else { v.to_be_bytes() }
    }
    fn ifd0(&self) -> Option<usize> {
        Some(self.u32(4)? as usize)
    }
    /// Position (within the TIFF block) of the orientation tag value in IFD0.
    fn orientation_value_offset(&self) -> Option<usize> {
        let ifd = self.ifd0()?;
        let n = self.u16(ifd)? as usize;
        (0..n)
            .map(|i| ifd + 2 + i * 12)
            .find_map(|e| (self.u16(e)? == TAG_ORIENTATION && self.u16(e + 2)? == TYPE_SHORT).then_some(e + 8))
    }
}

/// Orientation read from a TIFF block (content of an EXIF segment, without "Exif\0\0").
pub fn exif_orientation(tiff: &[u8]) -> Option<u8> {
    let t = Tiff::new(tiff)?;
    let v = t.u16(t.orientation_value_offset()?)?;
    (1..=8).contains(&v).then_some(v as u8)
}

/// EXIF segment of a JPEG: (position of the TIFF block in the file, block length,
/// position of the APP1 marker).
fn find_exif(jpeg: &[u8]) -> Option<(usize, usize, usize)> {
    if jpeg.get(0..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut pos = 2;
    while pos + 4 <= jpeg.len() {
        if jpeg[pos] != 0xFF {
            return None;
        }
        let marker = jpeg[pos + 1];
        if marker == 0xD8 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 || marker == 0xFF {
            pos += if marker == 0xFF { 1 } else { 2 };
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            return None; // start of compressed data: no EXIF before it
        }
        let len = u16::from_be_bytes([jpeg[pos + 2], jpeg[pos + 3]]) as usize;
        if marker == 0xE1 && jpeg.get(pos + 4..pos + 10) == Some(b"Exif\0\0") && len >= 8 {
            return Some((pos + 10, len - 8, pos));
        }
        pos += 2 + len;
    }
    None
}

/// Orientation of a JPEG (in memory; only the header is read).
pub fn jpeg_orientation(jpeg: &[u8]) -> Option<u8> {
    let (start, len, _) = find_exif(jpeg)?;
    exif_orientation(jpeg.get(start..start + len)?)
}

/// Orientation of a Fujifilm RAF, read from the EXIF of its embedded JPEG.
pub fn raf_orientation(raf: &[u8]) -> Option<u8> {
    if raf.get(0..15)? != b"FUJIFILMCCD-RAW" {
        return None;
    }
    let off = u32::from_be_bytes(raf.get(84..88)?.try_into().ok()?) as usize;
    let len = u32::from_be_bytes(raf.get(88..92)?.try_into().ok()?) as usize;
    jpeg_orientation(raf.get(off..off.checked_add(len)?.min(raf.len()))?)
}

// --- Applying to pixels ---------------------------------------------------------------------

/// Straightens the image according to EXIF orientation `o` (1 = nothing to do).
pub fn apply(img: DecodedImage, o: u8) -> DecodedImage {
    if !(2..=8).contains(&o) {
        return img;
    }
    apply_ref(&img, o)
}

/// Like [`apply`], producing a new image (the original stays intact).
pub fn apply_ref(img: &DecodedImage, o: u8) -> DecodedImage {
    let (w, h) = (img.width as usize, img.height as usize);
    let swap = o >= 5;
    let (ow, oh) = if swap { (h, w) } else { (w, h) };
    // For each output pixel (x, y), the matching source pixel.
    let src = |x: usize, y: usize| -> usize {
        let (sx, sy) = match o {
            2 => (w - 1 - x, y),
            3 => (w - 1 - x, h - 1 - y),
            4 => (x, h - 1 - y),
            5 => (y, x),
            6 => (y, h - 1 - x),
            7 => (w - 1 - y, h - 1 - x),
            _ => (w - 1 - y, x), // 8
        };
        sy * w + sx
    };
    fn remap<T: Copy + Default>(p: &[T], ow: usize, oh: usize, src: impl Fn(usize, usize) -> usize) -> Vec<T> {
        let mut out = vec![T::default(); ow * oh * 4];
        for y in 0..oh {
            for x in 0..ow {
                let s = src(x, y) * 4;
                let d = (y * ow + x) * 4;
                out[d..d + 4].copy_from_slice(&p[s..s + 4]);
            }
        }
        out
    }
    let pixels = match &img.pixels {
        Pixels::Rgba8Srgb(p) => Pixels::Rgba8Srgb(remap(p, ow, oh, src)),
        Pixels::Rgba16FLinear(p) => Pixels::Rgba16FLinear(remap(p, ow, oh, src)),
    };
    DecodedImage { width: ow as u32, height: oh as u32, pixels, source: img.source, mono: img.mono }
}

/// Orientation after a 90° rotation (clockwise if `cw`).
pub fn rotated(o: u8, cw: bool) -> u8 {
    const CW: [u8; 9] = [0, 6, 7, 8, 5, 2, 3, 4, 1];
    const CCW: [u8; 9] = [0, 8, 5, 6, 7, 4, 1, 2, 3];
    let o = if (1..=8).contains(&o) { o } else { 1 };
    if cw { CW[o as usize] } else { CCW[o as usize] }
}

// --- Lossless JPEG rotation -----------------------------------------------------------------

/// Rotates a JPEG by 90° losslessly by changing only its EXIF orientation.
/// Common case (tag present): 2 bytes rewritten in place, instant even on a network
/// share. Otherwise the EXIF is completed and the file rewritten (via a temporary
/// file, so it is never damaged). Returns the new orientation.
pub fn rotate_jpeg_file(path: &Path, cw: bool) -> std::io::Result<u8> {
    let bad = |m: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, m.to_string());

    // 1. Header only (the EXIF is in the first 64 KB).
    let mut head = vec![0u8; 256 * 1024];
    let n = {
        let mut f = std::fs::File::open(path)?;
        let mut read = 0;
        loop {
            let k = f.read(&mut head[read..])?;
            if k == 0 || read + k == head.len() {
                break read + k;
            }
            read += k;
        }
    };
    head.truncate(n);
    if head.get(0..2) != Some(&[0xFF, 0xD8]) {
        return Err(bad("ce n'est pas un JPEG"));
    }

    if let Some((start, len, _)) = find_exif(&head)
        && start + len <= head.len()
    {
        let t = Tiff::new(&head[start..start + len]).ok_or_else(|| bad("EXIF illisible"))?;
        if let Some(voff) = t.orientation_value_offset() {
            let old = t.u16(voff).unwrap_or(1) as u8;
            let new = rotated(old, cw);
            let mut f = OpenOptions::new().write(true).open(path)?;
            f.seek(SeekFrom::Start((start + voff) as u64))?;
            f.write_all(&t.put_u16(new as u16))?;
            f.flush()?;
            return Ok(new);
        }
    }

    // 2. No orientation tag: full rewrite of the file.
    let data = std::fs::read(path)?;
    let new = rotated(1, cw);
    let out = with_orientation(&data, new).ok_or_else(|| bad("structure JPEG/EXIF non gérée"))?;
    let tmp = path.with_extension("yannsee-tmp");
    std::fs::write(&tmp, &out)?;
    std::fs::rename(&tmp, path)?;
    Ok(new)
}

/// Copy of the JPEG with an orientation tag `o` added (existing or new EXIF).
fn with_orientation(jpeg: &[u8], o: u8) -> Option<Vec<u8>> {
    match find_exif(jpeg) {
        Some((start, len, app1)) => {
            // IFD0 copied to the end of the TIFF block with the extra entry: the existing data
            // does not move, its offsets stay valid.
            let tiff = &jpeg[start..start + len];
            let t = Tiff::new(tiff)?;
            let ifd = t.ifd0()?;
            let count = t.u16(ifd)? as usize;
            let mut entries: Vec<[u8; 12]> = (0..count)
                .map(|i| tiff.get(ifd + 2 + i * 12..ifd + 14 + i * 12)?.try_into().ok())
                .collect::<Option<_>>()?;
            let next = tiff.get(ifd + 2 + count * 12..ifd + 6 + count * 12)?.to_vec();
            let mut e = [0u8; 12];
            e[0..2].copy_from_slice(&t.put_u16(TAG_ORIENTATION));
            e[2..4].copy_from_slice(&t.put_u16(TYPE_SHORT));
            e[4..8].copy_from_slice(&t.put_u32(1));
            e[8..10].copy_from_slice(&t.put_u16(o as u16));
            let tag_of =
                |x: &[u8; 12]| if t.le { u16::from_le_bytes([x[0], x[1]]) } else { u16::from_be_bytes([x[0], x[1]]) };
            let at = entries.iter().position(|x| tag_of(x) > TAG_ORIENTATION).unwrap_or(entries.len());
            entries.insert(at, e);

            let mut new_tiff = tiff.to_vec();
            if new_tiff.len() % 2 == 1 {
                new_tiff.push(0);
            }
            let new_ifd = new_tiff.len() as u32;
            new_tiff.extend_from_slice(&t.put_u16(entries.len() as u16));
            for x in &entries {
                new_tiff.extend_from_slice(x);
            }
            new_tiff.extend_from_slice(&next);
            new_tiff[4..8].copy_from_slice(&t.put_u32(new_ifd));

            let seg_len = 2 + 6 + new_tiff.len();
            if seg_len > 0xFFFF {
                return None;
            }
            let mut out = Vec::with_capacity(jpeg.len() + 64);
            out.extend_from_slice(&jpeg[..app1]);
            out.extend_from_slice(&[0xFF, 0xE1]);
            out.extend_from_slice(&(seg_len as u16).to_be_bytes());
            out.extend_from_slice(b"Exif\0\0");
            out.extend_from_slice(&new_tiff);
            out.extend_from_slice(&jpeg[start + len..]);
            Some(out)
        }
        None => {
            // New minimal EXIF segment, after SOI (and after APP0/JFIF if present).
            let mut tiff = Vec::new();
            tiff.extend_from_slice(b"II*\0");
            tiff.extend_from_slice(&8u32.to_le_bytes());
            tiff.extend_from_slice(&1u16.to_le_bytes());
            tiff.extend_from_slice(&TAG_ORIENTATION.to_le_bytes());
            tiff.extend_from_slice(&TYPE_SHORT.to_le_bytes());
            tiff.extend_from_slice(&1u32.to_le_bytes());
            tiff.extend_from_slice(&(o as u16).to_le_bytes());
            tiff.extend_from_slice(&[0, 0]);
            tiff.extend_from_slice(&0u32.to_le_bytes());
            let mut insert_at = 2;
            if jpeg.get(2..4) == Some(&[0xFF, 0xE0]) {
                let l = u16::from_be_bytes([*jpeg.get(4)?, *jpeg.get(5)?]) as usize;
                insert_at = 4 + l;
            }
            let seg_len = (2 + 6 + tiff.len()) as u16;
            let mut out = Vec::with_capacity(jpeg.len() + 64);
            out.extend_from_slice(jpeg.get(..insert_at)?);
            out.extend_from_slice(&[0xFF, 0xE1]);
            out.extend_from_slice(&seg_len.to_be_bytes());
            out.extend_from_slice(b"Exif\0\0");
            out.extend_from_slice(&tiff);
            out.extend_from_slice(&jpeg[insert_at..]);
            Some(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img(w: u32, h: u32) -> DecodedImage {
        // Pixel (x, y) encoded by its R value = y*w + x.
        let px = (0..w * h).flat_map(|i| [i as u8, 0, 0, 255]).collect();
        DecodedImage { width: w, height: h, pixels: Pixels::Rgba8Srgb(px), source: "t", mono: None }
    }

    fn r(img: &DecodedImage) -> Vec<u8> {
        let Pixels::Rgba8Srgb(p) = &img.pixels else { panic!() };
        p.chunks(4).map(|c| c[0]).collect()
    }

    #[test]
    fn apply_rotations() {
        // 3×2 : 0 1 2 / 3 4 5
        let cw = apply(img(3, 2), 6);
        assert_eq!((cw.width, cw.height), (2, 3));
        assert_eq!(r(&cw), [3, 0, 4, 1, 5, 2]);
        let ccw = apply(img(3, 2), 8);
        assert_eq!(r(&ccw), [2, 5, 1, 4, 0, 3]);
        assert_eq!(r(&apply(img(3, 2), 3)), [5, 4, 3, 2, 1, 0]);
    }

    #[test]
    fn rotation_table_composes() {
        for o in 1..=8 {
            assert_eq!(rotated(rotated(o, true), false), o);
            let four = (0..4).fold(o, |a, _| rotated(a, true));
            assert_eq!(four, o);
        }
        assert_eq!(rotated(1, true), 6);
        assert_eq!(rotated(1, false), 8);
    }

    /// Minimal JPEG: SOI, APP0 JFIF, [EXIF], dummy SOS, EOI.
    fn fake_jpeg(exif: Option<Vec<u8>>) -> Vec<u8> {
        let mut j = vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 16];
        j.extend_from_slice(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        if let Some(t) = exif {
            j.extend_from_slice(&[0xFF, 0xE1]);
            j.extend_from_slice(&((t.len() + 8) as u16).to_be_bytes());
            j.extend_from_slice(b"Exif\0\0");
            j.extend_from_slice(&t);
        }
        j.extend_from_slice(&[0xFF, 0xDA, 0, 2, 0x12, 0x34, 0xFF, 0xD9]);
        j
    }

    fn tiff_be(tags: &[(u16, u16)]) -> Vec<u8> {
        let mut t = b"MM\0*".to_vec();
        t.extend_from_slice(&8u32.to_be_bytes());
        t.extend_from_slice(&(tags.len() as u16).to_be_bytes());
        for (tag, v) in tags {
            t.extend_from_slice(&tag.to_be_bytes());
            t.extend_from_slice(&3u16.to_be_bytes());
            t.extend_from_slice(&1u32.to_be_bytes());
            t.extend_from_slice(&v.to_be_bytes());
            t.extend_from_slice(&[0, 0]);
        }
        t.extend_from_slice(&0u32.to_be_bytes());
        t
    }

    #[test]
    fn rotate_file_in_place_and_by_insertion() {
        let dir = std::env::temp_dir().join(format!("yannsee-orient-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cases = [
            ("avec_balise.jpg", fake_jpeg(Some(tiff_be(&[(0x010F, 7), (0x0112, 1)])))),
            ("exif_sans_balise.jpg", fake_jpeg(Some(tiff_be(&[(0x010F, 7), (0x0131, 9)])))),
            ("sans_exif.jpg", fake_jpeg(None)),
        ];
        for (name, bytes) in cases {
            let p = dir.join(name);
            std::fs::write(&p, &bytes).unwrap();
            assert_eq!(rotate_jpeg_file(&p, true).unwrap(), 6, "{name}");
            assert_eq!(rotate_jpeg_file(&p, true).unwrap(), 3, "{name}");
            assert_eq!(rotate_jpeg_file(&p, false).unwrap(), 6, "{name}");
            let data = std::fs::read(&p).unwrap();
            assert_eq!(jpeg_orientation(&data), Some(6), "{name}");
            // The compressed data is intact (identical end of file).
            assert!(data.ends_with(&[0xFF, 0xDA, 0, 2, 0x12, 0x34, 0xFF, 0xD9]), "{name}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod probe {
    /// Diagnostics: orientation of every RAF/JPEG in the `YANNSEE_PROBE` folder
    /// (only the header is read). `cargo test --release orient_probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn orient_probe() {
        use std::io::Read;
        let dir = std::env::var("YANNSEE_PROBE").expect("YANNSEE_PROBE");
        let mut paths: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).collect();
        paths.sort();
        for p in paths {
            let mut head = vec![0u8; 1 << 20];
            let n = std::fs::File::open(&p).and_then(|mut f| f.read(&mut head)).unwrap_or(0);
            head.truncate(n);
            let o = super::raf_orientation(&head).or_else(|| super::jpeg_orientation(&head));
            println!("{:<24} {:?}", p.file_name().unwrap().to_string_lossy(), o);
        }
    }
}

#[cfg(test)]
mod real_file {
    /// Diagnostics: rotates a real JPEG (a copy!) given by `YANNSEE_ROTATE_FILE`
    /// once clockwise, then checks the straightened decode.
    #[test]
    #[ignore]
    fn rotate_real_jpeg() {
        let path = std::path::PathBuf::from(std::env::var("YANNSEE_ROTATE_FILE").expect("YANNSEE_ROTATE_FILE"));
        let before = super::super::decoder::decode(&path, 16384).unwrap();
        let o = super::rotate_jpeg_file(&path, true).unwrap();
        let after = super::super::decoder::decode(&path, 16384).unwrap();
        println!(
            "orientation écrite : {o} ; avant {}x{} ; après {}x{}",
            before.width, before.height, after.width, after.height
        );
        assert_eq!((after.width, after.height), (before.height, before.width));
    }
}
