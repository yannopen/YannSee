# YannSee

Visionneuse d'images plein écran pour Windows, instantanée, à l'ergonomie d'ACDSee (DOS / Win95), en Rust pur.
JPEG, PNG, WebP, TIFF, BMP, GIF, TGA, OpenEXR, Radiance HDR et RAW (dont Fujifilm X-Trans), avec profils ICC et LUT couleur `.vlut`.
BD au format `.cbr` (RAR 4) et `.cbz` (zip), lues comme un dossier d'images.

## Installation

**Programme d'installation** (à partir de la v0.4.0) : `YannSee-setup-X.Y.Z.exe` (~31 Mo, Windows 10/11 x64), sur la
page [Releases](https://github.com/yannopen/YannSee/releases/latest). Il installe YannSee pour votre compte, sans droits
administrateur, dans `%LOCALAPPDATA%\Programs\YannSee` : la visionneuse, l'agrandissement IA et ses deux modèles, et
l'association des images et des BD. Désinstallation : Paramètres → Applications → YannSee (vos réglages et votre
panier, dans `%APPDATA%\YannSee`, sont conservés). Programme non signé : Windows SmartScreen peut demander une
confirmation (« Informations complémentaires » → « Exécuter quand même »).

Versions précédentes : zip `YannSee-vX.Y.Z-windows-x64.zip`, extraire `yannsee.exe` dans un dossier.

**Depuis les sources** :

```powershell
cargo build --release
```

L'exécutable est `target\release\yannsee.exe` (autonome, aucune DLL à fournir). Pour ouvrir les images par
double-clic :

```powershell
.\target\release\yannsee.exe --register
```

puis, une fois par type de fichier : clic droit sur une image → **Ouvrir avec** → **YannSee** → **Toujours**
(ou Paramètres > Applications > Applications par défaut > YannSee). `--unregister` annule l'association.
Si l'exécutable est déplacé, relancer `--register` depuis son nouvel emplacement.

## Utilisation

`yannsee.exe <image> [--lut <fichier.vlut>]` — l'image s'ouvre en plein écran (ou en fenêtre, voir ci-dessous) ; tout le dossier se parcourt
(tri naturel : `img2` avant `img10`). Une seule fenêtre : rouvrir une image la transmet à la fenêtre existante.

| Action | Raccourci |
|---|---|
| Image suivante / précédente | Molette, `→` / `←`, `PageDown` / `PageUp` |
| Première / dernière image | `Début` / `Fin` |
| Zoom avant / arrière | `+` / `-` |
| Zoom 100 % | `/` du pavé numérique, ou `1` |
| Ajuster à l'écran | `*` du pavé numérique, ou `0` |
| Déplacer l'image (zoomée) | Clic gauche + glisser |
| Rotation sans perte (JPEG) | `Alt + ←` (anti-horaire) / `Alt + →` (horaire) |
| Ajouter / retirer du Basket | `Ctrl + B` |
| Mode spectre (fausses couleurs) | `S` |
| Mode négatif | `I` |
| Plein écran ↔ fenêtre | `Entrée` |
| Exposition + / - / remise à zéro (EXR, HDR, RAW) | `Ctrl` `+` / `Ctrl` `-` / `Ctrl` `0` |
| Informations (HUD) | `Tab` |
| Menu (Basket, modes, mode fenêtré, LUT, réglages) | Clic droit |
| Quitter | `Échap`, double-clic gauche ou clic du milieu |

Tous les raccourcis clavier se changent dans *Settings* → *Raccourcis clavier* (cliquer sur la touche, puis appuyer
sur la nouvelle ; une même action peut avoir plusieurs touches).

* **Exposition** (EXR, HDR, RAW) : `Ctrl +` / `Ctrl -` éclaircit ou assombrit par pas d'un demi-diaphragme ; la valeur
  reste d'une image à l'autre et s'affiche dans le HUD.
* **Redessiner en photo ou en CG** (clic droit → *AI redraw*, facultatif) : l'image est redessinée par
  **Qwen-Image-Edit 2511** s'il est installé (le plus fidèle au dessin), sinon par SDXL guidé par le trait. Une page de BD est traitée case par case (les cases s'affichent au fur et à mesure) et ses bulles
  d'origine sont remises en place. Le même menu montre l'original, relance une autre version ou enregistre le résultat ;
  le fichier d'origine n'est jamais modifié. *Prompt…* ouvre un champ pour guider l'IA quand elle se trompe, une
  consigne par ligne : « case 5 : l'animal est un léopard » ne refait que cette case (comptée dans le sens de lecture)
  et garde les autres ; sans numéro, la consigne vaut pour toute l'image. Avec SDXL, écrire plutôt en anglais. Demande une carte NVIDIA (8 Go de mémoire vidéo ou plus).
  Au premier usage, choisissez un dossier : un **ComfyUI** déjà installé est utilisé tel quel ; sinon YannSee y
  installe le nécessaire (environ 13 Go à télécharger, 17 Go sur le disque) après votre accord. *AI settings…* permet
  de choisir le modèle : Qwen-Image-Edit ou une variante de SDXL (RealVisXL, Juggernaut, DreamShaper XL, Pony…).
  Qwen-Image-Edit n'est pas téléchargé par YannSee : il est utilisé si le dossier `models` de ComfyUI contient le modèle
  (`diffusion_models` ou `unet`, nom avec « qwen » et « edit », `.safetensors` ou `.gguf`), le LoRA *Lightning 4steps*
  (`loras`), `qwen_2.5_vl_7b…` (`text_encoders`) et `qwen_image_vae` (`vae`). Un `.gguf` demande le module ComfyUI-GGUF.
* **BD** (`.cbr`, `.cbz`) : l'archive s'ouvre sur sa première page. La molette fait défiler une page plus haute que
  l'écran, puis passe à la suivante en bas (à la précédente en haut) ; les flèches tournent les pages.
* **Agrandissement IA des BD** (clic droit → *AI upscale*, facultatif) : au-delà de 100 %, une page de BD est
  agrandie par Real-ESRGAN (*General x4v3* : traits nets, couleurs gardées, ~1,3 s par page ; *Anime 6B* : encore plus
  net mais couleurs en aplats, ~5 s) sur la carte graphique. La page normale s'affiche d'abord, la version IA la
  remplace dès qu'elle est prête. Demande `yannsee_upscale.dll` à côté de l'exe et les modèles dans `models\`.
* **Garder le zoom** (clic droit → *Keep zoom level*) : le niveau de zoom reste le même d'une image à l'autre, sur la
  même zone (pratique pour comparer des photos). Désactivé par défaut.
* **Reprendre une BD** (clic droit → *Remember last page*, activé par défaut) : en rouvrant une BD, YannSee propose de
  reprendre à la dernière page lue. L'historique ne contient pas le nom des albums, seulement une empreinte.
* **Fit width / Fit height** (clic droit) : ajuster la largeur ou la hauteur de l'image à l'écran (gardé au
  lancement suivant) ; idéal en BD avec *Fit width*. Les
  `.cbr` au format RAR5 (WinRAR 5 et plus) ne sont pas encore pris en charge.
* **Photos verticales** (RAF, JPEG) : redressées automatiquement d'après leurs métadonnées.
* **Images monocanal** (displacement, cartes de hauteur, masques — EXR ou PNG/TIFF en gris) : affichées en noir et
  blanc.
* **Mode spectre** (`S`, toutes les images) : fausses couleurs de la valeur, ou de la moyenne R, V, B pour une
  image couleur (bleu = la plus basse, rouge = la plus haute).
* **Mode négatif** (`I`, toutes les images) : combinable avec le mode spectre ; le négatif est appliqué d'abord
  (le spectre est alors inversé : rouge = la valeur la plus basse).
* **Mode fenêtré** (clic droit → *Windowed mode*, ou `Entrée`) : fenêtre redimensionnable, gardée au lancement suivant. Une image
  plus petite que l'écran s'ouvre à 100 % dans une fenêtre à sa taille ; une plus grande ouvre une fenêtre sur tout
  l'écran, image ajustée. Réduire la fenêtre réduit l'image. Le même menu ramène au plein écran.
* **Rotation sans perte** : seule la balise d'orientation EXIF du fichier est modifiée ; l'image n'est pas recompressée.
* **Basket** : panier de sélection conservé d'une session à l'autre ; *Copy Basket to Folder…* copie les fichiers
  sans jamais écraser (suffixe « (2) »).
* **À la fermeture**, la dernière image vue est sélectionnée dans l'Explorateur (désactivable dans les réglages).

## Vos réglages

Rangés dans le dossier de profil Windows **`%APPDATA%\YannSee`** (quel que soit l'endroit où est `yannsee.exe`).
Une ancienne version les gardait à côté de l'exe : ils y sont encore lus tant qu'il n'y en a pas de copie dans
`%APPDATA%\YannSee` (rien n'est perdu à la mise à jour).

| Fichier | Rôle |
|---|---|
| `config.toml` | Réglages : `max_ram_mb` (budget du cache, défaut 2048), `select_in_explorer` (défaut `true`), `windowed` (mode fenêtré, défaut `false`), `fit` (`page`, `width` ou `height`), `keep_zoom`, `remember_page` |
| `shortcuts.txt` | Raccourcis clavier modifiés |
| `ai.txt` | *AI redraw* : dossier de ComfyUI et des modèles, modèle choisi (Qwen-Image-Edit ou SDXL) |
| `basket.txt` | Contenu du Basket (un chemin par ligne) |
| `history.txt` | Dernière page lue de chaque BD (nom haché, page) |
| `default.vlut` | LUT chargée au démarrage (facultatif, aussi accepté à côté de l'exe) — voir `VLUT_SPEC.md` et `tools/bake_vlut.py` |

## Pour aller plus loin

* `CLAUDE.md` : architecture, cache, pipeline couleur, tests, diagnostic (`YANNSEE_TRACE`), limites connues.
* `VLUT_SPEC.md` : format binaire des LUT et script de génération OpenColorIO.
* `docs/PORTAGE_MAC.md` : brief pour un portage macOS Apple Silicon.

## Licence

Apache 2.0 (voir `LICENSE`). L'exécutable inclut la bibliothèque `rawler` (lecture des RAW), sous LGPL 2.1, et des
polices sous licences libres : détails et code source dans `NOTICE`.
