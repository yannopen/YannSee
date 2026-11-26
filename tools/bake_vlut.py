#!/usr/bin/env python3
"""Generates .vlut files for YannSee from an OpenColorIO configuration.

Format: see VLUT_SPEC.md. Dependencies: pip install opencolorio numpy
"""
import struct
import numpy as np
import PyOpenColorIO as ocio

def bake_vlut(
    output_path: str,
    src_colorspace: str = "Linear Rec.709 (sRGB)",
    display: str = "sRGB - Display",
    view: str = "ACES 1.0 - SDR Video",
    shaper_colorspace: str = "ACEScct",
    lut1d_size: int = 4096,
    shaper_min: float = 0.0,
    shaper_max: float = 16.0,
    lut3d_size: int = 65,
    ocio_config_path: str | None = None,
):
    # Load the OCIO config (built-in ACES 1.3/2.0 if None)
    if ocio_config_path:
        config = ocio.Config.CreateFromFile(ocio_config_path)
    else:
        config = ocio.Config.CreateFromBuiltinConfig("cg-config-v2.1.0_aces-v1.3_ocio-v2.3")

    # 1. Create the 1D shaper processor: Src Linear -> ACEScct (normalised to [0, 1])
    proc_1d = config.getProcessor(src_colorspace, shaper_colorspace).getDefaultCPUProcessor()
    
    lin_vals = np.linspace(shaper_min, shaper_max, lut1d_size, dtype=np.float32)
    lut1d_rgb = np.stack([lin_vals, lin_vals, lin_vals], axis=-1)
    proc_1d.applyRGB(lut1d_rgb)
    lut1d_rgb = np.clip(lut1d_rgb, 0.0, 1.0)
    
    # Add an alpha channel = 1.0 -> (lut1d_size, 4) float32
    lut1d_rgba = np.ones((lut1d_size, 4), dtype=np.float32)
    lut1d_rgba[:, :3] = lut1d_rgb

    # 2. Create the 3D LUT processor: ACEScct -> Display/View (ACES ODT)
    proc_3d = config.getProcessor(
        shaper_colorspace,
        display,
        view,
        ocio.TRANSFORM_DIR_FORWARD
    ).getDefaultCPUProcessor()

    # 3D grid: B varies slowest, R fastest (C / wgpu memory order)
    grid = np.linspace(0.0, 1.0, lut3d_size, dtype=np.float32)
    b, g, r = np.meshgrid(grid, grid, grid, indexing="ij")
    lut3d_rgb = np.stack([r, g, b], axis=-1).reshape(-1, 3).copy()
    
    proc_3d.applyRGB(lut3d_rgb)
    lut3d_rgb = np.clip(lut3d_rgb, 0.0, 1.0)

    # Add an alpha channel = 1.0 -> (lut3d_size^3, 4) float32
    lut3d_rgba = np.ones((lut3d_size ** 3, 4), dtype=np.float32)
    lut3d_rgba[:, :3] = lut3d_rgb

    # 3. Write the binary .vlut file
    header = struct.pack(
        "<4sIIffI8s",
        b"VLUT",
        1,              # version
        lut1d_size,
        shaper_min,
        shaper_max,
        lut3d_size,
        b"\x00" * 8
    )

    with open(output_path, "wb") as f:
        f.write(header)
        f.write(lut1d_rgba.tobytes())
        f.write(lut3d_rgba.tobytes())

    print(f"LUT générée avec succès : {output_path} ({(32 + lut1d_rgba.nbytes + lut3d_rgba.nbytes) / 1024 / 1024:.2f} Mo)")

if __name__ == "__main__":
    # Example 1: Linear Rec.709 EXR -> ACES sRGB
    bake_vlut("lin_rec709_to_aces_srgb.vlut", src_colorspace="Linear Rec.709 (sRGB)")
    # Example 2: ACEScg EXR -> ACES sRGB
    bake_vlut("acescg_to_aces_srgb.vlut", src_colorspace="ACEScg")
