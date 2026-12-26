//! RAM-bounded hierarchical cache + multi-threaded preloading (CLAUDE.md §4).
//!
//! Two levels, each with its own budget:
//! * **Screen** (1 GB by default): each image downscaled to the screen size
//!   (area average, linear light). Used as long as we stay in Fit mode:
//!   small, so many fit in the cache and they upload to the GPU instantly.
//! * **Full resolution** (1 GB by default): the complete decoded image (demosaiced RAW),
//!   in the target colour space. Only used when zooming beyond Fit.
//!
//! The workers (2 or 3) prepare `N`, `N+1`, `N+2`, `N-1`, `N+3`, `N-2`… first, as long as
//! each budget allows; file reads are done one at a time in that order (disk/network
//! bandwidth), decodes in parallel.
//! Beyond the budget, the images furthest from the current index are freed.
//! The main thread does no I/O, no decoding and no GPU upload.

pub mod archive;
pub mod decoder;
pub mod orient;
mod rar;
pub mod resize;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::Instant;

use winit::event_loop::EventLoopProxy;

use crate::color::Vlut;
use crate::color::vlut::VlutError;
use crate::renderer::{GpuImage, GpuUploader};
use decoder::DecodedImage;

/// Preloading order, as an offset from the current image:
/// 0, +1, +2, -1, then two forward for one backward, up to ±60.
fn preload_order() -> &'static [isize] {
    use std::sync::OnceLock;
    static ORDER: OnceLock<Vec<isize>> = OnceLock::new();
    ORDER.get_or_init(|| {
        let mut v = vec![0, 1, 2, -1];
        let (mut fwd, mut back) = (3isize, 2isize);
        while fwd <= 60 {
            v.extend([fwd, fwd + 1, -back]);
            fwd += 2;
            back += 1;
        }
        v
    })
}

/// Screen versions with rank < FIT_GPU_RANKS have their texture ready in video memory
/// (a few MB each): switching images is then instant.
const FIT_GPU_RANKS: usize = 8;

/// Events sent to the `winit` loop.
pub enum LoaderEvent {
    /// Sorted list (natural sort) of the folder's images, and position of the opened file.
    DirScanned {
        files: Vec<PathBuf>,
        current: Option<usize>,
    },
    /// The current image changed state: read `ImageCache::current_status` again.
    CurrentChanged,
    LutReady(Box<Vlut>),
    LutFailed {
        path: PathBuf,
        error: String,
    },
    /// `.vlut` file chosen in the native picker.
    LutPicked(PathBuf),
    /// Basket copy: progress (`done` / `total`) or end.
    CopyProgress {
        done: usize,
        total: usize,
    },
    CopyDone {
        dest: PathBuf,
        copied: usize,
        errors: Vec<String>,
    },
    /// Message to show briefly (save error, etc.).
    Notice(String),
    /// Another launch of YannSee hands over its file (single instance).
    OpenFile(Option<PathBuf>),
    /// Lossless JPEG rotation written to the file.
    Rotated {
        path: PathBuf,
        cw: bool,
    },
    /// AI upscaling: a page is ready on the GPU (x4).
    Upscaled {
        path: PathBuf,
        model: crate::config::UpscaleModel,
        gpu: Arc<GpuImage>,
    },
    /// AI redraw (photo / CG): progress, images, installation.
    Ai(crate::reimagine::Event),
    /// AI redraw: the input image is written, hand this request to the process `worker`.
    AiRequest {
        worker: u64,
        id: u64,
        request: String,
    },
    /// AI upscaling refused for this page (too large, HDR, error).
    UpscaleSkipped {
        path: PathBuf,
        reason: String,
    },
}

/// Image ready for the screen.
pub struct Shown {
    pub gpu: Arc<GpuImage>,
    /// Full-resolution image size (zoom/pan coordinates).
    pub full_size: (u32, u32),
    /// `true` if the texture is the full resolution.
    pub is_full: bool,
    /// Pixel origin / format (for the HUD).
    pub source: &'static str,
    pub linear: bool,
    /// Single-channel image: (min, max) range of its values.
    pub mono: Option<(f32, f32)>,
    /// (min, max) range spread by the spectrum mode (`decoder::spectrum_range`).
    pub range: (f32, f32),
}

/// State of the current image as seen from the main thread.
pub enum Status {
    Ready(Shown),
    Failed(String),
    Pending,
}

/// A cached version of an image (screen or full resolution).
struct Tier {
    cpu: Arc<DecodedImage>,
    gpu: Option<Arc<GpuImage>>,
    bytes: usize,
    full_size: (u32, u32),
    /// Screen version that is also the full resolution (image smaller than the screen).
    is_full: bool,
    /// Spectrum mode range, computed once on the screen version.
    range: (f32, f32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Level {
    Fit,
    Full,
}

enum Job {
    /// Read + decode; `keep_full`: also keep the full resolution.
    Decode {
        path: PathBuf,
        keep_full: bool,
    },
    Upload {
        path: PathBuf,
        level: Level,
        cpu: Arc<DecodedImage>,
    },
    /// Rotate the cached screen version by 90° (after a lossless JPEG rotation).
    Rotate {
        path: PathBuf,
        cw: bool,
        cpu: Arc<DecodedImage>,
    },
}

impl Job {
    fn path(&self) -> &PathBuf {
        match self {
            Job::Decode { path, .. } | Job::Upload { path, .. } | Job::Rotate { path, .. } => path,
        }
    }
}

struct State {
    files: Vec<PathBuf>,
    index_of: HashMap<PathBuf, usize>,
    current: usize,
    /// The user zoomed beyond Fit: the full resolution is requested.
    need_full: bool,
    screen: (u32, u32),
    fit: HashMap<PathBuf, Tier>,
    full: HashMap<PathBuf, Tier>,
    fit_bytes: usize,
    full_bytes: usize,
    fit_max: usize,
    full_max: usize,
    in_flight: HashSet<PathBuf>,
    failed: HashMap<PathBuf, String>,
    /// Rotations to apply to the cached screen versions, in order.
    rotations: Vec<(PathBuf, bool)>,
    /// In-flight decodes that became wrong (file rotated meanwhile): result to discard.
    stale: HashSet<PathBuf>,
    /// Disabled in tests (no GPU).
    gpu_enabled: bool,
    shutdown: bool,
}

impl State {
    fn current_path(&self) -> Option<&PathBuf> {
        self.files.get(self.current)
    }

    /// Preloading rank of a file (None = outside the window).
    fn rank(&self, path: &Path) -> Option<usize> {
        let idx = *self.index_of.get(path)? as isize;
        let off = idx - self.current as isize;
        preload_order().iter().position(|&o| o == off)
    }

    /// Eviction score: the higher it is, the sooner the image is freed.
    fn evict_score(&self, path: &Path) -> usize {
        match self.rank(path) {
            Some(r) => r,
            None => match self.index_of.get(path) {
                Some(&i) => preload_order().len() + i.abs_diff(self.current),
                None => usize::MAX, // no longer in the folder
            },
        }
    }

    /// Number of ranks that fit in a budget, from the observed average size.
    fn ranks_for(bytes: usize, count: usize, max: usize, default: usize) -> usize {
        match bytes.checked_div(count) {
            None | Some(0) => default,
            Some(avg) => (max / avg).clamp(1, preload_order().len()),
        }
    }

    fn fit_ranks(&self) -> usize {
        Self::ranks_for(self.fit_bytes, self.fit.len(), self.fit_max, 8)
    }

    fn full_ranks(&self) -> usize {
        Self::ranks_for(self.full_bytes, self.full.len(), self.full_max, 2)
    }

    /// Is the full resolution of `path` available?
    fn has_full(&self, path: &Path) -> bool {
        self.full.contains_key(path) || self.fit.get(path).is_some_and(|t| t.is_full)
    }

    /// Should the full resolution of this file be kept?
    fn wants_full(&self, path: &Path) -> bool {
        let is_current = self.current_path().is_some_and(|c| c == path);
        (is_current && self.need_full) || self.rank(path).is_some_and(|r| r < self.full_ranks())
    }

    /// Next useful job, by priority.
    fn pick_job(&self) -> Option<Job> {
        let busy = |p: &PathBuf| self.in_flight.contains(p) || self.failed.contains_key(p);

        // 0. Rotation requested by the user: immediate (small screen image).
        if let Some((path, cw)) = self.rotations.first()
            && !self.in_flight.contains(path)
            && let Some(t) = self.fit.get(path)
        {
            return Some(Job::Rotate { path: path.clone(), cw: *cw, cpu: t.cpu.clone() });
        }

        if let Some(cur) = self.current_path() {
            // 1. Current image missing: it gets the whole machine to itself.
            if !self.fit.contains_key(cur) && !self.failed.contains_key(cur) {
                return (!self.in_flight.contains(cur))
                    .then(|| Job::Decode { path: cur.clone(), keep_full: self.wants_full(cur) });
            }
            // 2. Zoom requested: full resolution of the current image, then its texture.
            if self.need_full && !busy(cur) {
                match self.full.get(cur) {
                    None if !self.has_full(cur) => {
                        return Some(Job::Decode { path: cur.clone(), keep_full: true });
                    }
                    Some(t) if t.gpu.is_none() && self.gpu_enabled => {
                        return Some(Job::Upload { path: cur.clone(), level: Level::Full, cpu: t.cpu.clone() });
                    }
                    _ => {}
                }
            }
        }

        // 3. Preloading by priority, within the budgets.
        let fit_ranks = self.fit_ranks();
        let full_ranks = self.full_ranks();
        for (rank, &off) in preload_order().iter().enumerate().take(fit_ranks.max(full_ranks)) {
            let idx = self.current as isize + off;
            if idx < 0 || idx as usize >= self.files.len() {
                continue;
            }
            let path = &self.files[idx as usize];
            if busy(path) {
                continue;
            }
            match self.fit.get(path) {
                None if rank < fit_ranks => {
                    return Some(Job::Decode { path: path.clone(), keep_full: rank < full_ranks });
                }
                Some(t) if rank < FIT_GPU_RANKS && t.gpu.is_none() && self.gpu_enabled => {
                    return Some(Job::Upload { path: path.clone(), level: Level::Fit, cpu: t.cpu.clone() });
                }
                _ => {}
            }
        }
        None
    }

    fn insert(&mut self, level: Level, path: PathBuf, tier: Tier) {
        let (map, bytes) = match level {
            Level::Fit => (&mut self.fit, &mut self.fit_bytes),
            Level::Full => (&mut self.full, &mut self.full_bytes),
        };
        *bytes += tier.bytes;
        if let Some(old) = map.insert(path, tier) {
            *bytes -= old.bytes;
        }
    }

    /// Frees, level by level, the furthest images until back under the budget.
    /// The current image is never freed (nor its full resolution while the zoom
    /// needs it).
    fn evict(&mut self) {
        let current = self.current_path().cloned();
        for level in [Level::Fit, Level::Full] {
            loop {
                let (map, bytes, max) = match level {
                    Level::Fit => (&self.fit, self.fit_bytes, self.fit_max),
                    Level::Full => (&self.full, self.full_bytes, self.full_max),
                };
                if bytes <= max {
                    break;
                }
                let protect_current = level == Level::Fit || self.need_full;
                let victim = map
                    .keys()
                    .filter(|p| !(protect_current && Some(*p) == current.as_ref()))
                    .max_by_key(|p| self.evict_score(p))
                    .cloned();
                let Some(v) = victim else { break };
                let removed = match level {
                    Level::Fit => self.fit.remove(&v).map(|t| {
                        self.fit_bytes -= t.bytes;
                        t.bytes
                    }),
                    Level::Full => self.full.remove(&v).map(|t| {
                        self.full_bytes -= t.bytes;
                        t.bytes
                    }),
                };
                if let Some(b) = removed {
                    trace(format_args!("libère {level:?} {} ({} Mo)", short(&v), b >> 20));
                }
            }
        }
    }

    /// Frees GPU textures that are no longer needed.
    fn trim_gpu(&mut self) {
        let current = self.current_path().cloned();
        let ranks: HashMap<PathBuf, Option<usize>> =
            self.fit.keys().chain(self.full.keys()).map(|p| (p.clone(), self.rank(p))).collect();
        for (p, t) in self.fit.iter_mut() {
            if ranks[p].is_none_or(|r| r >= FIT_GPU_RANKS) {
                t.gpu = None;
            }
        }
        let keep_full = self.need_full;
        for (p, t) in self.full.iter_mut() {
            if !(keep_full && Some(p) == current.as_ref()) {
                t.gpu = None;
            }
        }
    }

    /// Best available version of the current image.
    fn status(&self) -> Status {
        let Some(path) = self.current_path() else { return Status::Pending };
        if let Some(err) = self.failed.get(path) {
            return Status::Failed(err.clone());
        }
        if self.need_full
            && let Some(t) = self.full.get(path)
            && let Some(gpu) = &t.gpu
        {
            return Status::Ready(Shown {
                gpu: gpu.clone(),
                full_size: t.full_size,
                is_full: true,
                source: t.cpu.source,
                linear: t.cpu.is_linear(),
                mono: t.cpu.mono,
                range: t.range,
            });
        }
        match self.fit.get(path) {
            Some(t) => match &t.gpu {
                Some(gpu) => Status::Ready(Shown {
                    gpu: gpu.clone(),
                    full_size: t.full_size,
                    is_full: t.is_full,
                    source: t.cpu.source,
                    linear: t.cpu.is_linear(),
                    mono: t.cpu.mono,
                    range: t.range,
                }),
                None => Status::Pending,
            },
            None => Status::Pending,
        }
    }
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    /// Serialises file reads (see the worker).
    io: Mutex<()>,
    /// GPU access, provided once wgpu is initialised: decoding starts before that.
    gpu: OnceLock<GpuUploader>,
    /// Max texture size (16384 guaranteed by DX12 until the adapter is known).
    max_dim: AtomicU32,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct ImageCache {
    shared: Arc<Shared>,
    proxy: EventLoopProxy<LoaderEvent>,
}

pub struct CacheConfig {
    pub fit_max_bytes: usize,
    pub full_max_bytes: usize,
    /// Screen size in physical pixels (size of the screen versions).
    pub screen: (u32, u32),
}

impl ImageCache {
    /// `initial`: file opened at launch, decoded even before the folder listing
    /// and during GPU initialisation (see [`ImageCache::set_gpu`]).
    pub fn new(proxy: EventLoopProxy<LoaderEvent>, config: CacheConfig, initial: Option<PathBuf>) -> Self {
        // A comic archive is not an image: its pages arrive with the listing.
        let files: Vec<PathBuf> = initial.filter(|p| !archive::is_archive(p)).into_iter().collect();
        let index_of = files.iter().cloned().enumerate().map(|(i, p)| (p, i)).collect();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                files,
                index_of,
                current: 0,
                need_full: false,
                screen: config.screen,
                fit: HashMap::new(),
                full: HashMap::new(),
                fit_bytes: 0,
                full_bytes: 0,
                fit_max: config.fit_max_bytes,
                full_max: config.full_max_bytes,
                in_flight: HashSet::new(),
                rotations: Vec::new(),
                stale: HashSet::new(),
                failed: HashMap::new(),
                gpu_enabled: false,
                shutdown: false,
            }),
            wake: Condvar::new(),
            io: Mutex::new(()),
            gpu: OnceLock::new(),
            max_dim: AtomicU32::new(16384),
        });
        // 3 workers: reads are sequential anyway, and each 40 Mpx RAW demosaic
        // takes ~1 GB of temporary memory.
        let n = thread::available_parallelism().map_or(2, |n| n.get() / 2).clamp(2, 3);
        for i in 0..n {
            let shared = shared.clone();
            let proxy = proxy.clone();
            thread::Builder::new()
                .name(format!("yannsee-worker-{i}"))
                .spawn(move || worker(shared, proxy))
                .expect("impossible de lancer un worker");
        }
        Self { shared, proxy }
    }

    /// The GPU is ready: images decoded in the meantime will be sent to it.
    pub fn set_gpu(&self, uploader: GpuUploader, max_texture_dim: u32) {
        self.shared.max_dim.store(max_texture_dim, Ordering::Relaxed);
        let _ = self.shared.gpu.set(uploader);
        self.update(|st| st.gpu_enabled = true);
    }

    fn update<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let mut st = self.shared.lock();
        let r = f(&mut st);
        drop(st);
        self.shared.wake.notify_all();
        r
    }

    /// Replaces the file list (result of the folder scan).
    pub fn set_files(&self, files: Vec<PathBuf>, current: usize) {
        self.update(|st| {
            st.index_of = files.iter().cloned().enumerate().map(|(i, p)| (p, i)).collect();
            st.files = files;
            st.current = current.min(st.files.len().saturating_sub(1));
            st.trim_gpu();
            st.evict();
        })
    }

    /// Changes the current image (back to Fit mode) and returns its state immediately.
    pub fn set_current(&self, index: usize) -> Status {
        self.update(|st| {
            st.current = index.min(st.files.len().saturating_sub(1));
            st.need_full = false;
            st.trim_gpu();
            st.status()
        })
    }

    /// Does the zoom go beyond Fit mode? Returns the state of the current image.
    pub fn set_need_full(&self, need: bool) -> Status {
        self.update(|st| {
            if st.need_full != need {
                st.need_full = need;
                st.trim_gpu();
            }
            st.status()
        })
    }

    pub fn current_status(&self) -> Status {
        self.shared.lock().status()
    }

    /// The file `path` has just been rotated by 90° losslessly (JPEG): rotates the cached
    /// screen version (immediate display) and forgets the full resolution, which will be
    /// read again from the already updated file.
    pub fn rotate(&self, path: &Path, cw: bool) {
        self.update(|st| {
            if let Some(t) = st.full.remove(path) {
                st.full_bytes -= t.bytes;
            }
            if st.in_flight.contains(path) && !st.rotations.iter().any(|(p, _)| p == path) {
                st.stale.insert(path.to_path_buf());
            }
            if st.fit.contains_key(path) {
                st.rotations.push((path.to_path_buf(), cw));
            }
        })
    }

    /// Changes the RAM budgets (settings); frees the excess immediately.
    pub fn set_budget(&self, fit_max_bytes: usize, full_max_bytes: usize) {
        self.update(|st| {
            st.fit_max = fit_max_bytes;
            st.full_max = full_max_bytes;
            st.evict();
        })
    }

    /// Usage (bytes, images) of the screen and full-resolution levels.
    pub fn usage(&self) -> ((usize, usize), (usize, usize)) {
        let st = self.shared.lock();
        ((st.fit_bytes, st.fit.len()), (st.full_bytes, st.full.len()))
    }

    /// Lists the folder of `file` on a separate thread (natural sort).
    pub fn scan_dir_of(&self, file: &Path) {
        let proxy = self.proxy.clone();
        let file = file.to_path_buf();
        thread::spawn(move || {
            if archive::is_archive(&file) {
                let t0 = Instant::now();
                match archive::list(&file, decoder::is_supported) {
                    Ok(pages) if pages.is_empty() => {
                        let _ = proxy.send_event(LoaderEvent::Notice(format!("{} : aucune image", short(&file))));
                    }
                    Ok(pages) => {
                        trace(format_args!("archive {} : {} pages en {:?}", short(&file), pages.len(), t0.elapsed()));
                        let _ = proxy.send_event(LoaderEvent::DirScanned { files: pages, current: Some(0) });
                    }
                    Err(e) => {
                        let _ = proxy.send_event(LoaderEvent::Notice(format!("{} : {e}", short(&file))));
                    }
                }
                return;
            }
            let (files, current) = scan_dir(&file);
            let _ = proxy.send_event(LoaderEvent::DirScanned { files, current });
        });
    }

    /// Reads a `.vlut` on a separate thread. `optional`: a missing file is ignored.
    pub fn load_lut(&self, path: &Path, optional: bool) {
        let proxy = self.proxy.clone();
        let path = path.to_path_buf();
        thread::spawn(move || {
            let event = match Vlut::load(&path) {
                Ok(lut) => LoaderEvent::LutReady(Box::new(lut)),
                Err(VlutError::Io(e)) if optional && e.kind() == std::io::ErrorKind::NotFound => return,
                Err(e) => LoaderEvent::LutFailed { path, error: e.to_string() },
            };
            let _ = proxy.send_event(event);
        });
    }
}

impl Drop for ImageCache {
    fn drop(&mut self) {
        // Workers stop at their next job; an in-flight demosaic is not waited for:
        // the process exits anyway.
        self.update(|st| st.shutdown = true);
    }
}

/// Result of a decode: screen version, and full resolution if it is kept.
struct Decoded {
    fit: Tier,
    full: Option<Tier>,
}

fn worker(shared: Arc<Shared>, proxy: EventLoopProxy<LoaderEvent>) {
    // Preloading always gives way to the UI thread (smooth pan).
    crate::platform::lower_current_thread();
    loop {
        // 1. Wait for a useful job. File reads go one at a time (`io` lock); the job is
        //    only chosen once that lock is held, so the highest-priority one at that moment
        //    is always the one read (e.g. the full resolution requested by a zoom jumps
        //    ahead of pending preloads).
        let (job, io) = loop {
            let mut st = shared.lock();
            let job = loop {
                if st.shutdown {
                    return;
                }
                if let Some(job) = st.pick_job() {
                    break job;
                }
                st = shared.wake.wait(st).unwrap_or_else(|e| e.into_inner());
            };
            if matches!(job, Job::Upload { .. } | Job::Rotate { .. }) {
                if let Job::Rotate { .. } = job {
                    st.rotations.remove(0);
                }
                st.in_flight.insert(job.path().clone());
                break (job, None); // no I/O: right away
            }
            drop(st);
            let io = shared.io.lock().unwrap_or_else(|e| e.into_inner());
            let mut st = shared.lock();
            match st.pick_job() {
                Some(job) => {
                    if let Job::Rotate { .. } = job {
                        st.rotations.remove(0);
                    }
                    st.in_flight.insert(job.path().clone());
                    let io = matches!(job, Job::Decode { .. }).then_some(io);
                    break (job, io);
                }
                None => continue,
            }
        };
        let path = job.path().clone();

        // 2. Run it outside the state lock.
        let outcome = match job {
            Job::Decode { path, keep_full } => {
                let io = io.expect("verrou de lecture pris pour un décodage");
                run_decode(&shared, &path, keep_full, io).map(Some)
            }
            Job::Upload { level, cpu, .. } => {
                let t0 = Instant::now();
                let uploader = shared.gpu.get().expect("tâche d'upload avant le GPU");
                let gpu = Arc::new(uploader.upload(&cpu));
                trace(format_args!("GPU {level:?} {} en {:?}", short(&path), t0.elapsed()));
                let mut st = shared.lock();
                let tier = match level {
                    Level::Fit => st.fit.get_mut(&path),
                    Level::Full => st.full.get_mut(&path),
                };
                if let Some(t) = tier {
                    t.gpu = Some(gpu);
                }
                drop(st);
                Ok(None)
            }
            Job::Rotate { cw, cpu, .. } => {
                let t0 = Instant::now();
                let rotated = Arc::new(orient::apply_ref(&cpu, if cw { 6 } else { 8 }));
                let gpu = shared.gpu.get().map(|u| Arc::new(u.upload(&rotated)));
                let mut st = shared.lock();
                if let Some(t) = st.fit.get_mut(&path) {
                    t.cpu = rotated;
                    t.gpu = gpu;
                    t.full_size = (t.full_size.1, t.full_size.0);
                }
                drop(st);
                trace(format_args!("rotation {} en {:?}", short(&path), t0.elapsed()));
                Ok(None)
            }
        };

        // 3. Store the result (or discard it if it became useless).
        let mut st = shared.lock();
        st.in_flight.remove(&path);
        let is_current = st.current_path() == Some(&path);
        let stale = st.stale.remove(&path);
        match outcome {
            Ok(Some(_)) if stale => trace(format_args!("jeté (fichier tourné pendant le décodage) {}", short(&path))),
            Ok(Some(d)) => {
                if is_current || st.rank(&path).is_some() {
                    st.insert(Level::Fit, path.clone(), d.fit);
                    if let Some(full) = d.full
                        && st.wants_full(&path)
                    {
                        st.insert(Level::Full, path.clone(), full);
                    }
                    st.trim_gpu();
                    st.evict();
                } else {
                    trace(format_args!("jeté (obsolète) {}", short(&path)));
                }
            }
            Ok(None) => {}
            Err(e) => {
                trace(format_args!("échec {} : {e}", short(&path)));
                st.failed.insert(path.clone(), e);
            }
        }
        drop(st);
        shared.wake.notify_all();
        if is_current && proxy.send_event(LoaderEvent::CurrentChanged).is_err() {
            return;
        }
    }
}

/// Read + decode + screen downscale + GPU upload of the useful versions.
/// `io`: read lock, released as soon as the file is read (decodes run in parallel,
/// reads sequentially: N+1 arrives whole before N+2).
fn run_decode(shared: &Shared, path: &Path, keep_full: bool, io: MutexGuard<'_, ()>) -> Result<Decoded, String> {
    let t0 = Instant::now();
    let max_dim = shared.max_dim.load(Ordering::Relaxed);
    let data = decoder::read_file(path);
    drop(io);
    let data = data.map_err(|e| e.to_string())?;
    let t_io = t0.elapsed();

    let full = match std::panic::catch_unwind(|| decoder::decode_bytes(path, data, max_dim)) {
        Ok(r) => r.map_err(|e| e.to_string())?,
        Err(_) => return Err("le décodeur a planté (fichier corrompu ?)".into()),
    };
    let t_dec = t0.elapsed();
    let full_size = (full.width, full.height);
    let full = Arc::new(full);

    let screen = shared.lock().screen;
    // `None`: image smaller than the screen, the full resolution serves as screen version.
    let fit_cpu = resize::fit_size(full.width, full.height, screen.0, screen.1)
        .map(|(w, h)| Arc::new(resize::resize(&full, w, h)));
    let t_fit = t0.elapsed();

    // Immediate GPU upload for nearby images (the current one first and foremost).
    let (fit_gpu_wanted, full_gpu_wanted) = {
        let st = shared.lock();
        let rank = st.rank(path);
        let is_current = st.current_path().is_some_and(|c| c == path);
        (rank.is_some_and(|r| r < FIT_GPU_RANKS), is_current && st.need_full)
    };
    let fit_is_full = fit_cpu.is_none();
    let fit_src = fit_cpu.clone().unwrap_or_else(|| full.clone());
    // GPU not ready yet (startup): uploads will happen as soon as it is.
    let uploader = shared.gpu.get();
    let fit_gpu = uploader.filter(|_| fit_gpu_wanted).map(|u| Arc::new(u.upload(&fit_src)));
    let full_gpu = uploader.filter(|_| full_gpu_wanted && !fit_is_full).map(|u| Arc::new(u.upload(&full)));

    trace(format_args!(
        "décodé {} {}x{} {} : lecture {:?}, décodage {:?}, réduction {:?}, GPU {:?}",
        short(path),
        full.width,
        full.height,
        full.source,
        t_io,
        t_dec - t_io,
        t_fit - t_dec,
        t0.elapsed() - t_fit
    ));

    let range = decoder::spectrum_range(&fit_src);
    let fit = Tier { bytes: fit_src.byte_size(), cpu: fit_src, gpu: fit_gpu, full_size, is_full: fit_is_full, range };
    let full = (keep_full && !fit_is_full).then(|| Tier {
        bytes: full.byte_size(),
        cpu: full,
        gpu: full_gpu,
        full_size,
        is_full: true,
        range,
    });
    Ok(Decoded { fit, full })
}

/// Lists the images in the folder of `file`, in natural order (img2 before img10).
/// The opened path is kept as is in the list (same key in the cache).
fn scan_dir(file: &Path) -> (Vec<PathBuf>, Option<usize>) {
    let Some(dir) = file.parent() else {
        return (vec![file.to_path_buf()], Some(0));
    };
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    let mut files: Vec<PathBuf> = match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .map(|e| e.path())
            .filter(|p| decoder::is_supported(p))
            .collect(),
        Err(_) => Vec::new(),
    };
    files.sort_by(|a, b| natord::compare_ignore_case(&file_name(a), &file_name(b)));

    // Windows: case-insensitive comparison.
    let target = file_name(file).to_lowercase();
    match files.iter().position(|p| file_name(p).to_lowercase() == target) {
        Some(i) => {
            files[i] = file.to_path_buf();
            (files, Some(i))
        }
        None => {
            // Opened file not listed (unknown extension…): keep it anyway.
            files.insert(0, file.to_path_buf());
            (files, Some(0))
        }
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn short(p: &Path) -> String {
    file_name(p)
}

/// Diagnostic log: active if the `YANNSEE_TRACE` environment variable holds a file
/// path (the release build has no console).
pub fn trace(args: std::fmt::Arguments<'_>) {
    use std::io::Write;
    use std::sync::OnceLock;
    static START: OnceLock<Instant> = OnceLock::new();
    static FILE: OnceLock<Option<Mutex<std::fs::File>>> = OnceLock::new();
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let file = FILE.get_or_init(|| {
        let path = std::env::var_os("YANNSEE_TRACE")?;
        std::fs::File::create(path).ok().map(Mutex::new)
    });
    if let Some(f) = file {
        let t = START.get_or_init(Instant::now).elapsed();
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut f) = f.lock() {
            let _ = writeln!(f, "[{n:04} {:>8.1} ms] {args}", t.as_secs_f64() * 1000.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(n: usize, current: usize, fit_max: usize, full_max: usize) -> State {
        let files: Vec<PathBuf> = (0..n).map(|i| PathBuf::from(format!("{i}.jpg"))).collect();
        State {
            index_of: files.iter().cloned().enumerate().map(|(i, p)| (p, i)).collect(),
            files,
            current,
            need_full: false,
            screen: (1920, 1080),
            fit: HashMap::new(),
            full: HashMap::new(),
            fit_bytes: 0,
            full_bytes: 0,
            fit_max,
            full_max,
            in_flight: HashSet::new(),
            rotations: Vec::new(),
            stale: HashSet::new(),
            failed: HashMap::new(),
            gpu_enabled: false,
            shutdown: false,
        }
    }

    fn tier(bytes: usize) -> Tier {
        let img = DecodedImage {
            width: 1,
            height: 1,
            pixels: decoder::Pixels::Rgba8Srgb(vec![0; 4]),
            source: "t",
            mono: None,
        };
        Tier { cpu: Arc::new(img), gpu: None, bytes, full_size: (4000, 3000), is_full: false, range: (0.0, 1.0) }
    }

    fn p(i: usize) -> PathBuf {
        PathBuf::from(format!("{i}.jpg"))
    }

    /// Takes the next decode job and marks it in progress.
    fn take(st: &mut State) -> Option<(PathBuf, bool)> {
        match st.pick_job()? {
            Job::Decode { path, keep_full } => {
                st.in_flight.insert(path.clone());
                Some((path, keep_full))
            }
            Job::Upload { .. } | Job::Rotate { .. } => None,
        }
    }

    #[test]
    fn rotation_goes_first_and_drops_full_definition() {
        let mut st = state(10, 5, 1000, 1000);
        st.insert(Level::Fit, p(5), tier(10));
        st.insert(Level::Full, p(5), tier(100));
        st.in_flight.insert(p(6));
        st.insert(Level::Fit, p(6), tier(10));
        // What ImageCache::rotate does, without the Condvar.
        for path in [p(5), p(6)] {
            if let Some(t) = st.full.remove(&path) {
                st.full_bytes -= t.bytes;
            }
            if st.in_flight.contains(&path) {
                st.stale.insert(path.clone());
            }
            st.rotations.push((path, true));
        }
        assert_eq!(st.full_bytes, 0);
        assert!(st.stale.contains(&p(6)), "décodage en cours de 6 : résultat à jeter");
        match st.pick_job() {
            Some(Job::Rotate { path, cw: true, .. }) => assert_eq!(path, p(5)),
            _ => panic!("la rotation doit passer en premier"),
        }
    }

    #[test]
    fn preload_order_starts_like_the_spec() {
        assert_eq!(&preload_order()[..7], &[0, 1, 2, -1, 3, 4, -2]);
    }

    #[test]
    fn current_first_and_alone_then_neighbours() {
        let mut st = state(100, 50, 1000, 300);
        assert_eq!(take(&mut st), Some((p(50), true)));
        assert!(st.pick_job().is_none(), "rien d'autre tant que la courante n'est pas prête");
        st.in_flight.clear();
        st.insert(Level::Fit, p(50), tier(10));
        st.insert(Level::Full, p(50), tier(100));
        // Screen budget 1000 / 10 = 100 ranks; full resolution 300 / 100 = 3 ranks.
        assert_eq!(take(&mut st), Some((p(51), true)));
        assert_eq!(take(&mut st), Some((p(52), true)));
        assert_eq!(take(&mut st), Some((p(49), false)), "N-1 : version écran seulement");
        assert_eq!(take(&mut st), Some((p(53), false)));
    }

    #[test]
    fn zoom_requests_full_definition_of_current() {
        let mut st = state(10, 5, 1000, 100);
        st.insert(Level::Fit, p(5), tier(10));
        st.insert(Level::Full, p(6), tier(100)); // full-resolution budget already full
        st.need_full = true;
        assert_eq!(take(&mut st), Some((p(5), true)));
        st.in_flight.clear();
        st.insert(Level::Full, p(5), tier(100));
        st.evict();
        assert!(st.full.contains_key(&p(5)), "la pleine déf de la courante est protégée");
        assert!(!st.full.contains_key(&p(6)));
    }

    #[test]
    fn eviction_drops_farthest_per_level() {
        let mut st = state(20, 10, 30, 1000);
        for i in [10, 11, 12] {
            st.insert(Level::Fit, p(i), tier(10));
        }
        st.current = 9;
        st.insert(Level::Fit, p(9), tier(10));
        st.evict();
        assert!(!st.fit.contains_key(&p(12)));
        assert_eq!(st.fit_bytes, 30);
    }
}
