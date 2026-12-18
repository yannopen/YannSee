//! Windows integration (Win32 API via `windows-sys`):
//! thread priorities, single instance, file type association.

use std::io::Write;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_PIPE_CONNECTED, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{PIPE_ACCESS_INBOUND, ReadFile};
use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_TYPE_BYTE};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW,
    RegSetValueExW,
};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_HIGHEST,
};
use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// --- Thread priorities -------------------------------------------------------------------

/// High-priority UI thread: rendering and panning stay smooth even when every core
/// is demosaicing (including the decoders' internal threads).
pub fn raise_current_thread() {
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
}

/// Preloading threads: they give way to the UI thread.
pub fn lower_current_thread() {
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
}

// --- Single instance -----------------------------------------------------------------------

const MUTEX_NAME: &str = "Local\\YannSee.SingleInstance";
const PIPE_NAME: &str = r"\\.\pipe\YannSee.Open";

/// Single-instance lock: while it lives, other launches hand their file to this
/// instance instead of opening a second window.
pub struct InstanceLock(HANDLE);

// The mutex handle is only a system identifier, usable from any thread.
unsafe impl Send for InstanceLock {}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// `Some(lock)` if we are the first instance, `None` if another one is already running.
pub fn acquire_single_instance() -> Option<InstanceLock> {
    let name = wide(MUTEX_NAME);
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    let already = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if handle.is_null() {
        return Some(InstanceLock(handle)); // unlikely failure: do not block the launch
    }
    if already {
        unsafe { CloseHandle(handle) };
        None
    } else {
        Some(InstanceLock(handle))
    }
}

/// Hands `path` to the already open instance (which comes to the foreground).
/// Retries briefly if that instance is still starting.
pub fn send_to_running_instance(path: Option<&Path>) -> bool {
    // Allow the other process to take the foreground (we have it: the user just
    // launched this process).
    unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    let message = path.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    for _ in 0..50 {
        if let Ok(mut pipe) = std::fs::OpenOptions::new().write(true).open(PIPE_NAME) {
            return pipe.write_all(message.as_bytes()).is_ok();
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    false
}

/// Listens for other launches (dedicated thread): `on_open` receives the handed-over path
/// (`None` if the other launch had no file: just bring the window to the foreground).
pub fn serve_open_requests(on_open: impl Fn(Option<PathBuf>) + Send + 'static) {
    std::thread::Builder::new()
        .name("yannsee-instance".into())
        .spawn(move || {
            let name = wide(PIPE_NAME);
            loop {
                let pipe = unsafe {
                    CreateNamedPipeW(
                        name.as_ptr(),
                        PIPE_ACCESS_INBOUND,
                        PIPE_TYPE_BYTE,
                        1,
                        0,
                        64 * 1024,
                        0,
                        std::ptr::null(),
                    )
                };
                if pipe == INVALID_HANDLE_VALUE {
                    return;
                }
                let connected = unsafe { ConnectNamedPipe(pipe, std::ptr::null_mut()) } != 0
                    || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
                if connected {
                    let mut data = Vec::new();
                    let mut buf = [0u8; 4096];
                    loop {
                        let mut read = 0u32;
                        let ok = unsafe {
                            ReadFile(pipe, buf.as_mut_ptr(), buf.len() as u32, &mut read, std::ptr::null_mut())
                        };
                        if ok == 0 || read == 0 {
                            break;
                        }
                        data.extend_from_slice(&buf[..read as usize]);
                    }
                    let text = String::from_utf8_lossy(&data).trim().to_string();
                    on_open((!text.is_empty()).then(|| PathBuf::from(text)));
                }
                unsafe {
                    DisconnectNamedPipe(pipe);
                    CloseHandle(pipe);
                }
            }
        })
        .expect("thread d'instance unique");
}

// --- File type association ------------------------------------------------------------

const PROG_ID: &str = "YannSee.Image";
const APP_KEY: &str = r"Software\YannSee";

struct Key(HKEY);

impl Key {
    fn create(path: &str) -> std::io::Result<Self> {
        let mut key: HKEY = std::ptr::null_mut();
        let p = wide(path);
        let err = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                p.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                std::ptr::null(),
                &mut key,
                std::ptr::null_mut(),
            )
        };
        if err != 0 {
            return Err(std::io::Error::from_raw_os_error(err as i32));
        }
        Ok(Self(key))
    }

    /// String value (empty `name` = the key's default value).
    fn set(&self, name: &str, value: &str) -> std::io::Result<()> {
        let n = wide(name);
        let v = wide(value);
        let err =
            unsafe { RegSetValueExW(self.0, n.as_ptr(), 0, REG_SZ, v.as_ptr() as *const u8, (v.len() * 2) as u32) };
        if err != 0 {
            return Err(std::io::Error::from_raw_os_error(err as i32));
        }
        Ok(())
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.0) };
    }
}

fn set_value(path: &str, name: &str, value: &str) -> std::io::Result<()> {
    Key::create(path)?.set(name, value)
}

/// Registers YannSee with Windows for the given extensions (current user, HKCU,
/// no admin rights): file icon, "Open with", and an entry in
/// Settings > Apps > Default apps.
///
/// Windows 10/11 does not let a program make itself the default app: the user confirms
/// once via "Open with" or Settings; the files then get the YannSee icon.
pub fn register_file_types(extensions: &[&str]) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let exe = exe.to_string_lossy();
    let icon = format!("\"{exe}\",0");
    let command = format!("\"{exe}\" \"%1\"");

    let classes = r"Software\Classes";
    set_value(&format!(r"{classes}\{PROG_ID}"), "", "Image (YannSee)")?;
    set_value(&format!(r"{classes}\{PROG_ID}\DefaultIcon"), "", &icon)?;
    set_value(&format!(r"{classes}\{PROG_ID}\shell\open\command"), "", &command)?;

    let app = format!(r"{classes}\Applications\yannsee.exe");
    set_value(&app, "FriendlyAppName", "YannSee")?;
    set_value(&format!(r"{app}\DefaultIcon"), "", &icon)?;
    set_value(&format!(r"{app}\shell\open\command"), "", &command)?;

    set_value(&format!(r"{APP_KEY}\Capabilities"), "ApplicationName", "YannSee")?;
    set_value(
        &format!(r"{APP_KEY}\Capabilities"),
        "ApplicationDescription",
        "Visionneuse d'images instantanée (JPEG, PNG, EXR, RAW)",
    )?;
    set_value(r"Software\RegisteredApplications", "YannSee", &format!(r"{APP_KEY}\Capabilities"))?;

    for ext in extensions {
        let ext = format!(".{}", ext.trim_start_matches('.'));
        set_value(&format!(r"{classes}\{ext}\OpenWithProgids"), PROG_ID, "")?;
        set_value(&format!(r"{app}\SupportedTypes"), &ext, "")?;
        set_value(&format!(r"{APP_KEY}\Capabilities\FileAssociations"), &ext, PROG_ID)?;
    }
    notify_shell();
    Ok(())
}

/// Removes everything [`register_file_types`] wrote.
pub fn unregister_file_types(extensions: &[&str]) -> std::io::Result<()> {
    let del = |path: &str| {
        let p = wide(path);
        unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, p.as_ptr()) };
    };
    del(&format!(r"Software\Classes\{PROG_ID}"));
    del(r"Software\Classes\Applications\yannsee.exe");
    del(APP_KEY);
    // Values added in keys shared with other applications.
    for ext in extensions {
        let ext = format!(".{}", ext.trim_start_matches('.'));
        let key = wide(&format!(r"Software\Classes\{ext}\OpenWithProgids"));
        let value = wide(PROG_ID);
        unsafe {
            windows_sys::Win32::System::Registry::RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr())
        };
    }
    let key = wide(r"Software\RegisteredApplications");
    let value = wide("YannSee");
    unsafe {
        windows_sys::Win32::System::Registry::RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr())
    };
    notify_shell();
    Ok(())
}

/// Asks Explorer to reload the associations (icons).
fn notify_shell() {
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, std::ptr::null(), std::ptr::null()) };
}

// --- Selection in Explorer -------------------------------------------------------------

/// Selects `path` in Windows Explorer (`SHOpenFolderAndSelectItems`): if a window
/// already shows its folder, the file is selected there and scrolled into view;
/// otherwise Windows opens a window on that folder.
pub fn select_in_explorer(path: &Path) -> bool {
    use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
    use windows_sys::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems};

    // COM is normally already initialised by winit on this thread; no effect otherwise.
    unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    let p = wide(&path.to_string_lossy());
    let pidl = unsafe { ILCreateFromPathW(p.as_ptr()) };
    if pidl.is_null() {
        return false;
    }
    // With 0 items, the pidl directly designates the file to select in its folder.
    let hr = unsafe { SHOpenFolderAndSelectItems(pidl, 0, std::ptr::null(), 0) };
    unsafe { ILFree(pidl) };
    hr >= 0
}

// --- Monitor work area -----------------------------------------------------------------

/// Work area (monitor minus taskbar) of the monitor showing `hwnd`, in physical pixels:
/// (x, y, width, height).
pub fn work_area(hwnd: isize) -> Option<(i32, i32, u32, u32)> {
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };

    let monitor = unsafe { MonitorFromWindow(hwnd as _, MONITOR_DEFAULTTONEAREST) };
    let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        return None;
    }
    let r = info.rcWork;
    Some((r.left, r.top, (r.right - r.left).max(1) as u32, (r.bottom - r.top).max(1) as u32))
}

// --- Per-user data folder --------------------------------------------------------------

/// Per-user settings folder recommended by Windows: `%APPDATA%\YannSee`
/// (`FOLDERID_RoamingAppData`). Independent of where the executable is, so settings survive
/// an exe run from a zip, from Program Files or from several copies.
/// Tests and diagnostics can point it elsewhere with the `YANNSEE_DATA_DIR` environment variable.
pub fn user_data_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("YANNSEE_DATA_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_RoamingAppData, SHGetKnownFolderPath};

    let mut raw: windows_sys::core::PWSTR = std::ptr::null_mut();
    let hr = unsafe { SHGetKnownFolderPath(&FOLDERID_RoamingAppData, 0, std::ptr::null_mut(), &mut raw) };
    let base = if hr >= 0 && !raw.is_null() {
        let len = (0..).take_while(|&i| unsafe { *raw.add(i) } != 0).count();
        let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(raw, len) });
        Some(PathBuf::from(s))
    } else {
        None
    };
    unsafe { CoTaskMemFree(raw as *const _) };
    let base = base.or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))?;
    Some(base.join("YannSee"))
}

/// A settings file in the per-user folder.
pub fn user_file(name: &str) -> Option<PathBuf> {
    Some(user_data_dir()?.join(name))
}

/// Where versions up to 0.2.0 kept the same file: next to the executable (read only, as a
/// fallback, so nothing is lost when upgrading).
pub fn legacy_file(name: &str) -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.join(name))
}

/// Reads a settings file: the per-user copy, or else the old copy next to the executable.
pub fn read_user_file(name: &str) -> Option<String> {
    read_first([user_file(name), legacy_file(name)])
}

/// First readable file among `candidates`.
pub fn read_first(candidates: impl IntoIterator<Item = Option<PathBuf>>) -> Option<String> {
    candidates.into_iter().flatten().find_map(|p| std::fs::read_to_string(p).ok())
}

/// Writes a settings file into the per-user folder (created if needed). Atomic: temporary
/// file then rename, so the file is never left half written.
pub fn write_user_file(name: &str, text: &str) -> std::io::Result<PathBuf> {
    let dir = user_data_dir().ok_or_else(|| std::io::Error::other("dossier %APPDATA% introuvable"))?;
    std::fs::create_dir_all(&dir)?;
    let file = dir.join(name);
    let tmp = dir.join(format!("{name}.tmp"));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &file)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_data_dir_is_in_appdata() {
        if std::env::var_os("YANNSEE_DATA_DIR").is_some() {
            return;
        }
        let dir = user_data_dir().expect("APPDATA");
        assert!(dir.ends_with("YannSee"));
        assert!(dir.parent().is_some_and(|p| p.ends_with("Roaming")), "{dir:?}");
    }

    #[test]
    fn read_first_falls_back_to_legacy() {
        let dir = std::env::temp_dir().join(format!("yannsee_rf_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (new, old) = (dir.join("new.txt"), dir.join("old.txt"));
        std::fs::write(&old, "old").unwrap();
        assert_eq!(read_first([Some(new.clone()), Some(old.clone())]).as_deref(), Some("old"));
        std::fs::write(&new, "new").unwrap();
        assert_eq!(read_first([Some(new), Some(old)]).as_deref(), Some("new"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
