//! Real-ESRGAN upscaling (x4) on the GPU, in pure Rust (wgpu compute shaders). Two network
//! families: RRDBNet (RealESRGAN_x4plus_anime_6B, x4plus) and SRVGGNetCompact
//! (realesr-general-x4v3, realesr-animevideov3), recognised from the weight names.
//!
//! Optional YannSee module: built as `yannsee_upscale.dll` and loaded with `LoadLibrary` only
//! when the user turns the option on, so it costs nothing at startup. It opens its own GPU
//! device (Rust objects cannot be shared safely across a DLL boundary); images cross the
//! boundary as plain RGBA8 buffers (see the `ys_upscale_*` C functions at the end).
//!
//! The network runs tile by tile (with context padding, like Real-ESRGAN's own tiled
//! inference), so a full comic page fits in GPU memory. Weights come from a `.ysm` file written
//! by `tools/convert_esrgan.py` from the official `.pth` checkpoint.

use std::collections::HashMap;
use std::path::Path;

use bytemuck::{Pod, Zeroable};

/// Output pixels per input pixel, per axis.
pub const SCALE: u32 = 4;
/// Version of the C interface (`ys_upscale_abi_version`).
pub const ABI_VERSION: u32 = 1;

const FLAG_LRELU: u32 = 1;
const FLAG_RES1: u32 = 2;
const FLAG_RES2: u32 = 4;
const FLAG_PRELU: u32 = 8;
/// Must match `OC`, `PX` and `workgroup_size` in conv.wgsl.
const OC: u32 = 16;
const PX: u32 = 4;
const WG: (u32, u32) = (16, 8);
/// Feature channels and growth channels of RRDBNet.
const NF: u32 = 64;
const GC: u32 = 32;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
struct Params {
    in_base: u32,
    out_base: u32,
    res1_base: u32,
    res2_base: u32,
    w_base: u32,
    b_base: u32,
    cin: u32,
    cout: u32,
    ow: u32,
    oh: u32,
    shift: u32,
    flags: u32,
    acc_scale: f32,
    res1_scale: f32,
    res2_scale: f32,
    /// PReLU slopes (one per output channel), with FLAG_PRELU.
    a_base: u32,
}

/// Position of one convolution's weights and bias in the weight buffer.
#[derive(Clone, Copy, Debug)]
struct Layer {
    w_base: u32,
    b_base: u32,
    cin: u32,
    cout: u32,
}

/// Timings of the last `upscale` call, for diagnostics.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub tiles: u32,
    pub gpu_seconds: f32,
    pub total_seconds: f32,
}

pub struct Engine {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    weights: wgpu::Buffer,
    layers: HashMap<String, Layer>,
    arch: Arch,
    /// Tile size (input pixels) and context around each tile.
    tile: u32,
    pad: u32,
    params_stride: u64,
    pub adapter: String,
    pub last: Stats,
}

fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};
    struct ThreadWaker(std::thread::Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut fut = std::pin::pin!(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(v) => return v,
            Poll::Pending => std::thread::park(),
        }
    }
}

/// Reads a `.ysm` weight file: name → (shape, values).
/// One tensor of a `.ysm` file: name, shape, values.
type Tensor = (String, Vec<u32>, Vec<f32>);

fn read_ysm(path: &Path) -> Result<Vec<Tensor>, String> {
    let data = std::fs::read(path).map_err(|e| format!("{} : {e}", path.display()))?;
    let mut p = 0usize;
    let mut take = |n: usize| -> Result<&[u8], String> {
        let s = data.get(p..p + n).ok_or("fichier de modèle tronqué")?;
        p += n;
        Ok(s)
    };
    if take(4)? != b"YSM1" {
        return Err("fichier de modèle invalide (signature)".into());
    }
    let u32_of = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let count = u32_of(take(4)?) as usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let nlen = u32_of(take(4)?) as usize;
        let name = String::from_utf8_lossy(take(nlen)?).into_owned();
        let ndim = u32_of(take(4)?) as usize;
        let dims: Vec<u32> = (0..ndim).map(|_| take(4).map(u32_of)).collect::<Result<_, _>>()?;
        let n: usize = dims.iter().map(|&d| d as usize).product();
        let values = take(n * 4)?.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect();
        out.push((name, dims, values));
    }
    Ok(out)
}

impl Engine {
    /// Opens the GPU and loads the model (`.ysm`). Takes ~0.5 s (GPU initialisation).
    pub fn new(model: &Path) -> Result<Self, String> {
        let tensors = read_ysm(model)?;
        let mut flat: Vec<f32> = Vec::new();
        let mut shapes: HashMap<String, (u32, Vec<u32>)> = HashMap::new();
        for (name, dims, values) in tensors {
            shapes.insert(name, (flat.len() as u32, dims));
            flat.extend(values);
        }
        let mut layers = HashMap::new();
        let mut prelu = HashMap::new();
        for (name, (base, dims)) in &shapes {
            let Some(stem) = name.strip_suffix(".weight") else { continue };
            if dims.len() == 1 {
                prelu.insert(stem.to_string(), *base);
                continue;
            }
            if dims.len() != 4 || dims[2] != 3 || dims[3] != 3 {
                return Err(format!("couche inattendue : {name} {dims:?}"));
            }
            let (b_base, bdims) = shapes.get(&format!("{stem}.bias")).ok_or(format!("biais absent : {stem}"))?;
            if bdims != &[dims[0]] {
                return Err(format!("biais inattendu : {stem}"));
            }
            layers.insert(stem.to_string(), Layer { w_base: *base, b_base: *b_base, cin: dims[1], cout: dims[0] });
        }
        let arch = if layers.contains_key("conv_first") {
            let blocks = (0..).take_while(|i| layers.contains_key(&format!("body.{i}.rdb1.conv1"))).count();
            for name in ["conv_first", "conv_body", "conv_up1", "conv_up2", "conv_hr", "conv_last"] {
                if !layers.contains_key(name) {
                    return Err(format!("couche absente : {name}"));
                }
            }
            if blocks == 0 || layers["conv_first"].cout != NF || layers["body.0.rdb1.conv1"].cout != GC {
                return Err("architecture non prise en charge (RRDBNet 64/32 attendu)".into());
            }
            Arch::Rrdb { blocks }
        } else {
            // SRVGGNetCompact: body.0 conv, body.1 PReLU, … body.N conv (3 x 16 channels).
            let n = (0..).take_while(|i| shapes.contains_key(&format!("body.{i}.weight"))).count();
            let mut convs = Vec::new();
            for i in (0..n).step_by(2) {
                let l = *layers.get(&format!("body.{i}")).ok_or(format!("couche absente : body.{i}"))?;
                let a = prelu.get(&format!("body.{}", i + 1)).copied();
                if (a.is_none()) != (i + 1 >= n) || l.cout != if i + 1 >= n { 3 * SCALE * SCALE } else { NF } {
                    return Err("architecture non prise en charge (SRVGGNetCompact x4 64 attendu)".into());
                }
                convs.push((l, a));
            }
            if convs.len() < 2 || convs[0].0.cin != 3 {
                return Err("architecture non reconnue".into());
            }
            Arch::Srvgg { convs }
        };

        // Diagnostics: YANNSEE_UPSCALE_BACKEND=dx12 or vulkan forces a backend.
        let backends = match std::env::var("YANNSEE_UPSCALE_BACKEND").as_deref() {
            Ok("dx12") => wgpu::Backends::DX12,
            Ok("vulkan") => wgpu::Backends::VULKAN,
            // Vulkan first: DX12's FXC takes ~45 s to compile the shader.
            _ => wgpu::Backends::VULKAN,
        };
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface: None,
            ..Default::default()
        }))
        .map_err(|e| format!("aucun GPU : {e}"))?;
        let info = adapter.get_info();
        let limits = adapter.limits();
        let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("yannsee-upscale"),
            required_features: wgpu::Features::empty(),
            required_limits: limits.clone(),
            ..Default::default()
        }))
        .map_err(|e| format!("création du device : {e}"))?;

        // Tile as large as the GPU's storage-buffer limit allows.
        let max_bytes = (limits.max_storage_buffer_binding_size as u64).min(limits.max_buffer_size);
        let pad = 10;
        let mut tile = if matches!(arch, Arch::Srvgg { .. }) { 512 } else { 256 };
        while tile > 32 && arch.arena_floats(tile + 2 * pad, tile + 2 * pad) * 4 > max_bytes {
            tile -= 32;
        }

        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("conv.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("conv.wgsl").into()),
        });
        let storage = |binding, read_only| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("upscale-bgl"),
            entries: &[
                storage(0, false),
                storage(1, true),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: std::num::NonZeroU64::new(std::mem::size_of::<Params>() as u64),
                    },
                    count: None,
                },
            ],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("upscale-pl"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("conv3x3"),
            layout: Some(&pl),
            module: &module,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
        let weights = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("weights"),
            size: (flat.len() * 4) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&weights, 0, bytemuck::cast_slice(&flat));
        let align = limits.min_uniform_buffer_offset_alignment as u64;
        let params_stride = (std::mem::size_of::<Params>() as u64).div_ceil(align) * align;

        Ok(Self {
            device,
            queue,
            pipeline,
            layout,
            weights,
            layers,
            arch,
            tile,
            pad,
            params_stride,
            adapter: format!("{} ({:?})", info.name, info.backend),
            last: Stats::default(),
        })
    }

    /// The dispatches running the network on one tile of `w` x `h` input pixels, and where the
    /// input goes / the output comes from in the arena.
    fn plan(&self, w: u32, h: u32) -> Plan {
        match &self.arch {
            Arch::Rrdb { blocks } => self.plan_rrdb(*blocks, w, h),
            Arch::Srvgg { convs } => plan_srvgg(convs, w, h),
        }
    }

    fn plan_rrdb(&self, blocks: usize, w: u32, h: u32) -> Plan {
        let r = Regions::new(w, h);
        let p = w * h;
        let mut params = Vec::new();
        let mut groups = Vec::new();
        let mut conv =
            |l: &Layer, input: u32, out: u32, scale_up: bool, flags: u32, scales: [f32; 3], res: [u32; 2]| {
                params.push(Params {
                    in_base: input,
                    out_base: out,
                    res1_base: res[0],
                    res2_base: res[1],
                    w_base: l.w_base,
                    b_base: l.b_base,
                    cin: l.cin,
                    cout: l.cout,
                    ow: 0,
                    oh: 0,
                    shift: scale_up as u32,
                    flags,
                    acc_scale: scales[0],
                    res1_scale: scales[1],
                    res2_scale: scales[2],
                    a_base: 0,
                });
            };
        let lay = |name: &str| self.layers[name];
        let plain = [1.0, 0.0, 0.0];

        // Input resolution.
        conv(&lay("conv_first"), r.input, r.a, false, 0, plain, [0, 0]);
        conv(&lay("conv_first"), r.input, r.f0, false, 0, plain, [0, 0]);
        let bufs = [r.a, r.b, r.c];
        for blk in 0..blocks {
            for k in 0..3 {
                let buf = bufs[k];
                for j in 1..5 {
                    let l = lay(&format!("body.{blk}.rdb{}.conv{j}", k + 1));
                    let out = buf + (NF + GC * (j - 1)) * p;
                    conv(&l, buf, out, false, FLAG_LRELU, plain, [0, 0]);
                }
                let l = lay(&format!("body.{blk}.rdb{}.conv5", k + 1));
                if k < 2 {
                    // RDB: x + 0.2 * conv5, into the next RDB's buffer.
                    conv(&l, buf, bufs[k + 1], false, FLAG_RES1, [0.2, 1.0, 0.0], [buf, 0]);
                } else {
                    // Last RDB folded with the RRDB residual: A + 0.2 * (C + 0.2 * conv5), in place in A.
                    conv(&l, buf, r.a, false, FLAG_RES1 | FLAG_RES2, [0.04, 0.2, 1.0], [buf, r.a]);
                }
            }
        }
        conv(&lay("conv_body"), r.a, r.c, false, FLAG_RES1, [1.0, 1.0, 0.0], [r.f0, 0]);
        // Upsampling: x2 (into U1), x2 (into U2), then two convolutions at x4.
        conv(&lay("conv_up1"), r.c, r.u1, true, FLAG_LRELU, plain, [0, 0]);
        conv(&lay("conv_up2"), r.u1, r.u2, true, FLAG_LRELU, plain, [0, 0]);
        conv(&lay("conv_hr"), r.u2, r.u3, false, FLAG_LRELU, plain, [0, 0]);
        conv(&lay("conv_last"), r.u3, r.out, false, 0, plain, [0, 0]);

        // Output size of each dispatch.
        let n = params.len();
        for (i, prm) in params.iter_mut().enumerate() {
            let (ow, oh) = match n - i {
                1 | 2 => (w * 4, h * 4),
                3 => (w * 4, h * 4),
                4 => (w * 2, h * 2),
                _ => (w, h),
            };
            prm.ow = ow;
            prm.oh = oh;
            groups.push((ow.div_ceil(PX * WG.0), oh.div_ceil(WG.1), prm.cout.div_ceil(OC)));
        }
        (params, groups, r.input, r.out)
    }

    /// Upscales an RGB image given as planar f32 in [0, 1] (3 planes of `w` x `h`). Returns the
    /// three planes of the x4 result, not clamped.
    pub fn upscale_planar(&mut self, rgb: &[f32], w: u32, h: u32) -> Result<Vec<f32>, String> {
        let t_total = std::time::Instant::now();
        let mut gpu = 0f32;
        let (ow, oh) = (w * SCALE, h * SCALE);
        let mut out = vec![0f32; (3 * ow * oh) as usize];
        let full = self.tile + 2 * self.pad;
        let arena = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("arena"),
            size: self.arch.arena_floats(full.min(w), full.min(h)) * 4,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let mut tiles = 0;
        for ty in (0..h).step_by(self.tile as usize) {
            for tx in (0..w).step_by(self.tile as usize) {
                tiles += 1;
                let (xa, ya) = (tx.saturating_sub(self.pad), ty.saturating_sub(self.pad));
                let (xb, yb) = ((tx + self.tile + self.pad).min(w), (ty + self.tile + self.pad).min(h));
                let (tw, th) = (xb - xa, yb - ya);
                let (params, groups, in_base, out_base) = self.plan(tw, th);

                // Tile input, planar.
                let mut input = vec![0f32; (3 * tw * th) as usize];
                for c in 0..3 {
                    for y in 0..th {
                        let src = (c * w * h + (ya + y) * w + xa) as usize;
                        let dst = (c * tw * th + y * tw) as usize;
                        input[dst..dst + tw as usize].copy_from_slice(&rgb[src..src + tw as usize]);
                    }
                }
                self.queue.write_buffer(&arena, in_base as u64 * 4, bytemuck::cast_slice(&input));

                let mut blob = vec![0u8; params.len() * self.params_stride as usize];
                for (i, prm) in params.iter().enumerate() {
                    let o = i * self.params_stride as usize;
                    blob[o..o + std::mem::size_of::<Params>()].copy_from_slice(bytemuck::bytes_of(prm));
                }
                let ubuf = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("params"),
                    size: blob.len() as u64,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                self.queue.write_buffer(&ubuf, 0, &blob);
                let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("upscale-bg"),
                    layout: &self.layout,
                    entries: &[
                        wgpu::BindGroupEntry { binding: 0, resource: arena.as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 1, resource: self.weights.as_entire_binding() },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                buffer: &ubuf,
                                offset: 0,
                                size: std::num::NonZeroU64::new(std::mem::size_of::<Params>() as u64),
                            }),
                        },
                    ],
                });
                // Both families end with 3 x 16 values per input pixel (RRDB: 3 planes at x4;
                // SRVGG: 48 planes at x1, rearranged below).
                let out_len = 3 * (tw * 4) * (th * 4);
                let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("readback"),
                    size: out_len as u64 * 4,
                    usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
                {
                    let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
                    pass.set_pipeline(&self.pipeline);
                    for (i, g) in groups.iter().enumerate() {
                        pass.set_bind_group(0, &bg, &[(i as u64 * self.params_stride) as u32]);
                        pass.dispatch_workgroups(g.0, g.1, g.2);
                    }
                }
                enc.copy_buffer_to_buffer(&arena, out_base as u64 * 4, &staging, 0, out_len as u64 * 4);
                let t_gpu = std::time::Instant::now();
                self.queue.submit([enc.finish()]);
                staging.map_async(wgpu::MapMode::Read, .., |_| {});
                self.device.poll(wgpu::PollType::wait_indefinitely()).map_err(|e| format!("GPU : {e}"))?;
                gpu += t_gpu.elapsed().as_secs_f32();
                {
                    let view = staging.get_mapped_range(..).map_err(|e| format!("lecture GPU : {e:?}"))?;
                    let raw: &[f32] = bytemuck::cast_slice(&view);
                    let shuffled;
                    let tile_out: &[f32] = match self.arch {
                        Arch::Rrdb { .. } => raw,
                        Arch::Srvgg { .. } => {
                            shuffled = pixel_shuffle_add(raw, &input, tw, th);
                            &shuffled
                        }
                    };
                    // Keep only the tile itself (drop the context), in full-image coordinates.
                    let (cw, ch) = ((self.tile.min(w - tx)) * 4, (self.tile.min(h - ty)) * 4);
                    let (ox, oy) = ((tx - xa) * 4, (ty - ya) * 4);
                    let (sw, sh) = (tw * 4, th * 4);
                    for c in 0..3 {
                        for y in 0..ch {
                            let src = (c * sw * sh + (oy + y) * sw + ox) as usize;
                            let dst = (c * ow * oh + (ty * 4 + y) * ow + tx * 4) as usize;
                            out[dst..dst + cw as usize].copy_from_slice(&tile_out[src..src + cw as usize]);
                        }
                    }
                }
                staging.unmap();
            }
        }
        self.last = Stats { tiles, gpu_seconds: gpu, total_seconds: t_total.elapsed().as_secs_f32() };
        Ok(out)
    }

    /// Upscales an RGBA8 image (alpha copied with nearest-neighbour). Returns `w*4` x `h*4` RGBA8.
    pub fn upscale_rgba8(&mut self, rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
        let n = (w * h) as usize;
        if rgba.len() < n * 4 {
            return Err("image trop courte".into());
        }
        let mut planar = vec![0f32; 3 * n];
        for i in 0..n {
            for c in 0..3 {
                planar[c * n + i] = rgba[i * 4 + c] as f32 / 255.0;
            }
        }
        let out = self.upscale_planar(&planar, w, h)?;
        let (ow, oh) = (w * SCALE, h * SCALE);
        let m = (ow * oh) as usize;
        let mut res = vec![0u8; m * 4];
        for y in 0..oh {
            for x in 0..ow {
                let i = (y * ow + x) as usize;
                for c in 0..3 {
                    res[i * 4 + c] = (out[c * m + i].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                }
                res[i * 4 + 3] = rgba[(((y / SCALE) * w + x / SCALE) * 4 + 3) as usize];
            }
        }
        Ok(res)
    }
}

/// Dispatches of one tile (parameters, workgroup counts), then the arena offsets of the input
/// image and of the network's output.
type Plan = (Vec<Params>, Vec<(u32, u32, u32)>, u32, u32);

/// Network family.
enum Arch {
    Rrdb {
        blocks: usize,
    },
    /// Convolutions in order, with their PReLU slopes (none for the last one).
    Srvgg {
        convs: Vec<(Layer, Option<u32>)>,
    },
}

impl Arch {
    /// Arena size (floats) for a tile of `w` x `h` input pixels.
    fn arena_floats(&self, w: u32, h: u32) -> u64 {
        let planes = match self {
            Arch::Rrdb { .. } => 2688,
            Arch::Srvgg { .. } => 179,
        };
        planes * w as u64 * h as u64
    }
}

/// SRVGGNetCompact: ping-pong between two 64-channel maps; the last convolution writes 48
/// channels at the input resolution (pixel-shuffled on readback).
fn plan_srvgg(convs: &[(Layer, Option<u32>)], w: u32, h: u32) -> Plan {
    let p = w * h;
    let (x, y, input, out) = (0, 64 * p, 128 * p, 131 * p);
    let mut params = Vec::new();
    let mut groups = Vec::new();
    let mut src = input;
    for (i, (l, a)) in convs.iter().enumerate() {
        let dst = if i + 1 == convs.len() {
            out
        } else if i % 2 == 0 {
            x
        } else {
            y
        };
        params.push(Params {
            in_base: src,
            out_base: dst,
            w_base: l.w_base,
            b_base: l.b_base,
            cin: l.cin,
            cout: l.cout,
            ow: w,
            oh: h,
            flags: if a.is_some() { FLAG_PRELU } else { 0 },
            acc_scale: 1.0,
            a_base: a.unwrap_or(0),
            ..Default::default()
        });
        groups.push((w.div_ceil(PX * WG.0), h.div_ceil(WG.1), l.cout.div_ceil(OC)));
        src = dst;
    }
    (params, groups, input, out)
}

/// SRVGG output: 48 planes (`c * 16 + dy * 4 + dx`) at the input resolution → 3 planes at x4,
/// plus the nearest-neighbour upscaled input (the network predicts a residual).
fn pixel_shuffle_add(raw: &[f32], input: &[f32], w: u32, h: u32) -> Vec<f32> {
    let (ow, oh) = (w * SCALE, h * SCALE);
    let (plane, oplane) = ((w * h) as usize, (ow * oh) as usize);
    let mut out = vec![0f32; 3 * oplane];
    for c in 0..3usize {
        for yy in 0..oh {
            for xx in 0..ow {
                let (sy, sx) = (yy / SCALE, xx / SCALE);
                let k = c * 16 + ((yy % SCALE) * SCALE + xx % SCALE) as usize;
                let i = (sy * w + sx) as usize;
                out[c * oplane + (yy * ow + xx) as usize] = raw[k * plane + i] + input[c * plane + i];
            }
        }
    }
    out
}

/// Feature maps of one tile in the arena (element offsets), for an input plane of `w` x `h`.
/// A, B, C: 192-channel buffers of the residual dense blocks (later reused by U1 and the
/// output), F0: first features (kept for the long skip), U2 / U3: x4 maps (U2 first holds the
/// input image).
struct Regions {
    input: u32,
    a: u32,
    b: u32,
    c: u32,
    f0: u32,
    u1: u32,
    u2: u32,
    u3: u32,
    out: u32,
}

impl Regions {
    fn new(w: u32, h: u32) -> Self {
        let p = w * h;
        Self { a: 0, b: 192 * p, c: 384 * p, f0: 576 * p, u1: 0, u2: 640 * p, u3: 1664 * p, input: 640 * p, out: 0 }
    }
}

// --- C interface (yannsee_upscale.dll) ------------------------------------------------------

/// Version of the interface: YannSee refuses a DLL with another version.
#[unsafe(no_mangle)]
pub extern "C" fn ys_upscale_abi_version() -> u32 {
    ABI_VERSION
}

/// Creates the engine from a `.ysm` model (UTF-16 path, NUL-terminated). Returns null on error,
/// with the message (UTF-8, NUL-terminated, truncated) in `err` if not null.
///
/// # Safety
/// `model` must be a valid NUL-terminated UTF-16 string; `err` null or `err_len` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ys_upscale_create(model: *const u16, err: *mut u8, err_len: usize) -> *mut Engine {
    let path = unsafe {
        let mut n = 0;
        while *model.add(n) != 0 {
            n += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(model, n))
    };
    match std::panic::catch_unwind(|| Engine::new(Path::new(&path))) {
        Ok(Ok(e)) => Box::into_raw(Box::new(e)),
        Ok(Err(msg)) => {
            unsafe { write_err(&msg, err, err_len) };
            std::ptr::null_mut()
        }
        Err(_) => {
            unsafe { write_err("le module d'agrandissement a planté", err, err_len) };
            std::ptr::null_mut()
        }
    }
}

/// Upscales `w` x `h` RGBA8 pixels into `out` (`w*4` x `h*4` RGBA8, allocated by the caller).
/// Returns 0 on success.
///
/// # Safety
/// `engine` from `ys_upscale_create`; `rgba` readable and `out` writable for the sizes above.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ys_upscale_run(
    engine: *mut Engine,
    rgba: *const u8,
    w: u32,
    h: u32,
    out: *mut u8,
    err: *mut u8,
    err_len: usize,
) -> i32 {
    let (engine, input) = unsafe { (&mut *engine, std::slice::from_raw_parts(rgba, (w * h * 4) as usize)) };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.upscale_rgba8(input, w, h)));
    match result {
        Ok(Ok(px)) => {
            unsafe { std::ptr::copy_nonoverlapping(px.as_ptr(), out, px.len()) };
            0
        }
        Ok(Err(msg)) => {
            unsafe { write_err(&msg, err, err_len) };
            1
        }
        Err(_) => {
            unsafe { write_err("le module d'agrandissement a planté", err, err_len) };
            2
        }
    }
}

/// Frees an engine from `ys_upscale_create`.
///
/// # Safety
/// `engine` from `ys_upscale_create`, not used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ys_upscale_destroy(engine: *mut Engine) {
    if !engine.is_null() {
        drop(unsafe { Box::from_raw(engine) });
    }
}

unsafe fn write_err(msg: &str, err: *mut u8, err_len: usize) {
    if err.is_null() || err_len == 0 {
        return;
    }
    let n = msg.len().min(err_len - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(msg.as_ptr(), err, n);
        *err.add(n) = 0;
    }
}
