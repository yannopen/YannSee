// YannSee — image display with zoom/pan and LUT pipeline (1D shaper + 3D).
//
// A single full-screen triangle; the fragment shader computes the position in the
// image from the screen position (physical pixels).

struct Params {
    // Image size in pixels.
    image_size: vec2<f32>,
    // Top-left corner of the image on screen, in pixels.
    offset: vec2<f32>,
    // Screen pixels per image pixel (1.0 = 100 %).
    scale: f32,
    // Samples per axis for downscaling (anti-aliasing), >= 1.
    taps: u32,
    // 1 if the LUT must be applied (LUT loaded AND linear image).
    lut_active: u32,
    // 1 if the surface is a *Srgb format (gamma encoding done by the hardware).
    surface_srgb: u32,
    shaper_min: f32,
    shaper_max: f32,
    lut1d_size: u32,
    lut3d_size: u32,
    // 1: spectrum mode (mean of R, G, B in false colours).
    spectrum: u32,
    // Value range spread over the palette.
    value_min: f32,
    value_max: f32,
    // 1: sRGB source texture (8-bit); 0: linear (EXR, HDR, RAW).
    source_srgb: u32,
    // 1: negative mode (applied before the spectrum mode when both are on).
    negative: u32,
    // Exposure: gain on linear values (1 for sRGB sources).
    exposure: f32,
    _pad1: u32,
    _pad2: u32,
};

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var image_tex: texture_2d<f32>;
@group(0) @binding(2) var image_sampler: sampler;
// 1D LUT stored as a 2D texture of height 1 (allows textureSampleLevel).
@group(0) @binding(3) var lut1d_tex: texture_2d<f32>;
@group(0) @binding(4) var lut3d_tex: texture_3d<f32>;
@group(0) @binding(5) var lut_sampler: sampler;

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
    // Triangle covering the whole screen.
    let x = f32((vi << 1u) & 2u) * 2.0 - 1.0;
    let y = f32(vi & 2u) * 2.0 - 1.0;
    return vec4<f32>(x, y, 0.0, 1.0);
}

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let lo = c / 12.92;
    let hi = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(hi, lo, c <= vec3<f32>(0.04045));
}

fn linear_to_srgb(c: vec3<f32>) -> vec3<f32> {
    let lo = c * 12.92;
    let hi = 1.055 * pow(c, vec3<f32>(1.0 / 2.4)) - 0.055;
    return select(hi, lo, c <= vec3<f32>(0.0031308));
}

// "Turbo" palette (Google, polynomial approximation): t ∈ [0, 1] → display-encoded colour,
// from dark blue (low) to dark red (high), through cyan, green and yellow.
fn turbo(t: f32) -> vec3<f32> {
    let r4 = vec4<f32>(0.13572138, 4.61539260, -42.66032258, 132.13108234);
    let g4 = vec4<f32>(0.09140261, 2.19418839, 4.84296658, -14.18503333);
    let b4 = vec4<f32>(0.10667330, 12.64194608, -60.58204836, 110.36276771);
    let r2 = vec2<f32>(-152.94239396, 59.28637943);
    let g2 = vec2<f32>(4.27729857, 2.82956604);
    let b2 = vec2<f32>(-89.90310912, 27.34824973);
    let x = clamp(t, 0.0, 1.0);
    let v4 = vec4<f32>(1.0, x, x * x, x * x * x);
    let v2 = v4.zw * v4.z;
    return clamp(
        vec3<f32>(dot(v4, r4) + dot(v2, r2), dot(v4, g4) + dot(v2, g2), dot(v4, b4) + dot(v2, b2)),
        vec3<f32>(0.0),
        vec3<f32>(1.0),
    );
}

// Applies the .vlut, per VLUT_SPEC.md §3.
// Input: linear scene RGB. Output: display-encoded RGB (display-referred).
fn apply_vlut(rgb: vec3<f32>) -> vec3<f32> {
    // 1. Normalisation into the 1D shaper domain.
    let u = clamp(
        (rgb - vec3<f32>(params.shaper_min)) / (params.shaper_max - params.shaper_min),
        vec3<f32>(0.0),
        vec3<f32>(1.0),
    );
    // Half-texel compensation.
    let texel_1d = 1.0 / f32(params.lut1d_size);
    let c1 = u * (1.0 - texel_1d) + (0.5 * texel_1d);

    // 2. 1D shaper, channel by channel.
    let sr = textureSampleLevel(lut1d_tex, lut_sampler, vec2<f32>(c1.r, 0.5), 0.0).r;
    let sg = textureSampleLevel(lut1d_tex, lut_sampler, vec2<f32>(c1.g, 0.5), 0.0).g;
    let sb = textureSampleLevel(lut1d_tex, lut_sampler, vec2<f32>(c1.b, 0.5), 0.0).b;
    let shaped = vec3<f32>(sr, sg, sb);

    // 3. 3D half-texel compensation, then 4. hardware trilinear sampling.
    let texel_3d = 1.0 / f32(params.lut3d_size);
    let c3 = shaped * (1.0 - texel_3d) + (0.5 * texel_3d);
    return textureSampleLevel(lut3d_tex, lut_sampler, c3, 0.0).rgb;
}

@fragment
fn fs_main(@builtin(position) frag: vec4<f32>) -> @location(0) vec4<f32> {
    // Position (in image pixels) of the centre of the screen pixel.
    let p = (frag.xy - params.offset) / params.scale;
    if (p.x < 0.0 || p.y < 0.0 || p.x >= params.image_size.x || p.y >= params.image_size.y) {
        return vec4<f32>(0.0, 0.0, 0.0, 1.0); // black background #000000
    }

    // Sampling: when downscaling, average of taps×taps bilinear samples spread over
    // the screen pixel's footprint (avoids aliasing without mipmaps).
    let footprint = 1.0 / params.scale;
    let n = max(params.taps, 1u);
    let step = footprint / f32(n);
    let start = p - vec2<f32>(footprint * 0.5) + vec2<f32>(step * 0.5);
    var acc = vec4<f32>(0.0);
    for (var j = 0u; j < n; j = j + 1u) {
        for (var i = 0u; i < n; i = i + 1u) {
            let q = start + vec2<f32>(f32(i), f32(j)) * step;
            acc = acc + textureSampleLevel(image_tex, image_sampler, q / params.image_size, 0.0);
        }
    }
    // Average in linear light (*Srgb textures are decoded by the hardware).
    let color = acc / f32(n * n);

    // Semi-transparent pixels are composited over the black background.
    var rgb = color.rgb * clamp(color.a, 0.0, 1.0);
    var display_encoded = false;
    if (params.spectrum == 1u) {
        // Spectrum mode: mean of the R, G, B channels (the value itself for a single-channel
        // image), spread from min to max over the Turbo palette. 8-bit images: mean of the
        // sRGB-encoded values, as the file's values are read.
        var v = color.rgb;
        if (params.source_srgb == 1u) {
            v = linear_to_srgb(clamp(v, vec3<f32>(0.0), vec3<f32>(1.0)));
        }
        let value = (v.r + v.g + v.b) / 3.0;
        let range = max(params.value_max - params.value_min, 1e-6);
        var t = (value - params.value_min) / range;
        if (params.negative == 1u) {
            // Negative first: the value is mirrored within its range, then coloured.
            t = 1.0 - t;
        }
        rgb = turbo(t);
        display_encoded = true;
    } else if (params.lut_active == 1u) {
        rgb = apply_vlut(rgb * params.exposure);
        display_encoded = true;
    } else {
        // Without a LUT: direct display, HDR values > 1 are clipped.
        rgb = clamp(rgb * params.exposure, vec3<f32>(0.0), vec3<f32>(1.0));
    }

    // Negative mode (without spectrum): inversion of the display-encoded image, i.e. the
    // classic negative of an 8-bit file; linear images are inverted after the LUT / clipping.
    if (params.negative == 1u && params.spectrum != 1u) {
        if (!display_encoded) {
            rgb = linear_to_srgb(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)));
            display_encoded = true;
        }
        rgb = vec3<f32>(1.0) - clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    }

    // Output: a *Srgb surface expects linear values; a Unorm surface expects encoded ones.
    if (params.surface_srgb == 1u) {
        if (display_encoded) {
            rgb = srgb_to_linear(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)));
        }
    } else if (!display_encoded) {
        rgb = linear_to_srgb(rgb);
    }
    return vec4<f32>(rgb, 1.0);
}
