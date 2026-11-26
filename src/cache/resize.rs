//! Image downscaling to the screen size (the cache's "fit" version).
//!
//! Exact area average (each source pixel contributes in proportion to its coverage),
//! separable (horizontal then vertical), computed in linear light: no aliasing and
//! no darkening of fine details.

use std::thread;

use exr::prelude::f16;

use super::decoder::{DecodedImage, Pixels};

/// Size of the version fitted to the `(sw, sh)` screen, aspect ratio kept.
/// `None` if the image already fits on screen (the full resolution then serves as screen version).
pub fn fit_size(w: u32, h: u32, sw: u32, sh: u32) -> Option<(u32, u32)> {
    if w <= sw && h <= sh {
        return None;
    }
    let s = (sw as f64 / w as f64).min(sh as f64 / h as f64);
    let dw = ((w as f64 * s).round() as u32).max(1);
    let dh = ((h as f64 * s).round() as u32).max(1);
    Some((dw, dh))
}

/// Contributions of a source row/column to each destination pixel.
struct Taps {
    /// For each destination pixel: (start in `src`, count).
    spans: Vec<(usize, usize)>,
    src: Vec<u32>,
    weight: Vec<f32>,
}

fn taps(src_len: u32, dst_len: u32) -> Taps {
    let ratio = src_len as f64 / dst_len as f64;
    let mut t = Taps { spans: Vec::with_capacity(dst_len as usize), src: Vec::new(), weight: Vec::new() };
    for d in 0..dst_len {
        let a = d as f64 * ratio;
        let b = ((d + 1) as f64 * ratio).min(src_len as f64);
        let start = t.src.len();
        let mut i = a.floor() as u32;
        while (i as f64) < b && i < src_len {
            let lo = (i as f64).max(a);
            let hi = ((i + 1) as f64).min(b);
            if hi > lo {
                t.src.push(i);
                t.weight.push(((hi - lo) / ratio) as f32);
            }
            i += 1;
        }
        t.spans.push((start, t.src.len() - start));
    }
    t
}

fn srgb_to_linear_table() -> [f32; 256] {
    let mut t = [0f32; 256];
    for (i, v) in t.iter_mut().enumerate() {
        let c = i as f32 / 255.0;
        *v = if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) };
    }
    t
}

fn linear_to_srgb_u8(v: f32) -> u8 {
    let v = v.clamp(0.0, 1.0);
    let c = if v <= 0.003_130_8 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
    (c * 255.0 + 0.5) as u8
}

/// Downscales `img` to `dw`×`dh` (must be smaller or equal).
pub fn resize(img: &DecodedImage, dw: u32, dh: u32) -> DecodedImage {
    let (sw, sh) = (img.width as usize, img.height as usize);
    let (dwu, dhu) = (dw as usize, dh as usize);
    let tx = taps(img.width, dw);
    let ty = taps(img.height, dh);
    let lut = srgb_to_linear_table();

    // Reads a source pixel as linear f32 RGBA.
    let fetch = |i: usize| -> [f32; 4] {
        match &img.pixels {
            Pixels::Rgba8Srgb(p) => {
                let q = &p[i * 4..i * 4 + 4];
                [lut[q[0] as usize], lut[q[1] as usize], lut[q[2] as usize], q[3] as f32 / 255.0]
            }
            Pixels::Rgba16FLinear(p) => {
                let q = &p[i * 4..i * 4 + 4];
                [
                    f16::from_bits(q[0]).to_f32(),
                    f16::from_bits(q[1]).to_f32(),
                    f16::from_bits(q[2]).to_f32(),
                    f16::from_bits(q[3]).to_f32(),
                ]
            }
        }
    };

    // 1. Horizontal pass: sh rows × dw columns, in parallel by strips.
    let mut tmp = vec![[0f32; 4]; sh * dwu];
    let threads = thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 8);
    let band = sh.div_ceil(threads).max(1);
    thread::scope(|s| {
        for (b, chunk) in tmp.chunks_mut(band * dwu).enumerate() {
            let (tx, fetch) = (&tx, &fetch);
            s.spawn(move || {
                crate::platform::lower_current_thread();
                for (r, row) in chunk.chunks_mut(dwu).enumerate() {
                    let y = b * band + r;
                    for (x, out) in row.iter_mut().enumerate() {
                        let (start, n) = tx.spans[x];
                        let mut acc = [0f32; 4];
                        for k in start..start + n {
                            let p = fetch(y * sw + tx.src[k] as usize);
                            let w = tx.weight[k];
                            for c in 0..4 {
                                acc[c] += p[c] * w;
                            }
                        }
                        *out = acc;
                    }
                }
            });
        }
    });

    // 2. Vertical pass (on the already narrow image: fast).
    let mut out = vec![[0f32; 4]; dwu * dhu];
    for y in 0..dhu {
        let (start, n) = ty.spans[y];
        let row = &mut out[y * dwu..(y + 1) * dwu];
        for k in start..start + n {
            let src = &tmp[ty.src[k] as usize * dwu..(ty.src[k] as usize + 1) * dwu];
            let w = ty.weight[k];
            for (o, p) in row.iter_mut().zip(src) {
                for c in 0..4 {
                    o[c] += p[c] * w;
                }
            }
        }
    }

    let pixels = match img.pixels {
        Pixels::Rgba8Srgb(_) => Pixels::Rgba8Srgb(
            out.iter()
                .flat_map(|p| {
                    [
                        linear_to_srgb_u8(p[0]),
                        linear_to_srgb_u8(p[1]),
                        linear_to_srgb_u8(p[2]),
                        (p[3].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                    ]
                })
                .collect(),
        ),
        Pixels::Rgba16FLinear(_) => {
            Pixels::Rgba16FLinear(out.iter().flat_map(|p| p.map(|v| f16::from_f32(v).to_bits())).collect())
        }
    };
    DecodedImage { width: dw, height: dh, pixels, source: img.source, mono: img.mono }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_size_keeps_ratio() {
        assert_eq!(fit_size(7728, 5152, 1920, 1080), Some((1620, 1080)));
        assert_eq!(fit_size(1000, 500, 1920, 1080), None);
    }

    #[test]
    fn weights_sum_to_one() {
        let t = taps(7728, 1620);
        for &(start, n) in &t.spans {
            let s: f32 = t.weight[start..start + n].iter().sum();
            assert!((s - 1.0).abs() < 1e-4, "somme {s}");
        }
    }

    #[test]
    fn checkerboard_averages_to_mid_grey_in_linear_light() {
        // 4×4 black/white checkerboard downscaled to 1×1: 50 % light = 188 in sRGB (not 128).
        let px: Vec<u8> = (0..16).flat_map(|i| if (i + i / 4) % 2 == 0 { [0, 0, 0, 255] } else { [255; 4] }).collect();
        let img = DecodedImage { width: 4, height: 4, pixels: Pixels::Rgba8Srgb(px), source: "t", mono: None };
        let r = resize(&img, 1, 1);
        let Pixels::Rgba8Srgb(p) = r.pixels else { panic!() };
        assert_eq!(p[0], 188);
        assert_eq!(p[3], 255);
    }
}
