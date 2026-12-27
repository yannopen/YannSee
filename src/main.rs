//! YannSee — instant image viewer (pure Rust, wgpu).
//!
//! Usage: `yannsee <image> [--lut <file.vlut>] [--redraw photo|cg]`
//! A `default.vlut` next to the executable is loaded automatically.
//! `yannsee --register` / `--unregister`: (un)associates image file types with YannSee.
//! Single instance: launching YannSee again hands the file to the open window.

// No console when launched from Explorer (release build).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod cache;
mod color;
mod config;
mod history;
mod keys;
mod platform;
mod reimagine;
mod renderer;
mod ui;
mod upscale;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Fullscreen, Icon, Window, WindowId};

use app::App;
use cache::{ImageCache, LoaderEvent, Status};
use config::{Config, UpscaleModel};
use keys::{Action, Chord, Keymap};
use reimagine::{Ai, Redrawn, Style};
use renderer::{GpuImage, Renderer};
use ui::{AiBusy, CopyState, Overlay, ResumePrompt, UiAction, UiState};

/// Double-click delay and tolerance (Windows defaults).
const DOUBLE_CLICK_TIME: Duration = Duration::from_millis(500);
const DOUBLE_CLICK_DIST: f64 = 4.0;
/// Exposure change per key press, and limit (stops).
const EXPOSURE_STEP: f32 = 0.5;
const MAX_EXPOSURE: f32 = 20.0;
/// Pixel scrolling (touchpads) equivalent to one wheel notch.
const PIXELS_PER_NOTCH: f64 = 60.0;
/// Comic archives: vertical scroll per wheel notch, as a fraction of the screen height.
const WHEEL_SCROLL: f32 = 0.2;
/// Windowed mode: size of the window before the first image is known.
const DEFAULT_WINDOW: (u32, u32) = (1280, 800);
/// Windowed mode: smallest client area when sized to a tiny image (the image sits centred in it).
const MIN_WINDOW: (u32, u32) = (320, 240);
/// Windowed mode at launch: the window waits this long for the first image (to open at its size).
const SHOW_WAIT: Duration = Duration::from_millis(700);

struct Args {
    image: Option<PathBuf>,
    lut: Option<PathBuf>,
    register: Option<bool>,
    /// AI redraw of the opened image, started as soon as it is shown.
    redraw: Option<Style>,
}

fn parse_args() -> Args {
    let mut args = Args { image: None, lut: None, register: None, redraw: None };
    let mut it = std::env::args_os().skip(1);
    while let Some(a) = it.next() {
        if a == "--lut" {
            args.lut = it.next().map(PathBuf::from);
        } else if a == "--redraw" {
            args.redraw = match it.next().as_deref().and_then(|s| s.to_str()) {
                Some("photo") => Some(Style::Photo),
                Some("cg") => Some(Style::Cg),
                _ => None,
            };
        } else if a == "--register" {
            args.register = Some(true);
        } else if a == "--unregister" {
            args.register = Some(false);
        } else if args.image.is_none() {
            args.image = Some(PathBuf::from(a));
        }
    }
    args
}

fn exe_dir() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.to_path_buf())
}

/// `default.vlut`: in `%APPDATA%\\YannSee` first, else next to the executable.
fn default_lut_path() -> Option<PathBuf> {
    [platform::user_file("default.vlut"), exe_dir().map(|d| d.join("default.vlut"))]
        .into_iter()
        .flatten()
        .find(|p| p.is_file())
}

/// Window title: the file name, or "archive · page" for a page of a comic archive.
fn display_name(p: &std::path::Path) -> String {
    match cache::archive::split(p) {
        Some((archive, entry)) => format!("{} · {entry}", file_name(archive)),
        None => file_name(p),
    }
}

fn file_name(p: &std::path::Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Window icon, embedded in the executable (no disk read).
fn window_icon() -> Option<Icon> {
    let img = image::load_from_memory_with_format(include_bytes!("../assets/icon.png"), image::ImageFormat::Png)
        .ok()?
        .into_rgba8();
    // Make the icon square (transparent background) to avoid distortion.
    let (w, h) = img.dimensions();
    let side = w.max(h);
    let mut square = image::RgbaImage::new(side, side);
    image::imageops::overlay(&mut square, &img, ((side - w) / 2) as i64, ((side - h) / 2) as i64);
    Icon::from_rgba(square.into_raw(), side, side).ok()
}

/// What is known about the image on screen (for the HUD).
struct ShownMeta {
    source: &'static str,
    linear: bool,
    is_full: bool,
    /// Single-channel image: (min, max) range of its values.
    mono: Option<(f32, f32)>,
    /// Range spread by the spectrum mode.
    range: (f32, f32),
}

struct Viewer {
    args: Args,
    config: Config,
    proxy: EventLoopProxy<LoaderEvent>,
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    cache: Option<ImageCache>,
    /// Image currently on screen (path + texture).
    displayed: Option<(PathBuf, Arc<GpuImage>)>,
    shown_meta: Option<ShownMeta>,
    app: App,
    overlay: Option<Overlay>,
    /// Was the overlay drawn on the last frame? If not, egui keeps a stale state
    /// ("mouse over the settings window") and must no longer capture anything.
    overlay_drawn: bool,
    /// Spectrum mode requested (S key): false colours (mean of R, G, B).
    spectrum: bool,
    /// Negative mode requested (I key), applied before the spectrum mode.
    negative: bool,
    /// Exposure of linear images (stops).
    exposure: f32,
    /// Keyboard shortcuts (shortcuts.txt).
    keys: Arc<Keymap>,
    ui: UiState,
    modifiers: ModifiersState,
    cursor: PhysicalPosition<f64>,
    dragging: bool,
    last_click: Option<(Instant, PhysicalPosition<f64>)>,
    scroll_accum: f64,
    /// File opened at launch (or handed over by another launch): if it is still the last
    /// image viewed on exit, Explorer already shows it selected.
    opened_path: Option<PathBuf>,
    /// Queue of JPEG rotations to write (dedicated thread, created on first use): one write
    /// at a time, in keypress order.
    rotator: Option<std::sync::mpsc::Sender<(PathBuf, bool)>>,
    /// The next new image shown starts at its bottom (scrolling up from the next page).
    enter_from_bottom: bool,
    /// Last pages read in comics (history.txt), loaded when the first comic is opened.
    history: Option<history::History>,
    /// Smooth scrolling: time of the last animated frame.
    last_anim: Option<Instant>,
    /// AI upscaling of comic pages beyond 100 %: thread (created on first use), upscaled pages
    /// kept on the GPU (path, model, x4 texture), page being computed, pages refused.
    upscaler: Option<upscale::Upscaler>,
    upscaled: Vec<(PathBuf, UpscaleModel, Arc<GpuImage>)>,
    upscale_wanted: Option<PathBuf>,
    upscale_skipped: Vec<PathBuf>,
    /// Which AI choices can be used (checked when the menu opens).
    upscale_available: [bool; 3],
    /// AI redraw as a photo / CG render (Python process, created on first use).
    ai: Ai,
    /// Texture of the current image from the cache, its full size, and the texture on screen
    /// (the same, or its AI upscaled version).
    base_image: Option<(Arc<GpuImage>, (u32, u32))>,
    on_screen: Option<Arc<GpuImage>>,
    /// Windowed mode: size the window to the next new image shown (launch, mode switch,
    /// file handed over). Browsing the folder keeps the window as it is.
    fit_window_pending: bool,
    /// Windowed mode at launch: the window stays hidden until the first image has sized it,
    /// or until this deadline.
    show_deadline: Option<Instant>,
    /// Diagnostics: time of the last frame drawn / of the last move during a drag.
    last_drag_frame: Option<Instant>,
    last_drag_move: Option<Instant>,
}

impl Viewer {
    fn new(args: Args, config: Config, proxy: EventLoopProxy<LoaderEvent>) -> Self {
        let opened = args.image.clone();
        let mut app = App::new(args.image.clone().filter(|p| !cache::archive::is_archive(p)));
        app.basket = app::load_basket();
        app.no_upscale = config.windowed;
        app.fit_mode = config.fit;
        app.keep_zoom = config.keep_zoom;
        let ai = Ai::new(proxy.clone());
        Self {
            ai,
            args,
            config,
            proxy,
            window: None,
            renderer: None,
            cache: None,
            displayed: None,
            shown_meta: None,
            app,
            overlay: None,
            overlay_drawn: false,
            spectrum: false,
            negative: false,
            exposure: 0.0,
            keys: Arc::new(Keymap::load()),
            ui: UiState::default(),
            modifiers: ModifiersState::empty(),
            cursor: PhysicalPosition::new(0.0, 0.0),
            dragging: false,
            last_click: None,
            scroll_accum: 0.0,
            last_drag_frame: None,
            last_drag_move: None,
            rotator: None,
            fit_window_pending: false,
            enter_from_bottom: false,
            history: None,
            last_anim: None,
            upscaler: None,
            upscaled: Vec::new(),
            upscale_wanted: None,
            upscale_skipped: Vec::new(),
            upscale_available: [true, false, false],
            base_image: None,
            on_screen: None,
            show_deadline: None,
            opened_path: opened,
        }
    }

    fn redraw(&self) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn toast(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        cache::trace(format_args!("message : {msg}"));
        self.ui.toast(msg);
        self.redraw();
    }

    /// Creates the egui overlay when first needed.
    fn ensure_overlay(&mut self) {
        if self.overlay.is_none()
            && let (Some(w), Some(r)) = (&self.window, &self.renderer)
        {
            self.overlay = Some(Overlay::new(w, r.max_texture_dim() as usize));
        }
    }

    /// Records the current comic page in the history (not while the resume question is open:
    /// the remembered page must not be replaced by the first one). `true` if recorded.
    fn record_reading(&mut self) -> bool {
        if !self.config.remember_page || self.ui.resume.is_some() {
            return false;
        }
        let (Some(path), Some(index)) = (&self.app.current_path, self.app.index) else { return false };
        let Some((archive, _)) = cache::archive::split(path) else { return false };
        let archive = archive.to_path_buf();
        self.history.get_or_insert_with(history::History::load).record(&archive, index as u32 + 1);
        true
    }

    /// Comic just opened: offers to resume at the remembered page, if any.
    fn offer_resume(&mut self) {
        if !self.config.remember_page {
            return;
        }
        let Some(path) = self.app.current_path.clone() else { return };
        let Some((archive, _)) = cache::archive::split(&path) else { return };
        let total = self.app.files.len() as u32;
        let page = self.history.get_or_insert_with(history::History::load).page(archive);
        cache::trace(format_args!("BD : {total} pages, dernière lue {page:?}"));
        if let Some(page) = page.filter(|p| *p > 1 && *p <= total) {
            self.ui.resume = Some(ResumePrompt { album: file_name(archive), page, total });
            self.redraw();
        }
    }

    fn save_config(&self) {
        let config = self.config;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            if let Err(e) = config.save() {
                let _ = proxy.send_event(LoaderEvent::Notice(format!("config.toml non enregistré : {e}")));
            }
        });
    }

    fn show(&mut self, path: PathBuf) {
        self.ui.resume = None;
        self.ui.note_for = None;
        if let Some(w) = &self.window {
            w.set_title(&format!("{} — YannSee", display_name(&path)));
        }
        let (Some(cache), Some(index)) = (&self.cache, self.app.index) else { return };
        cache::trace(format_args!("navigation -> {}", path.display()));
        let status = cache.set_current(index);
        self.apply_status(status);
        self.redraw(); // Basket badge / HUD of the new image
    }

    /// Shows the current image if it is ready. If not yet, the previous image stays
    /// on screen until it arrives (no black flash).
    fn apply_status(&mut self, status: Status) {
        let Some(current) = self.app.current_path.clone() else { return };
        match status {
            Status::Ready(shown) => {
                let gpu = shown.gpu;
                if let Some((p, g)) = &self.displayed
                    && *p == current
                    && Arc::ptr_eq(g, &gpu)
                {
                    return; // already on screen
                }
                // Same image, same dimensions (screen version ↔ full resolution): keep the zoom.
                // Dimensions changed (rotation): back to Fit mode.
                let same_image = self.displayed.as_ref().is_some_and(|(p, _)| *p == current)
                    && self.app.image_size == Some(shown.full_size);
                let (w, h) = shown.full_size;
                if let Some(r) = &mut self.renderer {
                    r.set_image(gpu.clone(), shown.full_size);
                }
                self.base_image = Some((gpu.clone(), shown.full_size));
                self.on_screen = Some(gpu.clone());
                self.displayed = Some((current.clone(), gpu.clone()));
                // Another version of the same image (screen ↔ full resolution): keep zoom and position.
                if !same_image {
                    let reading = cache::archive::is_virtual(&current);
                    self.app.on_image_shown(w, h, std::mem::take(&mut self.enter_from_bottom), reading);
                    if self.fit_window_pending {
                        self.fit_window_pending = false;
                        self.fit_window_to_image();
                    }
                }
                cache::trace(format_args!(
                    "affichée {} ({}x{}{})",
                    current.display(),
                    gpu.width,
                    gpu.height,
                    if shown.is_full { ", pleine déf" } else { ", version écran" }
                ));
                self.shown_meta = Some(ShownMeta {
                    source: shown.source,
                    linear: shown.linear,
                    is_full: shown.is_full,
                    mono: shown.mono,
                    range: shown.range,
                });
                self.sync_spectrum();
                self.redraw();
                self.reveal_window();
                // Fit width / height can enlarge beyond the screen version: ask for the full resolution.
                if !same_image && self.app.scale() > self.app.page_scale() * 1.001 {
                    self.zoom(|_| {});
                }
                self.update_upscale();
                if let Some(style) = self.args.redraw.take() {
                    self.redraw_with_ai(style);
                }
            }
            Status::Failed(error) => {
                // Black screen rather than the previous image, so as not to mislead.
                if let Some(r) = &mut self.renderer {
                    r.clear_image();
                }
                self.displayed = None;
                self.base_image = None;
                self.on_screen = None;
                self.shown_meta = None;
                self.sync_spectrum();
                self.app.image_size = None;
                self.toast(format!("{} : {error}", file_name(&current)));
                self.reveal_window();
            }
            Status::Pending => {}
        }
    }

    fn navigate(&mut self, delta: isize) {
        self.enter_from_bottom = false;
        if let Some(p) = self.app.step(delta) {
            self.show(p);
        }
    }

    fn go_to(&mut self, index: usize) {
        if let Some(p) = self.app.go_to(index) {
            self.show(p);
        }
    }

    fn on_key(&mut self, event_loop: &ActiveEventLoop, ev: &KeyEvent) {
        if ev.state != ElementState::Pressed {
            return;
        }
        cache::trace(format_args!("touche {:?}{}", ev.logical_key, if ev.repeat { " (répétition)" } else { "" }));
        // Settings waiting for a new shortcut: the key press is the answer, not a command.
        if let Some((action, slot)) = self.ui.capture {
            if ev.logical_key == Key::Named(NamedKey::Escape) && action != Action::Quit {
                self.ui.capture = None;
            } else if let Some(chord) = Chord::from_event(ev, self.modifiers) {
                self.ui.capture = None;
                self.ui.assign_key(action, slot, chord);
            }
            return self.redraw();
        }
        // Escape first closes the menu / settings, whatever its shortcut is.
        if ev.logical_key == Key::Named(NamedKey::Escape) && self.ui.close_popups() {
            return self.redraw();
        }
        let action = Chord::from_event(ev, self.modifiers).and_then(|c| self.keys.action(&c));
        let Some(action) = action.filter(|a| !(ev.repeat && a.is_toggle())) else { return };
        match action {
            Action::Next => self.navigate(1),
            Action::Previous => self.navigate(-1),
            Action::First => self.go_to(0),
            Action::Last => self.go_to(self.app.last_index()),
            Action::ZoomIn => self.zoom(|a| a.zoom_by(app::ZOOM_STEP)),
            Action::ZoomOut => self.zoom(|a| a.zoom_by(1.0 / app::ZOOM_STEP)),
            Action::ZoomActual => self.zoom(App::zoom_actual),
            Action::ZoomFit => self.zoom(App::zoom_fit),
            Action::Windowed => self.toggle_windowed(),
            Action::RotateLeft => self.rotate_jpeg(false),
            Action::RotateRight => self.rotate_jpeg(true),
            Action::Basket => self.toggle_basket(),
            Action::Spectrum => self.toggle_spectrum(),
            Action::Negative => self.toggle_negative(),
            Action::ExposureUp => self.set_exposure(self.exposure + EXPOSURE_STEP),
            Action::ExposureDown => self.set_exposure(self.exposure - EXPOSURE_STEP),
            Action::ExposureReset => self.set_exposure(0.0),
            Action::Hud => self.toggle_hud(),
            Action::Quit => event_loop.exit(),
        }
    }

    /// Exposure of high dynamic range images (EXR, HDR, RAW), in stops. Stays from one image to
    /// the next; no effect on 8-bit images.
    fn set_exposure(&mut self, stops: f32) {
        if !self.shown_meta.as_ref().is_some_and(|m| m.linear) {
            self.toast("Exposition : images EXR, HDR et RAW seulement");
            return;
        }
        self.exposure = stops.clamp(-MAX_EXPOSURE, MAX_EXPOSURE);
        self.sync_spectrum();
        self.toast(format!("Exposition : {:+.1} EV", self.exposure));
    }

    /// Alt+← / Alt+→: lossless counter-clockwise / clockwise rotation (JPEG only),
    /// by rewriting the file's EXIF orientation.
    fn rotate_jpeg(&mut self, cw: bool) {
        let Some(path) = self.app.current_path.clone() else { return };
        if !cache::decoder::is_jpeg(&path) {
            self.toast("Rotation sans perte : JPEG uniquement");
            return;
        }
        if cache::archive::is_virtual(&path) {
            self.toast("Rotation impossible : la page est dans une archive");
            return;
        }
        let tx = self.rotator.get_or_insert_with(|| {
            let (tx, rx) = std::sync::mpsc::channel::<(PathBuf, bool)>();
            let proxy = self.proxy.clone();
            std::thread::Builder::new()
                .name("yannsee-rotation".into())
                .spawn(move || {
                    for (path, cw) in rx {
                        let event = match cache::orient::rotate_jpeg_file(&path, cw) {
                            Ok(_) => LoaderEvent::Rotated { path, cw },
                            Err(e) => LoaderEvent::Notice(format!("Rotation impossible ({}) : {e}", file_name(&path))),
                        };
                        let _ = proxy.send_event(event);
                    }
                })
                .expect("thread de rotation");
            tx
        });
        let _ = tx.send((path, cw));
    }

    /// S key / menu: spectrum mode (false colours of the mean of R, G, B, or of the single
    /// channel). The choice stays active from one image to the next.
    fn toggle_spectrum(&mut self) {
        self.spectrum = !self.spectrum;
        self.sync_spectrum();
        let range = self.shown_meta.as_ref().map(|m| m.range);
        self.toast(if self.spectrum {
            match range {
                Some((lo, hi)) => format!("Mode spectre : {lo:.4} (bleu) → {hi:.4} (rouge)"),
                None => "Mode spectre activé".to_string(),
            }
        } else {
            "Mode spectre désactivé".to_string()
        });
    }

    /// I key / menu: negative mode, combinable with the spectrum mode (negative first).
    /// The choice stays active from one image to the next.
    fn toggle_negative(&mut self) {
        self.negative = !self.negative;
        self.sync_spectrum();
        self.toast(if self.negative { "Mode négatif activé" } else { "Mode négatif désactivé" });
    }

    /// Passes the spectrum and negative modes of the displayed image to the renderer.
    fn sync_spectrum(&mut self) {
        let range = if self.spectrum { self.shown_meta.as_ref().map(|m| m.range) } else { None };
        if let Some(r) = &mut self.renderer {
            r.set_spectrum(range);
            r.set_negative(self.negative);
            r.set_exposure(self.exposure);
        }
        self.redraw();
    }

    /// Right-click menu: switches between borderless full screen and a resizable window.
    /// The choice is saved in config.toml and used at the next launch.
    fn toggle_windowed(&mut self) {
        let windowed = !self.config.windowed;
        self.config.windowed = windowed;
        self.app.no_upscale = windowed;
        if let Some(w) = &self.window {
            if windowed {
                w.set_fullscreen(None);
                w.set_decorations(true);
                w.set_resizable(true);
            } else {
                w.set_fullscreen(Some(Fullscreen::Borderless(None)));
            }
        }
        if windowed {
            self.fit_window_to_image();
        }
        self.sync_window_size();
        self.app.zoom_fit();
        let config = self.config;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            if let Err(e) = config.save() {
                let _ = proxy.send_event(LoaderEvent::Notice(format!("config.toml non enregistré : {e}")));
            }
        });
        self.toast(if windowed { "Mode fenêtré" } else { "Plein écran" });
    }

    /// Windowed mode: sizes the window to the displayed image. An image that fits on screen is
    /// shown at 100 % in a window of its size (centred); a larger one gets a window covering the
    /// whole work area (image fitted). Does nothing in full screen.
    fn fit_window_to_image(&mut self) {
        let (Some(window), Some((iw, ih))) = (&self.window, self.app.image_size) else {
            self.fit_window_pending = self.config.windowed;
            return;
        };
        if window.fullscreen().is_some() {
            return;
        }
        if window.is_maximized() {
            window.set_maximized(false);
        }
        let area = hwnd(window).and_then(platform::work_area).or_else(|| {
            window.current_monitor().map(|m| (m.position().x, m.position().y, m.size().width, m.size().height))
        });
        let Some((ax, ay, aw, ah)) = area else { return };
        // Title bar and borders around the client area.
        let (inner, outer) = (window.inner_size(), window.outer_size());
        let deco = (outer.width.saturating_sub(inner.width), outer.height.saturating_sub(inner.height));
        let max_inner = (aw.saturating_sub(deco.0).max(1), ah.saturating_sub(deco.1).max(1));
        let (w, h) = if iw <= max_inner.0 && ih <= max_inner.1 {
            (iw.max(MIN_WINDOW.0), ih.max(MIN_WINDOW.1))
        } else {
            max_inner
        };
        let x = ax + (aw as i32 - (w + deco.0) as i32) / 2;
        let y = ay + (ah as i32 - (h + deco.1) as i32) / 2;
        let _ = window.request_inner_size(PhysicalSize::new(w, h));
        window.set_outer_position(PhysicalPosition::new(x.max(ax), y.max(ay)));
        cache::trace(format_args!("fenêtre ajustée à l'image {iw}x{ih} : {w}x{h}"));
        self.sync_window_size();
    }

    /// Passes the current client size to the renderer and the zoom (also done on Resized,
    /// which may come later than a programmatic resize).
    fn sync_window_size(&mut self) {
        let Some(window) = &self.window else { return };
        let size = window.inner_size();
        if let Some(r) = &mut self.renderer {
            r.resize(size.width.max(1), size.height.max(1));
        }
        self.app.set_screen(size.width, size.height);
        self.redraw();
    }

    /// Windowed mode at launch: shows the window once the first image has sized it.
    fn reveal_window(&mut self) {
        if self.show_deadline.take().is_none() {
            return;
        }
        self.render();
        if let Some(w) = &self.window {
            w.set_visible(true);
        }
        cache::trace(format_args!("fenêtre visible"));
    }

    /// Right-click menu: fit width / fit height (choosing the active one again goes back to
    /// the whole page). Saved in config.toml.
    fn set_fit(&mut self, mode: config::FitMode) {
        let mode = if self.config.fit == mode { config::FitMode::Page } else { mode };
        self.config.fit = mode;
        self.zoom(|a| a.set_fit_mode(mode));
        let config = self.config;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            if let Err(e) = config.save() {
                let _ = proxy.send_event(LoaderEvent::Notice(format!("config.toml non enregistré : {e}")));
            }
        });
        self.toast(match mode {
            config::FitMode::Page => "Ajustement : image entière",
            config::FitMode::Width => "Ajustement : largeur",
            config::FitMode::Height => "Ajustement : hauteur",
        });
    }

    /// Wheel. In a comic archive, a page taller than the screen scrolls first; the page turns
    /// once its bottom (or top, going back) is reached. Elsewhere, the wheel turns the image.
    fn on_wheel(&mut self, notches: f64) {
        cache::trace(format_args!("molette {notches:+}"));
        let down = notches < 0.0;
        let in_archive = self.app.current_path.as_deref().is_some_and(cache::archive::is_virtual);
        if in_archive {
            let step = self.app.screen.1 as f32 * WHEEL_SCROLL;
            if self.app.scroll_vertical(if down { step } else { -step }) {
                // Animated in render(): one step per displayed frame (VSync).
                self.last_anim.get_or_insert_with(Instant::now);
                self.redraw();
                return;
            }
        }
        if down {
            self.navigate(1);
        } else {
            // Going back by scrolling up: the previous page appears at its bottom (set before
            // showing it: a cached page is displayed at once).
            self.enter_from_bottom = in_archive;
            match self.app.step(-1) {
                Some(p) => self.show(p),
                None => self.enter_from_bottom = false,
            }
        }
    }

    fn toggle_hud(&mut self) {
        self.ui.hud = !self.ui.hud;
        self.redraw();
    }

    fn toggle_basket(&mut self) {
        if let Some(added) = self.app.toggle_basket() {
            cache::trace(format_args!("basket {} ({})", if added { "+" } else { "-" }, self.app.basket.len()));
            if !added {
                self.toast(format!("Retirée du Basket ({} restantes)", self.app.basket.len()));
            }
            self.persist_basket();
            self.redraw();
        }
    }

    /// Saves the Basket (separate thread): it survives closing the application.
    fn persist_basket(&self) {
        let paths = self.app.basket_sorted();
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            if let Err(e) = app::save_basket(&paths) {
                let _ = proxy.send_event(LoaderEvent::Notice(format!("Basket non enregistré : {e}")));
            }
        });
    }

    /// Opens another file (handed over by a second launch of YannSee).
    fn open_file(&mut self, path: PathBuf) {
        // Another file is opened: keep where the current comic was left.
        if self.record_reading()
            && let Some(h) = &self.history
            && let Err(e) = h.save()
        {
            cache::trace(format_args!("history.txt non enregistré : {e}"));
        }
        self.ui.close_popups();
        self.opened_path = Some(path.clone());
        if cache::archive::is_archive(&path) {
            // Comic archive: its pages are shown once listed (DirScanned).
            self.app.files = Vec::new();
            self.app.index = None;
            self.app.current_path = None;
            if let Some(cache) = &self.cache {
                cache.set_files(Vec::new(), 0);
                cache.scan_dir_of(&path);
            }
            if let Some(w) = &self.window {
                w.set_title(&format!("{} — YannSee", file_name(&path)));
            }
            return;
        }
        self.app.files = vec![path.clone()];
        self.app.index = Some(0);
        self.app.current_path = Some(path.clone());
        if let Some(cache) = &self.cache {
            cache.set_files(vec![path.clone()], 0);
            cache.scan_dir_of(&path);
        }
        self.show(path);
    }

    /// Comic page shown beyond 100 % with AI upscaling on: the page to upscale.
    fn upscale_target(&self) -> Option<PathBuf> {
        if self.config.upscale == UpscaleModel::Off || self.app.scale() <= 1.0001 {
            return None;
        }
        self.app.current_path.clone().filter(|p| cache::archive::is_virtual(p))
    }

    fn has_upscaled(&self, page: &PathBuf) -> Option<Arc<GpuImage>> {
        self.upscaled.iter().find(|(p, m, _)| p == page && *m == self.config.upscale).map(|(_, _, g)| g.clone())
    }

    /// Asks for the AI version of the current page if needed, then shows the right texture.
    fn update_upscale(&mut self) {
        if let Some(page) = self.upscale_target()
            && self.has_upscaled(&page).is_none()
            && self.upscale_wanted.as_ref() != Some(&page)
            && !self.upscale_skipped.contains(&page)
            && let Some(r) = &self.renderer
        {
            let up = self
                .upscaler
                .get_or_insert_with(|| upscale::Upscaler::new(self.proxy.clone(), r.uploader(), r.max_texture_dim()));
            up.request(page.clone(), self.config.upscale);
            cache::trace(format_args!("IA demandée : {}", page.display()));
            self.upscale_wanted = Some(page);
        }
        self.choose_texture();
    }

    /// Shows the AI version of the current page when it applies and is ready, otherwise the
    /// texture from the cache.
    fn choose_texture(&mut self) {
        let Some((base, full)) = self.base_image.clone() else { return };
        let redrawn = self.shown_redraw().map(|r| r.gpu.clone());
        let want = redrawn.or_else(|| self.upscale_target().and_then(|p| self.has_upscaled(&p))).unwrap_or(base);
        if self.on_screen.as_ref().is_some_and(|g| Arc::ptr_eq(g, &want)) {
            return;
        }
        if let Some(r) = &mut self.renderer {
            r.set_image(want.clone(), full);
        }
        self.on_screen = Some(want);
        self.redraw();
    }

    /// AI redraw of the image on screen, if it is the version to show.
    fn shown_redraw(&self) -> Option<&Redrawn> {
        let (path, _) = self.displayed.as_ref()?;
        self.ai.result(path).filter(|_| self.ai.show)
    }

    /// Right-click menu: redraws the current image. Without a usable folder, opens the AI window.
    fn redraw_with_ai(&mut self, style: Style) {
        let (Some(path), Some(r)) = (self.app.current_path.clone(), &self.renderer) else { return };
        if self.ai.config.folder.is_none() {
            self.ai.config.folder = reimagine::detect_folder();
        }
        if !reimagine::inspect(&self.ai.config).ready() {
            self.open_ai_window();
            return;
        }
        let (uploader, max) = (r.uploader(), r.max_texture_dim());
        let note = self.ui.notes.get(&path).cloned().unwrap_or_default();
        if let Err(e) = self.ai.start(path, style, &note, self.exposure, uploader, max) {
            self.toast(format!("IA : {e}"));
        }
        self.sync_ai();
    }

    fn open_ai_window(&mut self) {
        if self.ai.config.folder.is_none() {
            self.ai.config.folder = reimagine::detect_folder();
        }
        self.ensure_overlay();
        self.ui.ai = Some((self.ai.config.clone(), reimagine::inspect(&self.ai.config)));
        self.redraw();
    }

    /// Applies and saves the AI settings, then refreshes the window if it is open.
    fn set_ai_config(&mut self, config: reimagine::AiConfig) {
        self.ai.config = config;
        if let Err(e) = self.ai.config.save() {
            self.toast(format!("ai.txt non enregistré : {e}"));
        }
        self.open_ai_window();
    }

    /// Progress panel, from the state of the AI.
    fn sync_ai(&mut self) {
        let job = self.ai.job.as_ref().map(|j| {
            let left = j.left.map(|s| match s {
                0..60 => format!(" · {s} s"),
                _ => format!(" · {} min {:02} s", s / 60, s % 60),
            });
            let text = format!("IA {} · {}{}", j.style.label(), j.text, left.unwrap_or_default());
            AiBusy { value: j.value, text, install: false }
        });
        let install =
            self.ai.setup.as_ref().map(|(value, text)| AiBusy { value: *value, text: text.clone(), install: true });
        self.ui.ai_busy = job.or(install);
        self.redraw();
    }

    /// Native dialog on a separate thread; the answer comes back as an event.
    fn ai_dialog(
        &self,
        title: &'static str,
        pick: impl FnOnce(rfd::FileDialog) -> Option<reimagine::Event> + Send + 'static,
    ) {
        let (window, proxy) = (self.window.clone(), self.proxy.clone());
        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new().set_title(title);
            if let Some(w) = &window {
                dialog = dialog.set_parent(&**w);
            }
            if let Some(event) = pick(dialog) {
                let _ = proxy.send_event(LoaderEvent::Ai(event));
            }
        });
    }

    /// Saves the redrawn image as PNG or JPEG where the user wants it.
    fn save_redraw(&mut self) {
        let Some(path) = self.app.current_path.clone() else { return };
        let Some((file, style)) = self.ai.result(&path).and_then(|r| Some((r.file.clone()?, r.style))) else { return };
        // Page of an archive: "album - page", next to the album.
        let (dir, stem) = match cache::archive::split(&path) {
            Some((archive, entry)) => {
                let stem = |p: &std::path::Path| p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
                (archive.parent(), format!("{} - {}", stem(archive), stem(std::path::Path::new(&entry))))
            }
            None => (path.parent(), path.file_stem().unwrap_or_default().to_string_lossy().into_owned()),
        };
        let dir = dir.map(|d| d.to_path_buf());
        let (window, proxy) = (self.window.clone(), self.proxy.clone());
        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new()
                .set_title("Save AI version")
                .add_filter("PNG", &["png"])
                .set_file_name(format!("{stem} ({}).png", style.label()));
            if let Some(d) = dir {
                dialog = dialog.set_directory(d);
            }
            if let Some(w) = &window {
                dialog = dialog.set_parent(&**w);
            }
            let Some(dest) = dialog.save_file() else { return };
            let msg = match std::fs::copy(&file, &dest) {
                Ok(_) => format!("Enregistrée : {}", dest.display()),
                Err(e) => format!("{} : {e}", dest.display()),
            };
            let _ = proxy.send_event(LoaderEvent::Notice(msg));
        });
    }

    fn on_ai_event(&mut self, event: reimagine::Event) {
        use reimagine::Event;
        let current = self.ai.job.as_ref().map(|j| j.id);
        match event {
            Event::FolderPicked(folder) => {
                self.set_ai_config(reimagine::AiConfig { folder: Some(folder), ..self.ai.config.clone() });
            }
            Event::CheckpointPicked(file) => {
                if reimagine::is_qwen(&file) || reimagine::is_sdxl(&file) {
                    self.set_ai_config(reimagine::AiConfig { checkpoint: Some(file), ..self.ai.config.clone() });
                } else {
                    self.toast(format!("{} n'est ni Qwen-Image-Edit, ni un modèle SDXL complet", file_name(&file)));
                }
            }
            Event::Progress { value, left, text } => {
                if let Some(job) = &mut self.ai.job {
                    (job.value, job.left, job.text) = (value, left, text);
                }
            }
            Event::Image { id, gpu, file } => {
                if current != Some(id) {
                    return;
                }
                let finished = file.is_some();
                let Some((path, style)) = self.ai.job.as_ref().map(|j| (j.path.clone(), j.style)) else { return };
                if finished {
                    self.ai.job = None;
                }
                self.ai.results.retain(|r| r.path != path);
                self.ai.results.push(Redrawn { path, style, gpu, file });
                while self.ai.results.len() > reimagine::MAX_KEPT {
                    let pages: Vec<Option<usize>> =
                        self.ai.results.iter().map(|r| self.app.files.iter().position(|f| *f == r.path)).collect();
                    let Some(i) = upscale::page_to_drop(&pages, self.app.index) else { break };
                    self.ai.results.remove(i);
                }
                self.choose_texture();
            }
            Event::Cancelled => {}
            Event::Failed { id, error } => {
                if id == 0 || current == Some(id) {
                    self.ai.cancel();
                    self.choose_texture();
                    self.toast(format!("IA : {error}"));
                }
            }
            Event::WorkerEnded { n, error } => {
                if self.ai.worker_ended(n) && self.ai.job.is_some() {
                    self.ai.cancel();
                    self.choose_texture();
                    self.toast(format!("IA : le processus s'est arrêté. {error}"));
                }
            }
            Event::SetupProgress { value, text } => {
                if self.ai.setup.is_some() {
                    self.ai.setup = Some((value, text));
                }
            }
            Event::SetupEnded(result) => {
                self.ai.install_ended();
                match result {
                    Ok(()) => self.toast("IA installée : clic droit, Photo ou CG"),
                    Err(e) => self.toast(format!("Installation : {e}")),
                }
                if self.ui.ai.is_some() {
                    self.open_ai_window();
                }
            }
        }
        self.sync_ai();
    }

    /// AI upscaling state for the HUD (comic pages only).
    fn upscale_state(&self) -> Option<String> {
        let name = match self.config.upscale {
            UpscaleModel::Off => return None,
            UpscaleModel::General => "General x4v3",
            UpscaleModel::Anime => "Anime 6B",
        };
        let page = self.app.current_path.as_ref().filter(|p| cache::archive::is_virtual(p))?;
        let state = if self.app.scale() <= 1.0001 {
            "au-delà de 100 %"
        } else if self.has_upscaled(page).is_some() {
            "affichée"
        } else if self.upscale_skipped.contains(page) {
            "pas pour cette page"
        } else {
            "calcul en cours…"
        };
        Some(format!("{name} — {state}"))
    }

    /// Right-click menu: AI upscaling choice, saved in config.toml.
    fn set_upscale(&mut self, model: UpscaleModel) {
        self.config.upscale = model;
        self.upscale_wanted = None;
        self.upscale_skipped.clear();
        let config = self.config;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            if let Err(e) = config.save() {
                let _ = proxy.send_event(LoaderEvent::Notice(format!("config.toml non enregistré : {e}")));
            }
        });
        self.toast(match model {
            UpscaleModel::Off => "Agrandissement IA désactivé",
            UpscaleModel::General => "Agrandissement IA : General x4v3 (BD, au-delà de 100 %)",
            UpscaleModel::Anime => "Agrandissement IA : Anime 6B (BD, au-delà de 100 %)",
        });
        self.update_upscale();
    }

    fn zoom(&mut self, f: impl FnOnce(&mut App)) {
        f(&mut self.app);
        // Beyond Fit mode the screen version is no longer enough: request the full resolution
        // (the screen version stays displayed, enlarged, until it arrives).
        let need_full = self.app.scale() > self.app.page_scale() * 1.001;
        if let Some(cache) = &self.cache {
            let status = cache.set_need_full(need_full);
            self.apply_status(status);
        }
        self.update_upscale();
        self.redraw();
    }

    fn open_menu(&mut self) {
        if self.ui.settings.is_some() {
            return;
        }
        self.ensure_overlay();
        self.upscale_available =
            [UpscaleModel::Off, UpscaleModel::General, UpscaleModel::Anime].map(upscale::available);
        cache::trace(format_args!(
            "menu : IA disponible {:?} (DLL {:?}, General {:?}, Anime {:?})",
            self.upscale_available,
            upscale::dll_path(),
            upscale::find_model(UpscaleModel::General),
            upscale::find_model(UpscaleModel::Anime)
        ));
        let scale = self.window.as_ref().map_or(1.0, |w| w.scale_factor());
        let pos = egui::pos2((self.cursor.x / scale) as f32, (self.cursor.y / scale) as f32);
        self.ui.menu_at = Some(pos);
        self.redraw();
    }

    fn on_ui_action(&mut self, action: UiAction) {
        match action.clone() {
            UiAction::CopyBasket => self.copy_basket(),
            UiAction::ToggleImageBasket => self.toggle_basket(),
            UiAction::ToggleSpectrum => self.toggle_spectrum(),
            UiAction::ToggleNegative => self.toggle_negative(),
            UiAction::ToggleWindowed => self.toggle_windowed(),
            UiAction::SetFit(mode) => self.set_fit(mode),
            UiAction::SetUpscale(model) => self.set_upscale(model),
            UiAction::ToggleKeepZoom => {
                self.config.keep_zoom = !self.config.keep_zoom;
                self.app.keep_zoom = self.config.keep_zoom;
                self.save_config();
                self.toast(if self.config.keep_zoom {
                    "Zoom conservé d'une image à l'autre"
                } else {
                    "Retour à l'ajustement à chaque image"
                });
            }
            UiAction::ToggleRememberPage => {
                self.config.remember_page = !self.config.remember_page;
                self.ui.resume = None;
                self.save_config();
                self.toast(if self.config.remember_page {
                    "BD : dernière page lue mémorisée"
                } else {
                    "BD : dernière page lue non mémorisée"
                });
            }
            UiAction::Resume(yes) => {
                let page = self.ui.resume.take().map(|r| r.page);
                if yes && let Some(page) = page {
                    self.go_to(page as usize - 1);
                }
                self.redraw();
            }
            UiAction::ClearBasket => {
                let n = self.app.basket.len();
                self.app.basket.clear();
                self.persist_basket();
                self.toast(format!("Basket vidé ({n} images)"));
            }
            UiAction::RegisterFileTypes | UiAction::UnregisterFileTypes => {
                let register = action == UiAction::RegisterFileTypes;
                let proxy = self.proxy.clone();
                std::thread::spawn(move || {
                    let exts = cache::decoder::supported_extensions();
                    let msg = match (register, register_types(register, &exts)) {
                        (true, Ok(())) => format!(
                            "{} types d'images associés à YannSee — confirmez-le une fois via « Ouvrir avec »",
                            exts.len()
                        ),
                        (false, Ok(())) => "Association des types d'images retirée".to_string(),
                        (_, Err(e)) => format!("Association impossible : {e}"),
                    };
                    let _ = proxy.send_event(LoaderEvent::Notice(msg));
                });
            }
            UiAction::SelectLut => {
                let window = self.window.clone();
                let proxy = self.proxy.clone();
                // Native dialog on a separate thread: rendering never freezes.
                std::thread::spawn(move || {
                    let mut dialog = rfd::FileDialog::new()
                        .set_title("Select Color LUT (.vlut)")
                        .add_filter("LUT YannSee", &["vlut"]);
                    if let Some(dir) = exe_dir() {
                        dialog = dialog.set_directory(dir);
                    }
                    if let Some(w) = &window {
                        dialog = dialog.set_parent(&**w);
                    }
                    if let Some(path) = dialog.pick_file() {
                        let _ = proxy.send_event(LoaderEvent::LutPicked(path));
                    }
                });
            }
            UiAction::DisableLut => {
                if let Some(r) = &mut self.renderer {
                    r.clear_lut();
                }
                self.toast("LUT désactivée");
            }
            UiAction::OpenSettings => self.ui.open_settings(self.config, self.keys.as_ref().clone()),
            UiAction::ExposureReset => self.set_exposure(0.0),
            UiAction::Redraw(style) => self.redraw_with_ai(style),
            UiAction::OpenNote => self.ui.note_for = self.app.current_path.clone(),
            UiAction::RedrawCancel => {
                self.ai.cancel();
                self.choose_texture();
                self.sync_ai();
            }
            UiAction::RedrawToggle => {
                self.ai.show = !self.ai.show;
                self.choose_texture();
            }
            UiAction::RedrawSave => self.save_redraw(),
            UiAction::OpenAi => self.open_ai_window(),
            UiAction::CloseAi => self.ui.ai = None,
            UiAction::AiConfig(config) => self.set_ai_config(config),
            UiAction::AiPickFolder => self.ai_dialog("Dossier de ComfyUI et des modèles", |d| {
                d.pick_folder().map(reimagine::Event::FolderPicked)
            }),
            UiAction::AiPickCheckpoint => self.ai_dialog("Modèle Qwen-Image-Edit ou SDXL", |d| {
                d.add_filter("Modèle", &["safetensors", "gguf"]).pick_file().map(reimagine::Event::CheckpointPicked)
            }),
            UiAction::AiInstall => {
                // Keep the folder shown in the window, even when it was only detected.
                let saved = self.ai.config.save().map_err(|e| e.to_string());
                if let Err(e) = saved.and_then(|()| self.ai.install()) {
                    self.toast(format!("Installation : {e}"));
                }
                self.sync_ai();
            }
            UiAction::AiStopInstall => self.ai.stop_install(),
            UiAction::SaveSettings(mut new_config, keys) => {
                if keys != *self.keys {
                    self.keys = Arc::new(keys.clone());
                    let proxy = self.proxy.clone();
                    std::thread::spawn(move || {
                        if let Err(e) = keys.save() {
                            let _ =
                                proxy.send_event(LoaderEvent::Notice(format!("shortcuts.txt non enregistré : {e}")));
                        }
                    });
                }
                // The settings dialog does not show the window mode: keep the current one.
                new_config.windowed = self.config.windowed;
                new_config.fit = self.config.fit;
                new_config.upscale = self.config.upscale;
                new_config.keep_zoom = self.config.keep_zoom;
                new_config.remember_page = self.config.remember_page;
                self.config = new_config;
                let (fit, full) = self.config.budgets();
                if let Some(cache) = &self.cache {
                    cache.set_budget(fit, full);
                }
                let config = self.config;
                let proxy = self.proxy.clone();
                std::thread::spawn(move || {
                    let msg = match config.save() {
                        Ok(()) => "Réglages enregistrés dans config.toml".to_string(),
                        Err(e) => format!("config.toml non enregistré : {e}"),
                    };
                    let _ = proxy.send_event(LoaderEvent::Notice(msg));
                });
            }
        }
        self.redraw();
    }

    /// Folder picker then copy, on a separate thread (the UI stays smooth).
    fn copy_basket(&mut self) {
        let files = self.app.basket_sorted();
        if files.is_empty() || self.ui.copy.is_some() {
            return;
        }
        self.ui.copy = Some(CopyState::Choosing);
        let window = self.window.clone();
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new().set_title("Copy Basket to Folder");
            if let Some(w) = &window {
                dialog = dialog.set_parent(&**w);
            }
            let Some(dest) = dialog.pick_folder() else {
                let _ = proxy.send_event(LoaderEvent::CopyDone { dest: PathBuf::new(), copied: 0, errors: Vec::new() });
                return;
            };
            let (copied, errors) = app::copy_files(&files, &dest, |done, total| {
                let _ = proxy.send_event(LoaderEvent::CopyProgress { done, total });
            });
            let _ = proxy.send_event(LoaderEvent::CopyDone { dest, copied, errors });
        });
    }

    fn on_loader_event(&mut self, event: LoaderEvent) {
        match event {
            LoaderEvent::DirScanned { files, current } => {
                cache::trace(format_args!("dossier listé : {} images", files.len()));
                if let Some(cache) = &self.cache {
                    cache.set_files(files.clone(), current.unwrap_or(0));
                }
                // Comic archive just listed: nothing is shown yet, start at its first page.
                let first = self.app.current_path.is_none()
                    || self.app.current_path.as_ref().is_some_and(|p| !files.contains(p));
                self.app.files = files;
                self.app.index = current;
                if first && let Some(p) = current.and_then(|i| self.app.files.get(i)).cloned() {
                    self.app.current_path = Some(p.clone());
                    self.show(p);
                    self.offer_resume();
                }
                self.redraw();
            }
            LoaderEvent::CurrentChanged => {
                if let Some(cache) = &self.cache {
                    let status = cache.current_status();
                    self.apply_status(status);
                }
            }
            LoaderEvent::LutReady(lut) => {
                let result = self.renderer.as_mut().map(|r| r.set_lut(&lut));
                match result {
                    Some(Ok(())) => {
                        let applies = self.shown_meta.as_ref().is_none_or(|m| m.linear);
                        self.toast(if applies {
                            format!("LUT active : {}", lut.name)
                        } else {
                            format!("LUT chargée : {} (s'applique aux images linéaires : EXR, RAW)", lut.name)
                        });
                    }
                    Some(Err(e)) => self.toast(format!("LUT {} refusée : {e}", lut.name)),
                    None => {}
                }
            }
            LoaderEvent::LutFailed { path, error } => self.toast(format!("LUT {} : {error}", file_name(&path))),
            LoaderEvent::LutPicked(path) => {
                if let Some(cache) = &self.cache {
                    cache.load_lut(&path, false);
                }
            }
            LoaderEvent::CopyProgress { done, total } => {
                self.ui.copy = Some(CopyState::Running { done, total });
                self.redraw();
            }
            LoaderEvent::CopyDone { dest, copied, errors } => {
                self.ui.copy = None;
                if dest.as_os_str().is_empty() {
                    self.toast("Copie annulée");
                } else if errors.is_empty() {
                    self.toast(format!("{copied} image(s) copiée(s) dans {}", dest.display()));
                } else {
                    for e in &errors {
                        cache::trace(format_args!("copie : {e}"));
                    }
                    self.toast(format!("{copied} copiée(s), {} échec(s) — ex. {}", errors.len(), errors[0]));
                }
            }
            LoaderEvent::Notice(msg) => self.toast(msg),
            LoaderEvent::Ai(event) => self.on_ai_event(event),
            LoaderEvent::AiRequest { worker, id, request } => self.ai.send_request(worker, id, &request),
            LoaderEvent::Upscaled { path, model, gpu } => {
                if self.upscale_wanted.as_ref() == Some(&path) {
                    self.upscale_wanted = None;
                }
                self.upscaled.retain(|(p, m, _)| !(*p == path && *m == model));
                self.upscaled.push((path.clone(), model, gpu));
                // Keep the pages around the current one, never dropping the one on screen.
                self.upscaled.retain(|(_, m, _)| *m == self.config.upscale);
                while self.upscaled.len() > upscale::MAX_KEPT {
                    let pages: Vec<Option<usize>> =
                        self.upscaled.iter().map(|(p, _, _)| self.app.files.iter().position(|f| f == p)).collect();
                    let Some(i) = upscale::page_to_drop(&pages, self.app.index) else { break };
                    cache::trace(format_args!("IA : page libérée {}", self.upscaled[i].0.display()));
                    self.upscaled.remove(i);
                }
                self.update_upscale();
                // Current page ready: prepare the next one.
                if self.app.current_path.as_ref() == Some(&path)
                    && self.upscale_target().is_some()
                    && let Some(next) = self.app.index.and_then(|i| self.app.files.get(i + 1)).cloned()
                    && cache::archive::is_virtual(&next)
                    && self.has_upscaled(&next).is_none()
                    && !self.upscale_skipped.contains(&next)
                    && let Some(up) = &self.upscaler
                {
                    up.request(next, self.config.upscale);
                }
                self.redraw();
            }
            LoaderEvent::UpscaleSkipped { path, reason } => {
                if self.upscale_wanted.as_ref() == Some(&path) {
                    self.upscale_wanted = None;
                }
                if self.app.current_path.as_ref() == Some(&path) {
                    self.toast(reason);
                }
                self.upscale_skipped.push(path);
            }
            LoaderEvent::Rotated { path, cw } => {
                cache::trace(format_args!(
                    "rotation enregistrée : {} ({})",
                    path.display(),
                    if cw { "horaire" } else { "anti-horaire" }
                ));
                if let Some(cache) = &self.cache {
                    cache.rotate(&path, cw);
                }
            }
            LoaderEvent::OpenFile(path) => {
                if let Some(w) = &self.window {
                    w.set_minimized(false);
                    w.focus_window();
                }
                if let Some(path) = path {
                    cache::trace(format_args!("fichier transmis : {}", path.display()));
                    self.fit_window_pending = self.config.windowed;
                    self.open_file(path);
                }
            }
        }
    }

    fn hud_info(&self) -> ui::Info {
        let (cache_fit, cache_full) = self.cache.as_ref().map_or(((0, 0), (0, 0)), |c| c.usage());
        ui::Info {
            name: self.app.current_path.as_deref().map(file_name).unwrap_or_default(),
            index: self.app.index.map(|i| (i, self.app.files.len())),
            full_size: self.app.image_size,
            source: self.shown_meta.as_ref().map_or("—", |m| m.source),
            linear: self.shown_meta.as_ref().is_some_and(|m| m.linear),
            showing_full: self.shown_meta.as_ref().is_some_and(|m| m.is_full),
            lut: self.renderer.as_ref().and_then(|r| r.lut_info()).map(|l| l.name.clone()),
            zoom_pct: self.app.scale() * 100.0,
            cache_fit,
            cache_full,
            max_ram_mb: self.config.max_ram_mb,
            basket_count: self.app.basket.len(),
            in_basket: self.app.current_in_basket(),
            mono: self.shown_meta.as_ref().and_then(|m| m.mono),
            range: self.shown_meta.as_ref().map(|m| m.range),
            spectrum: self.spectrum,
            negative: self.negative,
            windowed: self.config.windowed,
            keys: self.keys.clone(),
            exposure: self.exposure,
            fit: self.config.fit,
            keep_zoom: self.config.keep_zoom,
            remember_page: self.config.remember_page,
            upscale: self.config.upscale,
            comic: self.app.current_path.as_deref().is_some_and(cache::archive::is_virtual),
            upscale_available: self.upscale_available,
            upscale_state: self.upscale_state(),
            redrawn: self
                .app
                .current_path
                .as_ref()
                .and_then(|p| self.ai.result(p))
                .map(|r| (r.style, r.file.is_some(), self.ai.show)),
        }
    }

    fn render(&mut self) {
        // Diagnostics (YANNSEE_TRACE): frames more than 25 ms apart during a pan.
        if self.dragging {
            let now = Instant::now();
            if let Some(prev) = self.last_drag_frame.replace(now) {
                let gap = now - prev;
                if gap > Duration::from_millis(25) && gap < Duration::from_secs(1) {
                    cache::trace(format_args!("pan : image lente ({gap:?})"));
                }
            }
        } else {
            self.last_drag_frame = None;
        }
        // Smooth scrolling: advance by the time since the previous frame, then ask for another.
        let mut animating = false;
        if self.app.is_scrolling() {
            let now = Instant::now();
            let dt = self.last_anim.replace(now).map_or(0.0, |t| (now - t).as_secs_f32());
            animating = self.app.animate(dt);
        }
        if !animating {
            self.last_anim = None;
        }
        let view = self.app.view_transform();
        let mut actions = Vec::new();
        let mut repaint = false;
        let overlay_frame = if self.ui.needs_overlay(self.app.current_in_basket()) {
            self.ensure_overlay();
            let info = self.hud_info();
            match (&mut self.overlay, &self.window) {
                (Some(overlay), Some(window)) => {
                    let ui_state = &mut self.ui;
                    let (frame, again) = overlay.run(window, |ctx| actions = ui::draw(ctx, ui_state, &info));
                    repaint = again;
                    Some(frame)
                }
                _ => None,
            }
        } else {
            None
        };
        self.overlay_drawn = overlay_frame.is_some();
        if let Some(r) = &mut self.renderer {
            r.render(view, overlay_frame);
        }
        for a in actions {
            self.on_ui_action(a);
        }
        if repaint || animating {
            self.redraw();
        }
    }
}

impl ApplicationHandler<LoaderEvent> for Viewer {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        // Window created invisible: it only appears after a first black frame
        // (otherwise Windows shows a white rectangle while the GPU initialises).
        let windowed = self.config.windowed;
        let mut attrs =
            Window::default_attributes().with_title("YannSee").with_visible(false).with_window_icon(window_icon());
        attrs = if windowed {
            attrs.with_inner_size(PhysicalSize::new(DEFAULT_WINDOW.0, DEFAULT_WINDOW.1)).with_resizable(true)
        } else {
            attrs.with_fullscreen(Some(Fullscreen::Borderless(None)))
        };
        #[cfg(windows)]
        {
            use winit::platform::windows::WindowAttributesExtWindows;
            attrs = attrs.with_taskbar_icon(window_icon());
        }
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                eprintln!("création de la fenêtre impossible : {e}");
                event_loop.exit();
                return;
            }
        };
        let size = window.inner_size();
        let (w, h) = (size.width.max(1), size.height.max(1));
        self.app.set_screen(w, h);
        // Screen versions are sized to the monitor, whatever the window size (windowed mode).
        let screen = window.current_monitor().map(|m| m.size()).unwrap_or(size);
        let screen = (screen.width.max(w), screen.height.max(h));

        // The cache starts before the GPU: the opened image is read and decoded during
        // wgpu initialisation (~0.5 s), even before the folder listing.
        let (fit_max_bytes, full_max_bytes) = self.config.budgets();
        let cache = ImageCache::new(
            self.proxy.clone(),
            cache::CacheConfig { fit_max_bytes, full_max_bytes, screen },
            self.args.image.clone(),
        );
        if let Some(path) = self.args.image.clone() {
            cache.scan_dir_of(&path);
            window.set_title(&format!("{} — YannSee", file_name(&path)));
        } else {
            self.ui.toast("Usage : yannsee <image> [--lut <fichier.vlut>]");
        }
        if let Some(lut) = &self.args.lut {
            cache.load_lut(lut, false);
        } else if let Some(lut) = default_lut_path() {
            cache.load_lut(&lut, true);
        }

        cache::trace(format_args!("fenêtre créée, init GPU…"));
        let mut renderer = match Renderer::new(window.clone()) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("initialisation GPU impossible : {e}");
                event_loop.exit();
                return;
            }
        };
        cache::trace(format_args!("GPU prêt"));
        cache.set_gpu(renderer.uploader(), renderer.max_texture_dim());
        let (w, h) = renderer.surface_size();
        self.app.set_screen(w, h);

        // First black frame, only then show the window. Windowed mode: the window waits
        // (briefly) for the first image, to open directly at its size.
        renderer.render(None, None);
        let wait_for_image = windowed && self.args.image.is_some();
        if !wait_for_image {
            window.set_visible(true);
            cache::trace(format_args!("fenêtre visible"));
        }

        self.cache = Some(cache);
        self.renderer = Some(renderer);
        self.window = Some(window);
        if wait_for_image {
            self.fit_window_pending = true;
            self.show_deadline = Some(Instant::now() + SHOW_WAIT);
        }
    }

    fn new_events(&mut self, _event_loop: &ActiveEventLoop, cause: StartCause) {
        // End of a short message: redraw to clear it.
        if let StartCause::ResumeTimeReached { .. } = cause {
            self.redraw();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.show_deadline.is_some_and(|d| Instant::now() >= d) {
            self.reveal_window();
        }
        let flow = match &self.ui.toast {
            Some((_, start)) if self.ui.toast_active() => ControlFlow::WaitUntil(*start + ui::TOAST_DURATION),
            Some(_) => {
                self.ui.toast = None;
                self.redraw();
                ControlFlow::Wait
            }
            None => ControlFlow::Wait,
        };
        let flow = match (flow, self.show_deadline) {
            (ControlFlow::WaitUntil(t), Some(d)) => ControlFlow::WaitUntil(t.min(d)),
            (_, Some(d)) => ControlFlow::WaitUntil(d),
            (f, None) => f,
        };
        event_loop.set_control_flow(flow);
    }

    /// Closing (Escape, middle click, double click): select the last image viewed
    /// in Explorer, if it differs from the one that was opened.
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.ai.shutdown();
        // Reading position: a few KB, written before anything else (the process is ending).
        if self.record_reading()
            && let Some(h) = &self.history
            && let Err(e) = h.save()
        {
            cache::trace(format_args!("history.txt non enregistré : {e}"));
        }
        let Some(mut last) = self.app.current_path.clone() else { return };
        // Page of a comic archive: select the archive itself.
        if let Some((archive, _)) = cache::archive::split(&last) {
            last = archive.to_path_buf();
        }
        if !self.config.select_in_explorer || self.opened_path.as_ref() == Some(&last) {
            return;
        }
        // Hide the viewer first: Explorer comes to the foreground immediately.
        if let Some(w) = &self.window {
            w.set_visible(false);
        }
        let ok = platform::select_in_explorer(&last);
        cache::trace(format_args!(
            "sélection dans l'Explorateur : {} ({})",
            last.display(),
            if ok { "ok" } else { "échec" }
        ));
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: LoaderEvent) {
        self.on_loader_event(event);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        // The overlay sees events first (click in the menu, typing…).
        // The keyboard is left to egui only when it expects text input (otherwise Tab, used by
        // egui for navigation, would never reach the HUD).
        let mut consumed = false;
        if let (Some(overlay), Some(window)) = (&mut self.overlay, &self.window) {
            // Key press answering "new shortcut": egui must not act on it (Tab, Enter, Space…).
            let capturing = self.ui.capture.is_some() && matches!(event, WindowEvent::KeyboardInput { .. });
            let (c, repaint) = if capturing { (false, false) } else { overlay.on_window_event(window, &event) };
            consumed = self.overlay_drawn
                && !capturing
                && match event {
                    WindowEvent::KeyboardInput { .. } => overlay.wants_keyboard(),
                    WindowEvent::MouseInput { .. } => c || overlay.wants_pointer(),
                    _ => c,
                };
            if repaint {
                window.request_redraw();
            }
        }

        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if let Some(r) = &mut self.renderer {
                    r.resize(size.width, size.height);
                }
                self.app.set_screen(size.width, size.height);
                self.update_upscale();
                self.redraw();
            }
            WindowEvent::RedrawRequested => self.render(),
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::KeyboardInput { event, .. } if !consumed => self.on_key(event_loop, &event),
            WindowEvent::MouseWheel { delta, .. } if !consumed && self.ui.menu_at.is_none() => {
                // Wheel down = next image.
                let notches = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y as f64,
                    MouseScrollDelta::PixelDelta(p) => {
                        self.scroll_accum += p.y / PIXELS_PER_NOTCH;
                        let whole = self.scroll_accum.trunc();
                        self.scroll_accum -= whole;
                        whole
                    }
                };
                if notches != 0.0 {
                    self.on_wheel(notches);
                }
            }
            // Middle click: quit.
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Middle, .. } if !consumed => {
                event_loop.exit();
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Right, .. } if !consumed => {
                self.open_menu();
            }
            WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => match state {
                ElementState::Pressed if !consumed => {
                    // A click outside the menu closes it, without counting towards a double click.
                    if self.ui.close_popups() {
                        self.last_click = None;
                        self.redraw();
                        return;
                    }
                    let now = Instant::now();
                    if let Some((t, pos)) = self.last_click {
                        let dist = ((pos.x - self.cursor.x).powi(2) + (pos.y - self.cursor.y).powi(2)).sqrt();
                        if now.duration_since(t) <= DOUBLE_CLICK_TIME && dist <= DOUBLE_CLICK_DIST {
                            event_loop.exit();
                            return;
                        }
                    }
                    self.last_click = Some((now, self.cursor));
                    self.dragging = true;
                }
                ElementState::Pressed => {}
                ElementState::Released => self.dragging = false,
            },
            WindowEvent::CursorMoved { position, .. } => {
                if self.dragging {
                    let now = Instant::now();
                    if let Some(prev) = self.last_drag_move.replace(now) {
                        let gap = now - prev;
                        if gap > Duration::from_millis(25) && gap < Duration::from_secs(1) {
                            cache::trace(format_args!("pan : mouvement souris reçu en retard ({gap:?})"));
                        }
                    }
                    let (dx, dy) = (position.x - self.cursor.x, position.y - self.cursor.y);
                    self.app.pan(dx as f32, dy as f32);
                    self.redraw();
                    // A drag is not the first click of a double click.
                    if let Some((_, start)) = self.last_click
                        && ((start.x - position.x).abs() > DOUBLE_CLICK_DIST
                            || (start.y - position.y).abs() > DOUBLE_CLICK_DIST)
                    {
                        self.last_click = None;
                    }
                }
                self.cursor = position;
            }
            _ => {}
        }
    }
}

fn register_types(register: bool, exts: &[&str]) -> std::io::Result<()> {
    if register { platform::register_file_types(exts) } else { platform::unregister_file_types(exts) }
}

fn main() {
    cache::trace(format_args!("démarrage (réglages : {:?})", platform::user_data_dir()));
    let args = parse_args();

    // `--register` / `--unregister`: file association, without opening a window.
    if let Some(register) = args.register {
        let exts = cache::decoder::supported_extensions();
        match register_types(register, &exts) {
            Ok(()) => println!("{} : {} extensions", if register { "Associé" } else { "Dissocié" }, exts.len()),
            Err(e) => {
                eprintln!("Échec : {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    // Single instance: if YannSee is already running, hand it the file and stop.
    let Some(_instance) = platform::acquire_single_instance() else {
        platform::send_to_running_instance(args.image.as_deref());
        return;
    };
    // The UI thread runs ahead of decoding (smooth pan during preloading).
    platform::raise_current_thread();

    // config.toml: a few bytes read before the window is created.
    let config = Config::load();
    let event_loop = match EventLoop::<LoaderEvent>::with_user_event().build() {
        Ok(el) => el,
        Err(e) => {
            eprintln!("boucle d'événements impossible : {e}");
            std::process::exit(1);
        }
    };
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();
    let open_proxy = proxy.clone();
    platform::serve_open_requests(move |path| {
        let _ = open_proxy.send_event(LoaderEvent::OpenFile(path));
    });
    let mut viewer = Viewer::new(args, config, proxy);
    if let Err(e) = event_loop.run_app(&mut viewer) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

/// Win32 handle of the window (work area of its monitor).
fn hwnd(window: &Window) -> Option<isize> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}
