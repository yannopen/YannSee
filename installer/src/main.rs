//! YannSee installer and uninstaller (one exe, pure Rust, no admin rights).
//!
//! Install (`yannsee-setup.exe`): unpacks the embedded files into
//! `%LOCALAPPDATA%\Programs\YannSee` (CRC-checked, via temporary files), copies itself there as
//! `uninstall.exe`, runs `yannsee.exe --register` (file associations, HKCU) and adds YannSee to
//! Settings > Apps (HKCU Uninstall key). The user's data in `%APPDATA%\YannSee` (settings,
//! basket) is never touched.
//!
//! Uninstall (`uninstall.exe --uninstall`, from Settings > Apps): copies itself to %TEMP% and
//! runs from there (a running exe cannot delete itself), then `yannsee.exe --unregister`,
//! deletes the installed files and the Uninstall key.
//!
//! Options: `--dir <folder>` (other install folder), `--silent` (no dialog), `--no-registry` (no file
//! association and no Settings > Apps entry: tests in a scratch folder never touch the registry).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::process::Command;

mod payload {
    include!(concat!(env!("OUT_DIR"), "/payload.rs"));
}

const VERSION: &str = env!("CARGO_PKG_VERSION");
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\YannSee";

struct Ui {
    silent: bool,
    /// Tests: leave the registry alone.
    no_registry: bool,
}

impl Ui {
    fn message(&self, text: &str, error: bool) {
        if self.silent {
            eprintln!("{text}");
            return;
        }
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MessageBoxW};
        let (t, c) = (wide(text), wide("YannSee"));
        let flags = MB_OK | if error { MB_ICONERROR } else { MB_ICONINFORMATION };
        unsafe { MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), flags) };
    }

    fn confirm(&self, text: &str) -> bool {
        if self.silent {
            return true;
        }
        use windows_sys::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONQUESTION, MB_YESNO, MessageBoxW};
        let (t, c) = (wide(text), wide("YannSee"));
        unsafe { MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), MB_YESNO | MB_ICONQUESTION) == IDYES }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn default_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Programs").join("YannSee"))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let ui =
        Ui { silent: args.iter().any(|a| a == "--silent"), no_registry: args.iter().any(|a| a == "--no-registry") };
    let arg_after = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).map(PathBuf::from);
    let dir = arg_after("--dir").or_else(default_dir);
    let Some(dir) = dir else {
        ui.message("Dossier %LOCALAPPDATA% introuvable.", true);
        std::process::exit(1);
    };
    let result = if let Some(target) = arg_after("--uninstall-run") {
        uninstall_run(&ui, &target)
    } else if args.iter().any(|a| a == "--uninstall") {
        uninstall_start(&ui, &dir, &args)
    } else {
        install(&ui, &dir)
    };
    if let Err(e) = result {
        ui.message(&e, true);
        std::process::exit(1);
    }
}

// --- Install -----------------------------------------------------------------------------------

fn install(ui: &Ui, dir: &Path) -> Result<(), String> {
    if !payload::FILES.iter().any(|f| f.0 == "yannsee.exe") {
        return Err("Ce programme d'installation est incomplet (yannsee.exe absent du paquet).".into());
    }
    let ai = payload::FILES.iter().any(|f| f.0 == "yannsee_upscale.dll");
    let question = format!(
        "Installer YannSee {VERSION} pour votre compte, sans droits administrateur ?\n\n\
         Dossier : {}\n\
         Contenu : la visionneuse{}, et l'association des images et des BD (.cbr, .cbz).\n\n\
         Vos réglages et votre panier (%APPDATA%\\YannSee) sont conservés.",
        dir.display(),
        if ai { ", l'agrandissement IA (General x4v3, Anime 6B)" } else { "" }
    );
    if !ui.confirm(&question) {
        return Ok(());
    }
    std::fs::create_dir_all(dir.join("models")).map_err(|e| format!("{} : {e}", dir.display()))?;

    // YannSee open from this folder: its files cannot be replaced.
    let exe = dir.join("yannsee.exe");
    if exe.exists() && std::fs::OpenOptions::new().write(true).open(&exe).is_err() {
        return Err("YannSee est ouvert : fermez-le, puis relancez l'installation.".into());
    }

    let mut total = 0u64;
    for (name, size, crc, packed) in payload::FILES {
        let data = miniz_oxide::inflate::decompress_to_vec_with_limit(packed, *size as usize)
            .map_err(|_| format!("{name} : paquet endommagé"))?;
        if data.len() as u64 != *size || crc32fast::hash(&data) != *crc {
            return Err(format!("{name} : paquet endommagé (CRC)"));
        }
        write_atomic(&dir.join(name), &data)?;
        total += size;
    }
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let uninstaller = dir.join("uninstall.exe");
    if !same_file(&me, &uninstaller) {
        std::fs::copy(&me, &uninstaller).map_err(|e| format!("uninstall.exe : {e}"))?;
    }

    if !ui.no_registry {
        let status = Command::new(&exe).arg("--register").status().map_err(|e| format!("yannsee.exe : {e}"))?;
        if !status.success() {
            return Err("L'association des fichiers a échoué (yannsee.exe --register).".into());
        }
        write_uninstall_key(dir, total + std::fs::metadata(&uninstaller).map(|m| m.len()).unwrap_or(0))?;
    }

    ui.message(
        &format!(
            "YannSee {VERSION} est installé.\n\n\
             Pour ouvrir vos images et vos BD d'un double-clic, faites une fois par type de fichier :\n\
             clic droit sur le fichier → Ouvrir avec → YannSee → Toujours.\n\n\
             Désinstallation : Paramètres → Applications → YannSee."
        ),
        false,
    );
    Ok(())
}

/// Writes through a temporary file then renames: a failed install never leaves half a file.
fn write_atomic(path: &Path, data: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp-install");
    std::fs::write(&tmp, data).map_err(|e| format!("{} : {e}", path.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{} : {e}", path.display())
    })
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

// --- Registry (HKCU) -------------------------------------------------------------------------

fn write_uninstall_key(dir: &Path, bytes: u64) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW,
        RegSetValueExW,
    };
    let mut key: HKEY = std::ptr::null_mut();
    let path = wide(UNINSTALL_KEY);
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err(format!("registre (désinstallation) : erreur {rc}"));
    }
    let set_str = |name: &str, value: &str| {
        let (n, v) = (wide(name), wide(value));
        unsafe { RegSetValueExW(key, n.as_ptr(), 0, REG_SZ, v.as_ptr().cast(), (v.len() * 2) as u32) }
    };
    let set_dword = |name: &str, value: u32| {
        let n = wide(name);
        unsafe { RegSetValueExW(key, n.as_ptr(), 0, REG_DWORD, (&value as *const u32).cast(), 4) }
    };
    let exe = dir.join("yannsee.exe");
    let uninst = dir.join("uninstall.exe");
    set_str("DisplayName", "YannSee");
    set_str("DisplayVersion", VERSION);
    set_str("Publisher", "yannopen");
    set_str("DisplayIcon", &format!("{},0", exe.display()));
    set_str("InstallLocation", &dir.display().to_string());
    set_str("UninstallString", &format!("\"{}\" --uninstall", uninst.display()));
    set_str("URLInfoAbout", "https://github.com/yannopen/YannSee");
    set_dword("EstimatedSize", (bytes / 1024) as u32);
    set_dword("NoModify", 1);
    set_dword("NoRepair", 1);
    unsafe { RegCloseKey(key) };
    Ok(())
}

fn delete_uninstall_key() {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteTreeW};
    let path = wide(UNINSTALL_KEY);
    unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, path.as_ptr()) };
}

// --- Uninstall ---------------------------------------------------------------------------------

/// From the installed `uninstall.exe`: confirm, then continue from a copy in %TEMP%.
fn uninstall_start(ui: &Ui, dir: &Path, args: &[String]) -> Result<(), String> {
    // Installed copy: the folder is the one it runs from.
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = if args.iter().any(|a| a == "--dir") { dir.to_path_buf() } else { me.parent().unwrap().to_path_buf() };
    if !ui.confirm(&format!(
        "Désinstaller YannSee ?\n\nLe programme ({}) et l'association des fichiers seront supprimés.\n\
         Vos réglages et votre panier (%APPDATA%\\YannSee) sont conservés.",
        dir.display()
    )) {
        return Ok(());
    }
    let temp = std::env::temp_dir().join(format!("yannsee-uninstall-{}.exe", std::process::id()));
    std::fs::copy(&me, &temp).map_err(|e| format!("{} : {e}", temp.display()))?;
    let mut cmd = Command::new(&temp);
    cmd.arg("--uninstall-run").arg(&dir);
    if ui.no_registry {
        cmd.arg("--no-registry");
    }
    if ui.silent {
        cmd.arg("--silent");
    }
    // Exit right away: the copy waits for this process to end before deleting uninstall.exe.
    cmd.spawn().map_err(|e| e.to_string())?;
    Ok(())
}

/// From the copy in %TEMP%: unregister, delete the installed files, remove the Uninstall key.
fn uninstall_run(ui: &Ui, dir: &Path) -> Result<(), String> {
    let exe = dir.join("yannsee.exe");
    if exe.exists() && std::fs::OpenOptions::new().write(true).open(&exe).is_err() {
        return Err("YannSee est ouvert : fermez-le, puis relancez la désinstallation.".into());
    }
    if exe.exists() && !ui.no_registry {
        let _ = Command::new(&exe).arg("--unregister").status();
    }
    // Only the files this installer put there (never the whole folder blindly).
    let uninstaller = dir.join("uninstall.exe");
    let mut left = Vec::new();
    let mut gone = false;
    for _ in 0..100 {
        if !uninstaller.exists() || std::fs::remove_file(&uninstaller).is_ok() {
            gone = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100)); // the parent is exiting
    }
    if !gone {
        left.push(uninstaller.display().to_string());
    }
    for (name, _, _, _) in payload::FILES {
        let p = dir.join(name);
        if p.exists() && std::fs::remove_file(&p).is_err() {
            left.push(p.display().to_string());
        }
    }
    let _ = std::fs::remove_dir(dir.join("models"));
    let _ = std::fs::remove_dir(dir);
    if !ui.no_registry {
        delete_uninstall_key();
    }
    if left.is_empty() {
        ui.message("YannSee est désinstallé. Vos réglages et votre panier sont conservés.", false);
        Ok(())
    } else {
        Err(format!("Désinstallation incomplète, fichiers restants :\n{}", left.join("\n")))
    }
}
