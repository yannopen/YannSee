# VLUT_SPEC.md — Spécification du Format Binaire `.vlut` & Générateur Python

## 1. Objectif
Permettre d'appliquer des transformations complexes OpenColorIO (ex: `Linear Rec.709 -> ACES 1.0 SDR Video` ou `ACEScg -> ACES 1.0 SDR Video`) dans le shader GPU de la visionneuse Rust **sans embarquer la bibliothèque C++ OpenColorIO**.

Le pipeline repose sur une architecture **1D Shaper LUT + 3D LUT** :
1. **1D Shaper LUT :** Convertit les valeurs linéaires HDR (ex: de `0.0` à `16.0` ou en échelle logarithmique stops) vers l'intervalle normalisé `[0.0, 1.0]`. Cela préserve la précision dans les ombres et évite le *banding* dans les hautes lumières avant d'entrer dans la LUT 3D.
2. **3D LUT (`N x N x N`) :** Applique la matrice de conversion de gamut, le *tone mapping* ACES (RRT + ODT) et la courbe de sortie écran.

---

## 2. Structure Binaire du Fichier `.vlut` (Little-Endian)

Tous les entiers et flottants sont encodés en **Little-Endian** (standard x86_64 Windows).

| Offset | Taille | Type Rust | Nom du champ | Description |
| :--- | :--- | :--- | :--- | :--- |
| `0x00` | 4 octets | `[u8; 4]` | `magic` | Signature fixe : `b"VLUT"` |
| `0x04` | 4 octets | `u32` | `version` | Version du format : `1` |
| `0x08` | 4 octets | `u32` | `lut1d_size` | Nombre d'entrées de la LUT 1D (ex: `4096`) |
| `0x0C` | 4 octets | `f32` | `shaper_min` | Valeur linéaire minimale en entrée du shaper (ex: `0.0`) |
| `0x10` | 4 octets | `f32` | `shaper_max` | Valeur linéaire maximale en entrée du shaper (ex: `16.0`) |
| `0x14` | 4 octets | `u32` | `lut3d_size` | Dimension par axe de la LUT 3D (ex: `65` pour `65x65x65`) |
| `0x18` | 8 octets | `[u8; 8]` | `reserved` | Réservé (padding à `0` pour alignement sur 32 octets) |
| `0x20` | `lut1d_size * 4 * 4` | `Vec<[f32; 4]>` | `lut1d_data` | Données RGBA (`f32`) de la LUT 1D (`A = 1.0`). Aligné pour upload direct en `Rgba32Float`. |
| `...` | `lut3d_size³ * 4 * 4` | `Vec<[f32; 4]>` | `lut3d_data` | Données RGBA (`f32`) de la LUT 3D (`A = 1.0`). Ordre mémoire : **R varie le plus vite, puis G, puis B** (standard `wgpu::Texture3D`). |

*Note : L'utilisation de 4 canaux (`RGBA` en `f32`) permet d'envoyer directement les slices d'octets dans `queue.write_texture(...)` de `wgpu` au format `TextureFormat::Rgba32Float` sans aucune conversion CPU au chargement.*

---

## 3. Algorithme d'Échantillonnage dans le Shader WGSL

Dans `shader.wgsl`, pour un pixel linéaire `color.rgb` lu depuis la texture EXR :

```wgsl
// 1. Normalisation dans le domaine du Shaper 1D
let u = clamp((color.rgb - vec3<f32>(params.shaper_min)) / (params.shaper_max - params.shaper_min), vec3<f32>(0.0), vec3<f32>(1.0));

// Compensation demi-texel pour texture 1D
let texel_1d = 1.0 / f32(params.lut1d_size);
let coord_1d = u * (1.0 - texel_1d) + (0.5 * texel_1d);

// 2. Application de la 1D Shaper LUT (par canal R, G, B)
let shaped_r = textureSample(lut1d_tex, lut_sampler, coord_1d.r).r;
let shaped_g = textureSample(lut1d_tex, lut_sampler, coord_1d.g).g;
let shaped_b = textureSample(lut1d_tex, lut_sampler, coord_1d.b).b;
let shaped = vec3<f32>(shaped_r, shaped_g, shaped_b);

// 3. Compensation demi-texel pour texture 3D
let texel_3d = 1.0 / f32(params.lut3d_size);
let coord_3d = shaped * (1.0 - texel_3d) + (0.5 * texel_3d);

// 4. Échantillonnage trilinéaire matériel dans la 3D LUT ACES
let final_rgb = textureSample(lut3d_tex, lut_sampler, coord_3d).rgb;
```

---

## 4. Script Python de Génération (`tools/bake_vlut.py`)

Ce script autonome utilise `PyOpenColorIO` (`pip install opencolorio numpy`) pour générer les fichiers `.vlut` depuis une configuration ACES officielle. Il est fourni tel quel dans `tools/bake_vlut.py` (hors build Rust) : `python tools/bake_vlut.py`.

```python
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
    # Charger la config OCIO (built-in ACES 1.3/2.0 si None)
    if ocio_config_path:
        config = ocio.Config.CreateFromFile(ocio_config_path)
    else:
        config = ocio.Config.CreateFromBuiltinConfig("cg-config-v2.1.0_aces-v1.3_ocio-v2.3")

    # 1. Créer le processeur 1D Shaper : Src Linear -> ACEScct (normalisé [0, 1])
    proc_1d = config.getProcessor(src_colorspace, shaper_colorspace).getDefaultCPUProcessor()
    
    lin_vals = np.linspace(shaper_min, shaper_max, lut1d_size, dtype=np.float32)
    lut1d_rgb = np.stack([lin_vals, lin_vals, lin_vals], axis=-1)
    proc_1d.applyRGB(lut1d_rgb)
    lut1d_rgb = np.clip(lut1d_rgb, 0.0, 1.0)
    
    # Ajouter canal Alpha = 1.0 -> (lut1d_size, 4) float32
    lut1d_rgba = np.ones((lut1d_size, 4), dtype=np.float32)
    lut1d_rgba[:, :3] = lut1d_rgb

    # 2. Créer le processeur 3D LUT : ACEScct -> Display/View (ACES ODT)
    proc_3d = config.getProcessor(
        shaper_colorspace,
        display,
        view,
        ocio.TRANSFORM_DIR_FORWARD
    ).getDefaultCPUProcessor()

    # Grille 3D : B varie le plus lentement, R varie le plus vite (ordre mémoire C / wgpu)
    grid = np.linspace(0.0, 1.0, lut3d_size, dtype=np.float32)
    b, g, r = np.meshgrid(grid, grid, grid, indexing="ij")
    lut3d_rgb = np.stack([r, g, b], axis=-1).reshape(-1, 3).copy()
    
    proc_3d.applyRGB(lut3d_rgb)
    lut3d_rgb = np.clip(lut3d_rgb, 0.0, 1.0)

    # Ajouter canal Alpha = 1.0 -> (lut3d_size^3, 4) float32
    lut3d_rgba = np.ones((lut3d_size ** 3, 4), dtype=np.float32)
    lut3d_rgba[:, :3] = lut3d_rgb

    # 3. Écriture du fichier binaire .vlut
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
    # Exemple 1 : EXR Linear Rec.709 -> ACES sRGB
    bake_vlut("lin_rec709_to_aces_srgb.vlut", src_colorspace="Linear Rec.709 (sRGB)")
    # Exemple 2 : EXR ACEScg -> ACES sRGB
    bake_vlut("acescg_to_aces_srgb.vlut", src_colorspace="ACEScg")
```

---

## 5. Notes d'implémentation dans YannSee (état au 2026-11-25)

* **Parser :** `src/color/vlut.rs`. Refuse les fichiers incohérents avant toute allocation : signature, version `1`,
  `2 ≤ lut1d_size ≤ 65536`, `2 ≤ lut3d_size ≤ 256`, `shaper_max > shaper_min` (finis), taille de fichier exacte
  (`32 + lut1d_size × 16 + lut3d_size³ × 16`). Les 8 octets réservés sont ignorés.
* **LUT 1D :** stockée dans une texture **2D de hauteur 1** (`lut1d_size × 1`) plutôt qu'une `texture_1d`, pour pouvoir
  utiliser `textureSampleLevel` sans contrainte de flux de contrôle uniforme. Échantillonnage et compensation
  demi-texel identiques au §3 (coordonnée `v = 0,5`). La taille est limitée par la texture 2D max du GPU (16384).
* **Format GPU :** `Rgba32Float` uploadé tel quel si l'adaptateur expose `FLOAT32_FILTERABLE` ; sinon conversion CPU
  en `Rgba16Float` au chargement (filtrage trilinéaire matériel conservé).
* **Application :** uniquement aux images **linéaires** (EXR, Radiance `.hdr`, RAW dématricés). Les images SDR (JPEG, PNG…) ne passent
  pas par la LUT ; le HUD indique « inactive : image SDR ».
* **Sortie :** la LUT produit des valeurs encodées pour l'écran (display-referred) ; comme la surface est en format
  `*Srgb`, le shader les re-linéarise (`srgb_to_linear`) avant écriture pour éviter un double gamma.
* **Chargement :** `--lut fichier.vlut`, `default.vlut` à côté de l'exécutable (facultatif, absence silencieuse), ou
  menu clic droit *Select Color LUT (.vlut)…* ; *Disable LUT* revient à l'affichage direct. Lecture sur un thread à part.
* **Tests :** `cargo test` couvre le parser (fichier valide, signature, longueur) ; le shader est validé par naga.
