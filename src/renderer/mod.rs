//! `wgpu` renderer: surface, image texture, LUTs and a single pipeline.

use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use exr::prelude::f16;
use wgpu::util::DeviceExt;
use winit::window::Window;

use crate::cache::decoder::{DecodedImage, Pixels};
use crate::color::Vlut;

/// Uniforms sent to the shader. Must match `Params` in `shader.wgsl` exactly.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct Params {
    pub image_size: [f32; 2],
    pub offset: [f32; 2],
    pub scale: f32,
    pub taps: u32,
    pub lut_active: u32,
    pub surface_srgb: u32,
    pub shaper_min: f32,
    pub shaper_max: f32,
    pub lut1d_size: u32,
    pub lut3d_size: u32,
    /// 1: spectrum mode (false colours): mean of R, G, B spread over the palette.
    pub spectrum: u32,
    /// Value range spread over the spectrum palette.
    pub value_min: f32,
    pub value_max: f32,
    /// 1: sRGB source texture (the mean is taken on the encoded values).
    pub source_srgb: u32,
    /// 1: negative mode (applied before the spectrum mode).
    pub negative: u32,
    /// Gain on linear values, before the LUT / clipping (1 for sRGB sources).
    pub exposure: f32,
    pub _pad: [u32; 2],
}

/// What the application asks to display for an image.
#[derive(Clone, Copy, Debug)]
pub struct ViewTransform {
    /// Screen pixels per image pixel.
    pub scale: f32,
    /// Top-left corner of the image on screen (physical pixels).
    pub offset: [f32; 2],
}

/// Size of the GPU upload strips sent from the workers.
const UPLOAD_STRIP_BYTES: usize = 8 * 1024 * 1024;

/// Image already in video memory, ready to display.
/// Created by the workers via [`GpuUploader`], displayed by the main thread.
pub struct GpuImage {
    view: wgpu::TextureView,
    pub width: u32,
    pub height: u32,
    pub linear: bool,
}

/// Cloneable handle letting worker threads send images to the GPU
/// (wgpu `Device` / `Queue` are `Send + Sync`): the main thread does no upload.
#[derive(Clone)]
pub struct GpuUploader {
    device: wgpu::Device,
    queue: wgpu::Queue,
}

impl GpuUploader {
    pub fn upload(&self, img: &DecodedImage) -> GpuImage {
        let (format, bytes): (wgpu::TextureFormat, &[u8]) = match &img.pixels {
            Pixels::Rgba8Srgb(p) => (wgpu::TextureFormat::Rgba8UnormSrgb, p.as_slice()),
            Pixels::Rgba16FLinear(p) => (wgpu::TextureFormat::Rgba16Float, bytemuck::cast_slice(p)),
        };
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("image"),
            size: wgpu::Extent3d { width: img.width, height: img.height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        // Sent in ~8 MB strips, submitted one by one: a 300 MB image never blocks the
        // GPU queue long enough to delay a frame of the UI thread
        // (smooth pan during preloading).
        let row_bytes = bytes.len() / img.height as usize;
        let rows_per_strip = (UPLOAD_STRIP_BYTES / row_bytes.max(1)).max(1) as u32;
        let mut y = 0;
        while y < img.height {
            let rows = rows_per_strip.min(img.height - y);
            let start = y as usize * row_bytes;
            let end = start + rows as usize * row_bytes;
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x: 0, y, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                &bytes[start..end],
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row_bytes as u32),
                    rows_per_image: Some(rows),
                },
                wgpu::Extent3d { width: img.width, height: rows, depth_or_array_layers: 1 },
            );
            self.queue.submit([]);
            y += rows;
            std::thread::yield_now();
        }
        GpuImage {
            view: texture.create_view(&Default::default()),
            width: img.width,
            height: img.height,
            linear: img.is_linear(),
        }
    }
}

struct LutTextures {
    lut1d: wgpu::TextureView,
    lut3d: wgpu::TextureView,
    /// `Some` if a real LUT is loaded, `None` for the dummy textures.
    info: Option<LutInfo>,
}

#[derive(Clone, Debug)]
pub struct LutInfo {
    pub name: String,
    pub lut1d_size: u32,
    pub lut3d_size: u32,
    pub shaper_min: f32,
    pub shaper_max: f32,
}

pub struct Renderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    surface_srgb: bool,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    uniform: wgpu::Buffer,
    sampler_linear: wgpu::Sampler,
    sampler_nearest: wgpu::Sampler,
    lut_sampler: wgpu::Sampler,
    /// LUT texture format: `Rgba32Float` if the GPU can filter it, otherwise `Rgba16Float`.
    lut_format: wgpu::TextureFormat,
    /// Displayed texture + logical image size (full resolution).
    image: Option<(Arc<GpuImage>, (u32, u32))>,
    lut: LutTextures,
    /// Bind groups [linear sampler, nearest sampler].
    bind_groups: Option<[wgpu::BindGroup; 2]>,
    max_texture_dim: u32,
    /// egui renderer (HUD, menu), created on first use.
    egui: Option<egui_wgpu::Renderer>,
    /// Spectrum mode active for the displayed image: (min, max) range of its values.
    spectrum: Option<(f32, f32)>,
    /// Negative mode active.
    negative: bool,
    /// Exposure of linear images, in stops.
    exposure: f32,
}

impl Renderer {
    pub fn new(window: Arc<Window>) -> Result<Self, String> {
        let t = std::time::Instant::now();
        let lap = |what: &str| crate::cache::trace(format_args!("  GPU {what} : {:?}", t.elapsed()));
        // DX12 first (the fastest to initialise on Windows: ~0.5 s versus ~0.6 s
        // for Vulkan, and ~0.7 s when querying both), Vulkan as fallback.
        let mut last_err = String::new();
        let mut found = None;
        for backends in [wgpu::Backends::DX12, wgpu::Backends::VULKAN] {
            let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
            desc.backends = backends;
            let instance = wgpu::Instance::new(desc);
            let surface = match instance.create_surface(window.clone()) {
                Ok(s) => s,
                Err(e) => {
                    last_err = format!("création de la surface : {e}");
                    continue;
                }
            };
            match block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                force_fallback_adapter: false,
                compatible_surface: Some(&surface),
                ..Default::default()
            })) {
                Ok(adapter) => {
                    found = Some((surface, adapter));
                    break;
                }
                Err(e) => last_err = format!("aucun GPU compatible : {e}"),
            }
        }
        let (surface, adapter) = found.ok_or(last_err)?;
        lap(&format!("adaptateur {:?} {}", adapter.get_info().backend, adapter.get_info().name));

        // Hardware filtering of f32 LUTs if available (VLUT_SPEC: direct Rgba32Float upload).
        let float32_filterable = adapter.features().contains(wgpu::Features::FLOAT32_FILTERABLE);
        let required_features =
            if float32_filterable { wgpu::Features::FLOAT32_FILTERABLE } else { wgpu::Features::empty() };
        // Actual GPU limits (16384 px textures instead of the default 8192).
        let required_limits = adapter.limits();
        let max_texture_dim = required_limits.max_texture_dimension_2d;

        let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("yannsee"),
            required_features,
            required_limits,
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }))
        .map_err(|e| format!("création du device : {e}"))?;
        lap("device");

        let size = window.inner_size();
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| f.is_srgb())
            .or_else(|| caps.formats.first().copied())
            .ok_or("la surface ne propose aucun format")?;
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .ok_or("surface incompatible avec ce GPU")?;
        config.format = format;
        config.present_mode = wgpu::PresentMode::AutoVsync;
        config.desired_maximum_frame_latency = 2;
        surface.configure(&device, &config);
        lap("surface");

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("shader.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
        });

        let tex_entry = |binding, dim| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: dim,
                multisampled: false,
            },
            count: None,
        };
        let sampler_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("yannsee-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                tex_entry(1, wgpu::TextureViewDimension::D2),
                sampler_entry(2),
                tex_entry(3, wgpu::TextureViewDimension::D2),
                tex_entry(4, wgpu::TextureViewDimension::D3),
                sampler_entry(5),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("yannsee-pl"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("yannsee-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState { format, blend: None, write_mask: wgpu::ColorWrites::ALL })],
            }),
            multiview_mask: None,
            cache: None,
        });
        lap("pipeline");

        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("params"),
            size: std::mem::size_of::<Params>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let make_sampler = |filter| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: None,
                address_mode_u: wgpu::AddressMode::ClampToEdge,
                address_mode_v: wgpu::AddressMode::ClampToEdge,
                address_mode_w: wgpu::AddressMode::ClampToEdge,
                mag_filter: filter,
                min_filter: filter,
                ..Default::default()
            })
        };
        let sampler_linear = make_sampler(wgpu::FilterMode::Linear);
        let sampler_nearest = make_sampler(wgpu::FilterMode::Nearest);
        let lut_sampler = make_sampler(wgpu::FilterMode::Linear);

        let lut_format =
            if float32_filterable { wgpu::TextureFormat::Rgba32Float } else { wgpu::TextureFormat::Rgba16Float };

        let lut = dummy_luts(&device, &queue, lut_format);
        Ok(Self {
            surface,
            device,
            queue,
            config,
            surface_srgb: format.is_srgb(),
            pipeline,
            layout,
            uniform,
            sampler_linear,
            sampler_nearest,
            lut_sampler,
            lut_format,
            image: None,
            lut,
            bind_groups: None,
            max_texture_dim,
            egui: None,
            spectrum: None,
            negative: false,
            exposure: 0.0,
        })
    }

    pub fn max_texture_dim(&self) -> u32 {
        self.max_texture_dim
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    pub fn surface_size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    pub fn uploader(&self) -> GpuUploader {
        GpuUploader { device: self.device.clone(), queue: self.queue.clone() }
    }

    /// Displays an image already in video memory (instant operation).
    /// `full_size`: full-resolution image size. The texture may be smaller
    /// (screen version): it is simply stretched over that size.
    pub fn set_image(&mut self, img: Arc<GpuImage>, full_size: (u32, u32)) {
        self.image = Some((img, full_size));
        self.bind_groups = None;
    }

    /// Spectrum mode (false colours) for the displayed image, with the range of its values;
    /// `None`: normal display.
    pub fn set_spectrum(&mut self, range: Option<(f32, f32)>) {
        self.spectrum = range;
    }

    /// Negative mode for the displayed image (before the spectrum mode if both are on).
    pub fn set_negative(&mut self, on: bool) {
        self.negative = on;
    }

    /// Exposure in stops, for linear images (EXR, HDR, RAW).
    pub fn set_exposure(&mut self, stops: f32) {
        self.exposure = stops;
    }

    pub fn clear_image(&mut self) {
        self.image = None;
        self.bind_groups = None;
    }

    /// Loads a `.vlut` onto the GPU. On error, the previous LUT stays active.
    pub fn set_lut(&mut self, lut: &Vlut) -> Result<(), String> {
        let max1d = self.max_texture_dim;
        let max3d = self.device.limits().max_texture_dimension_3d;
        if lut.lut1d_size > max1d {
            return Err(format!("LUT 1D trop grande pour ce GPU ({} > {max1d})", lut.lut1d_size));
        }
        if lut.lut3d_size > max3d {
            return Err(format!("LUT 3D trop grande pour ce GPU ({} > {max3d})", lut.lut3d_size));
        }
        let n = lut.lut3d_size;
        let lut1d = upload_lut_texture(
            &self.device,
            &self.queue,
            self.lut_format,
            "lut1d",
            wgpu::TextureDimension::D2,
            wgpu::Extent3d { width: lut.lut1d_size, height: 1, depth_or_array_layers: 1 },
            &lut.lut1d_data,
        );
        let lut3d = upload_lut_texture(
            &self.device,
            &self.queue,
            self.lut_format,
            "lut3d",
            wgpu::TextureDimension::D3,
            wgpu::Extent3d { width: n, height: n, depth_or_array_layers: n },
            &lut.lut3d_data,
        );
        self.lut = LutTextures {
            lut1d,
            lut3d,
            info: Some(LutInfo {
                name: lut.name.clone(),
                lut1d_size: lut.lut1d_size,
                lut3d_size: lut.lut3d_size,
                shaper_min: lut.shaper_min,
                shaper_max: lut.shaper_max,
            }),
        };
        self.bind_groups = None;
        Ok(())
    }

    /// Disables the LUT (back to the dummy textures).
    pub fn clear_lut(&mut self) {
        self.lut = dummy_luts(&self.device, &self.queue, self.lut_format);
        self.bind_groups = None;
    }

    pub fn lut_info(&self) -> Option<&LutInfo> {
        self.lut.info.as_ref()
    }

    fn ensure_bind_groups(&mut self) {
        if self.bind_groups.is_some() {
            return;
        }
        let Some((image, _)) = &self.image else { return };
        let make = |sampler: &wgpu::Sampler| {
            self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("yannsee-bg"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: self.uniform.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&image.view) },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(sampler) },
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&self.lut.lut1d) },
                    wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(&self.lut.lut3d) },
                    wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::Sampler(&self.lut_sampler) },
                ],
            })
        };
        self.bind_groups = Some([make(&self.sampler_linear), make(&self.sampler_nearest)]);
    }

    /// Draws the image (or a black screen if `view` is `None`), then the egui overlay.
    pub fn render(&mut self, view: Option<ViewTransform>, overlay: Option<crate::ui::EguiFrame>) {
        let t_start = std::time::Instant::now();
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f) | wgpu::CurrentSurfaceTexture::Suboptimal(f) => f,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                return;
            }
            _ => return, // Timeout / Occluded / Validation: skip this frame.
        };
        let target = frame.texture.create_view(&Default::default());

        self.ensure_bind_groups();
        let draw = match (view, &self.image, &self.bind_groups) {
            (Some(v), Some((img, full)), Some(groups)) => {
                // Actual scale within the texture (differs from v.scale for the screen version).
                let tex_scale = v.scale * full.0 as f32 / img.width as f32;
                let lut = self.lut.info.as_ref();
                let params = Params {
                    image_size: [full.0 as f32, full.1 as f32],
                    offset: v.offset,
                    scale: v.scale,
                    // Downscaling: up to 4×4 samples per screen pixel.
                    taps: if tex_scale < 0.99 { (1.0 / tex_scale).ceil().min(4.0) as u32 } else { 1 },
                    lut_active: (lut.is_some() && img.linear) as u32,
                    surface_srgb: self.surface_srgb as u32,
                    shaper_min: lut.map_or(0.0, |l| l.shaper_min),
                    shaper_max: lut.map_or(1.0, |l| l.shaper_max),
                    lut1d_size: lut.map_or(1, |l| l.lut1d_size),
                    lut3d_size: lut.map_or(1, |l| l.lut3d_size),
                    spectrum: self.spectrum.is_some() as u32,
                    value_min: self.spectrum.map_or(0.0, |s| s.0),
                    value_max: self.spectrum.map_or(1.0, |s| s.1),
                    source_srgb: !img.linear as u32,
                    negative: self.negative as u32,
                    exposure: if img.linear { self.exposure.exp2() } else { 1.0 },
                    _pad: [0; 2],
                };
                self.queue.write_buffer(&self.uniform, 0, bytemuck::bytes_of(&params));
                // Nearest when magnifying (sharp pixels), bilinear when downscaling.
                Some(if tex_scale >= 0.99 { &groups[1] } else { &groups[0] })
            }
            _ => None,
        };

        let mut encoder = self.device.create_command_encoder(&Default::default());

        // egui overlay: renderer created on first use (nothing at startup).
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.config.width, self.config.height],
            pixels_per_point: overlay.as_ref().map_or(1.0, |o| o.pixels_per_point),
        };
        let mut extra_cmds = Vec::new();
        if let Some(o) = &overlay {
            let egui = self.egui.get_or_insert_with(|| {
                egui_wgpu::Renderer::new(&self.device, self.config.format, egui_wgpu::RendererOptions::default())
            });
            for (id, deltas) in &o.textures.set {
                for delta in deltas {
                    egui.update_texture(&self.device, &self.queue, *id, delta);
                }
            }
            extra_cmds = egui.update_buffers(&self.device, &self.queue, &mut encoder, &o.primitives, &screen);
        }

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("main"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if let Some(group) = draw {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, group, &[]);
                pass.draw(0..3, 0..1);
            }
            if let (Some(o), Some(egui)) = (&overlay, &self.egui) {
                let mut pass = pass.forget_lifetime();
                egui.render(&mut pass, &o.primitives, &screen);
            }
        }
        if let (Some(o), Some(egui)) = (&overlay, &mut self.egui) {
            for id in &o.textures.free {
                egui.free_texture(id);
            }
        }
        let t_acquire = t_start.elapsed();
        self.queue.submit(extra_cmds.into_iter().chain([encoder.finish()]));
        let t_submit = t_start.elapsed();
        self.queue.present(frame);
        let t_total = t_start.elapsed();
        // Diagnostics (YANNSEE_TRACE): abnormally long render.
        if t_total > std::time::Duration::from_millis(20) {
            crate::cache::trace(format_args!(
                "rendu lent : {t_total:?} (acquisition+préparation {t_acquire:?}, submit {:?}, present {:?})",
                t_submit - t_acquire,
                t_total - t_submit
            ));
        }
    }
}

/// RGBA f32 LE data → texture. Converted to f16 only if the GPU cannot
/// filter `Rgba32Float` textures.
fn upload_lut_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    format: wgpu::TextureFormat,
    label: &str,
    dimension: wgpu::TextureDimension,
    size: wgpu::Extent3d,
    rgba_f32_le: &[u8],
) -> wgpu::TextureView {
    let converted;
    let data: &[u8] = if format == wgpu::TextureFormat::Rgba32Float {
        rgba_f32_le
    } else {
        converted = rgba_f32_le
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| f16::from_f32(f32::from_le_bytes(*c)).to_bits())
            .collect::<Vec<u16>>();
        bytemuck::cast_slice(&converted)
    };
    let texture = device.create_texture_with_data(
        queue,
        &wgpu::TextureDescriptor {
            label: Some(label),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        },
        wgpu::util::TextureDataOrder::LayerMajor,
        data,
    );
    texture.create_view(&Default::default())
}

/// 1×1 / 1×1×1 LUT textures, bound when no `.vlut` is loaded
/// (the shader does not read them: `lut_active = 0`).
fn dummy_luts(device: &wgpu::Device, queue: &wgpu::Queue, format: wgpu::TextureFormat) -> LutTextures {
    let one: Vec<u8> = [1.0f32; 4].iter().flat_map(|v| v.to_le_bytes()).collect();
    let ext = wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 };
    LutTextures {
        lut1d: upload_lut_texture(device, queue, format, "lut1d-dummy", wgpu::TextureDimension::D2, ext, &one),
        lut3d: upload_lut_texture(device, queue, format, "lut3d-dummy", wgpu::TextureDimension::D3, ext, &one),
        info: None,
    }
}

/// Minimal executor for wgpu's initialisation futures (avoids a dependency).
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

#[cfg(test)]
mod tests {
    use super::*;
    use wgpu::naga;

    /// The shader must be valid (naga parsing + validation) and `Params` must
    /// have exactly the size expected by the WGSL.
    #[test]
    fn shader_is_valid_and_params_match() {
        let module = naga::front::wgsl::parse_str(include_str!("shader.wgsl")).expect("WGSL invalide");
        naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all())
            .validate(&module)
            .expect("validation naga");
        let params = module.types.iter().find(|(_, t)| t.name.as_deref() == Some("Params")).expect("struct Params");
        let size = params.1.inner.size(module.to_ctx());
        assert_eq!(size as usize, std::mem::size_of::<Params>());
    }
}
