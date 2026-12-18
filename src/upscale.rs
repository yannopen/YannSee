//! AI upscaling of comic pages beyond 100 % (optional module `yannsee_upscale.dll`).
//!
//! Nothing here runs at startup: the thread and the DLL are only created when the option is
//! on and a comic page is zoomed beyond 100 %. The DLL (Real-ESRGAN in wgpu compute shaders)
//! opens its own GPU device; pages cross the boundary as RGBA8 buffers. The x4 result is
//! uploaded as a normal texture and shown in place of the page (see main.rs).
//!
//! Files: `yannsee_upscale.dll` next to the executable; models (`.ysm`) in `models\` next to
//! the executable or in `%APPDATA%\YannSee\models`.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Instant;

use winit::event_loop::EventLoopProxy;

use crate::cache::LoaderEvent;
use crate::cache::decoder::{self, DecodedImage, Pixels};
use crate::config::UpscaleModel;
use crate::renderer::GpuUploader;

pub const DLL_NAME: &str = "yannsee_upscale.dll";
/// Interface version expected from the DLL (`ys_upscale_abi_version`).
const ABI_VERSION: u32 = 1;
/// Output pixels per input pixel, per axis.
pub const SCALE: u32 = 4;
/// Largest upscaled page kept (pixels): beyond, the page is large enough without AI and the
/// x4 texture would take too much video memory.
const MAX_OUTPUT_PIXELS: u64 = 80_000_000;

/// Upscaled pages kept on the GPU (~100 MB of video memory each for an ordinary page).
pub const MAX_KEPT: usize = 3;
/// Requests waiting in the thread: the current page and the next one. Older ones belong to
/// pages already left; coming back to such a page asks for it again.
const MAX_PENDING: usize = 2;

/// Which upscaled page to drop when there are too many: the furthest from the current page
/// (`None`: no longer in the list, dropped first). The page on screen is never chosen.
pub fn page_to_drop(pages: &[Option<usize>], current: Option<usize>) -> Option<usize> {
    let distance = |p: &Option<usize>| match (p, current) {
        (Some(p), Some(c)) => p.abs_diff(c),
        _ => usize::MAX,
    };
    (0..pages.len()).filter(|&i| pages[i].is_none() || pages[i] != current).max_by_key(|&i| distance(&pages[i]))
}

/// Model file of each choice.
pub fn model_file(model: UpscaleModel) -> Option<&'static str> {
    match model {
        UpscaleModel::Off => None,
        UpscaleModel::General => Some("general_x4v3.ysm"),
        UpscaleModel::Anime => Some("anime6b.ysm"),
    }
}

fn exe_dir() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.to_path_buf())
}

pub fn dll_path() -> Option<PathBuf> {
    exe_dir().map(|d| d.join(DLL_NAME)).filter(|p| p.is_file())
}

/// Model file: `models\` next to the executable, else `%APPDATA%\YannSee\models`.
pub fn find_model(model: UpscaleModel) -> Option<PathBuf> {
    let name = model_file(model)?;
    [exe_dir().map(|d| d.join("models").join(name)), crate::platform::user_file("models").map(|d| d.join(name))]
        .into_iter()
        .flatten()
        .find(|p| p.is_file())
}

/// Can this choice be used (DLL and model present)? Checked when the menu opens.
pub fn available(model: UpscaleModel) -> bool {
    model == UpscaleModel::Off || (dll_path().is_some() && find_model(model).is_some())
}

// --- DLL ---------------------------------------------------------------------------------------

type AbiVersion = unsafe extern "C" fn() -> u32;
type Create = unsafe extern "C" fn(*const u16, *mut u8, usize) -> *mut c_void;
type Run = unsafe extern "C" fn(*mut c_void, *const u8, u32, u32, *mut u8, *mut u8, usize) -> i32;
type Destroy = unsafe extern "C" fn(*mut c_void);

/// The loaded DLL and its functions.
struct Dll {
    module: windows_sys::Win32::Foundation::HMODULE,
    create: Create,
    run: Run,
    destroy: Destroy,
}

impl Dll {
    fn load(path: &Path) -> Result<Self, String> {
        use windows_sys::Win32::Foundation::FreeLibrary;
        use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
        let wide: Vec<u16> = path.as_os_str().encode_wide_nul();
        let module = unsafe { LoadLibraryW(wide.as_ptr()) };
        if module.is_null() {
            return Err(format!("{DLL_NAME} : chargement impossible"));
        }
        let sym = |name: &[u8]| unsafe { GetProcAddress(module, name.as_ptr()) };
        let (ver, create, run, destroy) = (
            sym(b"ys_upscale_abi_version\0"),
            sym(b"ys_upscale_create\0"),
            sym(b"ys_upscale_run\0"),
            sym(b"ys_upscale_destroy\0"),
        );
        let (Some(ver), Some(create), Some(run), Some(destroy)) = (ver, create, run, destroy) else {
            unsafe { FreeLibrary(module) };
            return Err(format!("{DLL_NAME} : fonctions absentes"));
        };
        // SAFETY: the symbols are the C functions of yannsee_upscale.dll with these signatures.
        let (ver, create, run, destroy): (AbiVersion, Create, Run, Destroy) = unsafe {
            (
                std::mem::transmute::<unsafe extern "system" fn() -> isize, AbiVersion>(ver),
                std::mem::transmute::<unsafe extern "system" fn() -> isize, Create>(create),
                std::mem::transmute::<unsafe extern "system" fn() -> isize, Run>(run),
                std::mem::transmute::<unsafe extern "system" fn() -> isize, Destroy>(destroy),
            )
        };
        let v = unsafe { ver() };
        if v != ABI_VERSION {
            unsafe { FreeLibrary(module) };
            return Err(format!("{DLL_NAME} : version {v} incompatible (attendue : {ABI_VERSION})"));
        }
        Ok(Self { module, create, run, destroy })
    }
}

impl Drop for Dll {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(self.module) };
    }
}

trait WideNul {
    fn encode_wide_nul(&self) -> Vec<u16>;
}

impl WideNul for std::ffi::OsStr {
    fn encode_wide_nul(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().chain(Some(0)).collect()
    }
}

fn err_text(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// An engine of the DLL (one model on its own GPU device).
struct Engine<'a> {
    dll: &'a Dll,
    handle: *mut c_void,
}

impl<'a> Engine<'a> {
    fn new(dll: &'a Dll, model: &Path) -> Result<Self, String> {
        let wide = model.as_os_str().encode_wide_nul();
        let mut err = [0u8; 512];
        let handle = unsafe { (dll.create)(wide.as_ptr(), err.as_mut_ptr(), err.len()) };
        if handle.is_null() {
            return Err(err_text(&err));
        }
        Ok(Self { dll, handle })
    }

    fn run(&self, rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
        let mut out = vec![0u8; (w * SCALE) as usize * (h * SCALE) as usize * 4];
        let mut err = [0u8; 512];
        let code =
            unsafe { (self.dll.run)(self.handle, rgba.as_ptr(), w, h, out.as_mut_ptr(), err.as_mut_ptr(), err.len()) };
        if code != 0 {
            return Err(err_text(&err));
        }
        Ok(out)
    }
}

impl Drop for Engine<'_> {
    fn drop(&mut self) {
        unsafe { (self.dll.destroy)(self.handle) };
    }
}

// --- Thread ------------------------------------------------------------------------------------

enum Job {
    /// Upscale this page (virtual path of an archive page) with this model.
    Page(PathBuf, UpscaleModel),
}

/// Handle of the upscaling thread (created on first use).
pub struct Upscaler {
    tx: Sender<Job>,
}

impl Upscaler {
    pub fn new(proxy: EventLoopProxy<LoaderEvent>, uploader: GpuUploader, max_texture: u32) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("yannsee-upscale".into())
            .spawn(move || {
                crate::platform::lower_current_thread();
                worker(rx, proxy, uploader, max_texture);
            })
            .expect("impossible de lancer le thread d'agrandissement");
        Self { tx }
    }

    /// Asks for a page. Requests queue up; the latest is done first (the current page).
    pub fn request(&self, page: PathBuf, model: UpscaleModel) {
        let _ = self.tx.send(Job::Page(page, model));
    }
}

fn worker(rx: Receiver<Job>, proxy: EventLoopProxy<LoaderEvent>, uploader: GpuUploader, max_texture: u32) {
    let notice = |msg: String| {
        crate::cache::trace(format_args!("IA : {msg}"));
        let _ = proxy.send_event(LoaderEvent::Notice(msg));
    };
    let Some(dll_file) = dll_path() else {
        notice(format!("Agrandissement IA : {DLL_NAME} absente à côté de yannsee.exe"));
        return;
    };
    let t0 = Instant::now();
    let dll = match Dll::load(&dll_file) {
        Ok(d) => d,
        Err(e) => {
            notice(format!("Agrandissement IA : {e}"));
            return;
        }
    };
    crate::cache::trace(format_args!("IA : DLL chargée en {:?}", t0.elapsed()));
    let mut engine: Option<(UpscaleModel, Engine)> = None;
    let mut pending: Vec<(PathBuf, UpscaleModel)> = Vec::new();
    loop {
        // Wait for work, then take everything queued: the most recent request comes first.
        if pending.is_empty() {
            match rx.recv() {
                Ok(Job::Page(p, m)) => pending.push((p, m)),
                Err(_) => return,
            }
        }
        while let Ok(Job::Page(p, m)) = rx.try_recv() {
            pending.retain(|(q, _)| *q != p);
            pending.push((p, m));
        }
        if pending.len() > MAX_PENDING {
            pending.drain(..pending.len() - MAX_PENDING);
        }
        let Some((page, model)) = pending.pop() else { continue };
        if engine.as_ref().is_none_or(|(m, _)| *m != model) {
            engine = None;
            let Some(file) = find_model(model) else {
                notice(format!("Agrandissement IA : modèle {} introuvable", model_file(model).unwrap_or("?")));
                continue;
            };
            let t = Instant::now();
            match Engine::new(&dll, &file) {
                Ok(e) => {
                    crate::cache::trace(format_args!("IA : moteur {model:?} prêt en {:?}", t.elapsed()));
                    engine = Some((model, e));
                }
                Err(e) => {
                    notice(format!("Agrandissement IA : {e}"));
                    continue;
                }
            }
        }
        let Some((_, eng)) = &engine else { continue };
        let t = Instant::now();
        let result = upscale_page(eng, &page, max_texture, &uploader);
        match result {
            Ok(gpu) => {
                crate::cache::trace(format_args!(
                    "IA : {} → {}x{} en {:?}",
                    page.display(),
                    gpu.width,
                    gpu.height,
                    t.elapsed()
                ));
                let _ = proxy.send_event(LoaderEvent::Upscaled { path: page, model, gpu: Arc::new(gpu) });
            }
            Err(e) => {
                crate::cache::trace(format_args!("IA : {} : {e}", page.display()));
                let _ = proxy.send_event(LoaderEvent::UpscaleSkipped { path: page, reason: e });
            }
        }
    }
}

/// Reads, decodes, upscales and uploads one page.
fn upscale_page(
    engine: &Engine,
    page: &Path,
    max_texture: u32,
    uploader: &GpuUploader,
) -> Result<crate::renderer::GpuImage, String> {
    let data = decoder::read_file(page).map_err(|e| e.to_string())?;
    let img = decoder::decode_bytes(page, data, max_texture).map_err(|e| e.to_string())?;
    let Pixels::Rgba8Srgb(px) = &img.pixels else {
        return Err("image linéaire (HDR) : pas d'agrandissement IA".into());
    };
    let (w, h) = (img.width, img.height);
    let (ow, oh) = (w * SCALE, h * SCALE);
    if ow > max_texture || oh > max_texture || ow as u64 * oh as u64 > MAX_OUTPUT_PIXELS {
        return Err(format!("page déjà grande ({w}x{h}) : pas d'agrandissement IA"));
    }
    let out = engine.run(px, w, h)?;
    let up = DecodedImage { width: ow, height: oh, pixels: Pixels::Rgba8Srgb(out), source: img.source, mono: img.mono };
    Ok(uploader.upload(&up))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_on_screen_is_never_dropped() {
        // Oldest first: page 5 is on screen and the oldest; late results must not evict it.
        assert_eq!(page_to_drop(&[Some(5), Some(6), Some(8), Some(9)], Some(5)), Some(3));
        assert_eq!(page_to_drop(&[Some(1), Some(5), Some(6), Some(7)], Some(5)), Some(0));
        // A page of another album goes first.
        assert_eq!(page_to_drop(&[Some(5), None, Some(40)], Some(5)), Some(1));
        assert_eq!(page_to_drop(&[Some(5)], Some(5)), None);
    }
}
