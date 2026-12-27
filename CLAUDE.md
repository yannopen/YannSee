# CLAUDE.md — Architecture & Spécifications Techniques de YannSee

> État au 2026-12-27 : utilisée au quotidien (Windows 11). Depuis les phases 1-2 : mode fenêtré, BD `.cbr`/`.cbz`,
> Fit width/height, défilement doux, réglages dans `%APPDATA%`, agrandissement IA facultatif (`upscale/`, §10).
> Version `Cargo.toml` 0.7.0 (redessin IA avec Qwen-Image-Edit et consignes, raccourcis modifiables, exposition), pas publiée sur GitHub.
> Dépôt public : <https://github.com/yannopen/YannSee> (`main`). Utilisation : `README.md`. Format des LUT : `VLUT_SPEC.md`. Portage macOS : `docs/PORTAGE_MAC.md`.

## 1. Vision & Philosophie du Projet

Visionneuse d'images ultra-légère et instantanée sous Windows, inspirée de l'ergonomie d'ACDSee (versions DOS / Win95),
dotée d'un moteur de rendu colorimétrique moderne (HDR/EXR, RAW récents, profils ICC, LUTs).

- **Priorité absolue :** zéro latence d'affichage, empreinte RAM bornée, démarrage le plus court possible.
- **Approche :** 100 % Rust pur. **Interdiction stricte** des dépendances qui compilent du C/C++ (pas de `cmake`,
  `vcpkg`, `opencv`, `opencolorio-sys`, `libraw-sys`, crate `cc`…). Tout compile avec un simple `cargo build --release`.
  Vérifier après tout ajout de dépendance :
  `cargo tree -e build,normal --target x86_64-pc-windows-msvc | grep -Ei "\b(cc|cmake|bindgen|pkg-config|vcpkg) v"` (doit être vide).

---

## 2. Ergonomie & Contrôles Utilisateur (UX)

Pas d'interface encombrante (pas de barre d'outils, pas de catalogue).

- **Lancement :** double-clic sur une image dans l'Explorateur (chemin en argument CLI) → ouverture en **plein écran
  sans bordure** (ou en fenêtre, voir *Mode fenêtré*). La fenêtre est créée invisible et n'apparaît qu'après une
  première image noire (jamais de flash blanc).
- **Mode fenêtré** (menu clic droit *Windowed mode* ou touche `Entrée`, 2026-12-09 ; `Entrée` le 2026-12-18) : fenêtre Windows normale, redimensionnable ; le mode
  choisi est gardé dans `config.toml` (`windowed`) et repris au lancement suivant. À l'ouverture (lancement, bascule
  de mode, fichier transmis), la fenêtre prend la taille de l'image si elle tient dans la zone de travail de l'écran
  (image à 100 %, centrée, zone client min. 320×240), sinon toute la zone de travail (image ajustée). En parcourant le
  dossier, la fenêtre garde sa taille. En fenêtré, le mode Fit n'agrandit jamais au-delà de 100 % (`App::no_upscale`).
  Au lancement en fenêtré, la fenêtre attend la première image (700 ms max) pour s'ouvrir directement à sa taille.
  Les versions écran du cache restent à la taille du moniteur.
- **Instance unique :** relancer YannSee transmet le fichier à la fenêtre déjà ouverte (mutex nommé + tube nommé),
  qui passe au premier plan.
- **Navigation :** `Molette` / `→` `←` / `PageDown` `PageUp` : image suivante / précédente du dossier (tri naturel
  `natord`, insensible à la casse) ; `Début` / `Fin` : première / dernière image.
- **Quitter :** `Échap`, `Double-clic gauche` ou `Clic du milieu`. `Échap` ferme d'abord le menu ou les réglages s'ils
  sont ouverts. À la fermeture, la dernière image vue est **sélectionnée dans l'Explorateur** (`SHOpenFolderAndSelectItems`)
  si elle diffère de l'image ouverte au départ (désactivable dans les réglages).
- **Zoom & Pan :**
  - Par défaut : **Fit to Screen** (ratio conservé, fond noir `#000000`).
  - Menu clic droit *Keep zoom level* (2026-12-18, `keep_zoom`, désactivé par défaut) : un zoom manuel reste le même
    d'une image à l'autre (même zone de l'image en proportion ; page de BD : en haut, ou en bas en remontant).
    Sans l'option, chaque image revient à l'ajustement.
  - Menu clic droit *Fit width* / *Fit height* (2026-12-18) : le mode Fit ajuste la largeur ou la hauteur de l'écran
    au lieu de l'image entière ; recliquer l'option active revient à l'image entière. Gardé dans `config.toml`
    (`fit = "page" | "width" | "height"`). Une image plus haute que l'écran s'ouvre en haut ; au-delà de la version
    écran, la pleine définition est demandée. Le glisser déplace l'image dès qu'elle dépasse l'écran.
  - `+` / `-` (ou pavé numérique) : zoom avant / arrière centré (facteur 1,25).
  - `/` du pavé numérique ou `1` : zoom 100 % (1 pixel image = 1 pixel écran).
  - `*` du pavé numérique ou `0` : retour au mode Fit.
  - `Clic gauche + glisser` (zoomé) : pan, borné aux bords de l'image.
- **Orientation :** RAF et JPEG verticaux redressés d'après l'orientation EXIF (RAF : EXIF du JPEG intégré).
  - `Alt + ←` / `Alt + →` (**JPEG uniquement**) : rotation anti-horaire / horaire **sans perte** — seule la balise
    d'orientation EXIF du fichier est réécrite (2 octets en place ; EXIF complété si absent).
- **Raccourcis modifiables** (2026-12-26, `src/keys.rs`) : *Settings* → *Raccourcis clavier* ; `Action` → liste de
  touches, enregistrés dans `shortcuts.txt`. Les raccourcis cités ici sont ceux d'origine. `Échap` ferme toujours
  d'abord menu / fenêtres, quel que soit le raccourci de sortie.
- **Exposition** (2026-12-26) : `Ctrl +` / `Ctrl -` (pas de 0,5 EV, ±20), `Ctrl 0` = 0 ; images linéaires seulement
  (EXR, HDR, RAW). Gain appliqué dans le shader **avant** LUT / écrêtage ; reste d'une image à l'autre, pas enregistré.
- **Basket (panier) :** `Ctrl + B` ajoute / retire l'image courante. Badge doré « Basket · N » en haut à droite quand
  l'image y est. **Persistant** entre les sessions (`basket.txt` dans `%APPDATA%\YannSee`).
- **Clic droit :** menu contextuel (egui) : *Add/Remove image to Basket*, *Copy Basket to Folder…* (sélecteur natif
  `rfd`, copie en arrière-plan, jamais d'écrasement : suffixe « (2) »), *Clear Basket*, *Select Color LUT (.vlut)…*,
  *Disable LUT*, *Settings (Max RAM Cache)…* (budget RAM, sélection dans l'Explorateur, association des fichiers).
- **BD (`.cbr`, `.cbz`, 2026-12-18)** : ouvrir une archive la parcourt comme un dossier (pages en tri naturel,
  préchargement identique). **Molette dans une archive uniquement** : une page plus haute que l'écran défile
  (20 % de l'écran par cran, **animé** : ressort critique amorti `App::animate`, \~0,3 s, départ et arrêt
  en douceur, crans successifs cumulés ; une étape par image affichée, VSync) ; en bas, le cran suivant passe à la page suivante (affichée en haut) ; en haut, à la
  page précédente (affichée en bas). Ailleurs, la molette change d'image comme avant. Le conteneur est reconnu au contenu (un `.cbr` zip est lu). Titre de fenêtre
  « archive · page ». Rotation Alt+flèches refusée dans une archive ; *Copy Basket* extrait la page sous le nom
  « archive - page » ; à la fermeture, l'archive est sélectionnée dans l'Explorateur.
- **Images monocanal** (EXR displacement / hauteur / masque, EXR `Y`, PNG / TIFF / TGA / JPEG en niveaux de gris) :
  affichées en **noir et blanc**.
- **Mode spectre** : `S` (ou menu clic droit *Spectrum mode*), **toutes les images** — fausses couleurs (palette Turbo,
  bleu → rouge) de la valeur (canal unique) ou de la **moyenne R, V, B** ; reste actif d'une image à l'autre.
  Plage étalée : min / max réels pour une image monocanal ou linéaire (EXR, HDR, RAW : calculés sur la version écran),
  \[0, 1] pour une image 8 bits (moyenne des valeurs encodées sRGB).
- **Mode négatif** : `I` (ou menu clic droit *Negative mode*), toutes les images, reste actif d'une image à
  l'autre ; combinable avec le mode spectre : négatif d'abord, puis spectre.
- **HUD :** `Tab` : fichier et position, taille et zoom, espace couleur, LUT, occupation du cache, Basket.
- **Messages :** erreurs (décodage, LUT, copie) et confirmations affichées quelques secondes en bas de l'écran.

---

## 3. Stack Technique (`Cargo.toml`)

- **Fenêtrage :** `winit` 0.30. **Rendu :** `wgpu` 30 (DX12 d'abord, Vulkan en secours) + `bytemuck`.
- **Décodage :** `zune-jpeg` (JPEG SIMD), `image` (PNG, WebP, TIFF, BMP, GIF, TGA), `exr` (f16), `image` (Radiance `.hdr`, en f16 linéaire), `rawler` (RAW, dont
  Fuji X-Trans), `qcms` (profils ICC → sRGB).
- **Archives de BD :** lecteur maison en Rust pur (`src/cache/archive.rs`, `rar.rs`) : ZIP (stocké / deflate via
  `miniz_oxide`) et **RAR 2.9-4.x** (LZ + Huffman, filtres standard E8, E8E9, delta, RGB, audio reconnus par le CRC de
  leur bytecode RarVM et exécutés nativement), écrit d'après la description du format (libarchive, BSD, en
  référence). Chaque page est vérifiée par CRC32 (`crc32fast`). Non pris en charge (message d'erreur) : RAR5, PPMd,
  filtre Itanium et programmes RarVM personnalisés, archives chiffrées ou en plusieurs volumes, ZIP64.
- **Interface :** `egui` + `egui-wgpu` + `egui-winit` 0.37, **initialisés au premier usage** (aucun coût au démarrage).
- **Dialogues natifs :** `rfd` (sur un thread à part : le rendu ne se fige jamais).
- **Tri naturel :** `natord`. **API Windows :** `windows-sys` (priorités de threads, instance unique, registre,
  Explorateur ; déclarations Rust officielles, sans code C, déjà tirées par winit/wgpu).
- **Build :** `build.rs` génère en Rust pur la ressource icône (`assets/icon.png` → `.res` multi-tailles, liée par
  `link.exe`) ; dépendance de build : `image` (png).
- Pas de crate `toml` : `config.toml` est lu par un petit parseur (`src/config.rs`).

---

## 4. Architecture Multi-Thread & Cache (`src/cache/`)

1. **Thread principal (UI / rendu)** : priorité **haute**. Jamais d'I/O d'image, de décodage ni d'upload GPU.
   Il gère winit, egui, les uniforms et le rendu (VSync). Seuls `config.toml` (quelques octets, avant la fenêtre) et
   `basket.txt` (lecture au démarrage) sont lus sur ce thread ; les écritures passent par des threads à part.
2. **Cache hiérarchique à deux niveaux** (décision utilisateur) :
   - **Versions écran** (moitié du budget, 1 Go par défaut) : chaque image réduite à la taille de l'écran (moyenne de
     surface en lumière linéaire, `resize.rs`). Affichées tant qu'on reste en Fit : petites, nombreuses (\~50-100),
     upload GPU de quelques ms.
   - **Pleine définition** (autre moitié, 1 Go) : image décodée complète, dans l'espace couleur cible. Utilisée au zoom
     au-delà de Fit ; la version écran reste affichée (agrandie) jusqu'à son arrivée.
   - Budget total = `max_ram_mb` de `config.toml` (défaut 2048). Il porte sur le **cache stocké** : le dépassement
     temporaire pendant un dématriçage / une réduction est accepté (pic mesuré \~3,8 Go avec 3 RAF 40 Mpx en cours).
   - Éviction par niveau : les images les plus éloignées de l'index courant d'abord ; la courante n'est jamais libérée.
3. **Préchargement** : 2 ou 3 workers en priorité **basse**.
   - Image courante absente → elle est décodée **seule** (toute la machine pour elle).
   - Puis ordre `N, N+1, N+2, N-1, N+3, N+4, N-2…` (jusqu'à ±60), limité au nombre d'images qui tiennent dans chaque
     budget (taille moyenne observée) : rien n'est décodé pour être libéré aussitôt.
   - **Lectures de fichiers sérialisées** (verrou `io`) ; la tâche est choisie *une fois le verrou obtenu*, donc
     toujours la plus prioritaire du moment (un zoom passe devant les préchargements). Décodages en parallèle.
   - Pas de relecture d'un fichier juste pour remplir le niveau pleine définition (le réseau sert à la navigation) :
     la pleine déf est gardée au passage pour les rangs proches, sinon relue à la demande au zoom.
   - Annulation : la priorité est recalculée à chaque prise de tâche (les demandes obsolètes ne démarrent pas) ;
     un résultat devenu inutile est jeté à l'arrivée ; un décodage en cours d'un fichier tourné est marqué périmé.
   - **Le cache démarre avant le GPU** : la première image se lit et se décode pendant l'initialisation de wgpu.
4. **GPU** : textures prêtes en mémoire vidéo pour les versions écran des 8 rangs les plus proches (navigation
   instantanée : 0-4 ms mesurés) ; pleine déf sur le GPU seulement pour l'image courante zoomée. Uploads faits **par les
   workers** (wgpu `Device`/`Queue` sont `Send + Sync`), **par bandes de 8 Mo** soumises une à une.
5. **RAW** : toujours **dématricés** (décision utilisateur : pas de JPEG embarqué comme version écran, pour garder le même
   rendu en Fit et au zoom). Sortie linéaire Rec.709 (étapes rawler sans gamma sRGB) en `Rgba16Float`.
   `full_image()` (JPEG pleine résolution embarqué) est utilisé seulement si le format en fournit un.
6. Images plus grandes que la texture max du GPU (16384) : réduites d'un facteur entier au décodage.

---

## 5. Pipeline Colorimétrique GPU (`src/renderer/`)

Tout dans le fragment shader (`shader.wgsl`) : changement de LUT instantané.

- **Textures source :** SDR (JPEG, PNG, TGA…) converties en sRGB par `qcms` → `Rgba8UnormSrgb` ; EXR, Radiance `.hdr` et RAW
  dématricés → `Rgba16Float` linéaire. La texture peut être la version écran : elle est étirée sur la taille logique de l'image.
- **Surface :** format `*Srgb` (encodage gamma matériel) ; sortie encodée par le shader sinon.
- **Échantillonnage :** en réduction, moyenne de jusqu'à 4×4 échantillons bilinéaires par pixel écran (pas de mipmaps) ;
  au plus proche en agrandissement (pixels nets à 100 % et au-delà). Décalage arrondi au pixel.
- **EXR sans R, G, B** (un seul canal, `Y`, ou deux canaux) : repli qui lit tous les canaux — canal unique ou
  luminance → gris ; deux canaux couleur → le manquant à 0. La plage (min, max) des images monocanal est calculée au
  décodage (`DecodedImage::mono`) ; pour les images 8/16 bits en gris elle vaut \[0, 1].
- **Mode négatif** (sans spectre) : inversion de l'image encodée écran (négatif classique d'un fichier 8 bits ;
  images linéaires inversées après LUT / écrêtage). Avec le spectre : la valeur est inversée dans sa plage
  (`t = 1 - t`) avant la palette. `Params` fait 80 octets (3 mots de bourrage).
- **Mode spectre** : prioritaire sur la LUT ; `turbo()` dans le shader, sortie display-referred ; plage
  (`decoder::spectrum_range`) calculée une fois par image au décodage et gardée dans le cache (`Tier::range`).
- **LUT `.vlut`** (`VLUT_SPEC.md`) : appliquée **seulement aux images linéaires** (EXR, HDR, RAW) — shaper 1D puis LUT 3D
  trilinéaire ; sortie display-referred re-linéarisée pour la surface sRGB. Sans LUT : écrêtage `[0, 1]`.
  Chargement : `--lut fichier.vlut`, `default.vlut` (dans `%APPDATA%\YannSee` ou à côté de l'exe), ou menu clic droit.

---

## 6. Structure du Projet

```text
src/
├── main.rs              # Point d'entrée, CLI, boucle winit, entrées, actions de l'interface
├── app.rs               # État : fichiers, index, zoom/pan, Basket (persistance, copie)
├── config.rs            # config.toml (budget RAM, sélection dans l'Explorateur)
├── platform.rs          # Win32 : priorités de threads, instance unique, association des fichiers, Explorateur
├── ui.rs                # Surimpression egui : HUD, badge, menu clic droit, réglages, messages
├── keys.rs              # Raccourcis clavier modifiables (shortcuts.txt)
├── reimagine.rs         # Redessin IA photo / CG : dossier ComfyUI, processus Python, installation (§11)
├── history.rs           # BD : dernière page lue par album (noms hachés), history.txt
├── upscale.rs           # Agrandissement IA : chargement de la DLL à la demande, thread, envoi GPU
├── cache/
│   ├── mod.rs           # Cache à deux niveaux, workers, priorités, scan du dossier, journal de diagnostic
│   ├── decoder.rs       # Décodage multi-format (zune-jpeg, image, exr, rawler, qcms)
│   ├── orient.rs        # Orientation EXIF (RAF, JPEG) + rotation JPEG sans perte
│   ├── resize.rs        # Réduction à la taille de l'écran (moyenne de surface, linéaire)
│   ├── archive.rs       # BD .cbr/.cbz : chemins virtuels « archive\page », index ZIP / RAR 4, pages solides
│   └── rar.rs           # Décompression RAR 2.9-4.x (LZ + Huffman, filtres standard)
├── color/
│   ├── mod.rs           # Profils ICC (qcms)
│   └── vlut.rs          # Parser binaire .vlut
└── renderer/
    ├── mod.rs           # wgpu : surface, textures, uploads par bandes, LUT, rendu + egui
    └── shader.wgsl      # Pan/zoom, réduction 4×4, LUT 1D + 3D
ai/yannsee_ai.py         # Processus Python du redessin IA (intégré à l'exe par include_str!)
ai/setup.ps1             # Installation autonome (ComfyUI, PyTorch, modèles), intégrée à l'exe ; garder le BOM UTF-8
build.rs                 # Icône de l'exe (ressource Windows générée en Rust pur)
assets/icon.png          # Icône (fenêtre, barre des tâches, exe, fichiers associés)
tools/bake_vlut.py       # Génération des .vlut depuis une config OCIO (Python, hors build)
tools/probe_window.ps1   # Test : taille de la fenêtre d'une copie de l'exe (mode fenêtré)
tools/fix_user_files.ps1 # À lancer dans le terminal de l'utilisateur : modèles / panier dans APPDATA, association
tools/build_installer.ps1 # Compile tout et produit YannSee-setup-<version>.exe
installer/               # Crate yannsee-setup : installateur / désinstallateur (Rust pur)
tools/convert_esrgan.py  # .pth Real-ESRGAN → .ysm (+ référence PyTorch)
tools/gen_conv_wgsl.py   # Génère upscale/src/conv.wgsl (convolution déroulée)
upscale/                 # Crate yannsee-upscale → yannsee_upscale.dll (Real-ESRGAN en wgpu, Rust pur)
models/                  # Poids IA (.pth officiels, .ysm convertis) — ignoré par git
docs/PORTAGE_MAC.md      # Brief de portage macOS Apple Silicon
```

**Données de l'utilisateur** (à ne jamais supprimer sans vérifier) : `config.toml`, `shortcuts.txt`, `ai.txt`, `basket.txt`, `history.txt`,
`default.vlut`
(facultatif), dans **`%APPDATA%\YannSee`** depuis la v0.2.1 (`platform::user_data_dir`, `FOLDERID_RoamingAppData`).
Lecture : copie de `%APPDATA%\YannSee`, sinon ancienne copie à côté de l'exe (≤ v0.2.0, jamais effacée) ; écriture
toujours dans `%APPDATA%\YannSee` (atomique). Variable `YANNSEE_DATA_DIR` : autre dossier, pour les tests (avec une
copie de l'exe, ne jamais écrire dans le vrai dossier de l'utilisateur).

---

## 7. Build, Tests, Diagnostic

- `cargo build --release` → `target\release\yannsee.exe` (\~1 min à froid). Les dépendances sont optimisées même en debug.
- Taille de la fenêtre (fenêtré / plein écran) : `tools/probe_window.ps1 -Exe <copie de l'exe> -Image <image>` —
  lance la copie, lit la taille de la fenêtre puis n'arrête que cette copie (jamais l'instance de l'utilisateur).
- `cargo test` : tests unitaires (parser .vlut, zoom/pan, Basket, cache et priorités, réduction, orientation et
  rotation sans perte, TGA, Radiance HDR, EXR monocanal, config, validation du shader par naga).
- `cargo clippy --all-targets` doit rester sans avertissement ; `cargo fmt` (lignes de 120, `rustfmt.toml`).
- Tests de diagnostic (`--ignored`) : `YANNSEE_PROBE=<dossier> cargo test --release probe -- --ignored --nocapture`
  (temps de décodage), `orient_probe` (orientation des fichiers d'un dossier), `rotate_real_jpeg`
  (`YANNSEE_ROTATE_FILE=<copie d'un JPEG>`), `archive_probe` (`YANNSEE_ARCHIVES=<dossier>` : décode toutes les pages
  de chaque `.cbr` / `.cbz`, CRC vérifié, lecture seule ; 2026-12-18 : les 5 tomes Antares du NAS, 280 pages, dont un
  RAR solide et des pages filtrées, tous corrects).
- **Journal** : `YANNSEE_TRACE=<fichier>` → horodatage du démarrage, de l'init GPU, des touches et crans de molette,
  de l'agrandissement IA, de chaque lecture / décodage /
  réduction / upload, des navigations, des rendus lents et des mouvements souris reçus en retard pendant un pan.
- `yannsee.exe --register` / `--unregister` : association des 37 extensions (dont `.cbr`, `.cbz`) (HKCU, sans droits admin) ; l'utilisateur
  confirme ensuite une fois via « Ouvrir avec » (Windows interdit l'auto-désignation).

## 8. Règles de travail

- Exe associé aux images **dans le registre réel** (vérifié le 2026-12-18 depuis le terminal de l'utilisateur) :
  `target\release\yannsee.exe`, réenregistré pour de vrai (37 extensions, dont `.cbr`/`.cbz`) depuis son terminal le
  2026-12-18 : choix de l'utilisateur, pour avoir l'agrandissement IA. Le compiler échoue si YannSee est ouvert. Ne pas fermer son instance ; ne pas toucher à `basket.txt` / `config.toml` de
  `%APPDATA%\YannSee` (copiés le 2026-12-18 depuis `target\release`, où les originaux restent). `target\release` ne sert
  plus qu'au développement : compiler ne gêne plus l'utilisateur. Tester avec une **copie de l'exe**,
  `YANNSEE_DATA_DIR` vers un dossier de test, et des **copies** d'images.
- Pas d'envoi de touches / clics simulés quand l'utilisateur travaille sur le PC.
- **Bac à sable** (constaté le 2026-12-18) : les commandes de Claude ne modifient vraiment que `C:\proj`, le scratchpad
  et le réseau. Écrire dans `%APPDATA%\YannSee` ou le registre (`--register`) **depuis le terminal de l'utilisateur**
  (`tools/fix_user_files.ps1` : copie modèles / panier, vérifie l'association) et y vérifier le résultat.
- Après un changement notable : mettre à jour ce fichier, `README.md`, et `C:\proj\INDEX.md`.
- **Licence** : Apache-2.0 (`LICENSE`) ; `NOTICE` liste ce qui a d'autres termes (rawler LGPL-2.1, polices egui,
  données Unicode, modèles Real-ESRGAN BSD-3 avec le texte de la licence). À mettre à jour si une dépendance non permissive est ajoutée.
- **Installateur** (`installer/`, crate `yannsee-setup`, 2026-12-18) : `tools/build_installer.ps1` compile la
  visionneuse, la DLL, puis `target\release\YannSee-setup-<version>.exe` (~31 Mo : exe + DLL + `models\*.ysm` +
  `LICENSE` + `NOTICE`, compressés par `installer/build.rs`, CRC vérifié à l'installation). Installation par
  utilisateur sans droits admin dans `%LOCALAPPDATA%\Programs\YannSee`, `yannsee.exe --register`, clé HKCU
  `…\Uninstall\YannSee` (Paramètres → Applications) ; `uninstall.exe --uninstall` se copie dans %TEMP% pour pouvoir
  s'effacer, ne supprime que ses fichiers et garde `%APPDATA%\YannSee`. Options de test : `--silent`, `--dir <dossier>`,
  **`--no-registry`** (obligatoire pour tester ailleurs que chez l'utilisateur : pas d'association, pas de clé).
  Testé le 2026-12-18, puis le 2026-12-26 pour la 0.5.0 (dossier de test, `--no-registry`) : 7 fichiers identiques, IA trouvée dans `models\`,
  désinstallation complète ; la partie registre n'est vérifiable que par une vraie installation.
  À la demande de l'utilisateur, `latest release\YannSee-setup-0.7.0.exe` (2026-12-27, non publié sur GitHub) à côté
  du `yannsee.exe` v0.3.0.
- **Publier une version** (≤ v0.3.0) : zip de `yannsee.exe` + `LICENSE` + `NOTICE` (`YannSee-vX.Y.Z-windows-x64.zip`, \~8 Mo) joint à une release GitHub
  (tag `vX.Y.Z`, version de `Cargo.toml` à jour ; v0.1.0 le 2026-11-27, v0.2.0 le 2026-12-09 : mode fenêtré ; v0.3.0 le 2026-12-18 : BD `.cbr` / `.cbz` et réglages dans `%APPDATA%` ; pas de v0.2.1 publiée). L'exe n'est jamais committé dans le dépôt.
- **Juste après chaque release** (demande de l'utilisateur, 2026-12-18) : copier `yannsee.exe` + `LICENSE` + `NOTICE`
  de la release (le contenu du zip publié) à deux endroits, ignorés par git :
  - **`C:\proj\YannSee\releases\vX.Y.Z\`** : une copie par version, jamais modifiée ni effacée ;
  - **`C:\proj\YannSee\latest release\`** : toujours ce dossier, toujours ce nom ; anciens fichiers remplacés.
    Vérifier avant que l'exe de ce dossier n'est pas ouvert (sinon « Access is denied »).
- Dépôt **public** : ne jamais committer de données personnelles (chemins du NAS, `basket.txt`, `config.toml`,
  images de l'utilisateur). Commits signés `yannopen <yannopen@users.noreply.github.com>` (config locale du dépôt).

## 9. Limites connues / pistes

- Démarrage : la fenêtre apparaît après \~0,5 s (initialisation DX12 de la RTX 3080 portable), loin de l'objectif
  initial de 50 ms ; piste : peindre la fenêtre en noir par GDI avant l'init GPU.
- Première image RAF sur le réseau : \~1,9 s (lecture 0,9 s à 100 Mo/s + dématriçage 0,8 s).
- Saccades possibles (20-60 ms) dans la demi-seconde après un passage à 100 % sur un RAF (upload de 318 Mo).
- RAW affichés en linéaire sans courbe de tonalité (plus ternes qu'un JPEG d'appareil) : une `.vlut` corrige.
- Sortie SDR seulement (pas de sortie HDR / scRGB de l'écran).
- Le parcours du dossier ne suit pas les fichiers ajoutés/supprimés pendant la visualisation.
- BD : lister un RAR sur le NAS prend 0,2-0,4 s (un en-tête par page, pas de répertoire central) ; RAR **solide** :
  une page se décode après toutes les précédentes (lecture dans l'ordre fluide, `Fin` ≈ 1 s pour 150 Mo) ; les pages
  décodées au passage (≤ 256 Mo) sont gardées hors du budget du cache. RAR5 non pris en charge.

## 10. Module facultatif d'agrandissement IA (`upscale/`, 2026-12-18)

- **But** : dans une BD, au-delà de 100 %, remplacer l'agrandissement au plus proche par **Real-ESRGAN Anime 6B**
  (RRDBNet x4, 6 blocs, 4,47 M paramètres) ou **realesr-general-x4v3**, au choix.
- **Dernière page lue** (`src/history.rs`, 2026-12-18, menu *Remember last page (comics)*, `remember_page`, activé par
  défaut) : à la fermeture ou à l'ouverture d'un autre fichier, la page courante de la BD est notée dans
  `%APPDATA%\YannSee\history.txt` : `<hash> <page>` par album, les plus récents d'abord (2000 max). Le nom de l'album
  est **haché** (FNV-1a 64 du nom de fichier en minuscules, sans le chemin), la page est en clair. À la réouverture :
  fenêtre « Reprendre page N » / « Depuis le début » (Échap = début) ; tant qu'elle est ouverte, la page mémorisée
  n'est pas écrasée. Journal : ligne « BD : N pages, dernière lue … ».
- **Dans YannSee** (`src/upscale.rs`) : menu clic droit *AI upscale (> 100 %)*, **visible seulement sur une page de BD** (choix de l'utilisateur : pas d'IA sur les images classiques) : *Off* / *General x4v3* /
  *Anime 6B* (`config.toml` : `upscale = "off" | "general" | "anime"`), choix grisés si la DLL ou le modèle manque.
  Ne s'applique qu'à une page de BD affichée au-delà de 100 %. Un thread à part (créé au premier usage) charge la DLL
  (`LoadLibraryW`, vérifie `ys_upscale_abi_version`), crée le moteur du modèle choisi, relit et décode la page
  lui-même, l'agrandit x4 et l'envoie au GPU comme une texture normale (`LoaderEvent::Upscaled`) ; main.rs affiche
  la page du cache puis la remplace (`choose_texture`), et prépare ensuite la page suivante. 3 pages x4 gardées, la plus éloignée de la page courante est retirée, jamais celle à l'écran (`page_to_drop`)
  (\~100 Mo de VRAM chacune). Refus (message) : image HDR, sortie > 80 Mpx ou > texture max. Ligne « IA » du HUD.
  Fichiers : `yannsee_upscale.dll` à côté de l'exe ; modèles `general_x4v3.ysm`, `anime6b.ysm` dans `models\` à côté
  de l'exe ou dans `%APPDATA%\YannSee\models` (copiés là sur ce PC le 2026-12-18). Mesuré dans l'appli (Antares T01) :
  DLL 1-46 ms, moteur General 0,2-0,7 s, page 1,2 s, page 1 affichée en IA \~2 s après le lancement.
  Pour une release : joindre la DLL et les modèles, et mentionner Real-ESRGAN (BSD-3) dans `NOTICE`.
- **Architecture** : crate `yannsee-upscale` du workspace → `yannsee_upscale.dll` (Rust pur, wgpu compute), chargée par
  `LoadLibrary` seulement à l'activation : rien au démarrage, exe inchangé. Interface C : `ys_upscale_abi_version`,
  `ys_upscale_create(chemin .ysm)`, `ys_upscale_run(RGBA8 → RGBA8 x4)`, `ys_upscale_destroy`. La DLL ouvre son propre
  device GPU (\~0,5 s, une fois) : les objets Rust ne traversent pas une frontière de DLL.
- **Calcul** : un seul shader de convolution 3x3 (`upscale/src/conv.wgsl`, **généré** par `tools/gen_conv_wgsl.py` :
  accumulateurs déroulés, sinon 3-5x plus lent), \~100 passes par tuile ; toutes les cartes dans un seul buffer
  (`Regions`), concaténations gratuites, résidus fusionnés. Tuiles 256 + 10 px de contexte (comme Real-ESRGAN).
  **Vulkan** d'abord : FXC (DX12) met \~45 s à compiler le shader (`YANNSEE_UPSCALE_BACKEND=dx12|vulkan`).
- **Poids** : `models/` (ignoré par git) : `RealESRGAN_x4plus_anime_6B.pth` (officiel, BSD-3, 17,9 Mo) converti en
  `anime6b.ysm` par `tools/convert_esrgan.py` (aussi référence PyTorch pour les contrôles).
- **Mesures** (RTX 3080 portable, page Antares 1080×1514 → 4320×6056) : **5,3 s** (PyTorch/cuDNN : 2,9 s fp32,
  2,0 s fp16). Contrôle exact sur 64×64 : écart max 7e-6 avec PyTorch. Bench :
  `cargo run --release -p yannsee-upscale --example bench -- check|page …`.
- **Rendu** (Anime 6B) : traits nets, mais aplats « style animé » : la texture aquarelle / trame disparaît. Mélanges
  essayés (prototype Python, 2026-12-18) : trait ESRGAN seul sur couleur bicubique → identique au bicubique (le halo
  flou reste) ; bande autour du trait ou luminance ESRGAN + chroma bicubique → retombe sur l'aplat ESRGAN.
- **Second modèle : `realesr-general-x4v3`** (SRVGGNetCompact : 34 conv 64 + PReLU, pixel shuffle x4 + entrée agrandie,
  1,2 M paramètres, BSD-3, 4,9 Mo → `models/general_x4v3.ysm`). La DLL reconnaît la famille aux noms des poids
  (`Arch::Rrdb` / `Arch::Srvgg`, `FLAG_PRELU`). **1,27 s par page** (PyTorch 0,61 s fp32), écart max 2,5e-6 avec PyTorch.
  Rendu : traits nets, couleurs moins aplaties qu'Anime 6B, meilleur compromis pour les BD aquarellées.
- **Pistes** : f16 (`SHADER_F16`, ~2x), variante `realesr-general-wdn-x4v3` (moins débruitée, garde le grain).

## 11. Redessin IA photo / CG (`src/reimagine.rs`, `ai/`, 2026-12-26 ; Qwen le 2026-12-27)

- **But** : clic droit → *AI redraw* → *Photo* / *CG* sur toute image : Qwen-Image-Edit 2511 s'il est complet,
  sinon SDXL img2img + ControlNet Union (lineart).
  Aussi `yannsee <image> --redraw photo|cg` (pratique pour tester). Rien au démarrage de YannSee.
- **Processus** : YannSee lance `python yannsee_ai.py --comfy <dossier> --serve` ; ComfyUI est utilisé **comme
  bibliothèque** (pas de serveur ni de port) et son dossier n'est jamais modifié. Lignes séparées par des tabulations
  sur stdin / stdout (protocole en tête du script). Il s'arrête avec YannSee (fin de stdin) ou après 5 min d'inactivité
  (rend la mémoire vidéo). Fichiers temporaires : `%TEMP%\YannSee-ai-<pid>\` (`worker.log` en cas d'erreur).
- **Qwen-Image-Edit** (`load_qwen`, `prepare_qwen`, `redraw_qwen`) : modèle de retouche sur consigne, 4 étapes (LoRA
  Lightning), bien meilleur que SDXL (âge, vêtements, décor gardés). Reconnu au nom (`is_qwen`, même règle en Rust et en
  Python) ; `.gguf` lu avec ComfyUI-GGUF (`custom_nodes` ou `models\yannsee`, avec le paquet `gguf`). Points vérifiés :
  référence encodée **à la taille exacte du résultat** (sinon le cadrage dérive et les bulles recollées se dédoublent) ;
  écrire « speech balloon » dans la consigne en fait inventer ; parler de couleur de peau brunit tout le monde (phrase retirée en 0.7.0) ;
  encodeur de texte, VAE puis modèle passent **chacun pour toutes les cases** et `make_room` libère 5 Go avant le VAE
  (sinon « out of memory » CUDA qui bloque le processus sur 8 Go ; dans ce cas il s'arrête et YannSee en relance un).
  RTX 3080 8 Go : ~34 s par case, page de 8 cases 5 min 11 s.
- **Consignes** (menu *Prompt…*, `UiState::note_for` / `notes`, `read_note` en Python, 2026-12-27) : texte gardé par image
  jusqu'à la fermeture, envoyé à chaque redessin de cette image. « case 5 : … » / « cases 2, 5 : … » = ces cases
  seulement (ordre de `find_panels`) ; s'il n'y a que des lignes de ce type et un résultat fini du même style, il sert
  de base et seules ces cases sont refaites. Ligne sans numéro : toutes les cases. Ajouté à la fin de la consigne Qwen
  (`QWEN_NOTE`), au début du prompt SDXL. Décrire ce qu'il faut voir : « pas un tigre » garde un visage de tigre.
- **Méthode SDXL** : cases trouvées en suivant le blanc de la page depuis les bords (`find_panels`), une case à la fois à
  ~1 Mpx ; image de départ sans l'encre (`remove_ink`), denoise 0,85, guidage 0,8 jusqu'à 80 % des étapes ; couleurs
  larges de l'original rendues (`keep_colours`) ; bulles d'origine recollées (`find_balloons`). Page entière d'un coup :
  le résultat reste une BD. Guidage plus faible : contenu inventé. SDXL de base : nettement moins bon qu'une variante photo.
- **Dossier** (`ai.txt`) : un ComfyUI existant (`.venv`, `venv` ou `python_embeded`) est utilisé tel quel ; sinon
  `setup.ps1` installe tout dans le dossier choisi (uv, Python 3.12, ComfyUI et PyTorch cu130 de versions fixées, modèles
  vérifiés par SHA-256, reprise après coupure), après un clic sur le bouton qui annonce la taille. Modèle automatique :
  Qwen le plus petit, sinon variante photo de SDXL ; les checkpoints SDXL sont reconnus à l'en-tête du fichier.
  `setup.ps1` n'installe que SDXL. Bruit coloré partout = fichier de modèle abîmé (vu le 2026-12-27 : bonne taille,
  mauvais SHA-256).
- **Sur ce PC** : ne rien télécharger, utiliser `C:\comfyui` (demande de l'utilisateur).
- **Limites** : visages et vêtements varient d'une case à l'autre ; onomatopées dessinées parfois déformées.

## 12. Backlog (demandes à faire)

(vide)

Fait :
- 2026-12-18 : `Entrée` plein écran ↔ fenêtré ; *Keep zoom level* ; dernière page lue des BD.
