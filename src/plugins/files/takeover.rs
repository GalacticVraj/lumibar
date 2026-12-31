//! Lumi Files instead of Explorer: folders and drives opened anywhere (double-click on the
//! desktop, "Open folder" in apps) start `LumiBar --files "<path>"` through a per-user default
//! verb that exists only while LumiBar runs; Win+E and the dock's Explorer icon open Lumi Files;
//! Explorer windows that still appear are reopened in Lumi Files. Virtual places Lumi Files
//! doesn't show (Control Panel, Network, …) stay in Explorer.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::core::{Interface, HSTRING, PCWSTR, VARIANT};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, IServiceProvider, CLSCTX_ALL};
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetClassNameW, IsWindowVisible, PostMessageW, ShowWindow, SW_HIDE, SW_SHOW, WM_CLOSE};

use crate::win;

/// The verb's key name under `…\shell`.
pub(super) const VERB: &str = "LumiFiles";
/// This PC and the Recycle Bin: their desktop icons open through these CLSIDs' default verb.
pub(super) const PC_CLSID: &str = "{20D04FE0-3AEA-1069-A2D8-08002B30309D}";
pub(super) const BIN_CLSID: &str = "{645FF040-5081-101B-9F08-00AA002F954E}";
/// Where the verb lives for real.
const CLASSES: &str = r"Software\Classes";
/// `dwData` of the WM_COPYDATA `LumiBar --files "<path>"` sends ("LMFS").
pub const COPYDATA_ID: usize = 0x4C4D_4653;
/// Poll caught Explorer windows for where they're going.
pub const TIMER_CATCH: usize = 0xF121;

/// On (the setting): LumiBar opens folders, not Explorer.
pub static ON: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// Explorer windows to leave alone: open before takeover started, or opened on purpose.
    static KNOWN: RefCell<HashSet<isize>> = RefCell::new(HashSet::new());
    /// Explorer windows caught, hidden, waiting to say where they're going.
    static CAUGHT: RefCell<Vec<(isize, Instant)>> = const { RefCell::new(Vec::new()) };
}

/// Until then, new Explorer windows are wanted (Open in Explorer, the fallback). Set from any thread.
static PASS_UNTIL: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

fn key(path: &str) -> HSTRING {
    HSTRING::from(path)
}

pub(super) fn reg_get(path: &str, name: &str) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut n = (buf.len() * 2) as u32;
    let name = HSTRING::from(name);
    unsafe { RegGetValueW(HKEY_CURRENT_USER, &key(path), &name, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as _), Some(&mut n)).ok().ok()? };
    Some(String::from_utf16_lossy(&buf[..(n as usize / 2).saturating_sub(1)]))
}

pub(super) fn reg_set(path: &str, name: &str, value: &str) {
    let v: Vec<u16> = value.encode_utf16().chain([0]).collect();
    let name = HSTRING::from(name);
    unsafe {
        let _ = RegSetKeyValueW(HKEY_CURRENT_USER, &key(path), if name.is_empty() { PCWSTR::null() } else { PCWSTR(name.as_ptr()) }, REG_SZ.0, Some(v.as_ptr() as _), (v.len() * 2) as u32);
    }
}

pub(super) fn delete_tree(path: &str) {
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &key(path));
        let _ = RegDeleteKeyW(HKEY_CURRENT_USER, &key(path));
    }
}

fn delete_value(path: &str) {
    unsafe {
        let mut k = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, &key(path), 0, KEY_SET_VALUE, &mut k).is_ok() {
            let _ = RegDeleteValueW(k, PCWSTR::null());
            let _ = RegCloseKey(k);
        }
    }
}

/// Make "open" on folders and drives run `exe --files "<path>"`, unless another app already
/// owns their default verb.
pub(super) fn write_keys(root: &str, exe: &str) {
    for kind in ["Directory", "Drive"] {
        let shell = format!(r"{root}\{kind}\shell");
        if reg_get(&shell, "").is_some_and(|v| !v.is_empty() && v != VERB) {
            continue;
        }
        reg_set(&format!(r"{shell}\{VERB}"), "", "Open in Lumi Files");
        reg_set(&format!(r"{shell}\{VERB}\command"), "", &format!(r#""{exe}" --files "%1""#));
        reg_set(&shell, "", VERB);
    }
    for (clsid, loc) in [(PC_CLSID, "pc"), (BIN_CLSID, "bin")] {
        let shell = format!(r"{root}\CLSID\{clsid}\shell");
        if reg_get(&shell, "").is_some_and(|v| !v.is_empty() && v != VERB) {
            continue;
        }
        reg_set(&format!(r"{shell}\{VERB}"), "", "Open in Lumi Files");
        reg_set(&format!(r"{shell}\{VERB}\command"), "", &format!(r#""{exe}" --files {loc}"#));
        reg_set(&shell, "", VERB);
    }
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
}

/// Put folders back to Explorer (only what `write_keys` made).
pub(super) fn remove_keys(root: &str) {
    for kind in ["Directory", "Drive"] {
        let shell = format!(r"{root}\{kind}\shell");
        if reg_get(&shell, "").as_deref() == Some(VERB) {
            delete_value(&shell);
        }
        delete_tree(&format!(r"{shell}\{VERB}"));
    }
    for clsid in [PC_CLSID, BIN_CLSID] {
        let shell = format!(r"{root}\CLSID\{clsid}\shell");
        if reg_get(&shell, "").as_deref() == Some(VERB) {
            delete_value(&shell);
        }
        delete_tree(&format!(r"{shell}\{VERB}"));
    }
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
}

#[cfg(test)]
pub(super) fn keys_present(root: &str) -> bool {
    reg_get(&format!(r"{root}\Directory\shell"), "").as_deref() == Some(VERB)
}

/// `--files` and its optional path.
pub fn files_arg(args: &[String]) -> Option<Option<String>> {
    let i = args.iter().position(|a| a == "--files")?;
    let p = args.get(i + 1).filter(|p| !p.starts_with("--")).map(|p| p.trim_end_matches(['"', '\\'])).unwrap_or_default();
    Some(Some(if p.len() == 2 && p.ends_with(':') { format!(r"{p}\") } else { p.to_string() }).filter(|p| !p.is_empty()))
}

/// `LumiBar --files [path]` with no LumiBar running (it crashed and left the verb): put folders
/// back to Explorer and open this one there.
pub fn fallback(path: Option<&str>) {
    remove_keys(CLASSES);
    let arg = match path {
        Some("pc") => "shell:MyComputerFolder".to_string(),
        Some("bin") => "shell:RecycleBinFolder".to_string(),
        Some(p) => format!("\"{p}\""),
        None => String::new(),
    };
    crate::apps::launch_with("explorer.exe", &arg);
}

/// Where an Explorer window's parsing name points, in Lumi Files terms; None to leave it.
pub(super) fn target_of(parsing: &str) -> Option<String> {
    let p = parsing.to_ascii_lowercase();
    match p.as_str() {
        "::{20d04fe0-3aea-1069-a2d8-08002b30309d}" => Some("pc".into()),
        "::{f874310e-b6b7-47dc-bc84-b9e6b38f5903}" => Some("home".into()),
        "::{645ff040-5081-101b-9f08-00aa002f954e}" => Some("bin".into()),
        _ if p.len() >= 3 && p.as_bytes()[1] == b':' && p.as_bytes()[2] == b'\\' && p.as_bytes()[0].is_ascii_alphabetic() => Some(parsing.into()),
        _ => None,
    }
}

/// Turn the takeover on or off (the setting, LumiBar start and quit).
pub fn set(on: bool) {
    let on = on && !crate::install::store();
    ON.store(on, Ordering::Relaxed);
    crate::input::WIN_E.store(on, Ordering::Relaxed);
    if on {
        if let Ok(exe) = std::env::current_exe() {
            write_keys(CLASSES, &exe.to_string_lossy());
        }
        // Explorer windows already open stay.
        KNOWN.with(|k| k.borrow_mut().extend(explorer_windows()));
    } else {
        remove_keys(CLASSES);
    }
}

/// Folders open in Explorer again (uninstall, or LumiBar keeps crashing).
pub fn undo() {
    remove_keys(CLASSES);
}

/// Let Explorer windows through for a moment: the user asked for Explorer.
pub fn pass() {
    if let Ok(mut p) = PASS_UNTIL.lock() {
        *p = Some(Instant::now() + Duration::from_secs(5));
    }
}

fn is_explorer(h: HWND) -> bool {
    let mut buf = [0u16; 32];
    let n = unsafe { GetClassNameW(h, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..n]) == "CabinetWClass"
}

/// Explorer windows on screen now.
fn explorer_windows() -> Vec<isize> {
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> windows::Win32::Foundation::BOOL {
        // Visible only: Windows keeps a hidden one preloaded and shows it for the next Explorer.
        if is_explorer(h) && IsWindowVisible(h).as_bool() {
            (*(lp.0 as *mut Vec<isize>)).push(h.0 as isize);
        }
        true.into()
    }
    let mut v: Vec<isize> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut v as *mut _ as isize));
    }
    v
}

/// A window appeared (shell events): a new Explorer window is hidden and reopened in Lumi Files.
pub fn on_shown(h: isize) {
    if !ON.load(Ordering::Relaxed) || KNOWN.with(|k| k.borrow().contains(&h)) || CAUGHT.with(|c| c.borrow().iter().any(|x| x.0 == h)) {
        return;
    }
    let hw = HWND(h as _);
    if !is_explorer(hw) {
        return;
    }
    if PASS_UNTIL.lock().ok().and_then(|p| *p).is_some_and(|t| Instant::now() < t) {
        KNOWN.with(|k| k.borrow_mut().insert(h));
        return;
    }
    unsafe {
        let _ = ShowWindow(hw, SW_HIDE);
    }
    CAUGHT.with(|c| c.borrow_mut().push((h, Instant::now())));
    win::set_timer(TIMER_CATCH, 50);
}

/// TIMER_CATCH: each caught window either says where it's going (closed, opened in Lumi Files),
/// is somewhere Lumi Files doesn't go (shown again, left alone), or takes too long (shown again).
pub fn tick() {
    let caught = CAUGHT.with(|c| std::mem::take(&mut *c.borrow_mut()));
    let mut waiting = Vec::new();
    for (h, since) in caught {
        let hw = HWND(h as _);
        match settled(hw) {
            Some(Some(t)) => unsafe {
                let _ = PostMessageW(hw, WM_CLOSE, WPARAM(0), LPARAM(0));
                super::host::open(Some(t));
            },
            Some(None) => release(h),
            None if since.elapsed() > Duration::from_secs(5) => release(h), // measured: 1.4–2.7 s to know
            None => waiting.push((h, since)),
        }
    }
    if waiting.is_empty() {
        win::kill_timer(TIMER_CATCH);
    }
    CAUGHT.with(|c| c.borrow_mut().extend(waiting));
}

fn release(h: isize) {
    KNOWN.with(|k| k.borrow_mut().insert(h));
    unsafe {
        let _ = ShowWindow(HWND(h as _), SW_SHOW);
    }
}

/// Where a caught Explorer window has finished going: `Some(target)` once it got there (the title
/// names the folder it shows), `None` while it's still on its way. The target is None for places
/// Lumi Files leaves to Explorer.
fn settled(h: HWND) -> Option<Option<String>> {
    let (parsing, display) = location(h)?;
    let mut b = [0u16; 512];
    let n = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(h, &mut b) } as usize;
    let title = String::from_utf16_lossy(&b[..n]);
    title.starts_with(&display).then(|| target_of(&parsing).filter(|t| browsable(t)))
}

/// A real folder (or This PC, Home, the bin), or a ZIP (the page opens it like one). A folder
/// inside a ZIP has a path too, but only Explorer knows it.
fn browsable(target: &str) -> bool {
    !target.contains('\\') || std::path::Path::new(target).is_dir() || is_zip(target)
}

fn is_zip(target: &str) -> bool {
    target.to_ascii_lowercase().ends_with(".zip") && std::path::Path::new(target).is_file()
}

/// The parsing and display names of the folder an Explorer window shows, once it has one.
fn location(h: HWND) -> Option<(String, String)> {
    unsafe {
        let sw: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL).ok()?;
        for i in 0..sw.Count().ok()? {
            let Ok(disp) = sw.Item(&VARIANT::from(i)) else { continue };
            let Ok(sp) = disp.cast::<IServiceProvider>() else { continue };
            let Ok(sb) = sp.QueryService::<IShellBrowser>(&SID_STopLevelBrowser) else { continue };
            // Explorer has tabs: the browser's window is the tab, inside the top-level window.
            if sb.GetWindow().ok().map(|w| windows::Win32::UI::WindowsAndMessaging::GetAncestor(w, windows::Win32::UI::WindowsAndMessaging::GA_ROOT)) != Some(h) {
                continue;
            }
            let fv: IFolderView = sb.QueryActiveShellView().ok()?.cast().ok()?;
            let pidl = fv.GetFolder::<IPersistFolder2>().ok()?.GetCurFolder().ok()?;
            let text = |kind| -> Option<String> {
                let n = SHGetNameFromIDList(pidl, kind).ok()?;
                let s = n.to_string().ok();
                CoTaskMemFree(Some(n.0 as _));
                s
            };
            let r = text(SIGDN_DESKTOPABSOLUTEPARSING).zip(text(SIGDN_NORMALDISPLAY));
            CoTaskMemFree(Some(pidl as _));
            return r;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(name: &str) -> String {
        format!(r"Software\LumiBarTest-{}-{name}\Classes", std::process::id())
    }

    #[test]
    fn verb_keys_written_and_removed() {
        let r = root("verb");
        write_keys(&r, r"C:\Apps\LumiBar.exe");
        for kind in ["Directory", "Drive"] {
            assert_eq!(reg_get(&format!(r"{r}\{kind}\shell"), "").as_deref(), Some(VERB));
            assert_eq!(reg_get(&format!(r"{r}\{kind}\shell\{VERB}\command"), "").as_deref(), Some(r#""C:\Apps\LumiBar.exe" --files "%1""#));
        }
        // This PC and the Recycle Bin (desktop icons) open in Lumi Files directly, not through Explorer.
        for (clsid, loc) in [(PC_CLSID, "pc"), (BIN_CLSID, "bin")] {
            assert_eq!(reg_get(&format!(r"{r}\CLSID\{clsid}\shell"), "").as_deref(), Some(VERB));
            assert_eq!(reg_get(&format!(r"{r}\CLSID\{clsid}\shell\{VERB}\command"), "").as_deref(), Some(format!(r#""C:\Apps\LumiBar.exe" --files {loc}"#).as_str()));
        }
        assert!(keys_present(&r));
        remove_keys(&r);
        assert!(!keys_present(&r));
        assert_eq!(reg_get(&format!(r"{r}\CLSID\{PC_CLSID}\shell"), ""), None);
        assert_eq!(reg_get(&format!(r"{r}\CLSID\{BIN_CLSID}\shell\{VERB}\command"), ""), None);
        assert_eq!(reg_get(&format!(r"{r}\Directory\shell"), ""), None);
        delete_tree(r.trim_end_matches(r"\Classes"));
    }

    #[test]
    fn someone_elses_default_verb_is_left_alone() {
        let r = root("other");
        reg_set(&format!(r"{r}\Directory\shell"), "", "theirs");
        write_keys(&r, r"C:\Apps\LumiBar.exe");
        assert_eq!(reg_get(&format!(r"{r}\Directory\shell"), "").as_deref(), Some("theirs"));
        remove_keys(&r);
        assert_eq!(reg_get(&format!(r"{r}\Directory\shell"), "").as_deref(), Some("theirs"));
        delete_tree(r.trim_end_matches(r"\Classes"));
    }

    #[test]
    fn a_zip_opened_in_explorer_comes_along() {
        let d = std::env::temp_dir().join(format!("lumibar-zip-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let zip = d.join("a.zip");
        std::fs::write(&zip, b"PK").unwrap();
        let ok = |p: &std::path::Path| browsable(&p.to_string_lossy());
        let got = (ok(&d), ok(&zip), ok(&zip.join("inside")), browsable("pc"));
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(got, (true, true, false, true));
    }

    #[test]
    fn where_explorer_was_going() {
        assert_eq!(target_of(r"C:\Users\you\Documents").as_deref(), Some(r"C:\Users\you\Documents"));
        assert_eq!(target_of(r"D:\").as_deref(), Some(r"D:\"));
        assert_eq!(target_of("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}").as_deref(), Some("pc"));
        assert_eq!(target_of("::{f874310e-b6b7-47dc-bc84-b9e6b38f5903}").as_deref(), Some("home"));
        assert_eq!(target_of("::{645FF040-5081-101B-9F08-00AA002F954E}").as_deref(), Some("bin"));
        assert_eq!(target_of("::{26EE0668-A00A-44D7-9371-BEB064C98683}"), None, "Control Panel stays in Explorer");
        assert_eq!(target_of(r"\\server\share"), None, "network shares stay in Explorer");
        assert_eq!(target_of(""), None);
    }

    #[test]
    fn preloaded_hidden_explorer_is_not_left_alone() {
        use windows::Win32::UI::WindowsAndMessaging::*;
        unsafe extern "system" fn wp(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> windows::Win32::Foundation::LRESULT {
            DefWindowProcW(h, m, w, l)
        }
        unsafe {
            let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap();
            let wc = WNDCLASSW { lpfnWndProc: Some(wp), hInstance: inst.into(), lpszClassName: windows::core::w!("CabinetWClass"), ..Default::default() };
            RegisterClassW(&wc);
            let mk = |style: WINDOW_STYLE| CreateWindowExW(WINDOW_EX_STYLE(0), windows::core::w!("CabinetWClass"), windows::core::w!("t"), style, -32000, -32000, 10, 10, None, None, inst, None).unwrap();
            let hidden = mk(WS_POPUP);
            let shown = mk(WS_POPUP | WS_VISIBLE);
            let open = explorer_windows();
            assert!(open.contains(&(shown.0 as isize)));
            assert!(!open.contains(&(hidden.0 as isize)), "a hidden (preloaded) Explorer window gets caught when it's shown");
            let _ = DestroyWindow(hidden);
            let _ = DestroyWindow(shown);
        }
    }

    /// Opens real Explorer windows (briefly, then closes them): run on request.
    #[test]
    #[ignore]
    fn real_explorer_timeline() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        let mut got = Vec::new();
        for arg in [r#""C:\Program Files""#, "shell:MyComputerFolder"] {
            let before: HashSet<isize> = all_explorer().into_iter().collect();
            std::process::Command::new("explorer.exe").arg(arg).spawn().unwrap();
            let t0 = Instant::now();
            let mut h = None;
            while h.is_none() && t0.elapsed() < Duration::from_secs(5) {
                h = all_explorer().into_iter().find(|w| !before.contains(w) || unsafe { IsWindowVisible(HWND(*w as _)).as_bool() } && !explorer_windows_before(&before, *w));
                std::thread::sleep(Duration::from_millis(20));
            }
            let h = h.expect("a new Explorer window");
            let t1 = Instant::now();
            let mut settled_at = None;
            let mut last = String::new();
            while t1.elapsed() < Duration::from_secs(2) {
                let now = format!("{:?} | {}", location(HWND(h as _)).map(|l| l.0), title(HWND(h as _)));
                if settled_at.is_none() {
                    if let Some(t) = settled(HWND(h as _)) {
                        settled_at = Some(t);
                    }
                }
                if now != last {
                    eprintln!("{arg} +{}ms new={} {now}", t1.elapsed().as_millis(), !before.contains(&h));
                    last = now;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            unsafe {
                let _ = PostMessageW(HWND(h as _), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            std::thread::sleep(Duration::from_millis(500));
            got.push(settled_at.flatten());
        }
        assert_eq!(got, [Some(r"C:\Program Files".to_string()), Some("pc".to_string())]);
    }
    fn all_explorer() -> Vec<isize> {
        unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> windows::Win32::Foundation::BOOL {
            if is_explorer(h) {
                (*(lp.0 as *mut Vec<isize>)).push(h.0 as isize);
            }
            true.into()
        }
        let mut v: Vec<isize> = Vec::new();
        unsafe {
            let _ = EnumWindows(Some(each), LPARAM(&mut v as *mut _ as isize));
        }
        v
    }
    /// A window that existed before counts as new once it turns visible (the preloaded one).
    fn explorer_windows_before(before: &HashSet<isize>, w: isize) -> bool {
        !before.contains(&w)
    }
    fn title(h: HWND) -> String {
        let mut b = [0u16; 256];
        let n = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(h, &mut b) } as usize;
        String::from_utf16_lossy(&b[..n])
    }

    #[test]
    fn files_argument() {
        let a = |v: &[&str]| files_arg(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(a(&["LumiBar.exe", "--files"]), Some(None));
        assert_eq!(a(&["LumiBar.exe", "--files", r"C:\x y"]), Some(Some(r"C:\x y".into())));
        assert_eq!(a(&["LumiBar.exe", "--files", ""]), Some(None));
        // `"C:\"` on the command line: the backslash escapes the quote.
        assert_eq!(a(&["LumiBar.exe", "--files", "C:\""]), Some(Some(r"C:\".into())));
        assert_eq!(a(&["LumiBar.exe", "--files", r"D:\Photos\"]), Some(Some(r"D:\Photos".into())));
        assert_eq!(a(&["LumiBar.exe"]), None);
    }
}
