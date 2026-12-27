"""YannSee AI worker: redraws an image as a photo or a CG render, with Qwen-Image-Edit (follows an
instruction, keeps the characters) or SDXL + line guidance. The model file given chooses the method.

Runs with the Python of a ComfyUI folder and uses ComfyUI as a library (no server, no web UI);
nothing is written into that folder. Started by YannSee (src/reimagine.rs):

    python yannsee_ai.py --comfy <ComfyUI folder> --serve

Protocol: UTF-8 lines, tab-separated fields. Requests on stdin:
    run <id> <photo|cg> <seed> <comic 0|1> <checkpoint> <input> <output> <previous result or empty> <note>
        note: details from the user, lines separated by \\x1f (see `read_note`)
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

# Qwen-Image-Edit: instruction, then what must not change. 4 steps thanks to the Lightning LoRA.
QWEN = {
    "photo": "Transform this comic drawing into a realistic photograph, a live-action film still with real people, "
    "real skin, real fabric, natural light. Remove all ink outlines.",
    "cg": "Transform this comic drawing into a high-end 3D animated movie still, stylized 3D characters, soft global "
    "illumination, detailed materials. Remove all ink outlines.",
}
# Tuned on comic panels: "speech balloon" makes the model invent some, any word about skin tone darkens everybody.
QWEN_KEEP = (
    " Keep exactly the same framing, composition and poses. Each person keeps their own age, face, hair and clothes. "
    "Keep all colours and the same background. Keep the lettering that is already drawn, where it is. "
    "Do not write anything else."
)
QWEN_NOTE = " Also: "
QWEN_SHIFT = 3.1
VAE_ROOM = 5e9  # bytes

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


def read_note(note, count):
    """Details typed by the user: (text for each panel, panels named). A line "case 5: ..." (or
    "cases 2, 5: ...") is for these panels only, any other line for all of them. The second value is
    `None` as soon as one line is for all."""
    texts, named, everywhere = [[] for _ in range(count)], set(), False
    for line in filter(None, (s.strip() for s in note.splitlines())):
        m = re.match(r"(?:cases?|panels?)\s*(\d+(?:\s*(?:,|et|and|&|\s)\s*\d+)*)\s*:\s*(.+)", line, re.IGNORECASE)
        chosen = {int(v) for v in re.findall(r"\d+", m[1])} if m else set(range(1, count + 1))
        if m and not chosen <= set(range(1, count + 1)):
            wrong = max(chosen) if max(chosen) > count else 0
            raise RuntimeError(f"case {wrong} introuvable : {count} case{'s' * (count > 1)} dans cette image")
        everywhere |= not m
        named |= chosen
        for n in chosen:
            texts[n - 1].append(m[2] if m else line)
    return [" ".join(t) for t in texts], None if everywhere or not named else {n - 1 for n in named}


def find_file(folders, accept):
    for folder in folders:
        if not os.path.isdir(folder):
            continue
        for root, _, files in os.walk(folder):
            for name in sorted(files):
                if accept(name.lower()):
                    return os.path.join(root, name)
    return None


def is_qwen(path):
    """Qwen-Image-Edit model? Same rule as `is_qwen` in src/reimagine.rs."""
    name = os.path.basename(path).lower()
    return "qwen" in name and "edit" in name


def load_gguf(path, comfy_dir):
    """Loads a .gguf image model with the ComfyUI-GGUF node, from custom_nodes or models\\yannsee."""
    import importlib
    import importlib.util
    import types

    extra = os.path.join(comfy_dir, "models", "yannsee")  # set up by YannSee, invisible to ComfyUI
    folders = [os.path.join(comfy_dir, "custom_nodes", "ComfyUI-GGUF"), os.path.join(extra, "ComfyUI-GGUF")]
    folder = next((f for f in folders if os.path.isfile(os.path.join(f, "nodes.py"))), None)
    if not folder:
        raise RuntimeError("module ComfyUI-GGUF absent (nécessaire pour un modèle .gguf)")
    if importlib.util.find_spec("gguf") is None:
        sys.path.append(extra)
    import gguf

    if "yannsee_gguf" not in sys.modules:
        spec = importlib.util.spec_from_file_location(
            "yannsee_gguf", os.path.join(folder, "__init__.py"), submodule_search_locations=[folder]
        )
        sys.modules["yannsee_gguf"] = module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        nodes_gguf = importlib.import_module("yannsee_gguf.nodes")
        convert = importlib.import_module("yannsee_gguf.tools.convert")
        read, detect = nodes_gguf.gguf_sd_loader, convert.detect_arch

        def detect_arch(keys):
            """Some Qwen files do not name their architecture."""
            if "txt_norm.weight" in keys and "transformer_blocks.0.attn.add_q_proj.weight" in keys:
                return types.SimpleNamespace(arch="qwen_image")
            return detect(keys)

        def reader(file, *args, **kwargs):
            """Some files also quantize 1-D weights, which the node does not expect: give them back plain."""
            import torch

            found = read(file, *args, **kwargs)
            sd = found[0] if isinstance(found, tuple) else found
            for t in gguf.GGUFReader(file).tensors:
                if t.name.endswith("norm.weight") and len(t.shape) == 1 and t.tensor_type.name.startswith("Q"):
                    if t.name in sd and t.shape[0] > 0:
                        sd[t.name] = torch.from_numpy(gguf.quants.dequantize(t.data, t.tensor_type).copy()).flatten()
            return found

        convert.detect_arch, nodes_gguf.gguf_sd_loader = detect_arch, reader
    import folder_paths

    # The node takes a file name: resolve it to the file asked for.
    full = folder_paths.get_full_path
    folder_paths.get_full_path = lambda kind, name: path if name == path else full(kind, name)
    try:
        return sys.modules["yannsee_gguf"].NODE_CLASS_MAPPINGS["UnetLoaderGGUF"]().load_unet(path)[0]
    finally:
        folder_paths.get_full_path = full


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

    def load_qwen(self, path):
        """Qwen-Image-Edit: image model + Lightning LoRA, text encoder that sees the image, VAE."""
        if self.checkpoint == path:
            return
        import comfy.sd
        from comfy_extras.nodes_model_advanced import ModelSamplingAuraFlow

        def need(folder, what, *words):
            found = find_file(
                [os.path.join(self.models, folder)],
                lambda n: n.endswith(".safetensors") and all(w in n for w in words),
            )
            if not found:
                raise RuntimeError(f"{what} absent (models\\{folder})")
            return found

        lora = need("loras", "accélérateur Qwen Lightning 4 étapes", "qwen", "edit", "lightning", "4step")
        encoder = need("text_encoders", "encodeur de texte Qwen 2.5 VL 7B", "qwen_2.5_vl")
        vae = need("vae", "VAE Qwen", "qwen_image_vae")
        progress("Chargement de " + os.path.basename(path), 0.02)
        self.unet = self.clip = self.vae = self.control = self.checkpoint = None
        self.mm.unload_all_models()
        self.mm.soft_empty_cache()
        with self.torch.inference_mode():
            gguf_file = path.lower().endswith(".gguf")
            unet = load_gguf(path, self.dir) if gguf_file else comfy.sd.load_diffusion_model(path)
            weights = self.utils.load_torch_file(lora, safe_load=True)
            unet = comfy.sd.load_lora_for_models(unet, None, weights, 1.0, 0)[0]
            self.unet = ModelSamplingAuraFlow().patch_aura(unet, QWEN_SHIFT)[0]
            self.clip = comfy.sd.load_clip([encoder], clip_type=comfy.sd.CLIPType.QWEN_IMAGE)
            self.vae = comfy.sd.VAE(sd=self.utils.load_torch_file(vae))
        self.checkpoint = path

    def prepare_qwen(self, parts, texts):
        """What the panels need before drawing, one step at a time for all of them: the text encoder (9 GB),
        the VAE and the image model would otherwise take each other's place in video memory at every panel."""
        import node_helpers
        import numpy as np
        from comfy_extras.nodes_qwen import TextEncodeQwenImageEditPlus
        from PIL import Image

        what = "Lecture des cases" if len(parts) > 1 else "Lecture de l'image"
        ready = []
        with self.torch.inference_mode():
            for n, (img, text) in enumerate(zip(parts, texts)):
                self.mm.throw_exception_if_processing_interrupted()
                progress(what, 0.05 + 0.04 * n / len(parts))
                k = (MAX_PIXELS / (img.width * img.height)) ** 0.5
                w, h = max(448, round(img.width * k / 16) * 16), max(448, round(img.height * k / 16) * 16)
                pixels = np.asarray(img.resize((w, h), Image.LANCZOS), np.float32) / 255.0
                pixels = self.torch.from_numpy(pixels)[None]
                ready.append((TextEncodeQwenImageEditPlus.execute(self.clip, text, None, pixels)[0], pixels))
            for n, (pos, pixels) in enumerate(ready):
                self.mm.throw_exception_if_processing_interrupted()
                self.make_room()
                # The reference has exactly the size of the result: otherwise the framing drifts.
                latent = self.vae.encode(pixels)
                keep = {"reference_latents": [latent], "reference_latents_method": "index_timestep_zero"}
                ready[n] = node_helpers.conditioning_set_values(pos, keep), latent
        return ready

    def make_room(self):
        """Video memory for the Qwen VAE: ComfyUI underestimates it, which can block an 8 GB card."""
        self.mm.free_memory(VAE_ROOM, self.mm.get_torch_device())

    def redraw_qwen(self, img, ready, req, seed, report):
        import numpy as np
        from PIL import Image

        torch, nodes = self.torch, self.nodes
        pos, latent = ready
        with torch.inference_mode():
            neg = nodes.ConditioningZeroOut().zero_out(pos)[0]
            self.utils.set_progress_bar_global_hook(lambda v, total, *_, **__: report(0.9 * v / max(total, 1)))
            try:
                out = nodes.common_ksampler(
                    self.unet, seed, req.get("steps") or 4, req.get("cfg") or 1.0, "euler", "simple", pos, neg,
                    {"samples": torch.zeros_like(latent)},
                )[0]
            finally:
                self.utils.set_progress_bar_global_hook(None)
            self.make_room()
            pixels = self.vae.decode(out["samples"])
            pixels = pixels.reshape(-1, *pixels.shape[-3:])[0]
        pixels = (pixels.float().cpu().numpy().clip(0, 1) * 255 + 0.5).astype(np.uint8)
        return keep_colours(Image.fromarray(pixels), img, 0.4)

    def run(self, req):
        from PIL import Image, ImageChops

        torch, nodes = self.torch, self.nodes
        style = STYLES[req["style"]]
        name = os.path.basename(req["checkpoint"]).lower()
        qwen = is_qwen(name)
        (self.load_qwen if qwen else self.load)(req["checkpoint"])

        positive, negative = style["positive"], style["negative"]
        if "pony" in name:
            positive = "score_9, score_8_up, score_7_up, rating_safe, " + positive
            negative = "score_4, score_5, score_6, rating_explicit, source_anime, source_cartoon, " + negative

        page = Image.open(req["input"]).convert("RGB")
        w0, h0 = page.size
        progress("Recherche des cases", 0.04 if qwen else 0.1)
        panels = find_panels(page) if req.get("panels", True) else [((0, 0, w0, h0), None)]
        # One scale for the whole page, so that every panel gets about enough pixels.
        areas = sorted((x1 - x0) * (y1 - y0) for (x0, y0, x1, y1), _ in panels)
        k = min(3.0, max(1.0, (MIN_PIXELS / areas[len(areas) // 2]) ** 0.5))
        k = min(k, (24e6 / (w0 * h0)) ** 0.5)
        size = (round(w0 * k), round(h0 * k))
        page_big = page.resize(size, Image.LANCZOS)
        balloons = find_balloons(page).resize(size, Image.BILINEAR) if req.get("comic") or panels[0][1] else None
        result = page_big.copy()

        notes, named = read_note(req.get("note") or "", len(panels))
        if named and req.get("base") and os.path.isfile(req["base"]):
            base = Image.open(req["base"]).convert("RGB")
            if base.size == size:  # only the panels named are drawn again
                result = base
                panels = [p for n, p in enumerate(panels) if n in named]
                notes = [t for n, t in enumerate(notes) if n in named]
                parts_only = Image.new("L", size, 0)  # balloons of the other panels: already in place
                for box, _ in panels:
                    parts_only.paste(255, tuple(round(v * k) for v in box))
                balloons = balloons and ImageChops.multiply(balloons, parts_only)

        parts = []
        for box, mask in panels:
            part = page.crop(box)
            if mask:  # neighbours inside the box: blank
                part = Image.composite(part, Image.new("RGB", part.size, "white"), mask.crop(box))
            parts.append(part)
        if qwen:
            text = QWEN[req["style"]] + QWEN_KEEP
            texts = [text + (f"{QWEN_NOTE}{note.rstrip('.')}." if note else "") for note in notes]
            ready = self.prepare_qwen(parts, texts)
        else:
            with torch.inference_mode():
                enc = nodes.CLIPTextEncode()
                neg = enc.encode(self.clip, negative)[0]
                ready = [(enc.encode(self.clip, f"({t}:1.2), {positive}" if t else positive)[0], neg) for t in notes]
        started = time.time()
        for n, (box, mask) in enumerate(panels):

            def report(part, n=n):
                done = (n + part) / len(panels)
                left = (time.time() - started) / max(done, 1e-6) * (1 - done)
                text = f"Case {n + 1}/{len(panels)}" if len(panels) > 1 else "Dessin"
                progress(text, 0.1 + 0.88 * done, left if done > 0.02 else None)

            report(0.0)
            seed = int(req.get("seed") or 1) + n
            if qwen:
                drawn = self.redraw_qwen(parts[n], ready[n], req, seed, report)
            else:
                drawn = self.redraw(parts[n], ready[n], req, name, seed, report)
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
        emit("error", rid, f"{e}".strip().split("\n")[0] or type(e).__name__)
        try:
            engine.torch.cuda.synchronize()
        except Exception:  # the card stays blocked for this process: YannSee starts a new one next time
            os._exit(1)


def serve(engine):
    jobs = queue.Queue()

    def reader():
        for line in sys.stdin:
            cmd, *f = line.rstrip("\r\n").split("\t")
            if cmd == "cancel":
                while not jobs.empty():
                    emit("cancelled", jobs.get_nowait()["id"])
                engine.mm.interrupt_current_processing(True)
            elif cmd == "run" and len(f) == 9:
                keys = ("id", "style", "seed", "comic", "checkpoint", "input", "output", "base", "note")
                req = dict(zip(keys, f))
                req["note"] = req["note"].replace("\x1f", "\n")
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
    p.add_argument("--note", help="details, same form as in YannSee")
    p.add_argument("--base", help="previous result, to draw only the panels named in the note")
    a = p.parse_args()
    for k in ("input", "output", "checkpoint", "base"):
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
