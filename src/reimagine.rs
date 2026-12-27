//! AI redraw of the current image as a photo or a CG render (Qwen-Image-Edit, or SDXL + line guidance).
//!
//! YannSee drives a Python process (`ai/yannsee_ai.py`, embedded here) which uses a ComfyUI
//! folder chosen by the user as a library. That folder is either an existing ComfyUI, used as it
//! is, or one installed by `ai/setup.ps1` (also embedded). Nothing here runs at startup: the
//! process starts at the first request and ends with YannSee, or after a few idle minutes.
//!
//! Settings: `ai.txt` in `%APPDATA%\YannSee` (folder, checkpoint: a Qwen-Image-Edit or SDXL file).

use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;

use winit::event_loop::EventLoopProxy;

use crate::cache::LoaderEvent;
use crate::cache::decoder::{self, DecodedImage, Pixels};
use crate::renderer::{GpuImage, GpuUploader};

const WORKER_PY: &str = include_str!("../ai/yannsee_ai.py");
const SETUP_PS1: &str = include_str!("../ai/setup.ps1");
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Redrawn images kept on the GPU.
pub const MAX_KEPT: usize = 3;
/// Disk space of ComfyUI + PyTorch once installed, and what is downloaded for them (bytes).
const RUNTIME_DISK: u64 = 7_000_000_000;
const RUNTIME_DOWNLOAD: u64 = 3_500_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Photo,
    Cg,
}

impl Style {
    pub fn label(self) -> &'static str {
        match self {
            Style::Photo => "Photo",
            Style::Cg => "CG",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Style::Photo => "photo",
            Style::Cg => "cg",
        }
    }
}

// --- Settings ----------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AiConfig {
    /// ComfyUI folder, or folder where YannSee installs it.
    pub folder: Option<PathBuf>,
    /// Model chosen by the user, Qwen-Image-Edit or SDXL (`None`: automatic).
    pub checkpoint: Option<PathBuf>,
}

impl AiConfig {
    const FILE: &str = "ai.txt";

    pub fn load() -> Self {
        Self::parse(&crate::platform::read_user_file(Self::FILE).unwrap_or_default())
    }

    fn parse(text: &str) -> Self {
        let mut c = Self::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else { continue };
            let value = Some(value.trim()).filter(|v| !v.is_empty()).map(PathBuf::from);
            match key.trim() {
                "folder" => c.folder = value,
                "checkpoint" => c.checkpoint = value,
                _ => {}
            }
        }
        c
    }

    fn to_text(&self) -> String {
        let show = |p: &Option<PathBuf>| p.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        format!("folder = {}\ncheckpoint = {}\n", show(&self.folder), show(&self.checkpoint))
    }

    pub fn save(&self) -> std::io::Result<()> {
        crate::platform::write_user_file(Self::FILE, &self.to_text()).map(|_| ())
    }
}

// --- What a folder contains --------------------------------------------------------------------

/// A model needed besides the program itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Model {
    /// Subfolder of `models`, also the name used by setup.ps1.
    pub dir: &'static str,
    pub label: &'static str,
    pub bytes: u64,
}

const MODELS: [Model; 3] = [
    Model { dir: "checkpoints", label: "RealVisXL 5.0 (SDXL)", bytes: 6_938_065_488 },
    Model { dir: "controlnet", label: "ControlNet Union (guidage par le trait)", bytes: 2_513_342_408 },
    Model { dir: "vae", label: "VAE SDXL", bytes: 334_641_162 },
];

/// State of the chosen folder (read when the menu or the AI window opens).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// ComfyUI folder and its Python, if both are usable.
    pub program: Option<(PathBuf, PathBuf)>,
    pub missing: Vec<Model>,
    /// SDXL checkpoints found.
    pub checkpoints: Vec<PathBuf>,
    /// Qwen-Image-Edit models that can be used (everything they need is there), smallest first.
    pub qwen: Vec<PathBuf>,
    /// Free space of the drive, if known.
    pub free: Option<u64>,
}

impl Status {
    pub fn ready(&self) -> bool {
        self.program.is_some() && (self.missing.is_empty() || !self.qwen.is_empty())
    }

    /// Bytes to download, and disk space needed.
    pub fn to_install(&self) -> (u64, u64) {
        let models: u64 = self.missing.iter().map(|m| m.bytes).sum();
        let (down, disk) = if self.program.is_none() { (RUNTIME_DOWNLOAD, RUNTIME_DISK) } else { (0, 0) };
        (models + down, models + disk)
    }
}

fn comfy_dir(folder: &Path) -> Option<PathBuf> {
    [folder.to_path_buf(), folder.join("ComfyUI")]
        .into_iter()
        .find(|d| d.join("main.py").is_file() && d.join("comfy").is_dir())
}

/// Looks at a folder: ComfyUI, its Python, the models.
pub fn inspect(config: &AiConfig) -> Status {
    let Some(folder) = &config.folder else { return Status { missing: MODELS.to_vec(), ..Status::default() } };
    let comfy = comfy_dir(folder);
    let program = comfy.as_ref().and_then(|c| {
        // Installed by setup.ps1: only once complete.
        let own = folder.join("venv");
        let own = own.join("yannsee-ready.txt").is_file().then(|| own.join("Scripts\\python.exe"));
        let parent = c.parent().unwrap_or(c);
        own.into_iter()
            .chain([
                c.join(".venv\\Scripts\\python.exe"),
                c.join("venv\\Scripts\\python.exe"),
                parent.join("python_embeded\\python.exe"),
            ])
            .find(|p| p.is_file())
            .map(|python| (c.clone(), python))
    });
    let models = comfy.unwrap_or_else(|| folder.join("ComfyUI")).join("models");
    let checkpoints: Vec<PathBuf> =
        safetensors(&models.join("checkpoints")).into_iter().filter(|p| is_sdxl(p)).collect();
    let has = |dir: &str| match dir {
        "checkpoints" => {
            !checkpoints.is_empty() || config.checkpoint.as_ref().is_some_and(|p| p.is_file() && !is_qwen(p))
        }
        _ => {
            let words = if dir == "vae" { ["sdxl", "fix"] } else { ["sdxl", "union"] };
            safetensors(&models.join(dir)).iter().any(|p| {
                let name = p.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
                words.iter().all(|w| name.contains(w))
            })
        }
    };
    let missing = MODELS.into_iter().filter(|m| !has(m.dir)).collect();
    let qwen = qwen_models(&models);
    Status { program, missing, checkpoints, qwen, free: free_space(folder) }
}

/// Qwen-Image-Edit model? Same rule as `is_qwen` in ai/yannsee_ai.py.
pub fn is_qwen(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    name.contains("qwen") && name.contains("edit")
}

/// Usable Qwen-Image-Edit models: the parts below are looked up by the same words in the worker.
fn qwen_models(models: &Path) -> Vec<PathBuf> {
    const PARTS: [(&str, &[&str]); 3] = [
        ("loras", &["qwen", "edit", "lightning", "4step"]),
        ("text_encoders", &["qwen_2.5_vl"]),
        ("vae", &["qwen_image_vae"]),
    ];
    let complete = PARTS.iter().all(|(dir, words)| {
        safetensors(&models.join(dir)).iter().any(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
            words.iter().all(|w| name.contains(w))
        })
    });
    if !complete {
        return Vec::new();
    }
    // A .gguf file needs the ComfyUI-GGUF module.
    let module = |dir: &Path| dir.join("ComfyUI-GGUF\\nodes.py").is_file();
    let gguf = module(&models.join("yannsee")) || models.parent().is_some_and(|c| module(&c.join("custom_nodes")));
    let mut found: Vec<PathBuf> = ["diffusion_models", "unet"]
        .iter()
        .flat_map(|dir| {
            let dir = models.join(dir);
            let mut files = files_with(&dir, "safetensors");
            if gguf {
                files.extend(files_with(&dir, "gguf"));
            }
            files
        })
        .filter(|p| is_qwen(p))
        .collect();
    found.sort_by_key(|p| std::fs::metadata(p).map_or(u64::MAX, |m| m.len()));
    found
}

fn safetensors(dir: &Path) -> Vec<PathBuf> {
    files_with(dir, "safetensors")
}

/// Files of a folder and its subfolders with this extension, sorted.
fn files_with(dir: &Path, extension: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut todo = vec![(dir.to_path_buf(), 0)];
    while let Some((d, depth)) = todo.pop() {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() && depth < 3 {
                todo.push((p, depth + 1));
            } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case(extension)) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// Is this checkpoint an SDXL one (or a variant)? Reads only the header: SDXL alone has a second
/// text encoder under this name, next to the image model.
pub fn is_sdxl(path: &Path) -> bool {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut f = std::fs::File::open(path)?;
        let mut len = [0u8; 8];
        f.read_exact(&mut len)?;
        let mut head = Vec::new();
        f.take(u64::from_le_bytes(len).min(16 << 20)).read_to_end(&mut head)?;
        Ok(head)
    };
    let Ok(head) = read() else { return false };
    let text = String::from_utf8_lossy(&head);
    text.contains("conditioner.embedders.1.model.") && text.contains("model.diffusion_model.input_blocks.")
}

/// SDXL checkpoint used when there is no Qwen-Image-Edit and no choice of the user: a photo-like variant if there is one (it
/// does better than the SDXL base for both styles).
fn automatic(checkpoints: &[PathBuf]) -> Option<PathBuf> {
    let name = |p: &PathBuf| p.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    let words = ["realvis", "juggernaut", "real", "photo"];
    words
        .iter()
        .find_map(|w| checkpoints.iter().find(|p| name(p).contains(w)))
        .or_else(|| checkpoints.iter().find(|p| !name(p).contains("refiner")))
        .cloned()
}

fn free_space(folder: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let existing = folder.ancestors().find(|p| p.is_dir())?;
    let wide: Vec<u16> = existing.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0u64;
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

/// ComfyUI folders worth proposing when none is chosen yet.
pub fn detect_folder() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    let mut candidates = vec![PathBuf::from("C:\\ComfyUI"), PathBuf::from("C:\\ComfyUI_windows_portable")];
    if let Some(h) = home {
        candidates.extend([h.join("ComfyUI"), h.join("Documents\\ComfyUI")]);
    }
    candidates.into_iter().find(|c| comfy_dir(c).is_some())
}

// --- Events ------------------------------------------------------------------------------------

/// Sent to the main thread. `id`: the request concerned; events of an old one are ignored.
pub enum Event {
    FolderPicked(PathBuf),
    CheckpointPicked(PathBuf),
    Progress {
        value: f32,
        left: Option<u32>,
        text: String,
    },
    /// Redrawn image on the GPU; `file` is set for the final one.
    Image {
        id: u64,
        gpu: Arc<GpuImage>,
        file: Option<PathBuf>,
    },
    Cancelled,
    Failed {
        id: u64,
        error: String,
    },
    /// The Python process number `n` has ended.
    WorkerEnded {
        n: u64,
        error: String,
    },
    SetupProgress {
        value: f32,
        text: String,
    },
    SetupEnded(Result<(), String>),
}

fn send(proxy: &EventLoopProxy<LoaderEvent>, event: Event) {
    let _ = proxy.send_event(LoaderEvent::Ai(event));
}

// --- State -------------------------------------------------------------------------------------

/// Redraw in progress.
pub struct Job {
    pub id: u64,
    pub path: PathBuf,
    pub style: Style,
    pub value: f32,
    pub left: Option<u32>,
    pub text: String,
}

/// A redrawn image.
pub struct Redrawn {
    pub path: PathBuf,
    pub style: Style,
    pub gpu: Arc<GpuImage>,
    /// PNG in the temporary folder (`None` while still being drawn).
    pub file: Option<PathBuf>,
}

struct Worker {
    n: u64,
    child: Child,
    stdin: ChildStdin,
}

pub struct Ai {
    pub config: AiConfig,
    pub job: Option<Job>,
    pub results: Vec<Redrawn>,
    /// Show the redrawn version where there is one (otherwise the original).
    pub show: bool,
    /// Installation in progress: share done and text.
    pub setup: Option<(f32, String)>,
    setup_child: Option<Child>,
    worker: Option<Worker>,
    proxy: EventLoopProxy<LoaderEvent>,
    count: u64,
}

/// Temporary folder of this YannSee (script, input and output images).
fn work_dir() -> PathBuf {
    std::env::temp_dir().join(format!("YannSee-ai-{}", std::process::id()))
}

impl Ai {
    pub fn new(proxy: EventLoopProxy<LoaderEvent>) -> Self {
        Self {
            config: AiConfig::load(),
            job: None,
            results: Vec::new(),
            show: true,
            setup: None,
            setup_child: None,
            worker: None,
            proxy,
            count: 0,
        }
    }

    pub fn result(&self, path: &Path) -> Option<&Redrawn> {
        self.results.iter().find(|r| r.path == path)
    }

    /// Starts redrawing an image. `exposure`: gain in stops for linear images. `note`: details from the
    /// user; when it only names panels ("case 5 : …"), the others are kept from the last result.
    pub fn start(
        &mut self,
        path: PathBuf,
        style: Style,
        note: &str,
        exposure: f32,
        uploader: GpuUploader,
        max_texture: u32,
    ) -> Result<(), String> {
        if self.job.is_some() {
            return Err("Un rendu IA est déjà en cours".into());
        }
        let status = inspect(&self.config);
        let Some((comfy, python)) = status.program else { return Err("ComfyUI introuvable".into()) };
        let checkpoint = self.config.checkpoint.clone().filter(|p| p.is_file());
        let checkpoint = checkpoint
            .or_else(|| status.qwen.first().cloned())
            .or_else(|| automatic(&status.checkpoints))
            .ok_or("aucun modèle")?;
        self.count += 1;
        let id = self.count;
        let dir = work_dir();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        if self.worker.is_none() {
            self.worker = Some(self.spawn(&dir, &comfy, &python, uploader, max_texture)?);
        }
        let worker = self.worker.as_ref().ok_or("processus IA absent")?;
        let n = worker.n;
        let (input, output) = (dir.join(format!("in{id}.png")), dir.join(format!("out{id}.png")));
        let base = self.result(&path).filter(|r| r.style == style).and_then(|r| r.file.clone());
        let request = format!(
            "run\t{id}\t{}\t{id}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            style.id(),
            crate::cache::archive::is_virtual(&path) as u8,
            checkpoint.display(),
            input.display(),
            output.display(),
            base.unwrap_or_default().display(),
            note_field(note)
        );
        crate::cache::trace(format_args!("IA dessin : {} {style:?}, {}", path.display(), checkpoint.display()));
        let (proxy, source) = (self.proxy.clone(), path.clone());
        // Decoding must not run on the main thread; the request follows once the file is written.
        std::thread::spawn(move || {
            let event = match export_png(&source, &input, exposure) {
                Ok(()) => LoaderEvent::AiRequest { worker: n, id, request },
                Err(error) => LoaderEvent::Ai(Event::Failed { id, error }),
            };
            let _ = proxy.send_event(event);
        });
        self.job = Some(Job { id, path, style, value: 0.0, left: None, text: "Démarrage de l'IA".into() });
        self.show = true;
        Ok(())
    }

    /// The input image is written: hands the request to the process.
    pub fn send_request(&mut self, n: u64, id: u64, request: &str) {
        if self.job.as_ref().is_none_or(|j| j.id != id) {
            return; // cancelled meanwhile
        }
        let ok = self
            .worker
            .as_mut()
            .filter(|w| w.n == n)
            .is_some_and(|w| w.stdin.write_all(request.as_bytes()).and_then(|()| w.stdin.flush()).is_ok());
        if !ok {
            send(&self.proxy, Event::Failed { id, error: "le processus IA s'est arrêté".into() });
        }
    }

    pub fn cancel(&mut self) {
        if let Some(job) = self.job.take() {
            self.results.retain(|r| r.file.is_some() || r.path != job.path);
            if let Some(w) = &mut self.worker {
                let _ = w.stdin.write_all(b"cancel\n").and_then(|()| w.stdin.flush());
            }
        }
    }

    fn spawn(
        &mut self,
        dir: &Path,
        comfy: &Path,
        python: &Path,
        uploader: GpuUploader,
        max_texture: u32,
    ) -> Result<Worker, String> {
        let script = dir.join("yannsee_ai.py");
        std::fs::write(&script, WORKER_PY).map_err(|e| e.to_string())?;
        let log = dir.join("worker.log");
        let stderr = std::fs::File::create(&log).map_err(|e| e.to_string())?;
        let mut child = Command::new(python)
            .arg("-s")
            .arg(&script)
            .arg("--comfy")
            .arg(comfy)
            .arg("--serve")
            .current_dir(dir)
            .env_remove("PYTHONPATH")
            .env_remove("PYTHONHOME")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("{} : {e}", python.display()))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err("processus IA sans entrée / sortie".into());
        };
        self.count += 1;
        let n = self.count;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            crate::platform::lower_current_thread();
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some(event) = read_answer(&line, &uploader, max_texture) {
                    send(&proxy, event);
                }
            }
            let error = std::fs::read(&log).map(|b| last_line(&String::from_utf8_lossy(&b))).unwrap_or_default();
            send(&proxy, Event::WorkerEnded { n, error });
        });
        Ok(Worker { n, child, stdin })
    }

    /// The process ended (idle, or crashed during a job).
    /// `true` if it was the one in use.
    pub fn worker_ended(&mut self, n: u64) -> bool {
        let Some(mut w) = self.worker.take_if(|w| w.n == n) else { return false };
        let _ = w.child.wait();
        true
    }

    /// Runs setup.ps1 on the chosen folder.
    pub fn install(&mut self) -> Result<(), String> {
        let Some(folder) = self.config.folder.clone() else { return Err("aucun dossier choisi".into()) };
        if self.setup.is_some() {
            return Ok(());
        }
        let status = inspect(&self.config);
        let dir = work_dir();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let script = dir.join("setup.ps1");
        std::fs::write(&script, SETUP_PS1).map_err(|e| e.to_string())?;
        let need: Vec<&str> = status.missing.iter().map(|m| m.dir).collect();
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script)
            .arg("-Folder")
            .arg(&folder)
            .arg("-Need")
            .arg(if need.is_empty() { "none".into() } else { need.join(",") });
        if status.program.is_some() {
            cmd.arg("-ModelsOnly");
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("PowerShell : {e}"))?;
        let stdout = child.stdout.take().ok_or("PowerShell sans sortie")?;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let mut end = Err("installation interrompue".to_string());
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let f: Vec<&str> = line.split('\t').collect();
                match f[..] {
                    ["progress", value, text] => {
                        let value = value.parse().unwrap_or(0.0);
                        send(&proxy, Event::SetupProgress { value, text: text.into() });
                    }
                    ["done"] => end = Ok(()),
                    ["error", e] => end = Err(e.into()),
                    _ => {}
                }
            }
            send(&proxy, Event::SetupEnded(end));
        });
        self.setup_child = Some(child);
        self.setup = Some((0.0, "Préparation".into()));
        Ok(())
    }

    /// Stops the installation and the downloads it started; what is done is kept.
    pub fn stop_install(&mut self) {
        if let Some(mut child) = self.setup_child.take() {
            let _ = Command::new("taskkill.exe")
                .args(["/T", "/F", "/PID", &child.id().to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .status();
            let _ = child.wait();
        }
    }

    pub fn install_ended(&mut self) {
        self.setup = None;
        if let Some(mut child) = self.setup_child.take() {
            let _ = child.wait();
        }
    }

    /// YannSee closes: end the processes, delete the temporary images.
    pub fn shutdown(&mut self) {
        self.stop_install();
        if let Some(mut w) = self.worker.take() {
            let _ = w.child.kill();
            let _ = w.child.wait();
        }
        if self.count > 0 || self.setup.is_some() {
            let _ = std::fs::remove_dir_all(work_dir());
        }
    }
}

/// User text as one field of a request: no tab, lines separated by \x1f.
fn note_field(note: &str) -> String {
    let clean =
        |l: &str| l.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().trim().to_string();
    note.lines().map(clean).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\x1f")
}

/// Last non-empty line of a log (the message of a Python exception).
fn last_line(log: &str) -> String {
    log.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or_default().trim().chars().take(200).collect()
}

/// Reads one line of the worker (protocol: see yannsee_ai.py). Loads the images it announces.
fn read_answer(line: &str, uploader: &GpuUploader, max_texture: u32) -> Option<Event> {
    let f: Vec<&str> = line.split('\t').collect();
    crate::cache::trace(format_args!("IA dessin : {line}"));
    match f[..] {
        ["progress", value, left, text] => Some(Event::Progress {
            value: value.parse().unwrap_or(0.0),
            left: left.parse::<i64>().ok().and_then(|v| u32::try_from(v).ok()),
            text: text.into(),
        }),
        ["partial", id, file] | ["done", id, file, _] => {
            let id = id.parse().ok()?;
            let file = PathBuf::from(file);
            let img = std::fs::read(&file)
                .map_err(|e| e.to_string())
                .and_then(|data| decoder::decode_bytes(&file, data, max_texture).map_err(|e| e.to_string()));
            let done = f[0] == "done";
            if !done {
                let _ = std::fs::remove_file(&file);
            }
            Some(match img {
                Ok(img) => Event::Image { id, gpu: Arc::new(uploader.upload(&img)), file: done.then_some(file) },
                Err(error) => Event::Failed { id, error },
            })
        }
        ["cancelled", _] => Some(Event::Cancelled),
        ["error", id, error] => Some(Event::Failed { id: id.parse().ok()?, error: error.into() }),
        _ => None,
    }
}

/// Writes the image as shown (orientation, sRGB) to an 8-bit PNG for the worker.
fn export_png(source: &Path, dest: &Path, exposure: f32) -> Result<(), String> {
    // SDXL works on 1 Mpx: beyond 6000 pixels per side, the detail would be lost anyway.
    let data = decoder::read_file(source).map_err(|e| e.to_string())?;
    let img = decoder::decode_bytes(source, data, 6000).map_err(|e| e.to_string())?;
    let (w, h) = (img.width, img.height);
    let rgb = to_rgb8(&img, exposure);
    let file = std::io::BufWriter::new(std::fs::File::create(dest).map_err(|e| e.to_string())?);
    use image::ImageEncoder;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    PngEncoder::new_with_quality(file, CompressionType::Fast, FilterType::Sub)
        .write_image(&rgb, w, h, image::ExtendedColorType::Rgb8)
        .map_err(|e| e.to_string())
}

fn to_rgb8(img: &DecodedImage, exposure: f32) -> Vec<u8> {
    match &img.pixels {
        Pixels::Rgba8Srgb(p) => p.as_chunks::<4>().0.iter().flat_map(|c| [c[0], c[1], c[2]]).collect(),
        Pixels::Rgba16FLinear(p) => {
            // One table for the 65536 possible half values.
            let gain = exposure.exp2();
            let table: Vec<u8> = (0..=u16::MAX)
                .map(|bits| {
                    let v = (exr::prelude::f16::from_bits(bits).to_f32() * gain).clamp(0.0, 1.0);
                    let s = if v <= 0.003_130_8 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
                    (s * 255.0 + 0.5) as u8
                })
                .collect();
            p.as_chunks::<4>().0.iter().flat_map(|c| [c[0], c[1], c[2]].map(|v| table[v as usize])).collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip() {
        let c = AiConfig { folder: Some("D:\\IA = test".into()), checkpoint: None };
        assert_eq!(AiConfig::parse(&c.to_text()), c);
        assert_eq!(AiConfig::parse(""), AiConfig::default());
    }

    #[test]
    fn automatic_prefers_photo_checkpoints() {
        let list = |n: &[&str]| n.iter().map(PathBuf::from).collect::<Vec<_>>();
        let pick = automatic(&list(&["sd_xl_base_1.0.safetensors", "cyberrealisticPony.safetensors"]));
        assert_eq!(pick, Some("cyberrealisticPony.safetensors".into()));
        assert_eq!(automatic(&list(&["sd_xl_base_1.0.safetensors"])), Some("sd_xl_base_1.0.safetensors".into()));
        assert_eq!(automatic(&[]), None);
    }

    #[test]
    fn folder_states() {
        let dir = std::env::temp_dir().join(format!("yannsee-ai-test-{}", std::process::id()));
        let config = AiConfig { folder: Some(dir.clone()), checkpoint: None };
        assert_eq!(inspect(&config).missing.len(), 3);
        let comfy = dir.join("ComfyUI");
        for d in ["comfy", "models\\checkpoints", "models\\vae", "models\\controlnet", ".venv\\Scripts"] {
            std::fs::create_dir_all(comfy.join(d)).unwrap();
        }
        let head = br#"{"conditioner.embedders.1.model.x":1,"model.diffusion_model.input_blocks.0":1}"#;
        let mut file = (head.len() as u64).to_le_bytes().to_vec();
        file.extend_from_slice(head);
        std::fs::write(comfy.join("main.py"), "").unwrap();
        std::fs::write(comfy.join(".venv\\Scripts\\python.exe"), "").unwrap();
        std::fs::write(comfy.join("models\\checkpoints\\a.safetensors"), &file).unwrap();
        std::fs::write(comfy.join("models\\checkpoints\\sd15.safetensors"), &file[..20]).unwrap();
        std::fs::write(comfy.join("models\\vae\\sdxl_vae_fp16_fix.safetensors"), "").unwrap();
        let s = inspect(&config);
        assert!(s.program.is_some() && !s.ready());
        assert_eq!(s.checkpoints.len(), 1);
        assert_eq!(s.missing.iter().map(|m| m.dir).collect::<Vec<_>>(), ["controlnet"]);
        // Qwen-Image-Edit complete: ready even without the SDXL parts.
        let models = comfy.join("models");
        for (d, name) in [
            ("unet", "qwen_image_edit_2511-Q4_K.gguf"),
            ("loras", "Qwen-Image-Edit-2511-Lightning-4steps-V1.0.safetensors"),
            ("text_encoders", "qwen_2.5_vl_7b_fp8_scaled.safetensors"),
            ("vae", "qwen_image_vae.safetensors"),
        ] {
            assert!(!inspect(&config).ready());
            std::fs::create_dir_all(models.join(d)).unwrap();
            std::fs::write(models.join(d).join(name), "").unwrap();
        }
        assert!(!inspect(&config).ready()); // .gguf without the module that reads it
        std::fs::create_dir_all(models.join("yannsee\\ComfyUI-GGUF")).unwrap();
        std::fs::write(models.join("yannsee\\ComfyUI-GGUF\\nodes.py"), "").unwrap();
        let s = inspect(&config);
        assert!(s.ready() && s.qwen.len() == 1 && s.checkpoints.len() == 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn note_is_one_field() {
        assert_eq!(note_field(" case 5 :\tun léopard\r\n\n  il pleut "), "case 5 : un léopard\x1fil pleut");
        assert_eq!(note_field("\n"), "");
    }

    #[test]
    fn linear_image_to_srgb() {
        let one = exr::prelude::f16::from_f32(0.25).to_bits();
        let img =
            DecodedImage { width: 1, height: 1, pixels: Pixels::Rgba16FLinear(vec![one; 4]), source: "", mono: None };
        assert_eq!(to_rgb8(&img, 0.0), [137; 3]);
        assert_eq!(to_rgb8(&img, 2.0), [255; 3]);
    }
}
