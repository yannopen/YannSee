//! Global viewer state: file list, current image, zoom/pan.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::config::FitMode;
use crate::renderer::ViewTransform;

/// Factor applied by `+` / `-`.
pub const ZOOM_STEP: f32 = 1.25;
const MIN_SCALE: f32 = 0.01;
const MAX_SCALE: f32 = 64.0;
/// Smooth wheel scrolling: angular frequency of the critically damped spring that moves the
/// image towards its target (rad/s). Speed starts at zero, rises, then fades: ~0.3 s per notch.
const SCROLL_SPRING: f32 = 14.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ZoomMode {
    /// Image fitted to the screen according to `App::fit_mode` (whole page, width or height),
    /// aspect ratio kept (default mode).
    Fit,
    /// Fixed scale: screen pixels per image pixel.
    Manual(f32),
}

pub struct App {
    /// Images of the current folder, natural sort. Empty until the scan arrives.
    pub files: Vec<PathBuf>,
    pub index: Option<usize>,
    /// File currently requested / displayed.
    pub current_path: Option<PathBuf>,
    /// Size of the displayed image (None = nothing on screen).
    pub image_size: Option<(u32, u32)>,
    pub zoom: ZoomMode,
    /// Image point (in image pixels) placed at the centre of the screen.
    pub center: (f32, f32),
    pub screen: (u32, u32),
    /// Windowed mode: Fit never enlarges an image beyond 100 %.
    pub no_upscale: bool,
    /// What Fit adjusts to (right-click menu).
    pub fit_mode: FitMode,
    /// Keep the zoom level (and the area looked at) when changing image.
    pub keep_zoom: bool,
    /// Smooth wheel scrolling: vertical centre the image is moving to, and current speed
    /// (image pixels per second). `None`: at rest.
    scroll_target: Option<f32>,
    scroll_speed: f32,
    /// Selection basket (Ctrl+B), in memory only.
    pub basket: HashSet<PathBuf>,
}

impl App {
    pub fn new(initial: Option<PathBuf>) -> Self {
        Self {
            files: Vec::new(),
            index: None,
            current_path: initial,
            image_size: None,
            zoom: ZoomMode::Fit,
            center: (0.0, 0.0),
            screen: (1, 1),
            no_upscale: false,
            fit_mode: FitMode::Page,
            keep_zoom: false,
            scroll_target: None,
            scroll_speed: 0.0,
            basket: HashSet::new(),
        }
    }

    /// File at `index + delta` (clamped, no wrap-around). `None` if unchanged.
    pub fn step(&mut self, delta: isize) -> Option<PathBuf> {
        let i = self.index? as isize;
        let last = self.files.len() as isize - 1;
        let j = (i + delta).clamp(0, last.max(0));
        if j == i {
            return None;
        }
        self.go_to(j as usize)
    }

    pub fn go_to(&mut self, j: usize) -> Option<PathBuf> {
        if j >= self.files.len() || Some(j) == self.index {
            return None;
        }
        self.index = Some(j);
        let p = self.files[j].clone();
        self.current_path = Some(p.clone());
        Some(p)
    }

    /// Adds or removes the current image from the Basket. Returns `true` if it is in it.
    pub fn toggle_basket(&mut self) -> Option<bool> {
        let p = self.current_path.clone()?;
        if self.basket.remove(&p) {
            Some(false)
        } else {
            self.basket.insert(p);
            Some(true)
        }
    }

    pub fn current_in_basket(&self) -> bool {
        self.current_path.as_ref().is_some_and(|p| self.basket.contains(p))
    }

    /// Basket files in folder order (then the others).
    pub fn basket_sorted(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = self.basket.iter().cloned().collect();
        let pos = |p: &PathBuf| self.files.iter().position(|f| f == p).unwrap_or(usize::MAX);
        v.sort_by_key(pos);
        v
    }

    pub fn last_index(&self) -> usize {
        self.files.len().saturating_sub(1)
    }

    /// New image displayed: back to Fit mode, horizontally centred; vertically at the top of the
    /// image, or at its bottom (`from_bottom`: arriving backwards, scrolling up from the next page).
    ///
    /// With `keep_zoom`, a manual zoom level is kept: same area of the image (proportionally),
    /// except for comic pages (`reading`), which start at their top (or bottom).
    pub fn on_image_shown(&mut self, width: u32, height: u32, from_bottom: bool, reading: bool) {
        let kept = match (self.keep_zoom, self.zoom, self.image_size) {
            (true, ZoomMode::Manual(s), Some((pw, ph))) => {
                Some((s, self.center.0 / pw.max(1) as f32, self.center.1 / ph.max(1) as f32))
            }
            _ => None,
        };
        self.image_size = Some((width, height));
        if let Some((s, rx, ry)) = kept {
            self.stop_scroll();
            self.zoom = ZoomMode::Manual(s);
            let (w, h) = (width as f32, height as f32);
            let y = match (reading, from_bottom) {
                (true, true) => h,
                (true, false) => 0.0,
                (false, _) => ry * h,
            };
            self.center = (rx * w, y);
            self.clamp_center();
            return;
        }
        self.zoom = ZoomMode::Fit;
        self.reset_center(from_bottom);
    }

    fn reset_center(&mut self, from_bottom: bool) {
        self.stop_scroll();
        let Some((w, h)) = self.image_size else { return };
        self.center = (w as f32 * 0.5, if from_bottom { h as f32 } else { 0.0 });
        self.clamp_center();
    }

    /// Scale at which the whole image fits on screen (the resolution of the cache's screen
    /// versions: zooming beyond it needs the full resolution).
    pub fn page_scale(&self) -> f32 {
        let Some((w, h)) = self.image_size else { return 1.0 };
        let (sw, sh) = (self.screen.0 as f32, self.screen.1 as f32);
        let s = (sw / w as f32).min(sh / h as f32);
        if self.no_upscale { s.min(1.0) } else { s }
    }

    /// Scale of the Fit mode: whole page, width or height of the screen.
    pub fn fit_scale(&self) -> f32 {
        let Some((w, h)) = self.image_size else { return 1.0 };
        let s = match self.fit_mode {
            FitMode::Page => return self.page_scale(),
            FitMode::Width => self.screen.0 as f32 / w as f32,
            FitMode::Height => self.screen.1 as f32 / h as f32,
        };
        if self.no_upscale { s.min(1.0) } else { s }
    }

    /// Changes the fit mode and goes back to Fit (top of the image).
    pub fn set_fit_mode(&mut self, mode: FitMode) {
        self.fit_mode = mode;
        self.zoom_fit();
    }

    /// Wheel in a comic archive: scrolls the image vertically by `dy` screen pixels (> 0 =
    /// down). Returns `false` when it cannot move that way (edge reached, or the image fits):
    /// it is then time to turn the page.
    pub fn scroll_vertical(&mut self, dy: f32) -> bool {
        let Some((_, h)) = self.image_size else { return false };
        let s = self.scale();
        let view = self.screen.1 as f32;
        if h as f32 * s <= view + 0.5 {
            return false;
        }
        let half = view * 0.5 / s;
        let (top, bottom) = (half, h as f32 - half);
        // Successive notches add up: the edge is judged on where the image is going.
        let from = self.scroll_target.unwrap_or(self.center.1);
        let at_edge = if dy > 0.0 { from >= bottom - 0.01 } else { from <= top + 0.01 };
        if at_edge {
            return false;
        }
        self.scroll_target = Some((from + dy / s).clamp(top, bottom));
        true
    }

    /// Smooth scrolling in progress?
    pub fn is_scrolling(&self) -> bool {
        self.scroll_target.is_some()
    }

    /// Advances the smooth scrolling by `dt` seconds. Returns `true` while it is still moving.
    pub fn animate(&mut self, dt: f32) -> bool {
        let Some(target) = self.scroll_target else { return false };
        // Critically damped spring, in small steps (stable whatever the frame rate).
        let w = SCROLL_SPRING;
        let mut left = dt.clamp(0.0, 0.1);
        while left > 0.0 {
            let h = left.min(0.004);
            let accel = w * w * (target - self.center.1) - 2.0 * w * self.scroll_speed;
            self.scroll_speed += accel * h;
            self.center.1 += self.scroll_speed * h;
            left -= h;
        }
        // At rest once within a quarter of a screen pixel and nearly still.
        let s = self.scale();
        if ((target - self.center.1) * s).abs() < 0.25 && (self.scroll_speed * s).abs() < 5.0 {
            self.center.1 = target;
            self.stop_scroll();
        }
        self.clamp_center();
        self.scroll_target.is_some()
    }

    fn stop_scroll(&mut self) {
        self.scroll_target = None;
        self.scroll_speed = 0.0;
    }

    pub fn scale(&self) -> f32 {
        match self.zoom {
            ZoomMode::Fit => self.fit_scale(),
            ZoomMode::Manual(s) => s,
        }
    }

    /// Zoom centred on the screen (`factor` > 1 = in).
    pub fn zoom_by(&mut self, factor: f32) {
        self.stop_scroll();
        let s = (self.scale() * factor).clamp(MIN_SCALE, MAX_SCALE);
        self.zoom = ZoomMode::Manual(s);
        self.clamp_center();
    }

    /// 100 %: 1 image pixel = 1 screen pixel.
    pub fn zoom_actual(&mut self) {
        self.stop_scroll();
        self.zoom = ZoomMode::Manual(1.0);
        self.clamp_center();
    }

    pub fn zoom_fit(&mut self) {
        self.zoom = ZoomMode::Fit;
        self.reset_center(false);
    }

    /// Mouse moved by (dx, dy) screen pixels during a drag (bounded: nothing moves on an axis
    /// where the image fits).
    pub fn pan(&mut self, dx: f32, dy: f32) {
        self.stop_scroll();
        let s = self.scale();
        self.center.0 -= dx / s;
        self.center.1 -= dy / s;
        self.clamp_center();
    }

    /// Keeps the image from leaving the screen; centres it on an axis where it is smaller than the screen.
    fn clamp_center(&mut self) {
        let Some((w, h)) = self.image_size else { return };
        let s = self.scale();
        let clamp_axis = |c: f32, img: f32, screen: f32| {
            let half_view = screen * 0.5 / s;
            if img * s <= screen { img * 0.5 } else { c.clamp(half_view, img - half_view) }
        };
        self.center.0 = clamp_axis(self.center.0, w as f32, self.screen.0 as f32);
        self.center.1 = clamp_axis(self.center.1, h as f32, self.screen.1 as f32);
    }

    pub fn set_screen(&mut self, width: u32, height: u32) {
        self.screen = (width.max(1), height.max(1));
        self.clamp_center();
    }

    pub fn view_transform(&self) -> Option<ViewTransform> {
        self.image_size?;
        let s = self.scale();
        let ox = self.screen.0 as f32 * 0.5 - self.center.0 * s;
        let oy = self.screen.1 as f32 * 0.5 - self.center.1 * s;
        // Offset rounded to the pixel: sharp rendering at 100 % and above.
        Some(ViewTransform { scale: s, offset: [ox.round(), oy.round()] })
    }
}

/// Persistent Basket file: `basket.txt` in `%APPDATA%\\YannSee` (one path per line).
const BASKET_FILE: &str = "basket.txt";

pub fn parse_basket(text: &str) -> HashSet<PathBuf> {
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(PathBuf::from).collect()
}

pub fn load_basket() -> HashSet<PathBuf> {
    crate::platform::read_user_file(BASKET_FILE).map(|t| parse_basket(&t)).unwrap_or_default()
}

/// Writes the Basket (call off the UI thread). Atomic write: temporary file
/// then rename, so the basket is never lost.
pub fn save_basket(paths: &[PathBuf]) -> std::io::Result<()> {
    let mut text = String::new();
    for p in paths {
        text.push_str(&p.to_string_lossy());
        text.push('\n');
    }
    crate::platform::write_user_file(BASKET_FILE, &text).map(|_| ())
}

/// Free destination for `name` in `dir`: `name.ext`, else `name (2).ext`, `name (3).ext`…
pub fn free_destination(dir: &Path, name: &std::ffi::OsStr) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let p = Path::new(name);
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (2..).map(|i| dir.join(format!("{stem} ({i}){ext}"))).find(|c| !c.exists()).expect("suite infinie")
}

/// Copies the files into `dest` (called on a separate thread).
/// `progress(done, total)` is called after each file. An existing file is never
/// overwritten: the copy gets a " (2)" suffix.
pub fn copy_files(files: &[PathBuf], dest: &Path, mut progress: impl FnMut(usize, usize)) -> (usize, Vec<String>) {
    let mut copied = 0;
    let mut errors = Vec::new();
    for (i, src) in files.iter().enumerate() {
        let result = match src.file_name() {
            // Page of a comic archive: extracted under the archive's name + the page's name.
            Some(name) if crate::cache::archive::is_virtual(src) => {
                let (archive, _) = crate::cache::archive::split(src).expect("virtual path");
                let stem = archive.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let name = format!("{stem} - {}", name.to_string_lossy());
                crate::cache::archive::read(src)
                    .and_then(|data| std::fs::write(free_destination(dest, std::ffi::OsStr::new(&name)), data))
            }
            Some(name) => std::fs::copy(src, free_destination(dest, name)).map(|_| ()),
            None => Err(std::io::Error::other("nom de fichier invalide")),
        };
        match result {
            Ok(()) => copied += 1,
            Err(e) => errors.push(format!("{} : {e}", src.display())),
        }
        progress(i + 1, files.len());
    }
    (copied, errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        let mut a = App::new(None);
        a.set_screen(1000, 500);
        a.on_image_shown(4000, 1000, false, false);
        a
    }

    #[test]
    fn fit_width_scrolls_then_turns_the_page() {
        let mut a = App::new(None);
        a.set_screen(1000, 500);
        a.set_fit_mode(FitMode::Width);
        a.on_image_shown(500, 1000, false, true);
        assert_eq!(a.scale(), 2.0); // 1000 px wide, 2000 px high on a 500 px screen
        assert_eq!(a.view_transform().unwrap().offset, [0.0, 0.0]); // top of the page
        assert!(!a.scroll_vertical(-100.0)); // already at the top: previous page
        let mut moves = 0;
        while a.scroll_vertical(400.0) {
            moves += 1;
        }
        assert_eq!(moves, 4); // 1500 px to scroll
        let mut frames = 0;
        while a.animate(1.0 / 60.0) {
            frames += 1;
        }
        assert!(frames > 5 && frames < 120, "{frames} frames");
        assert_eq!(a.view_transform().unwrap().offset, [0.0, -1500.0]); // bottom of the page
        a.on_image_shown(500, 1000, true, true); // arriving backwards: bottom of the page
        assert_eq!(a.view_transform().unwrap().offset, [0.0, -1500.0]);
        a.set_fit_mode(FitMode::Height);
        assert_eq!(a.scale(), 0.5);
        assert!(!a.scroll_vertical(100.0)); // fits vertically: next page
    }

    #[test]
    fn smooth_scroll_accelerates_then_slows_down() {
        let mut a = App::new(None);
        a.set_screen(1000, 500);
        a.set_fit_mode(FitMode::Width);
        a.on_image_shown(500, 1000, false, true);
        let start = a.center.1;
        assert!(a.scroll_vertical(100.0)); // 50 image px down
        assert_eq!(a.center.1, start); // nothing jumps: the motion is animated
        let mut steps = Vec::new();
        let mut last = a.center.1;
        while a.animate(1.0 / 60.0) {
            steps.push(a.center.1 - last);
            last = a.center.1;
        }
        assert!((a.center.1 - (start + 50.0)).abs() < 1e-3);
        let peak = steps.iter().cloned().fold(0.0, f32::max);
        assert!(steps[0] < peak * 0.8, "starts gently: {steps:?}");
        assert!(steps.iter().all(|&d| d >= -1e-3), "never goes back: {steps:?}");
    }

    #[test]
    fn keep_zoom_keeps_scale_and_area() {
        let mut a = app(); // 4000x1000 on a 1000x500 screen
        a.zoom_actual();
        a.pan(-1000.0, 0.0); // look at the right part
        let cx = a.center.0;
        a.on_image_shown(4000, 1000, false, false);
        assert_eq!(a.zoom, ZoomMode::Fit); // default: back to Fit
        a.keep_zoom = true;
        a.zoom_actual();
        a.pan(-1000.0, 0.0);
        a.on_image_shown(4000, 1000, false, false); // same size: same area
        assert_eq!(a.zoom, ZoomMode::Manual(1.0));
        assert!((a.center.0 - cx).abs() < 1.0);
        a.on_image_shown(4000, 2000, false, true); // comic page: top of the page
        assert_eq!(a.view_transform().unwrap().offset[1], 0.0);
        a.zoom_fit();
        a.on_image_shown(4000, 1000, false, false); // Fit stays Fit
        assert_eq!(a.zoom, ZoomMode::Fit);
    }

    #[test]
    fn fit_keeps_ratio_and_centers() {
        let a = app();
        assert_eq!(a.scale(), 0.25);
        let v = a.view_transform().unwrap();
        assert_eq!(v.offset, [0.0, 125.0]);
    }

    #[test]
    fn pan_is_clamped_to_image() {
        let mut a = app();
        a.zoom_actual();
        a.pan(100_000.0, 100_000.0);
        assert_eq!(a.center, (500.0, 250.0));
        a.pan(-100_000.0, 0.0);
        assert_eq!(a.center.0, 3500.0);
    }

    #[test]
    fn basket_toggle_and_copy_without_overwrite() {
        let dir = std::env::temp_dir().join(format!("yannsee-test-{}", std::process::id()));
        let (src_dir, dst_dir) = (dir.join("src"), dir.join("dst"));
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();
        let a = src_dir.join("a.jpg");
        std::fs::write(&a, b"A").unwrap();
        std::fs::write(dst_dir.join("a.jpg"), b"deja la").unwrap();

        let mut app = App::new(Some(a.clone()));
        assert_eq!(app.toggle_basket(), Some(true));
        assert!(app.current_in_basket());
        let (copied, errors) = copy_files(&app.basket_sorted(), &dst_dir, |_, _| {});
        assert_eq!((copied, errors.len()), (1, 0));
        assert_eq!(std::fs::read(dst_dir.join("a.jpg")).unwrap(), b"deja la");
        assert_eq!(std::fs::read(dst_dir.join("a (2).jpg")).unwrap(), b"A");
        assert_eq!(app.toggle_basket(), Some(false));
        assert!(app.basket.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn basket_file_parsing() {
        let set = parse_basket("C:\\a\\1.jpg\r\n\r\n  D:\\b c\\2.RAF  \n");
        assert_eq!(set.len(), 2);
        assert!(set.contains(&PathBuf::from(r"D:\b c\2.RAF")));
    }

    #[test]
    fn navigation_is_bounded() {
        let mut a = App::new(None);
        a.files = vec!["a".into(), "b".into()];
        a.index = Some(0);
        assert!(a.step(-1).is_none());
        assert_eq!(a.step(1), Some(PathBuf::from("b")));
        assert!(a.step(1).is_none());
    }
}
