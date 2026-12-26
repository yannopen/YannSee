"""YannSee AI worker: redraws an image as a photo or a CG render (SDXL + line guidance).

Runs with the Python of a ComfyUI folder and uses ComfyUI as a library (no server, no web UI);
nothing is written into that folder. Started by YannSee (src/reimagine.rs):

    python yannsee_ai.py --comfy <ComfyUI folder> --serve

Protocol: UTF-8 lines, tab-separated fields. Requests on stdin:
    run <id> <photo|cg> <seed> <comic 0|1> <checkpoint> <input> <output>
    cancel
Answers on stdout:
    ready | progress <0-1> <seconds left or -1> <text> | partial <id> <file>
    done <id> <file> <seconds> | cancelled <id> | error <id> <message>
The process ends as soon as stdin closes, even in the middle of an image: it never outlives YannSee.
It also ends after 5 idle minutes.

Manual test: python yannsee_ai.py --comfy <folder> --input a.png --output b.png --style cg
"""

import argparse
import os
import queue
import re
import sys
import threading
import time

sys.dont_write_bytecode = True  # leave the ComfyUI folder untouched

# Working size of a panel (pixels): SDXL is trained around 1 Mpx.
MIN_PIXELS, MAX_PIXELS = 0.65e6, 1.05e6
UNION_LINEART = 3  # "canny/lineart/anime_lineart/mlsd" slot of ControlNet Union

STYLES = {
    "photo": {
        "positive": "RAW photo, photorealistic live-action film still, real people, natural skin texture, "
        "real clothes, real materials, natural lighting, 35mm photograph, highly detailed, sharp focus",
        "negative": "drawing, comic, cartoon, anime, illustration, painting, sketch, line art, ink outlines, "
        "3d render, cgi, plastic skin, deformed, blurry, lowres, watermark, text, nsfw, nude, shirtless",
    },
    "cg": {
        "positive": "(3d animated movie still:1.3), (stylized 3d characters:1.2), cgi, 3d render, "
        "smooth shaded surfaces, soft global illumination, subsurface scattering, detailed 3d textures",
        "negative": "(drawing, comic, line art, ink outlines, black outlines, cel shading:1.3), flat colors, sketch, "
        "painting, 2d, photograph, photorealistic, film grain, pointy ears, elf, "
        "deformed, blurry, lowres, watermark, text, nsfw, nude, shirtless",
    },
}
# Redrawing strength and line guidance (strength, share of the steps), tuned on comic panels:
# less guidance invents content, less denoise keeps the drawn look.
DENOISE, CONTROL, CONTROL_END = 0.85, 0.8, 0.8

IDLE_SECONDS = 300

_real_stdout = sys.stdout
_out_lock = threading.Lock()


def emit(*fields):
    line = "\t".join(re.sub(r"[\t\r\n]+", " ", str(f)) for f in fields)
    with _out_lock:
        _real_stdout.write(line + "\n")
        _real_stdout.flush()


def progress(text, value, left=None):
    emit("progress", f"{value:.3f}", -1 if left is None else round(left), text)


def find_file(folders, accept):
    for folder in folders:
        if not os.path.isdir(folder):
            continue
        for root, _, files in os.walk(folder):
            for name in sorted(files):
                if accept(name.lower()):
                    return os.path.join(root, name)
    return None


def line_map(img):
    """Ink lines as white on black ("standard lineart": local darkness, no extra model)."""
    import numpy as np
    from PIL import Image, ImageFilter

    x = np.asarray(img, np.float32)
    blur = np.asarray(img.filter(ImageFilter.GaussianBlur(6)), np.float32)
    dark = np.clip(np.min(blur - x, axis=2), 0, None)
    strong = dark[dark > 8]
    dark /= max(16.0, float(np.median(strong)) if strong.size else 16.0)
    line = np.clip(dark * 127, 0, 255).astype(np.uint8)
    return Image.fromarray(np.repeat(line[..., None], 3, axis=2))


def remove_ink(img):
    """Thin dark lines take the colour around them: the start image is no longer a drawing."""
    from PIL import ImageFilter

    r = max(3, round(min(img.size) / 130) | 1)
    img = img.filter(ImageFilter.MaxFilter(r + 2)).filter(ImageFilter.MinFilter(r))
    return img.filter(ImageFilter.GaussianBlur(r / 2))


def find_panels(img):
    """Panels of a comic page: list of (box, mask), mask covering the whole page (`None`: the
    whole image, not a page with panels). The page white is followed from the edges inwards, up
    to the panel frames: works on tilted scans and panels that are not rectangles."""
    import numpy as np
    from PIL import Image
    from scipy import ndimage

    whole = [((0, 0, *img.size), None)]
    k = min(1.0, 1200 / max(img.size))
    small = img.resize((max(1, round(img.width * k)), max(1, round(img.height * k))), Image.BILINEAR)
    light = np.asarray(small, np.uint8).min(axis=2) > 212
    labels, _ = ndimage.label(np.pad(light, 1, constant_values=True))
    inside = (labels != labels[0, 0])[1:-1, 1:-1]
    edge = np.concatenate((inside[0], inside[-1], inside[:, 0], inside[:, -1]))
    if edge.mean() > 0.35:  # no white margin around: a cover, a photo, a single drawing
        return whole
    # Lettering that crosses a gutter ties two panels together: drop thin links, then give every
    # pixel to the nearest panel.
    link = max(9, round(0.045 * min(inside.shape)))
    core = ndimage.maximum_filter(ndimage.minimum_filter(inside, link), link)
    parts, count = ndimage.label(core)
    if count == 0:
        return whole
    away, nearest = ndimage.distance_transform_edt(parts == 0, return_indices=True)
    owner = np.where(inside & (away < 0.6 * link), parts[tuple(nearest)], 0)  # farther: page number…
    panels = []
    for i in range(1, count + 1):
        mine = owner == i
        if mine.sum() < 0.012 * mine.size:
            continue
        ys, xs = np.flatnonzero(mine.any(axis=1)), np.flatnonzero(mine.any(axis=0))
        box = [xs[0] / k, ys[0] / k, (xs[-1] + 1) / k, (ys[-1] + 1) / k]
        box = tuple(min(round(v), m) for v, m in zip(box, img.size * 2))
        mask = Image.fromarray((ndimage.binary_fill_holes(mine) * 255).astype(np.uint8))
        panels.append((box, mask.resize(img.size, Image.BILINEAR)))
    # Reading order: rows, then left to right.
    row = img.height / 12
    panels.sort(key=lambda p: (round(p[0][1] / row), p[0][0]))
    return panels or whole


def find_balloons(img):
    """Mask (0-255) of the speech balloons: light areas full of small dark marks (letters)."""
    import numpy as np
    from PIL import Image, ImageFilter
    from scipy import ndimage

    x = np.asarray(img, np.int16)
    light = (x.min(axis=2) > 215) & (x.max(axis=2) - x.min(axis=2) < 32)
    labels, count = ndimage.label(light)
    mask = np.zeros(light.shape, bool)
    total = light.size
    for i, (sy, sx) in enumerate(ndimage.find_objects(labels), 1):
        h, w = sy.stop - sy.start, sx.stop - sx.start
        if not (0.004 * total < h * w < 0.6 * total) or min(h, w) < 12:
            continue
        area = labels[sy, sx] == i
        filled = ndimage.binary_fill_holes(area)
        marks = filled & ~area
        share = marks.sum() / max(filled.sum(), 1)
        # Letters: several marks about as tall as lettering, making up most of the dark area.
        spots = ndimage.label(marks)[0]
        inks = np.bincount(spots.ravel())[1:]
        tall = [s[0].stop - s[0].start for s in ndimage.find_objects(spots)]
        good = [n for n, t in zip(inks, tall) if 0.004 * light.shape[0] < t < 0.022 * light.shape[0]]
        letters = len(good) if sum(good) > 0.6 * marks.sum() else 0
        # A balloon is paper white, not a pale sky or a light wall.
        paper = np.median(x[sy, sx].min(axis=2)[area]) > 236
        if paper and filled.sum() > 0.45 * h * w and 0.04 < share < 0.5 and letters >= 4:
            mask[sy, sx] |= filled
    # Include the outline of the balloon, soft edge.
    grow = max(2, round(max(img.size) / 500))
    mask = ndimage.binary_dilation(mask, iterations=grow)
    return Image.fromarray((mask * 255).astype(np.uint8)).filter(ImageFilter.GaussianBlur(1))


def keep_colours(drawn, original, amount=0.7):
    """Gives the redrawn panel the broad colours of the original (clothes, sky): SDXL drifts."""
    import numpy as np
    from PIL import Image, ImageFilter

    a, b = original.resize(drawn.size, Image.BILINEAR).convert("YCbCr"), drawn.convert("YCbCr")
    blur = ImageFilter.GaussianBlur(max(drawn.size) / 45)
    out = [b.getchannel(0)]
    for c in (1, 2):
        wide = [np.asarray(im.getchannel(c).filter(blur), np.float32) for im in (a, b)]
        moved = np.asarray(b.getchannel(c), np.float32) + amount * (wide[0] - wide[1])
        out.append(Image.fromarray(moved.clip(0, 255).astype(np.uint8)))
    return Image.merge("YCbCr", out).convert("RGB")


class Engine:
    def __init__(self, comfy_dir):
        self.dir = os.path.abspath(comfy_dir)
        sys.path.insert(0, self.dir)
        os.chdir(self.dir)
        import comfy.model_management as mm
        import comfy.utils
        import nodes
        import torch

        self.mm, self.utils, self.nodes, self.torch = mm, comfy.utils, nodes, torch
        self.checkpoint = None
        self.control = None
        self.vae = None
        self.models = os.path.join(self.dir, "models")

    def load(self, checkpoint):
        import comfy.controlnet
        import comfy.sd

        if self.control is None:
            path = find_file(
                [os.path.join(self.models, "controlnet")],
                lambda n: "sdxl" in n and "union" in n and n.endswith(".safetensors"),
            )
            if not path:
                raise RuntimeError("guidage par le trait absent (models\\controlnet, ControlNet Union SDXL)")
            progress("Chargement du guidage par le trait", 0.02)
            self.control = comfy.controlnet.load_controlnet(path)
            self.control.set_extra_arg("control_type", [UNION_LINEART])
        if self.checkpoint != checkpoint:
            progress("Chargement de " + os.path.basename(checkpoint), 0.05)
            self.unet = self.clip = self.vae = None
            self.checkpoint = None
            self.mm.unload_all_models()
            self.mm.soft_empty_cache()
            unet, clip, vae = comfy.sd.load_checkpoint_guess_config(checkpoint, output_vae=True, output_clip=True)[:3]
            kind = type(unet.model.model_config).__name__ if unet is not None else "?"
            if not kind.startswith("SDXL"):
                raise RuntimeError(f"{os.path.basename(checkpoint)} n'est pas un modèle SDXL ({kind})")
            fixed = find_file(
                [os.path.join(self.models, "vae")],
                lambda n: "sdxl" in n and "fix" in n and n.endswith(".safetensors"),
            )
            if fixed or vae is None:
                vae = comfy.sd.VAE(sd=self.utils.load_torch_file(fixed))
            self.unet, self.clip, self.vae = unet, clip, vae
            self.checkpoint = checkpoint

    def run(self, req):
        from PIL import Image

        torch, nodes = self.torch, self.nodes
        style = STYLES[req["style"]]
        name = os.path.basename(req["checkpoint"]).lower()
        self.load(req["checkpoint"])

        positive, negative = style["positive"], style["negative"]
        if "pony" in name:
            positive = "score_9, score_8_up, score_7_up, rating_safe, " + positive
            negative = "score_4, score_5, score_6, rating_explicit, source_anime, source_cartoon, " + negative
        if req.get("prompt"):
            positive = req["prompt"] + ", " + positive

        page = Image.open(req["input"]).convert("RGB")
        w0, h0 = page.size
        progress("Recherche des cases", 0.1)
        panels = find_panels(page) if req.get("panels", True) else [((0, 0, w0, h0), None)]
        # One scale for the whole page, so that every panel gets about enough pixels.
        areas = sorted((x1 - x0) * (y1 - y0) for (x0, y0, x1, y1), _ in panels)
        k = min(3.0, max(1.0, (MIN_PIXELS / areas[len(areas) // 2]) ** 0.5))
        k = min(k, (24e6 / (w0 * h0)) ** 0.5)
        size = (round(w0 * k), round(h0 * k))
        page_big = page.resize(size, Image.LANCZOS)
        balloons = find_balloons(page).resize(size, Image.BILINEAR) if req.get("comic") or panels[0][1] else None
        result = page_big.copy()

        with torch.inference_mode():
            enc = nodes.CLIPTextEncode()
            cond = enc.encode(self.clip, positive)[0], enc.encode(self.clip, negative)[0]
        started = time.time()
        for n, (box, mask) in enumerate(panels):

            def report(part, n=n):
                done = (n + part) / len(panels)
                left = (time.time() - started) / max(done, 1e-6) * (1 - done)
                text = f"Case {n + 1}/{len(panels)}" if len(panels) > 1 else "Dessin"
                progress(text, 0.1 + 0.88 * done, left if done > 0.02 else None)

            report(0.0)
            part = page.crop(box)
            if mask:  # neighbours inside the box: blank
                part = Image.composite(part, Image.new("RGB", part.size, "white"), mask.crop(box))
            drawn = self.redraw(part, cond, req, name, int(req.get("seed") or 1) + n, report)
            x0, y0, x1, y1 = (round(v * k) for v in box)
            drawn = drawn.resize((x1 - x0, y1 - y0), Image.LANCZOS)
            result.paste(drawn, (x0, y0), mask and mask.crop(box).resize(drawn.size, Image.BILINEAR))
            if balloons is not None:
                result.paste(page_big, (0, 0), balloons)
            if n + 1 < len(panels) and req.get("id"):
                preview = f"{req['output']}.{n}.jpg"
                result.save(preview, quality=90)
                emit("partial", req["id"], preview)
        tmp = req["output"] + ".part.png"
        result.save(tmp, compress_level=1)
        os.replace(tmp, req["output"])
        return {"width": size[0], "height": size[1], "panels": len(panels)}

    def redraw(self, img, cond, req, name, seed, report):
        """One panel: SDXL starting from the picture without its ink, guided by its lines."""
        import numpy as np
        from PIL import Image

        torch, nodes = self.torch, self.nodes
        w0, h0 = img.size
        k = (min(MAX_PIXELS, max(MIN_PIXELS, w0 * h0)) / (w0 * h0)) ** 0.5
        w, h = max(448, round(w0 * k / 32) * 32), max(448, round(h0 * k / 32) * 32)
        lines = line_map(img.resize((w, h), Image.LANCZOS))
        start = remove_ink(img).resize((w, h), Image.LANCZOS)
        to_tensor = lambda im: torch.from_numpy(np.asarray(im, np.float32) / 255.0)[None]
        fast = re.search(r"lightning|turbo|hyper|lcm", name)
        steps, cfg, sampler, scheduler = (8, 1.8, "dpmpp_sde", "karras") if fast else (24, 5.0, "dpmpp_2m", "karras")
        steps, cfg = req.get("steps") or steps, req.get("cfg") or cfg
        denoise = req.get("denoise") or DENOISE
        with torch.inference_mode():
            pos, neg = nodes.ControlNetApplyAdvanced().apply_controlnet(
                *cond, self.control, to_tensor(lines), req.get("control") or CONTROL, 0.0,
                req.get("control_end") or CONTROL_END, self.vae,
            )
            latent = {"samples": self.vae.encode(to_tensor(start))}
            self.utils.set_progress_bar_global_hook(lambda v, total, *_, **__: report(0.9 * v / max(total, 1)))
            try:
                out = nodes.common_ksampler(
                    self.unet, seed, max(1, round(steps * denoise)), cfg, sampler, scheduler, pos, neg, latent,
                    denoise=denoise,
                )[0]
            finally:
                self.utils.set_progress_bar_global_hook(None)
            pixels = self.vae.decode(out["samples"])[0]
        drawn = Image.fromarray((pixels.float().cpu().numpy().clip(0, 1) * 255 + 0.5).astype(np.uint8))
        return keep_colours(drawn, img)


def execute(engine, req):
    rid = req.get("id", 0)
    t0 = time.time()
    try:
        engine.run(req)
        emit("done", rid, req["output"], round(time.time() - t0, 1))
    except engine.mm.InterruptProcessingException:
        emit("cancelled", rid)
    except engine.mm.OOM_EXCEPTION:
        engine.mm.unload_all_models()
        engine.mm.soft_empty_cache()
        emit("error", rid, "mémoire de la carte graphique insuffisante")
    except Exception as e:  # reported to YannSee; the worker stays alive for the next image
        import traceback

        traceback.print_exc(file=sys.stderr)
        emit("error", rid, f"{e}" or type(e).__name__)


def serve(engine):
    jobs = queue.Queue()

    def reader():
        for line in sys.stdin:
            cmd, *f = line.rstrip("\r\n").split("\t")
            if cmd == "cancel":
                while not jobs.empty():
                    emit("cancelled", jobs.get_nowait()["id"])
                engine.mm.interrupt_current_processing(True)
            elif cmd == "run" and len(f) == 7:
                keys = ("id", "style", "seed", "comic", "checkpoint", "input", "output")
                req = dict(zip(keys, f))
                jobs.put({**req, "id": int(req["id"]), "seed": int(req["seed"]), "comic": req["comic"] == "1"})
        os._exit(0)  # YannSee is gone

    threading.Thread(target=reader, daemon=True).start()
    emit("ready")
    while True:
        try:
            req = jobs.get(timeout=IDLE_SECONDS)
        except queue.Empty:
            os._exit(0)  # gives the video memory back; YannSee starts a new worker when needed
        engine.mm.interrupt_current_processing(False)
        execute(engine, req)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--comfy", required=True)
    p.add_argument("--serve", action="store_true")
    p.add_argument("--input")
    p.add_argument("--output")
    p.add_argument("--style", choices=list(STYLES), default="cg")
    p.add_argument("--checkpoint")
    p.add_argument("--seed", type=int, default=1)
    for k in ("denoise", "control", "control_end", "cfg"):
        p.add_argument("--" + k.replace("_", "-"), type=float)
    p.add_argument("--steps", type=int)
    a = p.parse_args()
    for k in ("input", "output", "checkpoint"):
        if getattr(a, k):
            setattr(a, k, os.path.abspath(getattr(a, k)))
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8", errors="replace")
    # ComfyUI prints to stdout: keep it for the protocol only.
    sys.stdout = sys.stderr
    sys.argv = sys.argv[:1]
    try:
        engine = Engine(a.comfy)
    except Exception as e:
        emit("error", 0, f"démarrage de ComfyUI impossible : {e}")
        raise
    if a.serve:
        serve(engine)
    else:
        req = {k: v for k, v in vars(a).items() if v is not None}
        req["checkpoint"] = a.checkpoint or os.path.join(engine.models, "checkpoints", "sd_xl_base_1.0.safetensors")
        execute(engine, req)


if __name__ == "__main__":
    main()
