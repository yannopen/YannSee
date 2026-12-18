"""Converts a Real-ESRGAN RRDBNet checkpoint (.pth) into YannSee's raw weight file (.ysm), and
optionally writes a PyTorch reference output for checking the GPU implementation.

Usage:
  python convert_esrgan.py RealESRGAN_x4plus_anime_6B.pth anime6b.ysm
  python convert_esrgan.py RealESRGAN_x4plus_anime_6B.pth anime6b.ysm --reference page.jpg out_dir [--crop 64]

.ysm format (little-endian):
  b"YSM1", u32 tensor count, then per tensor:
  u32 name length, name (UTF-8), u32 ndim, ndim x u32 dims, f32 data (row-major, PyTorch order).

Needs torch (and numpy + Pillow for --reference). The checkpoint is loaded with weights_only=True
(no code from the file is ever run).
"""
import struct
import sys
import time

import torch
import torch.nn as nn
import torch.nn.functional as F


def load_params(path):
    ckpt = torch.load(path, map_location="cpu", weights_only=True)
    return ckpt.get("params_ema", ckpt.get("params", ckpt))


def write_ysm(params, out):
    with open(out, "wb") as f:
        f.write(b"YSM1")
        f.write(struct.pack("<I", len(params)))
        for name, t in params.items():
            t = t.detach().to(torch.float32).contiguous()
            raw = name.encode("utf-8")
            f.write(struct.pack("<I", len(raw)))
            f.write(raw)
            f.write(struct.pack("<I", t.dim()))
            f.write(struct.pack(f"<{t.dim()}I", *t.shape))
            f.write(t.numpy().tobytes())


# --- Reference network (same as basicsr's RRDBNet, scale 4) --------------------------------


class RDB(nn.Module):
    def __init__(self, nf=64, gc=32):
        super().__init__()
        self.conv1 = nn.Conv2d(nf, gc, 3, 1, 1)
        self.conv2 = nn.Conv2d(nf + gc, gc, 3, 1, 1)
        self.conv3 = nn.Conv2d(nf + 2 * gc, gc, 3, 1, 1)
        self.conv4 = nn.Conv2d(nf + 3 * gc, gc, 3, 1, 1)
        self.conv5 = nn.Conv2d(nf + 4 * gc, nf, 3, 1, 1)

    def forward(self, x):
        lr = lambda t: F.leaky_relu(t, 0.2)
        x1 = lr(self.conv1(x))
        x2 = lr(self.conv2(torch.cat((x, x1), 1)))
        x3 = lr(self.conv3(torch.cat((x, x1, x2), 1)))
        x4 = lr(self.conv4(torch.cat((x, x1, x2, x3), 1)))
        x5 = self.conv5(torch.cat((x, x1, x2, x3, x4), 1))
        return x5 * 0.2 + x


class RRDB(nn.Module):
    def __init__(self, nf=64, gc=32):
        super().__init__()
        self.rdb1, self.rdb2, self.rdb3 = RDB(nf, gc), RDB(nf, gc), RDB(nf, gc)

    def forward(self, x):
        return self.rdb3(self.rdb2(self.rdb1(x))) * 0.2 + x


class RRDBNet(nn.Module):
    def __init__(self, nb, nf=64, gc=32):
        super().__init__()
        self.conv_first = nn.Conv2d(3, nf, 3, 1, 1)
        self.body = nn.Sequential(*[RRDB(nf, gc) for _ in range(nb)])
        self.conv_body = nn.Conv2d(nf, nf, 3, 1, 1)
        self.conv_up1 = nn.Conv2d(nf, nf, 3, 1, 1)
        self.conv_up2 = nn.Conv2d(nf, nf, 3, 1, 1)
        self.conv_hr = nn.Conv2d(nf, nf, 3, 1, 1)
        self.conv_last = nn.Conv2d(nf, 3, 3, 1, 1)

    def forward(self, x):
        lr = lambda t: F.leaky_relu(t, 0.2)
        feat = self.conv_first(x)
        feat = feat + self.conv_body(self.body(feat))
        feat = lr(self.conv_up1(F.interpolate(feat, scale_factor=2, mode="nearest")))
        feat = lr(self.conv_up2(F.interpolate(feat, scale_factor=2, mode="nearest")))
        return self.conv_last(lr(self.conv_hr(feat)))


class SRVGGNetCompact(nn.Module):
    """realesr-general-x4v3 / realesr-animevideov3: conv + PReLU stack, pixel shuffle x4,
    added to the nearest-upsampled input (same as basicsr's SRVGGNetCompact)."""

    def __init__(self, num_conv, nf=64, scale=4):
        super().__init__()
        self.scale = scale
        layers = [nn.Conv2d(3, nf, 3, 1, 1), nn.PReLU(nf)]
        for _ in range(num_conv):
            layers += [nn.Conv2d(nf, nf, 3, 1, 1), nn.PReLU(nf)]
        layers.append(nn.Conv2d(nf, 3 * scale * scale, 3, 1, 1))
        self.body = nn.ModuleList(layers)

    def forward(self, x):
        out = x
        for layer in self.body:
            out = layer(out)
        out = F.pixel_shuffle(out, self.scale)
        return out + F.interpolate(x, scale_factor=self.scale, mode="nearest")


def make_net(params):
    if "conv_first.weight" in params:
        nb = 1 + max(int(k.split(".")[1]) for k in params if k.startswith("body."))
        return RRDBNet(nb)
    n_layers = 1 + max(int(k.split(".")[1]) for k in params if k.startswith("body."))
    return SRVGGNetCompact((n_layers - 3) // 2)


def reference(params, page, out_dir, crop):
    import numpy as np
    from PIL import Image

    net = make_net(params)
    net.load_state_dict(params)
    net.eval()
    img = np.asarray(Image.open(page).convert("RGB"), dtype=np.float32) / 255.0
    h, w, _ = img.shape
    # Small crop from the middle: exact comparison with the GPU implementation.
    y0, x0 = (h - crop) // 2, (w - crop) // 2
    tile = img[y0 : y0 + crop, x0 : x0 + crop]
    with torch.no_grad():
        t = torch.from_numpy(tile).permute(2, 0, 1)[None]
        out = net(t)[0].permute(1, 2, 0).numpy()
    tile.astype("<f4").tofile(f"{out_dir}/ref_in.f32")
    out.astype("<f4").tofile(f"{out_dir}/ref_out.f32")
    print(f"reference: crop {crop}x{crop} at ({x0},{y0}) of {w}x{h} -> {out.shape}")

    # Whole page on CUDA, by tiles (speed baseline for an optimised implementation).
    if torch.cuda.is_available():
        dev = torch.device("cuda")
        net = net.to(dev)
        full = torch.from_numpy(img).permute(2, 0, 1)[None].to(dev)
        tile_size, pad = 256, 10
        result = torch.zeros((1, 3, h * 4, w * 4), device=dev)
        for half in (False, True):
            n = net.half() if half else net.float()
            src = full.half() if half else full
            res = result.half() if half else result
            torch.cuda.synchronize()
            t0 = time.time()
            with torch.no_grad():
                for ty in range(0, h, tile_size):
                    for tx in range(0, w, tile_size):
                        ya, xa = max(ty - pad, 0), max(tx - pad, 0)
                        yb, xb = min(ty + tile_size + pad, h), min(tx + tile_size + pad, w)
                        o = n(src[:, :, ya:yb, xa:xb])
                        th, tw = min(tile_size, h - ty), min(tile_size, w - tx)
                        res[:, :, ty * 4 : (ty + th) * 4, tx * 4 : (tx + tw) * 4] = o[
                            :, :, (ty - ya) * 4 : (ty - ya + th) * 4, (tx - xa) * 4 : (tx - xa + tw) * 4
                        ]
            torch.cuda.synchronize()
            print(f"PyTorch CUDA {'fp16' if half else 'fp32'}: whole page {w}x{h} -> {w*4}x{h*4} in {time.time()-t0:.2f} s")
            if not half:
                out_img = (res[0].clamp(0, 1).permute(1, 2, 0).float().cpu().numpy() * 255 + 0.5).astype("uint8")
                Image.fromarray(out_img).save(f"{out_dir}/pytorch_x4.png")


if __name__ == "__main__":
    params = load_params(sys.argv[1])
    write_ysm(params, sys.argv[2])
    print(f"{sys.argv[2]}: {len(params)} tensors, {sum(t.numel() for t in params.values())} parameters")
    if "--reference" in sys.argv:
        i = sys.argv.index("--reference")
        crop = int(sys.argv[sys.argv.index("--crop") + 1]) if "--crop" in sys.argv else 64
        reference(params, sys.argv[i + 1], sys.argv[i + 2], crop)
