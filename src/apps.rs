//! App model: pinned apps (seeded from the user's real taskbar pins), shortcut resolution,
//! icon extraction (crisp 256px shell icons, incl. UWP/Store apps) and launching.

use std::cell::RefCell;
use std::collections::HashMap;

use windows::core::{Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::DeleteObject;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gfx::gfx;
use crate::shell::{self, AppWindow};

/// One dock entry: a pinned app and/or a group of running windows.
#[derive(Clone, Debug)]
pub struct DockApp {
    /// Stable id: the launch target (lnk path / exe / shell:AppsFolder\AUMID).
    pub id: String,
    pub name: String,
    pub exe: Option<String>,
    pub aumid: Option<String>,
    pub pinned: bool,
    /// Window handles, most recently used first.
    pub windows: Vec<isize>,
}

impl DockApp {
    pub fn matches(&self, w: &AppWindow) -> bool {
        if let (Some(a), Some(b)) = (&self.aumid, &w.aumid) {
            if a.eq_ignore_ascii_case(b) {
                return true;
            }
        }
        match &self.exe {
            Some(e) => !w.exe.is_empty() && *e == w.exe && !e.ends_with("applicationframehost.exe") && (self.aumid.is_none() || w.aumid.is_none()),
            None => false,
        }
    }
    pub fn icon_source(&self) -> String {
        match (&self.aumid, &self.exe) {
            (Some(a), _) if self.id.starts_with("shell:") => format!("shell:AppsFolder\\{a}"),
            _ if self.id.to_lowercase().ends_with(".lnk") => self.id.clone(),
            (_, Some(e)) => e.clone(),
            (Some(a), None) => format!("shell:AppsFolder\\{a}"),
            _ => self.id.clone(),
        }
    }
    pub fn running(&self) -> bool {
        !self.windows.is_empty()
    }
}

#[derive(Clone, Debug, Default)]
struct LinkInfo {
    target: Option<String>,
    aumid: Option<String>,
}

thread_local! {
    static LINKS: RefCell<HashMap<String, LinkInfo>> = RefCell::new(HashMap::new());
    static ICONS: RefCell<HashMap<String, Option<IWICBitmapSource>>> = RefCell::new(HashMap::new());
    /// Friendly names of shell:AppsFolder targets (successful lookups only).
    static NAMES: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
}

/// The (lower-cased) target of a .lnk shortcut.
pub fn link_target(path: &str) -> Option<String> {
    resolve_link(path).target
}

fn resolve_link(path: &str) -> LinkInfo {
    if let Some(i) = LINKS.with(|l| l.borrow().get(path).cloned()) {
        return i;
    }
    let info = unsafe {
        (|| -> Option<LinkInfo> {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
            let pf: IPersistFile = link.cast().ok()?;
            pf.Load(&HSTRING::from(path), STGM_READ).ok()?;
            let mut buf = [0u16; 1024];
            let _ = link.GetPath(&mut buf, std::ptr::null_mut(), 0);
            let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
            let raw = String::from_utf16_lossy(&buf[..n]);
            let target = if raw.is_empty() { None } else { Some(expand_env(&raw).to_lowercase()) };
            let aumid = link.cast::<IPropertyStore>().ok().and_then(|s| shell::read_string_prop(&s, &shell::PKEY_APPUSERMODEL_ID));
            Some(LinkInfo { target, aumid })
        })()
        .unwrap_or_default()
    };
    LINKS.with(|l| l.borrow_mut().insert(path.to_string(), info.clone()));
    info
}

/// Expand %VARS% in a path or command line.
pub fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        if let Some(j) = after.find('%') {
            let name = &after[..j];
            out.push_str(&std::env::var(name).unwrap_or_else(|_| format!("%{name}%")));
            rest = &after[j + 1..];
        } else {
            out.push_str(&rest[i..]);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

/// Build a DockApp description for a pinned launch target.
pub fn pinned_app(target: &str) -> DockApp {
    let lower = target.to_lowercase();
    let (exe, aumid) = if lower.ends_with(".lnk") {
        let i = resolve_link(target);
        (i.target.filter(|t| t.ends_with(".exe")), i.aumid)
    } else if let Some(a) = target.strip_prefix("shell:AppsFolder\\") {
        (None, Some(a.to_string()))
    } else {
        (Some(lower.clone()), None)
    };
    DockApp { id: target.to_string(), name: display_name(target), exe, aumid, pinned: true, windows: Vec::new() }
}

pub fn display_name(target: &str) -> String {
    if let Some(a) = target.strip_prefix("shell:AppsFolder\\") {
        // Cached: the dock rebuilds on every window change and settings tweak (slider drags
        // fire ~10×/s), and an AppsFolder lookup costs milliseconds of UI thread each time.
        if let Some(n) = NAMES.with(|c| c.borrow().get(target).cloned()) {
            return n;
        }
        // Friendly name from the shell item.
        unsafe {
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(target), None) {
                if let Ok(n) = item.GetDisplayName(SIGDN_NORMALDISPLAY) {
                    let s = n.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(n.0 as _));
                    if !s.is_empty() {
                        NAMES.with(|c| c.borrow_mut().insert(target.to_string(), s.clone()));
                        return s;
                    }
                }
            }
        }
        return a.split('!').next().unwrap_or(a).split('_').next().unwrap_or(a).to_string();
    }
    std::path::Path::new(target).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| target.to_string())
}

/// Seed pins from the real Windows taskbar the first time LumiBar runs.
pub fn taskbar_pins() -> Vec<String> {
    let mut out = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let dir = std::path::PathBuf::from(appdata).join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar");
        if let Ok(rd) = std::fs::read_dir(dir) {
            let mut v: Vec<_> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().map(|e| e.eq_ignore_ascii_case("lnk")).unwrap_or(false)).collect();
            v.sort();
            out.extend(v.into_iter().map(|p| p.to_string_lossy().to_string()));
        }
    }
    if out.is_empty() {
        out.push(r"C:\Windows\explorer.exe".into());
    }
    out
}

/// Group running windows into dock apps: pinned first (in pin order), then running-only apps
/// in order of first appearance (stable — icons never jump around).
pub fn build(pins: &[String], windows: &[AppWindow], previous: &[DockApp]) -> Vec<DockApp> {
    let mut apps: Vec<DockApp> = pins.iter().map(|p| pinned_app(p)).collect();
    // Keep running-only apps in their previous order.
    for p in previous.iter().filter(|a| !a.pinned) {
        if !apps.iter().any(|a| a.id == p.id) {
            apps.push(DockApp { windows: Vec::new(), ..p.clone() });
        }
    }
    for w in windows {
        if let Some(a) = apps.iter_mut().find(|a| a.matches(w)) {
            a.windows.push(w.hwnd);
            continue;
        }
        // An app ID Windows doesn't know (a portable app, a browser with its own data folder) has no
        // icon and can't be launched: go by the exe instead.
        let aumid = w.aumid.clone().filter(|a| w.exe.is_empty() || w.exe.ends_with("applicationframehost.exe") || known_app(a));
        let w = &AppWindow { aumid, ..w.clone() };
        let id = w.icon_source();
        if let Some(a) = apps.iter_mut().find(|a| a.id == id) {
            a.windows.push(w.hwnd);
            continue;
        }
        let name = if w.aumid.is_some() { display_name(&format!("shell:AppsFolder\\{}", w.aumid.as_ref().unwrap())) } else { pretty_exe_name(&w.exe, &w.title) };
        apps.push(DockApp { id, name, exe: (!w.exe.is_empty()).then(|| w.exe.clone()), aumid: w.aumid.clone(), pinned: false, windows: vec![w.hwnd] });
    }
    apps.retain(|a| a.pinned || a.running());
    apps
}

/// False only when Windows says there is no such app (any other error may pass).
fn known_app(aumid: &str) -> bool {
    let item = unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(format!("shell:AppsFolder\\{aumid}")), None) };
    !item.is_err_and(|e| e.code() == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND.to_hresult())
}

fn pretty_exe_name(exe: &str, title: &str) -> String {
    // Prefer the file description from the exe's shell item; fall back to the window title tail.
    unsafe {
        if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(exe), None) {
            if let Ok(n) = item.GetDisplayName(SIGDN_NORMALDISPLAY) {
                let s = n.to_string().unwrap_or_default();
                CoTaskMemFree(Some(n.0 as _));
                let s = s.trim_end_matches(".exe").to_string();
                if !s.is_empty() {
                    return capitalize(&s);
                }
            }
        }
    }
    title.rsplit(" - ").next().unwrap_or(title).to_string()
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

// ───────────────────────────── icons ─────────────────────────────

/// High-resolution icon for any shell parsing name (path, .lnk, shell:AppsFolder\AUMID). Cached.
pub fn icon(source: &str) -> Option<IWICBitmapSource> {
    if let Some(v) = icon_cached(source) {
        return v;
    }
    let v = icon_hbitmap(source, 256, true).and_then(icon_from_hbitmap);
    cache_icon(source, &v);
    v
}

/// Cache lookup only (never touches the shell).
pub fn icon_cached(source: &str) -> Option<Option<IWICBitmapSource>> {
    ICONS.with(|c| c.borrow().get(source).cloned())
}

/// Remember a loaded icon (`icon`'s rules), so later sync lookups are instant.
pub fn cache_icon(source: &str, v: &Option<IWICBitmapSource>) {
    // Cache app icons only (exe / shortcut / AUMID); arbitrary files would grow it unbounded.
    let lower = source.to_ascii_lowercase();
    // Only successes: a failed load (shell not ready yet, e.g. right after startup) is retried.
    if v.is_some() && (lower.ends_with(".exe") || lower.ends_with(".lnk") || lower.starts_with("shell:")) {
        ICONS.with(|c| c.borrow_mut().insert(source.to_string(), v.clone()));
    }
}

/// The slow half of an icon load (shell extraction, often tens of ms): safe on any COM
/// thread. Returns a raw HBITMAP the caller hands to `icon_from_hbitmap`.
pub fn icon_hbitmap(source: &str, px: i32, icon_only: bool) -> Option<isize> {
    unsafe {
        let f: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(source), None).ok()?;
        let mut flags = SIIGBF_BIGGERSIZEOK;
        if icon_only {
            flags |= SIIGBF_ICONONLY;
        }
        Some(f.GetImage(SIZE { cx: px, cy: px }, flags).ok()?.0 as isize)
    }
}

/// The fast half (UI thread): HBITMAP → WIC bitmap. Consumes (deletes) `hbm`.
pub fn icon_from_hbitmap(hbm: isize) -> Option<IWICBitmapSource> {
    use windows::Win32::Graphics::Gdi::HBITMAP;
    let hbm = HBITMAP(hbm as _);
    unsafe {
        let wic = &gfx().wic;
        let src: Option<IWICBitmapSource> = wic.CreateBitmapFromHBITMAP(hbm, None, WICBitmapUsePremultipliedAlpha).ok().and_then(|b| b.cast().ok());
        // Some shell bitmaps carry no alpha at all → treat as opaque.
        let src = match src {
            Some(s) if all_transparent(&s) => wic.CreateBitmapFromHBITMAP(hbm, None, WICBitmapIgnoreAlpha).ok().and_then(|b| b.cast().ok()),
            s => s,
        };
        let _ = DeleteObject(hbm);
        src
    }
}

fn all_transparent(src: &IWICBitmapSource) -> bool {
    unsafe {
        let (mut w, mut h) = (0u32, 0u32);
        if src.GetSize(&mut w, &mut h).is_err() || w == 0 || h == 0 {
            return true;
        }
        let row = (w * 4) as usize;
        let mut buf = vec![0u8; row];
        let mid = WICRect { X: 0, Y: (h / 2) as i32, Width: w as i32, Height: 1 };
        if src.CopyPixels(&mid, row as u32, &mut buf).is_err() {
            return false;
        }
        buf.chunks_exact(4).all(|p| p[3] == 0)
    }
}

/// Icon for a live window: its app's shell icon, falling back to the window's own HICON.
pub fn window_icon(w: &AppWindow) -> Option<IWICBitmapSource> {
    let src = w.icon_source();
    if !src.is_empty() {
        if let Some(i) = icon(&src) {
            return Some(i);
        }
    }
    unsafe {
        let h = w.h();
        let mut res = 0usize;
        let _ = SendMessageTimeoutW(h, WM_GETICON, WPARAM(ICON_BIG as usize), LPARAM(0), SMTO_ABORTIFHUNG, 50, Some(&mut res));
        let mut hi = res as isize;
        if hi == 0 {
            hi = GetClassLongPtrW(h, GCLP_HICON) as isize;
        }
        if hi == 0 {
            return None;
        }
        let b = gfx().wic.CreateBitmapFromHICON(HICON(hi as *mut _)).ok()?;
        b.cast().ok()
    }
}

// ───────────────────────────── launching ─────────────────────────────

pub fn launch(target: &str) -> bool {
    // The dock's File Explorer icon → Lumi Files, when it's taking over.
    if crate::plugins::files::takeover::ON.load(std::sync::atomic::Ordering::Relaxed) && (target.eq_ignore_ascii_case("explorer.exe") || target.to_ascii_lowercase().ends_with(r"\explorer.exe")) {
        crate::event::post(crate::event::Event::Timer(crate::plugins::files::host::TIMER_OPEN));
        return true;
    }
    unsafe {
        let t = HSTRING::from(target);
        let r = ShellExecuteW(None, &HSTRING::from("open"), &t, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
        r.0 as isize > 32
    }
}

/// `launch` with arguments ("chrome.exe" finds the installed Chrome through App Paths).
pub fn launch_with(target: &str, params: &str) -> bool {
    unsafe {
        let r = ShellExecuteW(None, &HSTRING::from("open"), &HSTRING::from(target), &HSTRING::from(params), PCWSTR::null(), SW_SHOWNORMAL);
        r.0 as isize > 32
    }
}

pub fn reveal_in_explorer(path: &str) {
    unsafe {
        let args = HSTRING::from(format!("/select,\"{path}\""));
        let _ = ShellExecuteW(None, &HSTRING::from("open"), &HSTRING::from("explorer.exe"), &args, PCWSTR::null(), SW_SHOWNORMAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_app_ids_go_by_the_exe() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        let exe = r"c:\windows\system32\notepad.exe";
        let win = |hwnd, aumid: &str| AppWindow { hwnd, title: "Notes".into(), exe: exe.into(), aumid: Some(aumid.into()), pid: 1, minimized: false };
        let wins = [win(1, "LumiBar.Test.NoSuchApp"), win(2, "LumiBar.Test.NoSuchApp")];
        let apps = build(&[], &wins, &[]);
        assert_eq!((apps.len(), apps[0].id.as_str(), apps[0].icon_source().as_str()), (1, exe, exe));
        assert_eq!(apps[0].windows, [1, 2], "its windows share one icon");
        assert!(!apps[0].name.contains("NoSuchApp"), "{}", apps[0].name);
        let again = build(&[], &wins, &apps);
        assert_eq!((again.len(), again[0].id.as_str()), (1, exe), "the icon stays put");
        // A known one keeps its ID.
        let known = build(&[], &[win(3, "windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel")], &[]);
        assert!(known[0].id.starts_with("shell:AppsFolder"), "{}", known[0].id);
    }
}
