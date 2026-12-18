//! Upscaling test bench.
//!
//! * Exact check against PyTorch (files written by `tools/convert_esrgan.py --reference`):
//!   `cargo run --release -p yannsee-upscale --example bench -- check <model.ysm> <ref_in.f32> <ref_out.f32> <size>`
//! * A whole page, with timings (and the average difference from a PyTorch result if given):
//!   `cargo run --release -p yannsee-upscale --example bench -- page <model.ysm> <page.jpg> <out.png> [pytorch_x4.png]`

use std::path::Path;
use std::time::Instant;

use yannsee_upscale::Engine;

fn read_f32(path: &str) -> Vec<f32> {
    std::fs::read(path).unwrap().as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let t0 = Instant::now();
    let mut engine = Engine::new(Path::new(&args[2])).expect("moteur");
    println!("GPU : {} — moteur prêt en {:.2} s", engine.adapter, t0.elapsed().as_secs_f32());
    match args[1].as_str() {
        "check" => {
            let size: u32 = args[5].parse().unwrap();
            let hwc = read_f32(&args[3]);
            let reference = read_f32(&args[4]);
            let n = (size * size) as usize;
            let mut planar = vec![0f32; 3 * n];
            for i in 0..n {
                for c in 0..3 {
                    planar[c * n + i] = hwc[i * 3 + c];
                }
            }
            let out = engine.upscale_planar(&planar, size, size).expect("agrandissement");
            let m = n * 16;
            let (mut max_err, mut sum) = (0f32, 0f64);
            for i in 0..m {
                for c in 0..3 {
                    let d = (out[c * m + i] - reference[i * 3 + c]).abs();
                    max_err = max_err.max(d);
                    sum += d as f64;
                }
            }
            println!(
                "contrôle {size}x{size} -> {}x{} : écart max {max_err:.2e}, moyen {:.2e} (valeurs 0-1)",
                size * 4,
                size * 4,
                sum / (3 * m) as f64
            );
        }
        "page" => {
            let img = image::open(&args[3]).expect("image").to_rgba8();
            let (w, h) = img.dimensions();
            let out = engine.upscale_rgba8(img.as_raw(), w, h).expect("agrandissement");
            let s = engine.last;
            println!(
                "page {w}x{h} -> {}x{} : {:.2} s ({} tuiles, GPU {:.2} s)",
                w * 4,
                h * 4,
                s.total_seconds,
                s.tiles,
                s.gpu_seconds
            );
            let result = image::RgbaImage::from_raw(w * 4, h * 4, out).unwrap();
            result.save(&args[4]).expect("écriture");
            if let Some(reference) = args.get(5) {
                let r = image::open(reference).expect("référence").to_rgb8();
                let mut sum = 0u64;
                let mut max = 0u8;
                for (a, b) in result.pixels().zip(r.pixels()) {
                    for c in 0..3 {
                        let d = a[c].abs_diff(b[c]);
                        sum += d as u64;
                        max = max.max(d);
                    }
                }
                println!(
                    "écart avec PyTorch : moyen {:.3} / 255, max {max} / 255",
                    sum as f64 / (3 * w as u64 * 4 * h as u64 * 4) as f64
                );
            }
        }
        _ => eprintln!("mode : check | page"),
    }
}
