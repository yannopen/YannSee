# Brief — Portage de YannSee sur macOS (Apple Silicon)

> Rédigé le 2026-11-25, à partir du code Windows à cet état (voir `CLAUDE.md`). Rien n'a encore été tenté sur Mac :
> les points marqués **[à vérifier]** sont des hypothèses à confirmer en premier.

## 1. Objectif
Même visionneuse, mêmes raccourcis (adaptés au Mac), même cache, même rendu couleur, sur Mac M1-M4
(`aarch64-apple-darwin`), en gardant la règle « Rust pur, aucune compilation C/C++ ». Une app `.app` qui s'ouvre par
double-clic dans le Finder et que l'on peut définir comme application par défaut des images.

## 2. Ce qui fonctionne tel quel (≈ 80 % du code)
* **Fenêtre et entrées** : `winit` 0.30 (backend macOS natif).
* **Rendu** : `wgpu` 30 → backend **Metal** (natif, rapide à initialiser). Shader WGSL inchangé (naga → MSL).
* **Interface** : `egui` / `egui-wgpu` / `egui-winit`.
* **Décodeurs** : `zune-jpeg`, `image`, `exr`, `rawler`, `qcms`, `natord` — Rust pur, multiplateformes.
* **Logique** : `app.rs`, `cache/*` (cache à deux niveaux, workers, priorités, réduction, orientation, rotation JPEG
  sans perte), `color/*`, `config.rs` (sauf l'emplacement du fichier), `ui.rs`, `renderer/*` (sauf choix du backend).
* `build.rs` ne fait déjà rien hors `windows-msvc` ; `#![windows_subsystem]` est ignoré ailleurs.

## 3. Ce qui est propre à Windows et doit être porté
Tout est regroupé dans **`src/platform.rs`** (+ quelques lignes de `main.rs` et `renderer/mod.rs`). Plan : découper en
`src/platform/mod.rs` (API commune) + `windows.rs` + `macos.rs`, et passer `windows-sys` en dépendance ciblée :

```toml
[target.'cfg(windows)'.dependencies]
windows-sys = { version = "0.61", features = [ ... ] }

[target.'cfg(target_os = "macos")'.dependencies]
objc2 = "…"            # Rust pur (FFI Objective-C), pas de compilation C
objc2-foundation = "…"
objc2-app-kit = "…"
```

| Fonction Windows | Équivalent macOS |
|---|---|
| Priorité des threads (`SetThreadPriority`) | Classes QoS : `pthread_set_qos_class_self_np` — thread UI en `USER_INTERACTIVE`, workers en `UTILITY` (FFI `libc`, Rust pur) |
| Instance unique (mutex + tube nommé) | **Inutile** : LaunchServices garantit une seule instance par bundle et envoie les nouveaux fichiers à l'app ouverte (voir piège n° 1) |
| Fichier ouvert = argument CLI | **Le Finder ne passe pas le chemin en argument** : il envoie un événement « ouvrir des documents » (piège n° 1) |
| `--register` (registre HKCU) | `Info.plist` du bundle : `CFBundleDocumentTypes` + UTI (§ 5) ; LaunchServices enregistre l'app à son premier lancement |
| Sélection dans l'Explorateur à la fermeture | `NSWorkspace.activateFileViewerSelectingURLs` (révèle et sélectionne dans le Finder) **[à vérifier : réutilise-t-il la fenêtre Finder existante ?]** |
| Icône `.res` via `build.rs` | Fichier `.icns` dans `YannSee.app/Contents/Resources` (généré depuis `assets/icon.png`, § 6) |
| Backend `wgpu::Backends::DX12` (puis Vulkan) | `wgpu::Backends::METAL` |
| `config.toml` / `basket.txt` à côté de l'exe | `~/Library/Application Support/YannSee/` (l'intérieur d'un `.app` signé n'est pas inscriptible) |

## 4. Pièges macOS identifiés
1. **Ouverture de fichiers par le Finder.** Au double-clic, macOS lance l'app *sans argument* puis lui envoie
   `application:openURLs:` (aussi quand l'app tourne déjà). **winit 0.30 ne transmet pas cet événement [à vérifier ;
   regarder winit 0.31+]**. Solution probable : au démarrage, ajouter la méthode `application:openURLs:` au délégué
   `NSApplication` créé par winit (avec `objc2`, `class_addMethod`), et renvoyer les chemins dans la boucle via
   l'`EventLoopProxy` existant (`LoaderEvent::OpenFile` existe déjà et fait exactement ce qu'il faut).
2. **Dialogues `rfd` hors du thread principal.** Sur macOS, `NSOpenPanel` doit s'exécuter sur le thread principal ;
   le code actuel appelle `rfd::FileDialog` depuis un thread à part → à remplacer par `rfd::AsyncFileDialog`
   (ou lancer le dialogue sur le thread principal) **[à vérifier : comportement exact de rfd 0.18]**.
3. **Plein écran.** `Fullscreen::Borderless` crée un nouvel Espace avec animation (~0,7 s). Pour l'ouverture
   instantanée : `WindowExtMacOS::set_simple_fullscreen(true)` (fenêtre sans bordure couvrant l'écran, sans Espace).
   Masquer la barre de menus et le Dock en plein écran (options de présentation).
4. **Mémoire unifiée.** Sur Apple Silicon, les textures GPU sont aussi en RAM : la version écran existe deux fois
   (copie CPU + texture des 8 rangs proches) et la pleine déf zoomée aussi. Soit compter les textures dans le budget,
   soit libérer la copie CPU d'une version écran une fois envoyée au GPU. (Bonus : les uploads sont quasi gratuits.)
5. **Écrans Retina.** `scale_factor` = 2 : les versions écran sont calculées en pixels physiques (ex. 3024×1964 sur un
   MacBook Pro 14") → ~24 Mo chacune en 8 bits, donc ~40 images dans 1 Go au lieu de ~100. Le zoom 100 % reste
   « 1 pixel image = 1 pixel physique » (déjà le cas).
6. **Clavier et souris.** `Alt` = `Option` (Option+←/→ pour la rotation) ; convention Mac `Cmd+B` plutôt que `Ctrl+B`
   (garder les deux) ; pas de pavé numérique sur la plupart des claviers Mac → `1` et `0` suffisent ; pas de clic du
   milieu sur Magic Mouse / trackpad (`Cmd+W` ou `Échap`) ; **défilement trackpad** : `PixelDelta` très fourni,
   régler `PIXELS_PER_NOTCH` pour ne pas sauter 10 images d'un geste ; ajouter le **pincement** pour zoomer
   (`WindowEvent::PinchGesture`) et le glisser à deux doigts pour le pan.
7. **Couleur.** Les écrans Mac sont en **Display P3**. Le rendu actuel (tout converti en sRGB) reste juste, mais
   n'exploite pas le gamut P3 : piste = sortie P3 (espace couleur du `CAMetalLayer`) et conversion `qcms` vers P3.
   Les écrans XDR permettent l'**EDR** (HDR) : surface `Rgba16Float` en « extended linear » pour afficher les EXR / RAW
   au-delà de 1.0 — amélioration propre au Mac, à garder pour plus tard.
8. **Signature.** Un `.app` copié depuis Internet est bloqué par Gatekeeper : signature ad hoc (`codesign -s -`) pour un
   usage perso ; signature Developer ID + notarisation si diffusion (compte Apple Developer payant).
9. **Réseau.** Un partage réseau Windows (`\\serveur\partage`) devient `/Volumes/partage` (SMB) : même débit (~100 Mo/s), le
   préchargement sérialisé reste pertinent.

## 5. Association des types de fichiers (`Info.plist`)
`CFBundleDocumentTypes` avec `CFBundleTypeRole = Viewer`, `LSHandlerRank = Alternate` (ou `Default`) et les UTI :
`public.jpeg`, `public.png`, `public.tiff`, `com.compuserve.gif`, `com.microsoft.bmp`, `org.webmproject.webp`,
`com.truevision.tga-image`, `com.ilm.openexr-image`, `public.camera-raw-image` (couvre RAF, NEF, CR2/CR3, ARW, DNG…)
**[à vérifier : UTI exacts déclarés par macOS pour TGA, EXR et chaque RAW]**. L'utilisateur choisit ensuite YannSee par
défaut via *Lire les informations → Ouvrir avec → Tout modifier*.

## 6. Build et paquet
* Construire **sur un Mac** : `rustup target add aarch64-apple-darwin` ; les *Command Line Tools* d'Xcode
  (`xcode-select --install`) fournissent l'éditeur de liens et le SDK — aucune dépendance n'est compilée en C.
  La compilation croisée depuis Windows n'est pas réaliste (SDK Apple requis pour l'édition de liens).
* Premier contrôle possible dès Windows : `rustup target add aarch64-apple-darwin` puis
  `cargo check --target aarch64-apple-darwin` (vérifie la compilation sans édition de liens) pour lister les erreurs.
* Bundle : `YannSee.app/Contents/{MacOS/yannsee, Info.plist, Resources/YannSee.icns}` — à la main (script) ou avec
  `cargo-bundle` (outil Rust). `.icns` : `iconutil -c icns` depuis un dossier `.iconset` généré à partir de
  `assets/icon.png` (16 à 1024 px).
* Binaire universel (Intel + Apple Silicon) inutile pour un usage perso : `aarch64` seul.

## 7. Plan proposé
1. **Compilation** (½ j) : dépendances ciblées, `platform/` découpé avec des implémentations macOS vides, backend
   Metal ; `cargo check` puis `cargo build` sur Mac ; ouverture d'une image passée en argument depuis le Terminal.
2. **Fenêtre et entrées** (½ j) : plein écran simple, raccourcis Mac (Cmd, Option), trackpad (défilement, pincement).
3. **Ouverture depuis le Finder** (1 j, le plus incertain) : `application:openURLs:` → `LoaderEvent::OpenFile` ;
   bundle `.app` + `Info.plist` + icône ; test double-clic sur JPEG et RAF.
4. **Plateforme** (½ j) : QoS des threads, `~/Library/Application Support`, `rfd` asynchrone, révélation dans le Finder.
5. **Mémoire unifiée** (½ j) : budget incluant les textures, ou libération des copies CPU envoyées au GPU.
6. **Mesures** (½ j) : `YANNSEE_TRACE` et tests `probe` sur les RAF X100VI (débit `zune-jpeg` sur ARM, dématriçage
   `rawler` sur cœurs M, démarrage Metal) ; comparer aux chiffres Windows de `CLAUDE.md`.
7. **Plus tard** : sortie Display P3 et EDR (HDR), signature / notarisation.

Estimation : **3 à 4 jours** pour une version utilisable au quotidien, hors P3/EDR et notarisation.

## 8. Points de vigilance pour ne rien casser côté Windows
* Chaque appel spécifique derrière `#[cfg(windows)]` / `#[cfg(target_os = "macos")]`, API commune dans
  `platform/mod.rs` ; la CI minimale = `cargo test` + `cargo clippy` sur les deux cibles.
* Garder la vérification « aucun crate `cc` / `cmake` » pour les deux cibles
  (`cargo tree --target aarch64-apple-darwin -e build,normal`).
* Les tests unitaires (cache, orientation, rotation, Basket, config, shader) sont indépendants de la plateforme et
  doivent passer tels quels sur Mac.
