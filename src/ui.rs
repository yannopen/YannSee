//! Minimal overlay (egui): HUD, Basket badge, context menu, settings and
//! short messages.
//!
//! egui is only initialised when first needed (Tab key, Ctrl+B, right click):
//! it costs nothing at startup.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::{Align2, Color32, Context, CornerRadius, Frame, Id, Margin, Order, Pos2, RichText, Vec2};
use winit::window::Window;

use crate::config::{Config, MAX_RAM_MB, MIN_RAM_MB};
use crate::keys::{Action, Chord, Keymap};
use crate::reimagine::{self, AiConfig, Style};

/// egui primitives ready to be drawn by the renderer.
pub struct EguiFrame {
    pub primitives: Vec<egui::ClippedPrimitive>,
    pub textures: egui::TexturesDelta,
    pub pixels_per_point: f32,
}

/// egui context + winit binding.
pub struct Overlay {
    ctx: Context,
    state: egui_winit::State,
}

impl Overlay {
    pub fn new(window: &Window, max_texture_side: usize) -> Self {
        let ctx = Context::default();
        ctx.set_visuals(egui::Visuals::dark());
        let state = egui_winit::State::new(
            ctx.clone(),
            egui::ViewportId::ROOT,
            window,
            Some(window.scale_factor() as f32),
            None,
            Some(max_texture_side),
        );
        Self { ctx, state }
    }

    /// Passes an event to egui. `true` if egui consumed it (click on the menu…).
    pub fn on_window_event(&mut self, window: &Window, event: &winit::event::WindowEvent) -> (bool, bool) {
        let r = self.state.on_window_event(window, event);
        (r.consumed, r.repaint)
    }

    /// egui expects keyboard input (settings text field).
    pub fn wants_keyboard(&self) -> bool {
        self.ctx.egui_wants_keyboard_input()
    }

    pub fn wants_pointer(&self) -> bool {
        self.ctx.egui_wants_pointer_input() || self.ctx.egui_is_using_pointer()
    }

    /// Runs one UI pass. Returns the primitives and `true` if egui wants another
    /// frame right away (animation, hover…).
    pub fn run(&mut self, window: &Window, ui: impl FnMut(&Context)) -> (EguiFrame, bool) {
        let input = self.state.take_egui_input(window);
        let out = self.ctx.run_pass(input, ui);
        self.state.handle_platform_output(window, out.platform_output);
        let repaint = out.viewport_output.get(&egui::ViewportId::ROOT).is_some_and(|v| v.repaint_delay.is_zero());
        let primitives = self.ctx.tessellate(out.shapes, out.pixels_per_point);
        (EguiFrame { primitives, textures: out.textures_delta, pixels_per_point: out.pixels_per_point }, repaint)
    }
}

/// What the UI asks the application to do.
#[derive(Debug, Clone, PartialEq)]
pub enum UiAction {
    ToggleImageBasket,
    ToggleSpectrum,
    ToggleNegative,
    ToggleWindowed,
    SetFit(crate::config::FitMode),
    SetUpscale(crate::config::UpscaleModel),
    ToggleKeepZoom,
    ToggleRememberPage,
    /// Answer to the resume prompt: go to the remembered page, or stay at the first.
    Resume(bool),
    CopyBasket,
    ClearBasket,
    SelectLut,
    DisableLut,
    OpenSettings,
    SaveSettings(Config, Keymap),
    ExposureReset,
    /// AI redraw: start, stop, original / redrawn, save the result.
    Redraw(Style),
    /// Window where details are typed to guide the AI redraw.
    OpenNote,
    RedrawCancel,
    RedrawToggle,
    RedrawSave,
    /// AI window: open, close, pick the folder or a checkpoint, save the choice, install.
    OpenAi,
    CloseAi,
    AiPickFolder,
    AiPickCheckpoint,
    AiConfig(AiConfig),
    AiInstall,
    AiStopInstall,
    RegisterFileTypes,
    UnregisterFileTypes,
}

/// UI state (outside egui).
#[derive(Default)]
pub struct UiState {
    pub hud: bool,
    /// Context menu open at this position (egui points).
    pub menu_at: Option<Pos2>,
    /// Settings window open, with the value being edited (MB).
    pub settings: Option<Config>,
    /// Shortcuts being edited in the settings window.
    pub keys: Keymap,
    /// Waiting for the key press of a new shortcut (action, chord replaced or `None`: added).
    pub capture: Option<(Action, Option<usize>)>,
    /// What the last assignment took from another action.
    pub key_note: Option<String>,
    pub toast: Option<(String, Instant)>,
    /// Basket copy in progress.
    pub copy: Option<CopyState>,
    /// Comic just reopened: offer to resume at the remembered page.
    pub resume: Option<ResumePrompt>,
    /// AI window open: settings and what the folder contains.
    pub ai: Option<(AiConfig, reimagine::Status)>,
    /// AI redraw or installation in progress (share done, text), drawn even without the menu.
    pub ai_busy: Option<AiBusy>,
    /// Image whose details for the AI redraw are being typed (window open).
    pub note_for: Option<PathBuf>,
    /// Details typed for each image, kept until YannSee closes.
    pub notes: HashMap<PathBuf, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AiBusy {
    pub value: f32,
    pub text: String,
    /// Installation (otherwise: an image being redrawn).
    pub install: bool,
}

/// Question shown when a comic already read is reopened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumePrompt {
    pub album: String,
    /// Remembered page (1-based) and number of pages.
    pub page: u32,
    pub total: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyState {
    /// Folder picker dialog open.
    Choosing,
    Running {
        done: usize,
        total: usize,
    },
}

pub const TOAST_DURATION: Duration = Duration::from_millis(2500);

impl UiState {
    pub fn toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    /// Should the toast still be shown?
    pub fn toast_active(&self) -> bool {
        self.toast.as_ref().is_some_and(|(_, t)| t.elapsed() < TOAST_DURATION)
    }

    /// Is there an overlay to draw?
    pub fn needs_overlay(&self, in_basket: bool) -> bool {
        self.hud
            || self.menu_at.is_some()
            || self.settings.is_some()
            || self.resume.is_some()
            || self.ai.is_some()
            || self.note_for.is_some()
            || self.ai_busy.is_some()
            || self.toast_active()
            || self.copy.is_some()
            || in_basket
    }

    pub fn open_settings(&mut self, config: Config, keys: Keymap) {
        self.settings = Some(config);
        self.keys = keys;
        self.capture = None;
        self.key_note = None;
    }

    /// Answer to a capture. A chord used elsewhere moves here, and the window says so.
    pub fn assign_key(&mut self, action: Action, slot: Option<usize>, chord: Chord) {
        let label = chord.label();
        let from = self.keys.assign(action, slot, chord);
        self.key_note = from.map(|a| format!("« {label} » retiré de : {}", a.label()));
    }

    /// Closes menu / settings. `true` if there was something to close.
    pub fn close_popups(&mut self) -> bool {
        let had = self.menu_at.is_some()
            || self.settings.is_some()
            || self.resume.is_some()
            || self.ai.is_some()
            || self.note_for.is_some();
        self.menu_at = None;
        self.settings = None;
        self.capture = None;
        self.resume = None;
        self.ai = None;
        self.note_for = None;
        had
    }
}

/// Information shown by the HUD and the badge.
pub struct Info {
    pub name: String,
    pub index: Option<(usize, usize)>,
    pub full_size: Option<(u32, u32)>,
    pub source: &'static str,
    pub linear: bool,
    pub showing_full: bool,
    pub lut: Option<String>,
    pub zoom_pct: f32,
    pub cache_fit: (usize, usize),
    pub cache_full: (usize, usize),
    pub max_ram_mb: u32,
    pub basket_count: usize,
    pub in_basket: bool,
    /// Single-channel image: (min, max) range of its values.
    pub mono: Option<(f32, f32)>,
    /// Range spread by the spectrum mode (displayed image).
    pub range: Option<(f32, f32)>,
    /// Spectrum mode requested (S key).
    pub spectrum: bool,
    /// Negative mode requested (I key).
    pub negative: bool,
    /// Windowed mode (instead of full screen).
    pub windowed: bool,
    /// Keyboard shortcuts (shown in the menu).
    pub keys: std::sync::Arc<Keymap>,
    /// Exposure of linear images (stops).
    pub exposure: f32,
    /// Fit mode (whole page, width, height).
    pub fit: crate::config::FitMode,
    /// AI upscaling choice, which choices can be used (module files present), and its state.
    /// Keep zoom level and remember the last comic page (right-click menu).
    pub keep_zoom: bool,
    pub remember_page: bool,
    pub upscale: crate::config::UpscaleModel,
    /// The current image is a page of a comic archive (AI upscaling applies to these only).
    pub comic: bool,
    pub upscale_available: [bool; 3],
    pub upscale_state: Option<String>,
    /// AI redraw of the current image: style, finished, on screen.
    pub redrawn: Option<(Style, bool, bool)>,
}

const PANEL: Color32 = Color32::from_rgba_premultiplied(0, 0, 0, 170);
const TEXT: Color32 = Color32::from_gray(210);
const DIM: Color32 = Color32::from_gray(140);
const GOLD: Color32 = Color32::from_rgb(240, 196, 64);

fn panel() -> Frame {
    Frame::new().fill(PANEL).corner_radius(CornerRadius::same(4)).inner_margin(Margin::symmetric(10, 6))
}

fn mb(bytes: usize) -> String {
    format!("{} Mo", bytes >> 20)
}

/// Draws the UI and returns the requested actions.
pub fn draw(ctx: &Context, st: &mut UiState, info: &Info) -> Vec<UiAction> {
    let mut actions = Vec::new();

    // --- HUD (top left) -------------------------------------------------------
    if st.hud {
        egui::Area::new(Id::unique("hud"))
            .anchor(Align2::LEFT_TOP, Vec2::new(16.0, 16.0))
            .interactable(false)
            .order(Order::Foreground)
            .show(ctx, |ui| {
                panel().show(ui, |ui| {
                    let line = |ui: &mut egui::Ui, label: &str, value: String| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(format!("{label:<9}")).monospace().color(DIM));
                            ui.label(RichText::new(value).monospace().color(TEXT));
                        });
                    };
                    let pos = info.index.map(|(i, n)| format!("  [{}/{}]", i + 1, n)).unwrap_or_default();
                    line(ui, "Fichier", format!("{}{pos}", info.name));
                    if let Some((w, h)) = info.full_size {
                        let mp = w as f64 * h as f64 / 1e6;
                        line(ui, "Taille", format!("{w} × {h}  ({mp:.1} Mpx)  zoom {:.0} %", info.zoom_pct));
                    }
                    let space = if info.linear { "linéaire Rec.709 (f16)" } else { "sRGB 8 bits" };
                    line(ui, "Couleur", format!("{} — {space}", info.source));
                    let lut = match (&info.lut, info.linear) {
                        (Some(name), true) => format!("{name} (active)"),
                        (Some(name), false) => format!("{name} (inactive : image SDR)"),
                        (None, _) => "aucune".into(),
                    };
                    line(ui, "LUT", lut);
                    if info.linear && info.exposure != 0.0 {
                        line(ui, "Expo", format!("{:+.1} EV", info.exposure));
                    }
                    if let Some(state) = &info.upscale_state {
                        line(ui, "IA", state.clone());
                    }
                    if let Some((lo, hi)) = info.mono {
                        let mode = if info.spectrum { "spectre" } else { "noir et blanc" };
                        line(ui, "Canal", format!("monocanal, valeurs {lo:.4} → {hi:.4} · {mode}"));
                    } else if let (true, Some((lo, hi))) = (info.spectrum, info.range) {
                        line(ui, "Spectre", format!("moyenne R, V, B, {lo:.4} → {hi:.4}"));
                    }
                    if info.negative {
                        let then = if info.spectrum { ", puis spectre" } else { "" };
                        line(ui, "Filtre", format!("négatif{then}"));
                    }
                    line(
                        ui,
                        "Cache",
                        format!(
                            "écran {} ({} img) · pleine déf {} ({} img) · max {} Mo{}",
                            mb(info.cache_fit.0),
                            info.cache_fit.1,
                            mb(info.cache_full.0),
                            info.cache_full.1,
                            info.max_ram_mb,
                            if info.showing_full { "" } else { " · affichage : version écran" }
                        ),
                    );
                    line(ui, "Basket", format!("{} image(s)", info.basket_count));
                });
            });
    }

    // --- Basket badge (top right) --------------------------------------------------
    if info.in_basket || st.copy.is_some() {
        egui::Area::new(Id::unique("basket"))
            .anchor(Align2::RIGHT_TOP, Vec2::new(-16.0, 16.0))
            .interactable(false)
            .order(Order::Foreground)
            .show(ctx, |ui| {
                panel().show(ui, |ui| {
                    if info.in_basket {
                        ui.horizontal(|ui| {
                            let (dot, _) = ui.allocate_exact_size(Vec2::splat(10.0), egui::Sense::hover());
                            ui.painter().circle_filled(dot.center(), 4.5, GOLD);
                            ui.label(RichText::new(format!("Basket · {}", info.basket_count)).color(GOLD).strong());
                        });
                    }
                    match st.copy {
                        Some(CopyState::Choosing) => {
                            ui.label(RichText::new("Copy Basket : choix du dossier…").color(TEXT));
                        }
                        Some(CopyState::Running { done, total }) => {
                            ui.label(RichText::new(format!("Copie {done}/{total}…")).color(TEXT));
                        }
                        None => {}
                    }
                });
            });
    }

    // --- Short message (bottom centre) -------------------------------------------------
    if let Some((msg, _)) = st.toast.as_ref().filter(|_| st.toast_active()) {
        egui::Area::new(Id::unique("toast"))
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -32.0))
            .interactable(false)
            .order(Order::Foreground)
            .show(ctx, |ui| {
                panel().show(ui, |ui| ui.label(RichText::new(msg).color(TEXT)));
            });
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    // --- Context menu (right click) ------------------------------------------------
    if let Some(pos) = st.menu_at {
        let n = info.basket_count;
        let mut spectrum_clicked = false;
        let mut negative_clicked = false;
        let mut windowed_clicked = false;
        let mut fit_clicked = None;
        let mut upscale_clicked = None;
        let mut keep_zoom_clicked = false;
        let mut remember_clicked = false;
        let resp =
            egui::Area::new(Id::unique("context-menu")).fixed_pos(pos).order(Order::Foreground).show(ctx, |ui| {
                Frame::menu(ui.style()).show(ui, |ui| {
                    ui.set_min_width(240.0);
                    let mut pick = |ui: &mut egui::Ui, enabled: bool, label: String, action: UiAction| {
                        if ui.add_enabled(enabled, egui::Button::new(label).frame(false)).clicked() {
                            actions.push(action);
                        }
                    };
                    let hint = |a: Action| info.keys.hint(a);
                    let toggle = if info.in_basket { "Remove image from Basket" } else { "Add image to Basket" };
                    pick(
                        ui,
                        info.full_size.is_some(),
                        format!("{toggle}{}", hint(Action::Basket)),
                        UiAction::ToggleImageBasket,
                    );
                    let mut on = info.spectrum;
                    if ui.checkbox(&mut on, format!("Spectrum mode{}", hint(Action::Spectrum))).changed() {
                        spectrum_clicked = true;
                    }
                    let mut neg = info.negative;
                    if ui.checkbox(&mut neg, format!("Negative mode{}", hint(Action::Negative))).changed() {
                        negative_clicked = true;
                    }
                    let mut windowed = info.windowed;
                    if ui.checkbox(&mut windowed, format!("Windowed mode{}", hint(Action::Windowed))).changed() {
                        windowed_clicked = true;
                    }
                    use crate::config::FitMode;
                    for (mode, label) in [(FitMode::Width, "Fit width"), (FitMode::Height, "Fit height")] {
                        let mut on = info.fit == mode;
                        if ui.checkbox(&mut on, label).changed() {
                            fit_clicked = Some(mode);
                        }
                    }
                    if info.linear && info.exposure != 0.0 {
                        let label = format!("Reset exposure ({:+.1} EV)", info.exposure);
                        pick(ui, true, label, UiAction::ExposureReset);
                    }
                    let mut keep = info.keep_zoom;
                    if ui.checkbox(&mut keep, "Keep zoom level").changed() {
                        keep_zoom_clicked = true;
                    }
                    let mut remember = info.remember_page;
                    if ui.checkbox(&mut remember, "Remember last page (comics)").changed() {
                        remember_clicked = true;
                    }
                    // Comic pages only: nothing to choose for an ordinary image.
                    if info.comic {
                        ui.separator();
                        ui.label(RichText::new("AI upscale (> 100 %)").color(DIM));
                        use crate::config::UpscaleModel;
                        let choices = [
                            (UpscaleModel::Off, "Off"),
                            (UpscaleModel::General, "General x4v3"),
                            (UpscaleModel::Anime, "Anime 6B"),
                        ];
                        for (i, (model, label)) in choices.into_iter().enumerate() {
                            let radio = egui::RadioButton::new(info.upscale == model, label);
                            if ui
                                .add_enabled(info.upscale_available[i], radio)
                                .on_disabled_hover_text("yannsee_upscale.dll ou fichier du modèle absent")
                                .clicked()
                            {
                                upscale_clicked = Some(model);
                            }
                        }
                    }
                    ui.separator();
                    ui.label(RichText::new("AI redraw").color(DIM));
                    let idle = st.ai_busy.is_none() && info.full_size.is_some();
                    for style in [Style::Photo, Style::Cg] {
                        let again = info.redrawn.is_some_and(|(s, _, _)| s == style);
                        let label = format!("{}{}", style.label(), if again { "  (another version)" } else { "" });
                        pick(ui, idle, label, UiAction::Redraw(style));
                    }
                    pick(ui, info.full_size.is_some(), "Prompt…".into(), UiAction::OpenNote);
                    if let Some((_, finished, shown)) = info.redrawn {
                        let label = if shown { "Show original" } else { "Show AI version" };
                        pick(ui, true, label.into(), UiAction::RedrawToggle);
                        pick(ui, finished, "Save AI version as…".into(), UiAction::RedrawSave);
                    }
                    pick(ui, true, "AI settings…".into(), UiAction::OpenAi);
                    ui.separator();
                    pick(
                        ui,
                        n > 0 && st.copy.is_none(),
                        format!("Copy Basket to Folder…  ({n})"),
                        UiAction::CopyBasket,
                    );
                    pick(ui, n > 0, "Clear Basket".into(), UiAction::ClearBasket);
                    ui.separator();
                    pick(ui, true, "Select Color LUT (.vlut)…".into(), UiAction::SelectLut);
                    if info.lut.is_some() {
                        pick(ui, true, "Disable LUT".into(), UiAction::DisableLut);
                    }
                    ui.separator();
                    pick(ui, true, "Settings (Max RAM Cache)…".into(), UiAction::OpenSettings);
                });
            });
        if spectrum_clicked {
            actions.push(UiAction::ToggleSpectrum);
        }
        if negative_clicked {
            actions.push(UiAction::ToggleNegative);
        }
        if keep_zoom_clicked {
            actions.push(UiAction::ToggleKeepZoom);
        }
        if remember_clicked {
            actions.push(UiAction::ToggleRememberPage);
        }
        if let Some(model) = upscale_clicked {
            actions.push(UiAction::SetUpscale(model));
        }
        if let Some(mode) = fit_clicked {
            actions.push(UiAction::SetFit(mode));
        }
        if windowed_clicked {
            actions.push(UiAction::ToggleWindowed);
        }
        // Closing: picking an entry here; left click elsewhere or Escape (main.rs).
        let _ = resp;
        if !actions.is_empty() {
            st.menu_at = None;
        }
    }

    // --- AI redraw or installation in progress (bottom right) ---------------------------------------
    if let Some(busy) = &st.ai_busy {
        egui::Area::new(Id::unique("ai-busy"))
            .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-16.0, -16.0))
            .order(Order::Foreground)
            .show(ctx, |ui| {
                panel().show(ui, |ui| {
                    ui.set_width(280.0);
                    ui.label(RichText::new(&busy.text).color(TEXT));
                    ui.add(egui::ProgressBar::new(busy.value).show_percentage());
                    if ui.button("Arrêter").clicked() {
                        actions.push(if busy.install { UiAction::AiStopInstall } else { UiAction::RedrawCancel });
                    }
                });
            });
    }

    // --- AI settings: folder, installation, checkpoint ------------------------------------------------
    if let Some((config, status)) = &st.ai {
        ai_window(ctx, config, status, st.ai_busy.as_ref().is_some_and(|b| b.install), &mut actions);
    }

    // --- AI redraw: details typed by the user ------------------------------------------------
    note_window(ctx, st, info, &mut actions);

    // --- Resume reading (comic reopened) ------------------------------------------------
    if let Some(r) = st.resume.clone() {
        egui::Window::new("Reprendre la lecture")
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(&r.album);
                ui.label(format!("Vous étiez à la page {} sur {}.", r.page, r.total));
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button(format!("Reprendre page {}", r.page)).clicked() {
                        actions.push(UiAction::Resume(true));
                    }
                    if ui.button("Depuis le début").clicked() {
                        actions.push(UiAction::Resume(false));
                    }
                });
            });
    }

    // --- Settings -------------------------------------------------------------------------
    if let Some(mut cfg) = st.settings {
        let mut close = false;
        egui::Window::new("Settings")
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label("Budget RAM total du cache d'images :");
                ui.add(
                    egui::DragValue::new(&mut cfg.max_ram_mb)
                        .range(MIN_RAM_MB..=MAX_RAM_MB)
                        .speed(32)
                        .suffix(" Mo"),
                );
                ui.label(
                    RichText::new(format!(
                        "{} Mo pour les versions écran, {} Mo pour la pleine définition.",
                        cfg.max_ram_mb / 2,
                        cfg.max_ram_mb - cfg.max_ram_mb / 2
                    ))
                    .color(DIM),
                );
                ui.separator();
                ui.checkbox(
                    &mut cfg.select_in_explorer,
                    "À la fermeture, sélectionner la dernière image vue dans l'Explorateur",
                );
                ui.label(RichText::new("Enregistré dans %APPDATA%\\YannSee\\config.toml.").color(DIM));
                ui.separator();
                ui.label("Fichiers images dans Windows :");
                ui.horizontal(|ui| {
                    if ui.button("Associer à YannSee (icône)").clicked() {
                        actions.push(UiAction::RegisterFileTypes);
                    }
                    if ui.button("Retirer").clicked() {
                        actions.push(UiAction::UnregisterFileTypes);
                    }
                });
                ui.label(
                    RichText::new(
                        "Windows demande ensuite de confirmer une fois YannSee comme application par défaut (« Ouvrir avec » ou Paramètres > Applications par défaut).",
                    )
                    .color(DIM),
                );
                ui.separator();
                shortcuts_section(ui, st);
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Enregistrer").clicked() {
                        actions.push(UiAction::SaveSettings(cfg, st.keys.clone()));
                        close = true;
                    }
                    if ui.button("Annuler").clicked() {
                        close = true;
                    }
                });
            });
        st.settings = if close { None } else { Some(cfg) };
        if close {
            st.capture = None;
        }
    }

    actions
}

/// Settings: list of the shortcuts, each one replaceable, removable, with "+" to add one.
fn shortcuts_section(ui: &mut egui::Ui, st: &mut UiState) {
    egui::CollapsingHeader::new("Raccourcis clavier").show(ui, |ui| {
        ui.label(
            RichText::new("Cliquez sur une touche pour la changer, sur + pour en ajouter une, sur × pour la retirer.")
                .color(DIM),
        );
        egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
            egui::Grid::new("shortcuts").num_columns(2).striped(true).show(ui, |ui| {
                for action in Action::all() {
                    ui.label(action.label());
                    ui.horizontal(|ui| {
                        let chords: Vec<String> = st.keys.list(action).iter().map(Chord::label).collect();
                        for (i, label) in chords.iter().enumerate() {
                            let waiting = st.capture == Some((action, Some(i)));
                            let text = if waiting { "Appuyez…" } else { label.as_str() };
                            if ui.selectable_label(waiting, RichText::new(text).monospace()).clicked() {
                                st.capture = Some((action, Some(i)));
                            }
                            if ui.small_button("×").clicked() {
                                st.keys.remove(action, i);
                                st.capture = None;
                            }
                        }
                        let waiting = st.capture == Some((action, None));
                        if ui.selectable_label(waiting, if waiting { "Appuyez…" } else { "+" }).clicked() {
                            st.capture = Some((action, None));
                        }
                    });
                    ui.end_row();
                }
            });
        });
        if let Some(note) = &st.key_note {
            ui.label(RichText::new(note).color(DIM));
        }
        if ui.button("Rétablir les raccourcis d'origine").clicked() {
            st.keys = Keymap::default();
            st.capture = None;
            st.key_note = None;
        }
    });
}

/// Window where the user guides the AI redraw. The text stays with the image until YannSee closes.
fn note_window(ctx: &Context, st: &mut UiState, info: &Info, actions: &mut Vec<UiAction>) {
    let Some(path) = st.note_for.clone() else { return };
    // The text field takes the keyboard: Escape would only leave the field.
    let mut close = ctx.input(|i| i.key_pressed(egui::Key::Escape));
    let idle = st.ai_busy.is_none() && info.full_size.is_some();
    let note = st.notes.entry(path).or_default();
    egui::Window::new("AI redraw — précisions")
        .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -24.0))
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            ui.set_width(560.0);
            let field = egui::TextEdit::multiline(note)
                .id_salt("ai-note")
                .desired_rows(4)
                .desired_width(f32::INFINITY)
                .hint_text("case 5 : l'animal est un léopard à taches noires");
            let field = ui.add(field);
            if ctx.memory(|m| m.focused().is_none()) && !close {
                field.request_focus();
            }
            let help = "Dites ce qu'il faut voir (pas ce qu'il ne faut pas : « pas un tigre » attire le tigre), une \
                        consigne par ligne. « case 5 : … » (ou « cases 2, 5 : … ») ne vaut que pour ces cases, \
                        comptées dans le sens de lecture : si l'image est déjà redessinée, elles \
                        seules sont refaites. Sans numéro, la consigne vaut pour toute l'image, qui est refaite.";
            ui.label(RichText::new(help).color(DIM));
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                for style in [Style::Photo, Style::Cg] {
                    if ui.add_enabled(idle, egui::Button::new(format!("Redessiner en {}", style.label()))).clicked() {
                        actions.push(UiAction::Redraw(style));
                        close = true;
                    }
                }
                if ui.button("Effacer").clicked() {
                    note.clear();
                }
                close |= ui.button("Fermer").clicked();
            });
        });
    if close {
        st.note_for = None;
    }
    st.notes.retain(|p, n| !n.trim().is_empty() || st.note_for.as_ref() == Some(p));
}

fn gb(bytes: u64) -> String {
    format!("{:.1} Go", bytes as f64 / 1e9).replace('.', ",")
}

/// AI window. Nothing is downloaded before a click on the button that gives the size.
fn ai_window(
    ctx: &Context,
    config: &AiConfig,
    status: &reimagine::Status,
    installing: bool,
    actions: &mut Vec<UiAction>,
) {
    egui::Window::new("AI redraw — réglages")
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            ui.set_max_width(520.0);
            ui.label("Redessine l'image en photo ou en image de synthèse, avec Qwen-Image-Edit ou SDXL.");
            ui.label(RichText::new("Carte NVIDIA nécessaire (8 Go de mémoire vidéo ou plus).").color(DIM));
            ui.separator();
            ui.label("Dossier de ComfyUI et des modèles :");
            ui.horizontal(|ui| {
                let shown = config.folder.as_ref().map_or("(aucun)".into(), |f| f.display().to_string());
                ui.label(RichText::new(shown).monospace());
                if ui.add_enabled(!installing, egui::Button::new("Choisir…")).clicked() {
                    actions.push(UiAction::AiPickFolder);
                }
            });
            if config.folder.is_some() {
                ui.label(match &status.program {
                    Some((comfy, _)) => format!("ComfyUI trouvé : {}", comfy.display()),
                    None => "ComfyUI absent de ce dossier : il sera installé (avec Python et PyTorch).".into(),
                });
                for m in status.missing.iter().filter(|_| !status.ready()) {
                    ui.label(RichText::new(format!("À télécharger : {}, {}", m.label, gb(m.bytes))).color(DIM));
                }
                if status.ready() {
                    ui.label(RichText::new("Prêt : clic droit sur une image, Photo ou CG.").color(GOLD));
                } else {
                    let (down, disk) = status.to_install();
                    let fits = status.free.is_none_or(|f| f > disk + disk / 20);
                    let free = status.free.map(|f| format!(", libre : {}", gb(f))).unwrap_or_default();
                    ui.label(format!("Place nécessaire : {}{free}", gb(disk)));
                    let label = format!("Télécharger et installer ({})", gb(down));
                    if ui
                        .add_enabled(fits && !installing, egui::Button::new(label))
                        .on_disabled_hover_text(if installing { "Installation en cours" } else { "Pas assez de place" })
                        .clicked()
                    {
                        actions.push(UiAction::AiInstall);
                    }
                }
            } else {
                ui.label(
                    RichText::new("Un ComfyUI déjà installé est utilisé tel quel. Sinon, choisissez un dossier vide.")
                        .color(DIM),
                );
            }
            ui.separator();
            ui.label("Modèle :");
            let name = |p: &std::path::Path| p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let current = config.checkpoint.as_ref().map_or("Automatique".into(), |p| name(p));
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt("checkpoint").width(320.0).selected_text(current).show_ui(ui, |ui| {
                    let mut choice = config.checkpoint.clone();
                    ui.selectable_value(&mut choice, None, "Automatique");
                    for p in status.qwen.iter().chain(&status.checkpoints) {
                        ui.selectable_value(&mut choice, Some(p.clone()), name(p));
                    }
                    if choice != config.checkpoint {
                        actions.push(UiAction::AiConfig(AiConfig { checkpoint: choice, ..config.clone() }));
                    }
                });
                if ui.button("Autre fichier…").clicked() {
                    actions.push(UiAction::AiPickCheckpoint);
                }
            });
            ui.label(
                RichText::new(
                    "Automatique : Qwen-Image-Edit s'il est là (le plus fidèle au dessin), sinon une variante photo de SDXL.",
                )
                .color(DIM),
            );
            ui.add_space(6.0);
            if ui.button("Fermer").clicked() {
                actions.push(UiAction::CloseAi);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, PointerButton, RawInput, Rect};

    fn info(redrawn: Option<(Style, bool, bool)>) -> Info {
        Info {
            name: "page.jpg".into(),
            index: None,
            full_size: Some((1000, 1500)),
            source: "JPEG",
            linear: false,
            showing_full: false,
            lut: None,
            zoom_pct: 100.0,
            cache_fit: (0, 0),
            cache_full: (0, 0),
            max_ram_mb: 2048,
            basket_count: 0,
            in_basket: false,
            mono: None,
            range: None,
            spectrum: false,
            negative: false,
            windowed: true,
            keys: Default::default(),
            exposure: 0.0,
            fit: Default::default(),
            keep_zoom: false,
            remember_page: true,
            upscale: Default::default(),
            comic: false,
            upscale_available: [true, false, false],
            upscale_state: None,
            redrawn,
        }
    }

    /// Draws the UI without a window, clicks on the text `label` and returns the actions.
    /// `None` if this text is not on screen.
    fn click(st: &mut UiState, info: &Info, label: &str) -> Option<Vec<UiAction>> {
        let ctx = Context::default();
        let mut frame = |events: Vec<Event>| {
            let screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 1000.0)));
            let mut actions = Vec::new();
            let mut out = ctx.run_pass(RawInput { screen_rect, events, ..Default::default() }, |ctx| {
                actions.extend(draw(ctx, st, info));
            });
            out.textures_delta.clear();
            (actions, out.shapes)
        };
        frame(vec![]);
        let (_, shapes) = frame(vec![]);
        let at = shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Text(t) if t.galley.text().starts_with(label) => Some(t.pos + t.galley.size() / 2.0),
            _ => None,
        })?;
        let button = |pressed| Event::PointerButton {
            pos: at,
            button: PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(vec![Event::PointerMoved(at)]);
        let mut actions = frame(vec![button(true)]).0;
        actions.extend(frame(vec![button(false)]).0);
        Some(actions)
    }

    fn menu() -> UiState {
        UiState { menu_at: Some(Pos2::new(20.0, 20.0)), ..Default::default() }
    }

    #[test]
    fn redraw_menu() {
        assert_eq!(click(&mut menu(), &info(None), "Photo"), Some(vec![UiAction::Redraw(Style::Photo)]));
        assert_eq!(click(&mut menu(), &info(None), "CG"), Some(vec![UiAction::Redraw(Style::Cg)]));
        assert_eq!(click(&mut menu(), &info(None), "Show original"), None);
        let done = info(Some((Style::Cg, true, true)));
        assert_eq!(click(&mut menu(), &done, "Show original"), Some(vec![UiAction::RedrawToggle]));
        assert_eq!(click(&mut menu(), &done, "Save AI version"), Some(vec![UiAction::RedrawSave]));
        let hidden = info(Some((Style::Cg, true, false)));
        assert_eq!(click(&mut menu(), &hidden, "Show AI version"), Some(vec![UiAction::RedrawToggle]));
        // Still being drawn: nothing to save, no second request.
        let mut busy = menu();
        busy.ai_busy = Some(AiBusy { value: 0.5, text: "IA CG".into(), install: false });
        assert_eq!(click(&mut busy, &info(Some((Style::Cg, false, true))), "Save AI version"), Some(vec![]));
        assert_eq!(click(&mut busy, &info(None), "Photo"), Some(vec![]));
        assert_eq!(click(&mut busy, &info(None), "Arrêter"), Some(vec![UiAction::RedrawCancel]));
    }

    #[test]
    fn note_window_starts_a_redraw() {
        assert_eq!(click(&mut menu(), &info(None), "Prompt…"), Some(vec![UiAction::OpenNote]));
        let path = PathBuf::from("page.jpg");
        let open = |note: &str| UiState {
            note_for: Some(path.clone()),
            notes: [(path.clone(), note.to_string())].into(),
            ..Default::default()
        };
        let mut st = open("case 5 : un léopard");
        assert_eq!(click(&mut st, &info(None), "Redessiner en CG"), Some(vec![UiAction::Redraw(Style::Cg)]));
        assert!(st.note_for.is_none() && st.notes[&path] == "case 5 : un léopard");
        let mut st = open("x");
        click(&mut st, &info(None), "Effacer");
        assert!(st.note_for.is_some() && st.notes[&path].is_empty());
        click(&mut st, &info(None), "Fermer");
        assert!(st.note_for.is_none() && st.notes.is_empty());
    }

    #[test]
    fn install_needs_a_click_and_enough_space() {
        let config = AiConfig { folder: Some("D:\\IA".into()), checkpoint: None };
        let state = |free| {
            let status = reimagine::Status { free: Some(free), ..reimagine::inspect(&AiConfig::default()) };
            UiState { ai: Some((config.clone(), status)), ..Default::default() }
        };
        let label = "Télécharger et installer (13,3 Go)";
        assert_eq!(click(&mut state(100 << 30), &info(None), label), Some(vec![UiAction::AiInstall]));
        assert_eq!(click(&mut state(5 << 30), &info(None), label), Some(vec![]));
        assert_eq!(click(&mut state(5 << 30), &info(None), "Choisir…"), Some(vec![UiAction::AiPickFolder]));
    }

    #[test]
    fn shortcut_capture() {
        let mut st = UiState::default();
        st.open_settings(Config::default(), Keymap::default());
        assert!(click(&mut st, &info(None), "Raccourcis clavier").is_some());
        assert_eq!(click(&mut st, &info(None), "Enregistrer").map(|a| a.len()), Some(1));
        assert!(st.settings.is_none());
    }
}
