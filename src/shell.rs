//! Window tracking: WinEvent hooks (out-of-context, delivered on the UI thread) feed a live,
//! z-ordered list of "real" app windows — the same set Alt+Tab would show.

use std::cell::RefCell;
use std::collections::HashMap;

use windows::core::{GUID, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow, PROPERTYKEY};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::event::{self, Event, ShellEv};
use crate::motion::Rect;
use crate::win;

#[derive(Clone, Debug, PartialEq)]
pub struct AppWindow {
    pub hwnd: isize,
    pub title: String,
    /// Lower-cased full exe path ("" if unknown).
    pub exe: String,
    /// Explicit AppUserModelID, if the window has one.
    pub aumid: Option<String>,
    pub pid: u32,
    pub minimized: bool,
}

impl AppWindow {
    pub fn h(&self) -> HWND {
        win::hwnd_of(self.hwnd)
    }
    /// Shell parsing name usable for icons / relaunch.
    pub fn icon_source(&self) -> String {
        match &self.aumid {
            Some(a) => format!("shell:AppsFolder\\{a}"),
            None => self.exe.clone(),
        }
    }
    pub fn app_name(&self) -> String {
        std::path::Path::new(&self.exe).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
    }
}

#[derive(Default)]
pub struct Tracker {
    /// App windows in z-order (topmost first ≈ most recently used).
    pub windows: Vec<AppWindow>,
    pub foreground: isize,
    /// Activation order, most recent first (survives z-order shuffles by topmost windows).
    mru: Vec<isize>,
    /// Last known info of windows, kept briefly after they disappear (for close animations).
    pub graveyard: HashMap<isize, AppWindow>,
}

thread_local! {
    static TRACKER: RefCell<Tracker> = RefCell::new(Tracker::default());
}

/// Read access to the tracker from anywhere on the UI thread.
pub fn with<R>(f: impl FnOnce(&Tracker) -> R) -> R {
    TRACKER.with(|t| f(&t.borrow()))
}
pub fn windows() -> Vec<AppWindow> {
    with(|t| t.windows.clone())
}
pub fn foreground() -> isize {
    with(|t| t.foreground)
}
/// App windows ordered by most-recent activation.
pub fn mru() -> Vec<AppWindow> {
    with(|t| {
        let mut v = t.windows.clone();
        v.sort_by_key(|w| t.mru.iter().position(|&h| h == w.hwnd).unwrap_or(usize::MAX));
        v
    })
}
pub fn find(hwnd: isize) -> Option<AppWindow> {
    with(|t| t.windows.iter().find(|w| w.hwnd == hwnd).cloned().or_else(|| t.graveyard.get(&hwnd).cloned()))
}

const EVENT_SYSTEM_FOREGROUND: u32 = 0x0003;
const EVENT_SYSTEM_MINIMIZESTART: u32 = 0x0016;
const EVENT_SYSTEM_MINIMIZEEND: u32 = 0x0017;
const EVENT_OBJECT_CREATE: u32 = 0x8000;
const EVENT_OBJECT_DESTROY: u32 = 0x8001;
const EVENT_OBJECT_SHOW: u32 = 0x8002;
const EVENT_OBJECT_HIDE: u32 = 0x8003;
const EVENT_OBJECT_NAMECHANGE: u32 = 0x800C;
const EVENT_OBJECT_CLOAKED: u32 = 0x8017;
const EVENT_OBJECT_UNCLOAKED: u32 = 0x8018;
const WINEVENT_OUTOFCONTEXT: u32 = 0;
const WINEVENT_SKIPOWNPROCESS: u32 = 2;

unsafe extern "system" fn on_event(_h: HWINEVENTHOOK, ev: u32, hwnd: HWND, id_object: i32, id_child: i32, _t: u32, _ms: u32) {
    HOOK_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if id_object != 0 || id_child != 0 || hwnd.is_invalid() {
        return; // only whole windows (OBJID_WINDOW, CHILDID_SELF)
    }
    if GetAncestor(hwnd, GA_ROOT) != hwnd {
        return;
    }
    let h = hwnd.0 as isize;
    let se = match ev {
        EVENT_SYSTEM_FOREGROUND => ShellEv::Foreground(h),
        EVENT_SYSTEM_MINIMIZESTART => ShellEv::MinimizeStart(h),
        EVENT_SYSTEM_MINIMIZEEND => ShellEv::MinimizeEnd(h),
        EVENT_OBJECT_SHOW | EVENT_OBJECT_UNCLOAKED => ShellEv::Shown(h),
        EVENT_OBJECT_DESTROY | EVENT_OBJECT_HIDE | EVENT_OBJECT_CLOAKED => ShellEv::Gone(h),
        EVENT_OBJECT_NAMECHANGE => ShellEv::Title(h),
        EVENT_OBJECT_CREATE => ShellEv::Refresh,
        _ => return,
    };
    event::post(Event::Shell(se));
}

const EVENT_OBJECT_LOCATIONCHANGE: u32 = 0x800B;

thread_local! {
    static LOC_HOOK: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static WATCHED: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

/// Callback counters (diagnostics: WinEvent callbacks run on the UI thread).
pub static HOOK_CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub static LOC_CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

unsafe extern "system" fn on_location(_h: HWINEVENTHOOK, _ev: u32, hwnd: HWND, id_object: i32, id_child: i32, _t: u32, _ms: u32) {
    LOC_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // Only the focused window itself (not its caret, scrollbars, children…).
    if id_object == 0 && id_child == 0 && hwnd.0 as isize == WATCHED.with(|w| w.get()) {
        event::post(Event::Shell(ShellEv::Location(hwnd.0 as isize)));
    }
}

/// Track size/position changes of the focused window — a video or game going fullscreen
/// happens inside the same window, so foreground events alone never see it. The hook is
/// scoped to that window's process to stay cheap.
fn watch_foreground_geometry(h: isize) {
    use windows::Win32::UI::Accessibility::UnhookWinEvent;
    WATCHED.with(|w| w.set(h));
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(win::hwnd_of(h), Some(&mut pid));
        let old = LOC_HOOK.with(|c| c.replace(0));
        if old != 0 {
            let _ = UnhookWinEvent(HWINEVENTHOOK(old as *mut _));
        }
        if pid != 0 && pid != std::process::id() {
            let hk = SetWinEventHook(EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE, None, Some(on_location), pid, 0, WINEVENT_OUTOFCONTEXT);
            LOC_HOOK.with(|c| c.set(hk.0 as isize));
        }
    }
}

pub fn install_hooks() {
    unsafe {
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        for (lo, hi) in [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_OBJECT_CREATE, EVENT_OBJECT_HIDE),
            (EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE),
            (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
        ] {
            let _ = SetWinEventHook(lo, hi, None, Some(on_event), 0, 0, flags);
        }
    }
    refresh();
    watch_foreground_geometry(unsafe { GetForegroundWindow().0 as isize });
}

/// Handle a shell event: keep the list fresh. Returns nothing; listeners read the tracker.
pub fn handle(ev: &ShellEv) {
    match *ev {
        ShellEv::Foreground(h) => {
            TRACKER.with(|t| {
                let mut t = t.borrow_mut();
                t.foreground = h;
                t.mru.retain(|&x| x != h);
                t.mru.insert(0, h);
            });
            watch_foreground_geometry(h);
        }
        ShellEv::Location(_) => {}
        ShellEv::Gone(h) => {
            // Popups, tooltips and menus come and go constantly: only app windows matter.
            let was_app = TRACKER.with(|t| {
                let mut t = t.borrow_mut();
                if t.graveyard.len() > 64 {
                    t.graveyard.clear();
                }
                match t.windows.iter().position(|w| w.hwnd == h) {
                    Some(i) => {
                        let w = t.windows.remove(i);
                        t.graveyard.insert(h, w);
                        true
                    }
                    None => false,
                }
            });
            if was_app {
                CHANGED.with(|c| c.set(true));
                schedule_refresh();
            }
        }
        ShellEv::MinimizeStart(h) | ShellEv::MinimizeEnd(h) => {
            let m = matches!(ev, ShellEv::MinimizeStart(_));
            TRACKER.with(|t| {
                if let Some(w) = t.borrow_mut().windows.iter_mut().find(|w| w.hwnd == h) {
                    w.minimized = m;
                }
            });
        }
        ShellEv::Title(h) => {
            let known = with(|t| t.windows.iter().any(|w| w.hwnd == h));
            if known {
                let title = window_title(win::hwnd_of(h));
                TRACKER.with(|t| {
                    if let Some(w) = t.borrow_mut().windows.iter_mut().find(|w| w.hwnd == h) {
                        w.title = title;
                    }
                });
            } else if is_app_window(win::hwnd_of(h)) {
                schedule_refresh(); // a window just became eligible (got its first title)
            }
        }
        ShellEv::Shown(h) => {
            let known = with(|t| t.windows.iter().any(|w| w.hwnd == h));
            if !known && is_app_window(win::hwnd_of(h)) {
                schedule_refresh();
            }
        }
        ShellEv::Refresh => schedule_refresh(),
    }
}

pub const TIMER_REFRESH: usize = 0x5E11;
fn schedule_refresh() {
    win::set_timer(TIMER_REFRESH, 40);
}

// Set when the app-window set changed since the dock last synced.
thread_local! {
    static CHANGED: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// True (once) if the window set/state changed since the last call — lets the dock skip
/// rebuilding when a refresh found nothing new.
pub fn take_changed() -> bool {
    CHANGED.with(|c| c.replace(false))
}

/// Re-enumerate windows. Cheap (a few hundred µs); debounced by the caller.
pub fn refresh() {
    win::kill_timer(TIMER_REFRESH);
    let mut list: Vec<HWND> = Vec::new();
    unsafe extern "system" fn cb(h: HWND, lp: LPARAM) -> BOOL {
        (*(lp.0 as *mut Vec<HWND>)).push(h);
        BOOL(1)
    }
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut list as *mut _ as isize));
    }
    let old: HashMap<isize, AppWindow> = with(|t| t.windows.iter().map(|w| (w.hwnd, w.clone())).collect());
    let mut out = Vec::new();
    for h in list {
        if !is_app_window(h) {
            continue;
        }
        let key = h.0 as isize;
        let minimized = unsafe { IsIconic(h).as_bool() };
        let title = window_title(h);
        let w = match old.get(&key) {
            Some(o) => AppWindow { title, minimized, ..o.clone() },
            None => {
                let (exe, pid) = exe_of(h);
                let (exe, aumid) = identity(&class_name(h), exe, aumid_of(h));
                AppWindow { hwnd: key, title, aumid, exe, pid, minimized }
            }
        };
        out.push(w);
    }
    let fg = unsafe { GetForegroundWindow().0 as isize };
    TRACKER.with(|t| {
        let mut t = t.borrow_mut();
        let sig = |v: &[AppWindow]| v.iter().map(|w| (w.hwnd, w.minimized)).collect::<Vec<_>>();
        if sig(&t.windows) != sig(&out) {
            CHANGED.with(|c| c.set(true));
        }
        t.windows = out;
        t.foreground = fg;
        let live: Vec<isize> = t.windows.iter().map(|w| w.hwnd).collect();
        t.mru.retain(|h| live.contains(h));
        for h in live {
            if !t.mru.contains(&h) {
                t.mru.push(h);
            }
        }
        // The focused window is by definition the most recent one.
        if let Some(i) = t.mru.iter().position(|&h| h == fg) {
            let h = t.mru.remove(i);
            t.mru.insert(0, h);
        }
    });
}

pub fn window_title(h: HWND) -> String {
    unsafe {
        let n = GetWindowTextLengthW(h);
        if n <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; n as usize + 1];
        let got = GetWindowTextW(h, &mut buf);
        String::from_utf16_lossy(&buf[..got as usize])
    }
}

pub fn class_name(h: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 128];
        let n = GetClassNameW(h, &mut buf);
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }
}

/// Lumi Files' window, and Windows' window for its running copies, moves and deletes.
const FILES_WINDOWS: [&str; 2] = ["LumiFilesWindow", "OperationStatusWindow"];

/// The Alt+Tab eligibility rules.
pub fn is_app_window(h: HWND) -> bool {
    unsafe {
        if !IsWindowVisible(h).as_bool() || win::is_cloaked(h) {
            return false;
        }
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW.0 != 0 || ex & WS_EX_NOACTIVATE.0 != 0 && ex & WS_EX_APPWINDOW.0 == 0 {
            return false;
        }
        let owner = GetWindow(h, GW_OWNER).unwrap_or_default();
        if !owner.is_invalid() && ex & WS_EX_APPWINDOW.0 == 0 {
            return false;
        }
        if GetWindowTextLengthW(h) == 0 {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        let cls = class_name(h);
        // LumiBar's own windows aren't apps, except Lumi Files and Windows' copy / replace window
        // for its operations (minimized, the dock is the only way back to it).
        if pid == std::process::id() && !FILES_WINDOWS.contains(&cls.as_str()) {
            return false;
        }
        if matches!(cls.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "Windows.UI.Core.CoreWindow" | "XamlExplorerHostIslandWindow") {
            return false;
        }
        let r = win::window_rect(h);
        r.w > 1.0 && r.h > 1.0
    }
}

pub fn process_path(pid: u32) -> String {
    unsafe {
        let Ok(hp) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let mut buf = vec![0u16; 1024];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(hp, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n).is_ok();
        let _ = CloseHandle(hp);
        if ok { String::from_utf16_lossy(&buf[..n as usize]).to_lowercase() } else { String::new() }
    }
}

/// (lower-cased exe path, pid). UWP frame windows resolve to the hosted app's exe.
pub fn exe_of(h: HWND) -> (String, u32) {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        let mut exe = process_path(pid);
        if exe.ends_with("applicationframehost.exe") {
            let mut found: (u32, HWND) = (pid, h);
            unsafe extern "system" fn child(c: HWND, lp: LPARAM) -> BOOL {
                let st = &mut *(lp.0 as *mut (u32, HWND));
                let mut p = 0u32;
                GetWindowThreadProcessId(c, Some(&mut p));
                if p != st.0 {
                    st.0 = p;
                    return BOOL(0);
                }
                BOOL(1)
            }
            let _ = EnumChildWindows(h, Some(child), LPARAM(&mut found as *mut _ as isize));
            if found.0 != pid {
                exe = process_path(found.0);
                pid = found.0;
            }
        }
        (exe, pid)
    }
}

pub const PKEY_APPUSERMODEL_ID: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3), pid: 5 };

pub fn read_string_prop(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    unsafe {
        let v = store.GetValue(key).ok()?;
        let s = v.to_string();
        if s.is_empty() { None } else { Some(s) }
    }
}

pub fn aumid_of(h: HWND) -> Option<String> {
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(h).ok()?;
        read_string_prop(&store, &PKEY_APPUSERMODEL_ID)
    }
}

/// Where a window will be when restored (screen px), even if it's currently minimized.
pub fn restored_rect(h: HWND) -> Rect {
    unsafe {
        if !IsIconic(h).as_bool() {
            return win::window_rect(h);
        }
        let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        if GetWindowPlacement(h, &mut wp).is_err() {
            return win::window_rect(h);
        }
        let m = win::monitor_of(h);
        if wp.flags.0 & WPF_RESTORETOMAXIMIZED.0 != 0 {
            return m.work;
        }
        // rcNormalPosition is in workspace coordinates.
        let r = win::rect_of(wp.rcNormalPosition);
        r.offset(m.work.x - m.rect.x, m.work.y - m.rect.y)
    }
}

/// True if the window covers its whole monitor (games, video, presentations).
/// The foreground app really covers its monitor (video, game, slideshow). Windows'
/// "busy" notification state can't be trusted for this: it stays on with nothing fullscreen.
pub fn foreground_fullscreen() -> bool {
    is_fullscreen(unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() })
}

pub fn is_fullscreen(h: HWND) -> bool {
    if h.is_invalid() {
        return false;
    }
    let cls = class_name(h);
    if matches!(cls.as_str(), "Progman" | "WorkerW") {
        return false;
    }
    let r = win::window_rect(h);
    let m = win::monitor_of(h);
    // Maximized windows aren't fullscreen (they keep their caption); real fullscreen —
    // browser video, games, slideshows — drops the caption and isn't 'zoomed'.
    let shown = unsafe {
        let style = GetWindowLongPtrW(h, GWL_STYLE) as u32;
        IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() && !IsZoomed(h).as_bool() && style & WS_CAPTION.0 != WS_CAPTION.0
    };
    shown && r.x <= m.rect.x && r.y <= m.rect.y && r.right() >= m.rect.right() && r.bottom() >= m.rect.bottom()
}

/// Which app a window belongs to on the dock: Lumi Files' windows are File Explorer's (they
/// gather under its icon, and that icon brings them forward); everything else is itself.
fn identity(class: &str, exe: String, aumid: Option<String>) -> (String, Option<String>) {
    if FILES_WINDOWS.contains(&class) {
        let win = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
        return (format!(r"{win}\explorer.exe").to_lowercase(), Some("Microsoft.Windows.Explorer".into()));
    }
    (exe, aumid)
}

/// Ask a window to close politely.
pub fn close_window(h: HWND) {
    unsafe {
        let _ = PostMessageW(h, WM_SYSCOMMAND, WPARAM(SC_CLOSE as usize), LPARAM(0));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn lumi_files_counts_as_file_explorer() {
        let (exe, aumid) = super::identity("LumiFilesWindow", r"c:\users\you\appdata\local\programs\lumibar\lumibar.exe".into(), Some("LumiBar.Files".into()));
        assert!(exe.ends_with(r"\windows\explorer.exe"), "{exe}");
        assert_eq!(aumid.as_deref(), Some("Microsoft.Windows.Explorer"), "the File Explorer pin matches by app ID");
        let (exe, aumid) = super::identity("Chrome_WidgetWin_1", r"c:\chrome.exe".into(), None);
        assert_eq!((exe.as_str(), aumid), (r"c:\chrome.exe", None), "other windows keep theirs");
    }
}
