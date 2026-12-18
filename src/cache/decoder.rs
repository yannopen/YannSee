//! Multi-format decoding, run only on worker threads.
//!
//! * JPEG            → `zune-jpeg` (SIMD) + `qcms`       → `Rgba8UnormSrgb`
//! * PNG/WebP/TIFF…  → `image` + `qcms`                  → `Rgba8UnormSrgb`
//! * OpenEXR         → `exr` (f16, linear)               → `Rgba16Float`
//! * Radiance HDR    → `image` (linear)                  → `Rgba16Float`
//! * RAW (X-Trans…)  → `rawler`: full-resolution embedded JPEG if present
//!   (`Rgba8UnormSrgb`), otherwise linear demosaic (`Rgba16Float`).

use std::fmt;
use std::io::Cursor;
use std::path::Path;

use exr::prelude::f16;

use super::orient;
use crate::color;

/// Pixels ready for GPU upload.
pub enum Pixels {
    /// 8-bit sRGB-encoded RGBA (`Rgba8UnormSrgb` texture).
    Rgba8Srgb(Vec<u8>),
    /// Linear `f16` RGBA, raw bits (`Rgba16Float` texture).
    Rgba16FLinear(Vec<u16>),
}

pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Pixels,
    pub source: &'static str,
    /// Single-channel image (greyscale: displacement, height, mask…): actual (min, max)
    /// range of the values, used by the spectrum mode. `None` for a colour image.
    pub mono: Option<(f32, f32)>,
}

impl DecodedImage {
    pub fn is_linear(&self) -> bool {
        matches!(self.pixels, Pixels::Rgba16FLinear(_))
    }

    /// Memory used by the pixels (cache RAM budget).
    pub fn byte_size(&self) -> usize {
        match &self.pixels {
            Pixels::Rgba8Srgb(v) => v.len(),
            Pixels::Rgba16FLinear(v) => v.len() * 2,
        }
    }
}

/// (min, max) range spread by the spectrum mode: that of the values of a single-channel
/// image, [0, 1] for an 8-bit image, otherwise that of the mean of R, G, B (linear image,
/// computed on the screen version: fast).
pub fn spectrum_range(img: &DecodedImage) -> (f32, f32) {
    if let Some(r) = img.mono {
        return r;
    }
    let Pixels::Rgba16FLinear(px) = &img.pixels else { return (0.0, 1.0) };
    let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
    for p in px.as_chunks::<4>().0 {
        let v = (f16::from_bits(p[0]).to_f32() + f16::from_bits(p[1]).to_f32() + f16::from_bits(p[2]).to_f32()) / 3.0;
        if v.is_finite() {
            lo = lo.min(v);
            hi = hi.max(v);
        }
    }
    if lo < hi {
        (lo, hi)
    } else if lo.is_finite() {
        (lo.min(0.0), lo.max(0.0) + 1.0)
    } else {
        (0.0, 1.0)
    }
}

#[derive(Debug)]
pub struct DecodeError(pub String);

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DecodeError {}

fn err(context: &str, e: impl fmt::Display) -> DecodeError {
    DecodeError(format!("{context} : {e}"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Jpeg,
    Exr,
    Hdr,
    Raw,
    Generic,
}

const JPEG_EXT: &[&str] = &["jpg", "jpeg", "jpe", "jfif"];
const GENERIC_EXT: &[&str] = &["png", "webp", "tif", "tiff", "bmp", "gif", "tga"];
const EXR_EXT: &[&str] = &["exr"];
/// Radiance RGBE (linear HDR).
const HDR_EXT: &[&str] = &["hdr", "rgbe"];
const RAW_EXT: &[&str] = &[
    "raf", "dng", "nef", "nrw", "cr2", "cr3", "crw", "arw", "srf", "sr2", "orf", "rw2", "pef", "srw", "erf", "kdc",
    "dcr", "mrw", "3fr", "iiq", "mos",
];

fn kind_of(path: &Path) -> Option<Kind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let e = ext.as_str();
    if JPEG_EXT.contains(&e) {
        Some(Kind::Jpeg)
    } else if EXR_EXT.contains(&e) {
        Some(Kind::Exr)
    } else if HDR_EXT.contains(&e) {
        Some(Kind::Hdr)
    } else if RAW_EXT.contains(&e) {
        Some(Kind::Raw)
    } else if GENERIC_EXT.contains(&e) {
        Some(Kind::Generic)
    } else {
        None
    }
}

/// All supported extensions (for file association).
pub fn supported_extensions() -> Vec<&'static str> {
    [JPEG_EXT, GENERIC_EXT, EXR_EXT, HDR_EXT, RAW_EXT, super::archive::ARCHIVE_EXT].concat()
}

/// JPEG file (the only format rotated losslessly with Alt+arrows)?
pub fn is_jpeg(path: &Path) -> bool {
    kind_of(path) == Some(Kind::Jpeg)
}

/// Does the file have an extension the viewer can open?
pub fn is_supported(path: &Path) -> bool {
    kind_of(path).is_some()
}

/// Reads the whole file into memory in one go (sequential read, much faster
/// than random access on a network share).
pub fn read_file(path: &Path) -> Result<Vec<u8>, DecodeError> {
    if kind_of(path).is_none() {
        return Err(DecodeError("format non supporté".into()));
    }
    if super::archive::is_virtual(path) {
        return super::archive::read(path).map_err(|e| err("archive", e));
    }
    std::fs::read(path).map_err(|e| err("lecture", e))
}

/// Reads then decodes `path` (see [`decode_bytes`]): used by the diagnostic tests.
#[cfg(test)]
pub fn decode(path: &Path, max_dim: u32) -> Result<DecodedImage, DecodeError> {
    decode_bytes(path, read_file(path)?, max_dim)
}

/// Decodes the content `data` of the file `path` (the extension picks the decoder).
/// `max_dim` is the GPU's maximum 2D texture size: beyond it, the image is downscaled
/// by an integer factor to stay displayable.
pub fn decode_bytes(path: &Path, data: Vec<u8>, max_dim: u32) -> Result<DecodedImage, DecodeError> {
    let kind = kind_of(path).ok_or_else(|| DecodeError("format non supporté".into()))?;
    let img = match kind {
        // Fall back to `image` if zune-jpeg rejects an unusual JPEG.
        Kind::Jpeg => decode_jpeg(&data).or_else(|e| decode_generic(path, &data).map_err(|_| e))?,
        Kind::Generic => decode_generic(path, &data)?,
        // EXR without R, G and B (displacement, height, mask…): fall back to all channels.
        Kind::Exr => decode_exr(&data).or_else(|e| decode_exr_any_channels(&data).map_err(|_| e))?,
        Kind::Hdr => decode_hdr(&data)?,
        Kind::Raw => decode_raw(path, data)?,
    };
    Ok(downscale_to_fit(img, max_dim))
}

fn decode_jpeg(data: &[u8]) -> Result<DecodedImage, DecodeError> {
    use zune_jpeg::zune_core::bytestream::ZCursor;
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;

    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(1 << 16)
        .set_max_height(1 << 16);
    let mut dec = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(data), options);
    dec.decode_headers().map_err(|e| err("JPEG (en-tête)", e))?;
    let icc = dec.icc_profile();
    let mut pixels = dec.decode().map_err(|e| err("JPEG", e))?;
    let info = dec.info().ok_or_else(|| DecodeError("JPEG : dimensions inconnues".into()))?;
    let (width, height) = (info.width as u32, info.height as u32);
    if pixels.len() != width as usize * height as usize * 4 {
        return Err(DecodeError("JPEG : taille de buffer inattendue".into()));
    }
    color::icc_to_srgb_rgba8(&mut pixels, icc.as_deref());
    // Portrait image (camera turned): EXIF orientation.
    let orientation = dec.exif().and_then(|e| orient::exif_orientation(e)).unwrap_or(1);
    let mono = (info.components == 1).then_some((0.0, 1.0));
    let img = DecodedImage { width, height, pixels: Pixels::Rgba8Srgb(pixels), source: "JPEG", mono };
    Ok(orient::apply(img, orientation))
}

fn decode_generic(path: &Path, data: &[u8]) -> Result<DecodedImage, DecodeError> {
    use image::ImageDecoder;

    let reader = image::ImageReader::new(Cursor::new(data)).with_guessed_format().map_err(|e| err("format", e))?;
    // TGA has no signature: with no format recognised from the content, trust the extension.
    let reader = match reader.format() {
        Some(_) => reader,
        None => {
            let mut r = reader;
            if let Ok(f) = image::ImageFormat::from_path(path) {
                r.set_format(f);
            }
            r
        }
    };
    let mut decoder = reader.into_decoder().map_err(|e| err("décodeur", e))?;
    let icc = decoder.icc_profile().ok().flatten();
    let orientation = decoder.orientation().ok();
    let mut img = image::DynamicImage::from_decoder(decoder).map_err(|e| err("décodage", e))?;
    if let Some(o) = orientation {
        img.apply_orientation(o);
    }
    // Greyscale PNG / TIFF / TGA (16-bit height maps in particular).
    let mono = matches!(
        img.color(),
        image::ColorType::L8 | image::ColorType::L16 | image::ColorType::La8 | image::ColorType::La16
    )
    .then_some((0.0, 1.0));
    let rgba = img.into_rgba8();
    let (width, height) = rgba.dimensions();
    let mut pixels = rgba.into_raw();
    color::icc_to_srgb_rgba8(&mut pixels, icc.as_deref());
    Ok(DecodedImage { width, height, pixels: Pixels::Rgba8Srgb(pixels), source: "image", mono })
}

/// Radiance `.hdr`: unbounded linear values → `Rgba16Float`, like EXR
/// (the `.vlut` LUT applies, nothing is clipped before display).
fn decode_hdr(data: &[u8]) -> Result<DecodedImage, DecodeError> {
    let decoder = image::codecs::hdr::HdrDecoder::new(Cursor::new(data)).map_err(|e| err("HDR (en-tête)", e))?;
    let img = image::DynamicImage::from_decoder(decoder).map_err(|e| err("HDR", e))?.into_rgb32f();
    let (width, height) = img.dimensions();
    let one = h(1.0);
    let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
    for p in img.pixels() {
        pixels.extend_from_slice(&[h(p[0]), h(p[1]), h(p[2]), one]);
    }
    Ok(DecodedImage {
        width,
        height,
        pixels: Pixels::Rgba16FLinear(pixels),
        source: "HDR Radiance (linéaire)",
        mono: None,
    })
}

/// EXR whose layer lacks the R, G and B channels: a single channel (displacement, height,
/// depth, mask) or luminance `Y` → greyscale; two colour channels → the missing one
/// is 0. Names are compared without the layer prefix (`diffuse.R` → `R`).
fn decode_exr_any_channels(data: &[u8]) -> Result<DecodedImage, DecodeError> {
    use exr::prelude::{FlatSamples, ReadChannels, ReadLayers};

    let image = exr::prelude::read()
        .no_deep_data()
        .largest_resolution_level()
        .all_channels()
        .first_valid_layer()
        .all_attributes()
        .from_buffered(Cursor::new(data))
        .map_err(|e| err("EXR", e))?;
    let size = image.layer_data.size;
    let (w, hgt) = (size.width(), size.height());
    let channels = &image.layer_data.channel_data.list;

    let short = |c: &exr::prelude::AnyChannel<FlatSamples>| {
        let name = c.name.to_string();
        name.rsplit('.').next().unwrap_or("").to_ascii_lowercase()
    };
    let find = |names: &[&str]| channels.iter().find(|c| names.contains(&short(c).as_str()));
    let sample = |c: &exr::prelude::AnyChannel<FlatSamples>, i: usize| -> f32 {
        match &c.sample_data {
            FlatSamples::F16(v) => v[i].to_f32(),
            FlatSamples::F32(v) => v[i],
            FlatSamples::U32(v) => v[i] as f32,
        }
    };

    let (r, g, b) = (find(&["r", "red"]), find(&["g", "green"]), find(&["b", "blue"]));
    let alpha = find(&["a", "alpha"]);
    let present = [r, g, b].iter().flatten().count();
    // Single grey source: isolated colour channel, else luminance, else first non-alpha channel.
    let gray = match present {
        1 => [r, g, b].into_iter().flatten().next(),
        0 => {
            find(&["y", "luminance"]).or_else(|| channels.iter().find(|c| !matches!(short(c).as_str(), "a" | "alpha")))
        }
        _ => None,
    };
    if present == 0 && gray.is_none() {
        return Err(DecodeError("EXR : aucun canal affichable".into()));
    }

    let one = h(1.0);
    let mut pixels = Vec::with_capacity(w * hgt * 4);
    let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
    for i in 0..w * hgt {
        let a = alpha.map_or(one, |c| h(sample(c, i)));
        if let Some(c) = gray {
            let s = sample(c, i);
            if s.is_finite() {
                lo = lo.min(s);
                hi = hi.max(s);
            }
            let v = h(s);
            pixels.extend_from_slice(&[v, v, v, a]);
        } else {
            let ch = |c: Option<&exr::prelude::AnyChannel<FlatSamples>>| c.map_or(h(0.0), |c| h(sample(c, i)));
            pixels.extend_from_slice(&[ch(r), ch(g), ch(b), a]);
        }
    }
    Ok(DecodedImage {
        width: w as u32,
        height: hgt as u32,
        pixels: Pixels::Rgba16FLinear(pixels),
        source: if gray.is_some() { "EXR 1 canal (gris, linéaire)" } else { "EXR canaux partiels (linéaire)" },
        mono: gray.map(|_| if lo < hi { (lo, hi) } else { (lo.min(0.0), lo.max(0.0) + 1.0) }),
    })
}

fn decode_exr(data: &[u8]) -> Result<DecodedImage, DecodeError> {
    use exr::prelude::{ReadChannels, ReadLayers};
    struct Buf {
        width: usize,
        data: Vec<u16>,
    }

    let image = exr::prelude::read()
        .no_deep_data()
        .largest_resolution_level()
        .rgba_channels(
            |size, _channels| Buf { width: size.width(), data: vec![0u16; size.width() * size.height() * 4] },
            |buf: &mut Buf, pos, (r, g, b, a): (f16, f16, f16, f16)| {
                let i = (pos.y() * buf.width + pos.x()) * 4;
                buf.data[i] = r.to_bits();
                buf.data[i + 1] = g.to_bits();
                buf.data[i + 2] = b.to_bits();
                buf.data[i + 3] = a.to_bits();
            },
        )
        .first_valid_layer()
        .all_attributes()
        .from_buffered(Cursor::new(data))
        .map_err(|e| err("EXR", e))?;

    let size = image.layer_data.size;
    let pixels = image.layer_data.channel_data.pixels.data;
    Ok(DecodedImage {
        width: size.width() as u32,
        height: size.height() as u32,
        pixels: Pixels::Rgba16FLinear(pixels),
        source: "EXR (linéaire)",
        mono: None,
    })
}

fn decode_raw(path: &Path, data: Vec<u8>) -> Result<DecodedImage, DecodeError> {
    use rawler::decoders::RawDecodeParams;
    use rawler::imgop::develop::{Intermediate, ProcessingStep, RawDevelop};

    let source = rawler::rawsource::RawSource::new_from_shared_vec(std::sync::Arc::new(data)).with_path(path);
    let decoder = rawler::get_decoder(&source).map_err(|e| err("RAW (format)", e))?;
    let params = RawDecodeParams::default();

    // Camera orientation (portrait photo): RAW metadata, otherwise EXIF of the
    // embedded JPEG (Fujifilm RAF).
    let orientation = orient::raf_orientation(source.buf())
        .or_else(|| {
            let o = decoder.raw_metadata(&source, &params).ok()?.exif.orientation?;
            (1..=8).contains(&o).then_some(o as u8)
        })
        .unwrap_or(1);

    // 1. Fast path: full-resolution embedded JPEG.
    if let Ok(Some(img)) = decoder.full_image(&source, &params) {
        let rgba = img.into_rgba8();
        let (width, height) = rgba.dimensions();
        let img = DecodedImage {
            width,
            height,
            pixels: Pixels::Rgba8Srgb(rgba.into_raw()),
            source: "RAW (JPEG embarqué)",
            mono: None,
        };
        return Ok(orient::apply(img, orientation));
    }

    // 2. Full demosaic, without the sRGB gamma step: linear Rec.709 output.
    let raw = decoder.raw_image(&source, &params, false).map_err(|e| err("RAW (données)", e))?;
    let develop = RawDevelop::new_with(&[
        ProcessingStep::Rescale,
        ProcessingStep::Demosaic,
        ProcessingStep::FujiRotate,
        ProcessingStep::CropActiveArea,
        ProcessingStep::WhiteBalance,
        ProcessingStep::Calibrate,
        ProcessingStep::CropDefault,
    ]);
    let inter = develop.develop_intermediate(&raw).map_err(|e| err("RAW (développement)", e))?;

    let one = h(1.0);
    let (width, height, data) = match inter {
        Intermediate::ThreeColor(p) => {
            let mut out = Vec::with_capacity(p.data.len() * 4);
            for [r, g, b] in p.data {
                out.extend_from_slice(&[h(r), h(g), h(b), one]);
            }
            (p.width, p.height, out)
        }
        Intermediate::FourColor(p) => {
            let mut out = Vec::with_capacity(p.data.len() * 4);
            for [r, g, b, _] in p.data {
                out.extend_from_slice(&[h(r), h(g), h(b), one]);
            }
            (p.width, p.height, out)
        }
        Intermediate::Monochrome(p) => {
            let (w, hgt) = (p.width, p.height);
            let mut out = Vec::with_capacity(p.data.len() * 4);
            for v in p.data {
                let v = h(v);
                out.extend_from_slice(&[v, v, v, one]);
            }
            (w, hgt, out)
        }
    };
    let img = DecodedImage {
        width: width as u32,
        height: height as u32,
        pixels: Pixels::Rgba16FLinear(data),
        source: "RAW (dématricé, linéaire)",
        mono: None,
    };
    Ok(orient::apply(img, orientation))
}

#[inline]
fn h(v: f32) -> u16 {
    f16::from_f32(v).to_bits()
}

/// Downscales the image by an integer factor (block average) if it exceeds `max_dim`.
fn downscale_to_fit(img: DecodedImage, max_dim: u32) -> DecodedImage {
    let longest = img.width.max(img.height);
    if max_dim == 0 || longest <= max_dim {
        return img;
    }
    let f = longest.div_ceil(max_dim) as usize;
    let (w, hgt) = (img.width as usize, img.height as usize);
    let (nw, nh) = (w / f, hgt / f);
    let n = (f * f) as f32;
    let pixels = match img.pixels {
        Pixels::Rgba8Srgb(src) => {
            let mut out = vec![0u8; nw * nh * 4];
            for y in 0..nh {
                for x in 0..nw {
                    let mut acc = [0u32; 4];
                    for dy in 0..f {
                        let row = ((y * f + dy) * w + x * f) * 4;
                        for dx in 0..f {
                            for (c, a) in acc.iter_mut().enumerate() {
                                *a += src[row + dx * 4 + c] as u32;
                            }
                        }
                    }
                    let o = (y * nw + x) * 4;
                    for (c, a) in acc.iter().enumerate() {
                        out[o + c] = (*a as f32 / n).round() as u8;
                    }
                }
            }
            Pixels::Rgba8Srgb(out)
        }
        Pixels::Rgba16FLinear(src) => {
            let mut out = vec![0u16; nw * nh * 4];
            for y in 0..nh {
                for x in 0..nw {
                    let mut acc = [0f32; 4];
                    for dy in 0..f {
                        let row = ((y * f + dy) * w + x * f) * 4;
                        for dx in 0..f {
                            for (c, a) in acc.iter_mut().enumerate() {
                                *a += f16::from_bits(src[row + dx * 4 + c]).to_f32();
                            }
                        }
                    }
                    let o = (y * nw + x) * 4;
                    for (c, a) in acc.iter().enumerate() {
                        out[o + c] = h(a / n);
                    }
                }
            }
            Pixels::Rgba16FLinear(out)
        }
    };
    DecodedImage { width: nw as u32, height: nh as u32, pixels, source: img.source, mono: img.mono }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spectrum_range_of_color_images() {
        // 8-bit: [0, 1]; linear: min / max of the mean of R, G, B.
        let sdr = DecodedImage { width: 1, height: 1, pixels: Pixels::Rgba8Srgb(vec![9; 4]), source: "t", mono: None };
        assert_eq!(spectrum_range(&sdr), (0.0, 1.0));
        let h = |v: f32| f16::from_f32(v).to_bits();
        let px = vec![h(0.0), h(0.5), h(1.0), h(1.0), h(3.0), h(3.0), h(3.0), h(1.0)];
        let hdr = DecodedImage { width: 2, height: 1, pixels: Pixels::Rgba16FLinear(px), source: "t", mono: None };
        assert_eq!(spectrum_range(&hdr), (0.5, 3.0));
    }

    #[test]
    fn decodes_single_channel_exr_as_gray() {
        // 2×1 EXR with a single f32 R channel (like a displacement map).
        use exr::prelude::*;
        let channel = AnyChannel::new("R", FlatSamples::F32(vec![0.25, 2.0]));
        let layer = Layer::new(
            (2, 1),
            LayerAttributes::named("displacement"),
            Encoding::FAST_LOSSLESS,
            AnyChannels::sort(vec![channel].into()),
        );
        let mut file = std::io::Cursor::new(Vec::new());
        Image::from_layer(layer).write().to_buffered(&mut file).unwrap();

        let img = decode_bytes(Path::new("disp.exr"), file.into_inner(), 16384).unwrap();
        assert_eq!((img.width, img.height), (2, 1));
        let Pixels::Rgba16FLinear(p) = img.pixels else { panic!() };
        let v: Vec<f32> = p.iter().map(|b| f16::from_bits(*b).to_f32()).collect();
        assert_eq!(v, [0.25, 0.25, 0.25, 1.0, 2.0, 2.0, 2.0, 1.0]);
    }

    #[test]
    fn decodes_radiance_hdr_as_linear_float() {
        // 2×1 Radiance file written by `image`'s encoder: HDR values (> 1) preserved.
        let px = [image::Rgb([4.0f32, 0.5, 0.25]), image::Rgb([0.0, 1.0, 16.0])];
        let mut file = Vec::new();
        image::codecs::hdr::HdrEncoder::new(&mut file).encode(&px, 2, 1).unwrap();
        let img = decode_bytes(Path::new("ciel.hdr"), file, 16384).unwrap();
        assert_eq!((img.width, img.height), (2, 1));
        assert!(img.is_linear());
        let Pixels::Rgba16FLinear(p) = img.pixels else { panic!() };
        let v: Vec<f32> = p.iter().map(|b| f16::from_bits(*b).to_f32()).collect();
        // RGBE: ~1 % precision.
        for (got, want) in v.iter().zip([4.0, 0.5, 0.25, 1.0, 0.0, 1.0, 16.0, 1.0]) {
            assert!((got - want).abs() <= want * 0.02 + 1e-3, "{got} au lieu de {want}");
        }
    }

    #[test]
    fn decodes_tga_by_extension() {
        // Uncompressed 2×1 TGA, 32 bits, top-left origin: red then green.
        let mut tga = vec![0u8, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 1, 0, 32, 0x28];
        tga.extend_from_slice(&[0, 0, 255, 255, 0, 255, 0, 255]); // BGRA
        let img = decode_bytes(Path::new("test.tga"), tga, 16384).unwrap();
        assert_eq!((img.width, img.height), (2, 1));
        let Pixels::Rgba8Srgb(p) = img.pixels else { panic!() };
        assert_eq!(p, [255, 0, 0, 255, 0, 255, 0, 255]);
    }

    /// Manual diagnostics: decodes every image in the `YANNSEE_PROBE` folder.
    /// `YANNSEE_PROBE=<folder> cargo test --release probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn probe() {
        let dir = std::env::var("YANNSEE_PROBE").expect("YANNSEE_PROBE non défini");
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if !is_supported(&path) {
                continue;
            }
            let t = std::time::Instant::now();
            match decode(&path, 16384) {
                Ok(img) => println!(
                    "{:<40} {:>5}x{:<5} {:<28} {:>7.1} Mo  {:?}  monocanal {:?}",
                    path.file_name().unwrap().to_string_lossy(),
                    img.width,
                    img.height,
                    img.source,
                    img.byte_size() as f64 / 1e6,
                    t.elapsed(),
                    img.mono
                ),
                Err(e) => println!("{:<40} ERREUR {e}", path.display()),
            }
        }
    }
}
