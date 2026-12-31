//! Self-install / uninstall (`LumiBar.exe --install` / `--uninstall`) and the one-time move
//! from the old name, Nexus OS (data folder, saved Wi-Fi sign-ins, Run key, install folder).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::core::{w, Interface, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::{GetCurrentProcessId, OpenProcess, TerminateProcess, PROCESS_TERMINATE};
use windows::Win32::UI::WindowsAndMessaging::*;

const ARP_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\LumiBar";
const OLD_CRED: &str = "NexusOS/wifi/";
const NEW_CRED: &str = "LumiBar/wifi/";

/// Installed from the Microsoft Store: the package's family name.
fn package() -> Option<&'static str> {
    static P: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    P.get_or_init(|| Some(windows::ApplicationModel::Package::Current().ok()?.Id().ok()?.FamilyName().ok()?.to_string())).as_deref()
}

/// The Microsoft Store edition: the Store installs and updates it, and it leaves out what a Store
/// app can't or mustn't do (registry tweaks, taking over File Explorer). LUMIBAR_STORE=1 shows
/// that edition from an ordinary build.
pub fn store() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| package().is_some() || std::env::var_os("LUMIBAR_STORE").is_some())
}

/// The folder our data folder is in: %APPDATA% (or `var`). A Store app's writes there land in a
/// private copy other apps can't open (Notepad, the browser), so it uses its own folder.
pub fn data_root(var: &str) -> Option<std::ffi::OsString> {
    match package() {
        Some(p) => Some(env_dir("LOCALAPPDATA").join("Packages").join(p).join("LocalState").into_os_string()),
        None => std::env::var_os(var),
    }
}

/// First run of the Store edition: ask before changing how Windows looks and works.
pub fn store_consent() {
    if !store() || crate::theme::settings().first_run_done {
        return;
    }
    let ask = |text: PCWSTR| unsafe { MessageBoxW(None, text, w!("LumiBar"), MB_YESNO | MB_ICONQUESTION | MB_SETFOREGROUND) == IDYES };
    let replace = ask(w!("Use LumiBar in place of the Windows taskbar?\n\nWhile LumiBar is running it hides the taskbar, shows its own Alt+Tab, Task View and screenshot tool, and animates windows as they minimize. Everything goes back when you quit LumiBar.\n\nChoose No to keep Windows as it is. You can change this in LumiBar settings."));
    let start = ask(w!("Start LumiBar when you sign in to Windows?\n\nYou can change this in LumiBar settings, or in Windows Settings > Apps > Startup."));
    crate::theme::update(|s| set_consent(s, replace, start));
}

fn set_consent(s: &mut crate::theme::Settings, replace: bool, start: bool) {
    (s.hide_taskbar, s.replace_alt_tab, s.replace_task_view, s.window_animations, s.prtsc_capture) = (replace, replace, replace, replace, replace);
    s.start_with_windows = start;
    s.share_safe = false; // changes the wallpaper while sharing: only when switched on
    s.files_takeover = false;
}

fn env_dir(var: &str) -> PathBuf {
    std::env::var_os(var).map(PathBuf::from).unwrap_or_default()
}
fn install_dir() -> PathBuf {
    env_dir("LOCALAPPDATA").join("Programs").join("LumiBar")
}
fn installed_exe() -> PathBuf {
    install_dir().join("LumiBar.exe")
}
/// Is this process the installed copy?
pub fn installed() -> bool {
    std::env::current_exe().is_ok_and(|e| e.starts_with(install_dir()))
}
fn shortcut() -> PathBuf {
    env_dir("APPDATA").join(r"Microsoft\Windows\Start Menu\Programs\LumiBar.lnk")
}

fn old_dir() -> PathBuf {
    env_dir("LOCALAPPDATA").join("Programs").join("NexusOS")
}

pub(crate) fn exe_of(pid: u32) -> Option<PathBuf> {
    use windows::Win32::System::Threading::{QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut buf, mut n) = ([0u16; 1024], 1024u32);
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n);
        let _ = CloseHandle(h);
        r.ok()?;
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..n as usize])))
    }
}

/// Running copies of us under either name (any folder), except this process.
fn running() -> Vec<u32> {
    // Other programs are called nexus.exe too: only the one from our old folder is ours.
    let old = named("nexus.exe").into_iter().filter(|p| exe_of(*p).is_some_and(|e| e.starts_with(old_dir())));
    named("lumibar.exe").into_iter().chain(old).collect()
}

/// Running programs whose exe has this name, except this process.
pub(crate) fn named(exe: &str) -> Vec<u32> {
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let me = GetCurrentProcessId();
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            if e.th32ProcessID != me && String::from_utf16_lossy(&e.szExeFile[..n]).eq_ignore_ascii_case(exe) {
                out.push(e.th32ProcessID);
            }
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

fn wait_gone(limit: Duration) -> bool {
    let t = Instant::now();
    while !running().is_empty() {
        if t.elapsed() > limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    true
}

/// Ask the old Nexus instance (its message window "NexusMessages") to quit. True if it was running.
fn quit_old() -> bool {
    unsafe {
        match FindWindowExW(HWND_MESSAGE, None, w!("NexusSurface"), w!("NexusMessages")) {
            Ok(h) if !h.is_invalid() => PostMessageW(h, crate::win::WM_QUIT_NEXUS, WPARAM(0), LPARAM(0)).is_ok(),
            _ => false,
        }
    }
}

/// Quit every other running copy (old Nexus and LumiBar) gracefully so each restores the
/// taskbar; whatever is still alive after a few seconds (hung, or a supervisor) is ended.
fn stop_running() {
    quit_old();
    crate::win::signal_quit();
    if wait_gone(Duration::from_secs(8)) {
        return;
    }
    for _ in 0..3 {
        for pid in running() {
            unsafe {
                if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) {
                    let _ = TerminateProcess(h, 1);
                    let _ = CloseHandle(h);
                }
            }
        }
        if wait_gone(Duration::from_secs(2)) {
            return;
        }
    }
}

/// First run after the rename: copy %APPDATA%\NexusOS to %APPDATA%\LumiBar (the old folder is
/// left alone) and move saved Wi-Fi portal sign-ins to their new Credential Manager name.
pub fn migrate() {
    let new = env_dir("APPDATA").join(crate::DATA_DIR);
    let old = env_dir("APPDATA").join("NexusOS");
    if !new.exists() && old.is_dir() {
        // The old app must not be writing while we copy; it quits gracefully (taskbar restored).
        if quit_old() {
            let t = Instant::now();
            while unsafe { FindWindowExW(HWND_MESSAGE, None, w!("NexusSurface"), w!("NexusMessages")) }.is_ok_and(|h| !h.is_invalid()) && t.elapsed().as_secs() < 5 {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        // Copy beside, then rename: a half-finished copy is never mistaken for migrated data.
        let tmp = new.with_extension("migrating");
        let _ = std::fs::remove_dir_all(&tmp);
        if copy_dir(&old, &tmp).is_ok() {
            let _ = std::fs::rename(&tmp, &new);
        }
    }
    migrate_credentials();
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &to.join(e.file_name()))?;
        } else {
            std::fs::copy(e.path(), to.join(e.file_name()))?;
        }
    }
    Ok(())
}

fn migrate_credentials() {
    use windows::Win32::Security::Credentials::{CredDeleteW, CredEnumerateW, CredFree, CredWriteW, CREDENTIALW, CRED_ENUMERATE_FLAGS, CRED_TYPE_GENERIC};
    unsafe {
        let (mut n, mut list): (u32, *mut *mut CREDENTIALW) = (0, std::ptr::null_mut());
        if CredEnumerateW(&HSTRING::from(format!("{OLD_CRED}*")), CRED_ENUMERATE_FLAGS(0), &mut n, &mut list).is_err() {
            return;
        }
        for i in 0..n as usize {
            let c = &**list.add(i);
            let Ok(name) = c.TargetName.to_string() else { continue };
            let Some(ssid) = name.strip_prefix(OLD_CRED) else { continue };
            let mut target: Vec<u16> = format!("{NEW_CRED}{ssid}").encode_utf16().chain(Some(0)).collect();
            let mut copy = *c;
            copy.TargetName = PWSTR(target.as_mut_ptr());
            if CredWriteW(&copy, 0).is_ok() {
                let _ = CredDeleteW(PCWSTR(c.TargetName.0), CRED_TYPE_GENERIC, 0);
            }
        }
        CredFree(list as _);
    }
}

/// The version `register` noted for the installed copy.
fn installed_version() -> Option<String> {
    let (mut buf, mut n) = ([0u16; 32], 64u32);
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(ARP_KEY), w!("DisplayVersion"), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as _), Some(&mut n)) };
    r.is_ok().then(|| String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)]))
}

/// Is version `a` older than `b` ("1.3.2" < "1.10.0")?
fn older(a: &str, b: &str) -> bool {
    let n = |v: &str| v.split('.').map(|p| p.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
    n(a) < n(b)
}

/// Double-clicked outside the install folder: offer to install, or to replace a different
/// installed version with this one.
/// True = installed (and the installed copy is starting), so this process should exit.
pub fn offer() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let update = installed_exe().exists();
    let same = || matches!((std::fs::read(&exe), std::fs::read(installed_exe())), (Ok(a), Ok(b)) if a == b);
    if installed() || (update && same()) || (!update && crate::win::instance().is_some()) {
        return false;
    }
    let newer = if update { installed_version().filter(|v| older(env!("CARGO_PKG_VERSION"), v)) } else { None };
    let text = if let Some(v) = &newer {
        format!("This is an OLDER LumiBar ({}). You have {v} installed.\n\nGo back to the older one? You would lose what {v} added and fixed.", env!("CARGO_PKG_VERSION"))
    } else if update {
        format!("Replace the installed LumiBar with this copy (version {})?\n\nYour settings are kept.", env!("CARGO_PKG_VERSION"))
    } else {
        format!(
            "Install LumiBar?\n\nIt will be copied to {}, added to the Start menu and started at sign-in.\n\nChoose No to just run it this once.",
            install_dir().display()
        )
    };
    let r = unsafe { MessageBoxW(None, &HSTRING::from(text), w!("LumiBar"), MB_YESNO | if newer.is_some() { MB_ICONWARNING | MB_DEFBUTTON2 } else { MB_ICONQUESTION }) };
    if r != IDYES {
        return newer.is_some(); // keep the newer one: don't run the old one beside it either
    }
    if let Err(e) = install() {
        unsafe { MessageBoxW(None, &HSTRING::from(format!("LumiBar could not be installed:\n{e}")), w!("LumiBar"), MB_ICONERROR) };
    }
    true
}

/// `--install`: copy this exe to %LOCALAPPDATA%\Programs\LumiBar, replace any running copy
/// (old Nexus included), migrate, register (Start menu, sign-in, Apps & features) and start it.
pub fn install() -> Result<PathBuf, String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let dest = installed_exe();
    stop_running();
    migrate();
    std::fs::create_dir_all(install_dir()).map_err(|e| e.to_string())?;
    if !same_file(&me, &dest) {
        // The exe of a just-ended process can stay locked for a moment.
        let t = Instant::now();
        while let Err(e) = std::fs::copy(&me, &dest) {
            if t.elapsed().as_secs() > 10 {
                return Err(format!("copy to {}: {e}", dest.display()));
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    // The old install folder (its exe is unlocked now that Nexus has quit).
    let _ = std::fs::remove_dir_all(old_dir());
    let _ = make_shortcut(&dest);
    crate::system::set_run_key(Some(&dest));
    register(&dest);
    std::process::Command::new(&dest).arg("--watch").spawn().map_err(|e| e.to_string())?;
    Ok(dest)
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y)
}

fn make_shortcut(exe: &Path) -> windows::core::Result<()> {
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let exe_h = HSTRING::from(exe.as_os_str());
        link.SetPath(&exe_h)?;
        link.SetArguments(w!("--watch"))?;
        link.SetIconLocation(&exe_h, 0)?;
        link.SetDescription(w!("LumiBar"))?;
        if let Some(dir) = exe.parent() {
            link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
        }
        link.cast::<IPersistFile>()?.Save(&HSTRING::from(shortcut().as_os_str()), true)
    }
}

/// The Apps & features (Add/Remove Programs) entry.
fn register(exe: &Path) {
    let exe_s = exe.display().to_string();
    let kb = std::fs::metadata(exe).map(|m| (m.len() / 1024) as u32).unwrap_or(0);
    unsafe {
        let mut hk = HKEY::default();
        if RegCreateKeyExW(HKEY_CURRENT_USER, &HSTRING::from(ARP_KEY), 0, PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, None, &mut hk, None).is_err() {
            return;
        }
        let sz = |name: &str, v: &str| {
            let w: Vec<u16> = v.encode_utf16().chain(Some(0)).collect();
            let _ = RegSetValueExW(hk, &HSTRING::from(name), 0, REG_SZ, Some(std::slice::from_raw_parts(w.as_ptr() as *const u8, w.len() * 2)));
        };
        let dword = |name: &str, v: u32| {
            let _ = RegSetValueExW(hk, &HSTRING::from(name), 0, REG_DWORD, Some(&v.to_le_bytes()));
        };
        sz("DisplayName", "LumiBar");
        sz("DisplayIcon", &format!("{exe_s},0"));
        sz("DisplayVersion", env!("CARGO_PKG_VERSION"));
        sz("Publisher", "LumiBar");
        sz("InstallLocation", &install_dir().display().to_string());
        sz("UninstallString", &format!("\"{exe_s}\" --uninstall"));
        dword("EstimatedSize", kb);
        dword("NoModify", 1);
        dword("NoRepair", 1);
        let _ = RegCloseKey(hk);
    }
}

/// `--uninstall`: quit LumiBar, undo the registration, delete the install folder. Settings in
/// %APPDATA%\LumiBar are kept.
pub fn uninstall() {
    stop_running();
    crate::plugins::companions::stop_bundled(); // LumiBar does this as it quits; it may have been killed
    crate::system::clean_up_after_crash();
    let _ = std::fs::remove_file(shortcut());
    crate::system::set_run_key(None);
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(ARP_KEY));
    }
    let data = env_dir("APPDATA").join(crate::DATA_DIR);
    let text = format!("LumiBar has been removed.\n\nYour settings are kept in {} (delete that folder to remove them too). If you added Claude Code hooks for LumiBar, remove them from Claude's settings.json.", data.display());
    unsafe { MessageBoxW(None, &HSTRING::from(text), w!("LumiBar"), MB_ICONINFORMATION) };
    // Last: this exe can only be deleted once the message above is closed and we exit.
    let dir = install_dir();
    let inside = std::env::current_exe().is_ok_and(|e| e.starts_with(&dir));
    if inside {
        // This exe is in the folder: let a hidden cmd remove it a moment after we exit.
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("cmd")
            .raw_arg(format!("/c ping -n 3 127.0.0.1 >nul & rd /s /q \"{}\"", dir.display()))
            .current_dir(std::env::temp_dir())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    } else {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_copy_is_told_apart() {
        assert!(older("1.3.1", "1.3.2") && older("1.9.0", "1.10.0"));
        assert!(!older("1.4.0", "1.4.0") && !older("1.4.0", "1.3.9") && !older("1.4.0", ""));
    }

    #[test]
    fn store_edition_asks_first() {
        let mut s = crate::theme::Settings::default();
        set_consent(&mut s, false, false);
        assert!(!(s.hide_taskbar || s.replace_alt_tab || s.replace_task_view || s.window_animations || s.prtsc_capture || s.start_with_windows || s.files_takeover || s.share_safe));
        set_consent(&mut s, true, true);
        assert!(s.hide_taskbar && s.start_with_windows && !s.files_takeover);
        assert!(package().is_none() && data_root("APPDATA") == std::env::var_os("APPDATA"), "an ordinary build keeps %APPDATA%");
    }
}
