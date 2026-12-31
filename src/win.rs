//! Win32 window plumbing: composition-hosted windows (no redirection bitmap → per-pixel
//! transparency for free), the wndproc → event bridge, monitors, DWM helpers, regions.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::event::{self, Btn, Event, MouseEv, MouseKind};
use crate::motion::Rect;

static NEXT_ID: AtomicU32 = AtomicU32::new(100);
/// Allocate a unique window id for event routing.
pub fn new_id() -> u32 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// Raw-input handler (set by the gesture engine). Called synchronously with WM_INPUT's lparam.
pub type RawInputHandler = fn(LPARAM);

thread_local! {
    static IDS: RefCell<HashMap<isize, u32>> = RefCell::new(HashMap::new());
    static HAND: Cell<bool> = const { Cell::new(false) };
    static RAW: Cell<Option<RawInputHandler>> = const { Cell::new(None) };
    static MSG_HWND: Cell<isize> = const { Cell::new(0) };
}

pub fn set_raw_input_handler(f: RawInputHandler) {
    RAW.with(|c| c.set(Some(f)));
}
/// Show the hand cursor while the pointer is over our windows.
pub fn set_hand_cursor(on: bool) {
    HAND.with(|c| c.set(on));
}
pub fn hwnd_of(h: isize) -> HWND {
    HWND(h as *mut _)
}
/// The hidden message window (wake-ups, timers, clipboard, raw input).
pub fn msg_hwnd() -> HWND {
    hwnd_of(MSG_HWND.with(|c| c.get()))
}

const CLASS: PCWSTR = w!("LumiBarSurface");
/// Posted to the message window by `LumiBar --quit`.
pub const WM_QUIT_NEXUS: u32 = WM_APP + 2;
/// Posted by `LumiBar --settings`: open the settings window.
pub const WM_SETTINGS_NEXUS: u32 = WM_APP + 3;
/// Fire timer event `wParam` in a running instance (previews of timed features).
pub const WM_POKE_NEXUS: u32 = WM_APP + 4;

/// Ask a running instance to quit gracefully (restores the taskbar). Returns true if found.
pub fn signal_quit() -> bool {
    signal(WM_QUIT_NEXUS)
}

/// Post `msg` to a running instance's message window. Returns true if found.
pub fn signal(msg: u32) -> bool {
    instance().is_some_and(|h| unsafe { PostMessageW(h, msg, WPARAM(0), LPARAM(0)).is_ok() })
}

/// Fire timer event `t` in a running instance (WM_POKE_NEXUS). Returns true if found.
pub fn poke(t: usize) -> bool {
    instance().is_some_and(|h| unsafe { PostMessageW(h, WM_POKE_NEXUS, WPARAM(t), LPARAM(0)).is_ok() })
}

/// The running instance's message window, if any.
pub fn instance() -> Option<HWND> {
    unsafe { FindWindowExW(HWND_MESSAGE, None, CLASS, w!("LumiBarMessages")).ok().filter(|h| !h.is_invalid()) }
}

/// Hand `data` to the instance's message window (WM_COPYDATA), waiting at most `ms`.
pub fn copy_data(h: HWND, id: usize, data: &[u8], ms: u32) -> bool {
    let cds = windows::Win32::System::DataExchange::COPYDATASTRUCT { dwData: id, cbData: data.len() as u32, lpData: data.as_ptr() as *mut _ };
    unsafe { SendMessageTimeoutW(h, WM_COPYDATA, WPARAM(0), LPARAM(&cds as *const _ as isize), SMTO_ABORTIFHUNG | SMTO_BLOCK, ms, None).0 != 0 }
}

fn register_class() {
    thread_local!(static DONE: Cell<bool> = const { Cell::new(false) });
    if DONE.with(|d| d.replace(true)) {
        return;
    }
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            // The app icon embedded by build.rs (icon group 1): Alt+Tab, Task Manager, title bars.
            hIcon: LoadIconW(hinst, PCWSTR(1 as _)).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
    }
}

#[derive(Clone, Copy)]
pub struct WinCfg {
    pub id: u32,
    pub topmost: bool,
    /// Clicking never steals focus from the user's app.
    pub noactivate: bool,
    /// Excluded from Alt+Tab / taskbar.
    pub tool: bool,
}

impl Default for WinCfg {
    fn default() -> Self {
        WinCfg { id: 0, topmost: true, noactivate: true, tool: true }
    }
}

/// Create a composition-hosted popup window (initially hidden).
pub fn create(cfg: WinCfg, title: &str) -> Result<HWND> {
    register_class();
    unsafe {
        let mut ex = WS_EX_NOREDIRECTIONBITMAP;
        if cfg.tool {
            ex |= WS_EX_TOOLWINDOW;
        }
        if cfg.topmost {
            ex |= WS_EX_TOPMOST;
        }
        if cfg.noactivate {
            ex |= WS_EX_NOACTIVATE;
        }
        let t: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
        let hinst = GetModuleHandleW(None)?;
        let h = CreateWindowExW(ex, CLASS, PCWSTR(t.as_ptr()), WS_POPUP, 0, 0, 1, 1, None, None, hinst, None)?;
        IDS.with(|m| m.borrow_mut().insert(h.0 as isize, cfg.id));
        let no_round = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(h, DWMWA_WINDOW_CORNER_PREFERENCE, &no_round as *const _ as _, 4);
        let none: u32 = 0xFFFF_FFFE; // DWMWA_COLOR_NONE
        let _ = DwmSetWindowAttribute(h, DWMWA_BORDER_COLOR, &none as *const _ as _, 4);
        let yes = BOOL(1);
        // We animate everything ourselves.
        let _ = DwmSetWindowAttribute(h, DWMWA_TRANSITIONS_FORCEDISABLED, &yes as *const _ as _, 4);
        // Allow Windows.UI.Composition host-backdrop (acrylic blur of what's behind us).
        let _ = DwmSetWindowAttribute(h, DWMWA_USE_HOSTBACKDROPBRUSH, &yes as *const _ as _, 4);
        Ok(h)
    }
}

/// Create the hidden message-only window used for wake-ups, timers and system notifications.
pub fn create_message_window() -> Result<HWND> {
    register_class();
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let h = CreateWindowExW(WINDOW_EX_STYLE::default(), CLASS, w!("LumiBarMessages"), WINDOW_STYLE::default(), 0, 0, 0, 0, HWND_MESSAGE, None, hinst, None)?;
        IDS.with(|m| m.borrow_mut().insert(h.0 as isize, 0));
        MSG_HWND.with(|c| c.set(h.0 as isize));
        Ok(h)
    }
}

pub fn set_timer(id: usize, ms: u32) {
    unsafe {
        SetTimer(msg_hwnd(), id, ms, None);
    }
}
pub fn kill_timer(id: usize) {
    unsafe {
        let _ = KillTimer(msg_hwnd(), id);
    }
}

/// The "TaskbarCreated" broadcast Explorer sends when it starts.
fn taskbar_created() -> u32 {
    static ID: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *ID.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) })
}

fn lp_xy(lp: LPARAM) -> (f32, f32) {
    let x = (lp.0 & 0xFFFF) as u16 as i16 as f32;
    let y = ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as f32;
    (x, y)
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let id = IDS.with(|m| m.borrow().get(&(h.0 as isize)).copied()).unwrap_or(0);
    let mouse = |kind: MouseKind, x: f32, y: f32| event::post(Event::Mouse { win: id, ev: MouseEv { kind, x, y } });
    if msg == event::WM_WAKE {
        crate::pump_nested();
        return LRESULT(0);
    }
    match msg {
        WM_MOUSEMOVE => {
            // Re-arm every move: mouse capture (SetCapture on press) silently cancels leave
            // tracking, and a cached "already tracking" flag then never re-armed it.
            let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
            let _ = TrackMouseEvent(&mut tme);
            let (x, y) = lp_xy(lp);
            mouse(MouseKind::Move, x, y);
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            mouse(MouseKind::Leave, -1.0, -1.0);
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            let (x, y) = lp_xy(lp);
            let b = match msg {
                WM_RBUTTONDOWN => Btn::Right,
                WM_MBUTTONDOWN => Btn::Middle,
                _ => Btn::Left,
            };
            SetCapture(h);
            mouse(MouseKind::Down(b), x, y);
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
            let (x, y) = lp_xy(lp);
            let b = match msg {
                WM_RBUTTONUP => Btn::Right,
                WM_MBUTTONUP => Btn::Middle,
                _ => Btn::Left,
            };
            let _ = ReleaseCapture();
            mouse(MouseKind::Up(b), x, y);
            // Released outside the window: no WM_MOUSELEAVE will come, so say it ourselves.
            if !cursor_over(h) {
                mouse(MouseKind::Leave, -1.0, -1.0);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let (sx, sy) = lp_xy(lp);
            let mut p = POINT { x: sx as i32, y: sy as i32 };
            let _ = ScreenToClient(h, &mut p);
            let delta = ((wp.0 >> 16) & 0xFFFF) as u16 as i16 as f32 / 120.0;
            mouse(MouseKind::Wheel(delta), p.x as f32, p.y as f32);
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => {
            let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
            if ex & WS_EX_NOACTIVATE.0 != 0 {
                LRESULT(MA_NOACTIVATE as isize)
            } else {
                DefWindowProcW(h, msg, wp, lp)
            }
        }
        WM_SETCURSOR => {
            let hand = HAND.with(|c| c.get());
            if let Ok(c) = LoadCursorW(None, if hand { IDC_HAND } else { IDC_ARROW }) {
                SetCursor(c);
            }
            LRESULT(1)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            event::post(Event::Key { win: id, vk: wp.0 as u32, down: true });
            LRESULT(0)
        }
        WM_KEYUP | WM_SYSKEYUP => {
            event::post(Event::Key { win: id, vk: wp.0 as u32, down: false });
            LRESULT(0)
        }
        WM_CHAR => {
            if let Some(ch) = char::from_u32(wp.0 as u32) {
                event::post(Event::Char { win: id, ch });
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            let active = (wp.0 & 0xFFFF) as u32 != WA_INACTIVE;
            event::post(Event::Activate { win: id, active });
            LRESULT(0)
        }
        WM_TIMER => {
            event::post(Event::Timer(wp.0));
            LRESULT(0)
        }
        WM_CLIPBOARDUPDATE => {
            event::post(Event::Clipboard);
            LRESULT(0)
        }
        WM_INPUT => {
            if let Some(f) = RAW.with(|c| c.get()) {
                f(lp);
            }
            DefWindowProcW(h, msg, wp, lp)
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED | WM_SETTINGCHANGE => {
            if msg != WM_SETTINGCHANGE || wp.0 as u32 == SPI_SETWORKAREA.0 || wp.0 as u32 == SPI_SETDESKWALLPAPER.0 {
                event::post(Event::Display);
            }
            if msg == WM_DPICHANGED {
                return LRESULT(0);
            }
            DefWindowProcW(h, msg, wp, lp)
        }
        // Back from sleep / hibernate (lid opened): monitors and the taskbar may have changed.
        WM_POWERBROADCAST => {
            if wp.0 == 0x12 || wp.0 == 0x7 {
                event::post(Event::Display);
            }
            // PBT_POWERSETTINGCHANGE: the screen turned on / off (registered by plugins::fun).
            if wp.0 == 0x8013 && lp.0 != 0 {
                let s = &*(lp.0 as *const windows::Win32::System::Power::POWERBROADCAST_SETTING);
                if s.PowerSetting == windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE && s.Data[0] != 2 {
                    event::post(Event::Timer(if s.Data[0] == 0 { crate::plugins::fun::TIMER_DISPLAY_OFF } else { crate::plugins::fun::TIMER_DISPLAY_ON }));
                }
            }
            // PBT_APMPOWERSTATUSCHANGE: charger plugged / unplugged.
            if wp.0 == 0xA {
                // lParam "NX" = preview the plug-in shock (no power change needed).
                event::post(Event::Timer(if lp.0 == 0x4E58 { crate::plugins::charge::TIMER_PREVIEW } else { crate::plugins::charge::TIMER_POWER }));
            }
            LRESULT(1)
        }
        // WM_WTSSESSION_CHANGE: the session locked (7) / unlocked (8).
        0x02B1 => {
            match wp.0 {
                7 => event::post(Event::Timer(crate::plugins::fun::TIMER_LOCK)),
                8 => event::post(Event::Timer(crate::plugins::fun::TIMER_UNLOCK)),
                _ => {}
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            BeginPaint(h, &mut ps);
            let _ = EndPaint(h, &ps);
            LRESULT(0)
        }
        // Task Manager / taskkill ask politely first: quit gracefully so the taskbar comes back.
        // (Non-tool windows such as Settings handle their own closing.)
        WM_CLOSE => {
            if GetWindowLongPtrW(h, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
                event::action(crate::event::Action::Quit);
            } else {
                event::post(Event::Close { win: id });
            }
            LRESULT(0)
        }
        // `LumiBar --claude …` (a Claude Code hook) forwarding one event line.
        WM_COPYDATA => {
            let cds = &*(lp.0 as *const windows::Win32::System::DataExchange::COPYDATASTRUCT);
            if cds.dwData == crate::plugins::files::takeover::COPYDATA_ID && cds.cbData <= 65536 {
                let b = if cds.lpData.is_null() { &[][..] } else { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) };
                let p = String::from_utf8_lossy(b).into_owned();
                event::run_on_ui(move || crate::plugins::files::host::open(Some(p).filter(|p| !p.is_empty())));
                return LRESULT(1);
            }
            if cds.dwData != crate::plugins::claude::COPYDATA_ID || cds.lpData.is_null() || cds.cbData > 4096 {
                return LRESULT(0);
            }
            let b = std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize);
            event::post(Event::Claude(String::from_utf8_lossy(b).into_owned()));
            LRESULT(1)
        }
        // Explorer (re)started — e.g. Tune-up's "Restart Explorer": hide the new taskbar and
        // re-register the dock's reserved space. Debounced: every top-level window gets it.
        m if m == taskbar_created() => {
            set_timer(crate::app::TIMER_EXPLORER, 1500);
            DefWindowProcW(h, msg, wp, lp)
        }
        m if m == WM_QUIT_NEXUS => {
            event::action(crate::event::Action::Quit);
            LRESULT(0)
        }
        m if m == WM_POKE_NEXUS => {
            event::post(Event::Timer(wp.0));
            LRESULT(0)
        }
        m if m == WM_SETTINGS_NEXUS => {
            event::action(crate::event::Action::OpenSettings);
            LRESULT(0)
        }
        WM_ENDSESSION => {
            if wp.0 != 0 {
                crate::system::restore_all(); // only if the session really ends
                crate::plugins::files::takeover::undo();
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(h, msg, wp, lp),
    }
}

// ───────────────────────────── window helpers ─────────────────────────────

pub fn place(h: HWND, x: i32, y: i32, w: i32, hgt: i32) {
    unsafe {
        let _ = SetWindowPos(h, HWND_TOPMOST, x, y, w, hgt, SWP_NOACTIVATE);
    }
}
pub fn show(h: HWND, on: bool) {
    unsafe {
        let _ = ShowWindow(h, if on { SW_SHOWNOACTIVATE } else { SW_HIDE });
    }
}
pub fn raise_topmost(h: HWND) {
    unsafe {
        let _ = SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE);
    }
}
pub fn set_noactivate(h: HWND, on: bool) {
    unsafe {
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
        let n = if on { ex | WS_EX_NOACTIVATE.0 as isize } else { ex & !(WS_EX_NOACTIVATE.0 as isize) };
        SetWindowLongPtrW(h, GWL_EXSTYLE, n);
    }
}

/// Set the window's hit/visibility region to a union of rounded rects (client px).
/// `None` removes the region (whole window).
pub fn set_region(h: HWND, shapes: Option<&[(Rect, f64)]>) {
    unsafe {
        let Some(shapes) = shapes else {
            SetWindowRgn(h, HRGN::default(), true);
            return;
        };
        let acc = CreateRectRgn(0, 0, 0, 0);
        for (r, rad) in shapes {
            let d = (rad * 2.0).round() as i32;
            let part = CreateRoundRectRgn(r.x.floor() as i32, r.y.floor() as i32, r.right().ceil() as i32 + 1, r.bottom().ceil() as i32 + 1, d, d);
            CombineRgn(acc, acc, part, RGN_OR);
            let _ = DeleteObject(part);
        }
        SetWindowRgn(h, acc, true); // system owns `acc` now
    }
}

pub fn window_rect(h: HWND) -> Rect {
    unsafe {
        let mut r = RECT::default();
        let _ = GetWindowRect(h, &mut r);
        rect_of(r)
    }
}
pub fn rect_of(r: RECT) -> Rect {
    Rect::new(r.left as f64, r.top as f64, (r.right - r.left) as f64, (r.bottom - r.top) as f64)
}
/// Visible bounds (excludes the invisible resize borders on Windows 10/11).
pub fn frame_bounds(h: HWND) -> Rect {
    unsafe {
        let mut r = RECT::default();
        if DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut _ as _, std::mem::size_of::<RECT>() as u32).is_ok() {
            rect_of(r)
        } else {
            window_rect(h)
        }
    }
}
pub fn is_cloaked(h: HWND) -> bool {
    unsafe {
        let mut c: u32 = 0;
        DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut c as *mut _ as _, 4).is_ok() && c != 0
    }
}
/// Bring a minimized window back to the state it had: maximized windows come back maximized.
/// Idempotent — unlike SW_RESTORE, which un-maximizes a window if it arrives twice (async
/// show commands race with IsIconic).
pub fn unminimize(h: HWND) {
    unsafe {
        if !IsIconic(h).as_bool() {
            return;
        }
        let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        let maximized = GetWindowPlacement(h, &mut wp).is_ok() && wp.flags.0 & WPF_RESTORETOMAXIMIZED.0 != 0;
        let _ = ShowWindowAsync(h, if maximized { SW_SHOWMAXIMIZED } else { SW_RESTORE });
    }
}

/// Bring a window to the foreground reliably (works around the foreground lock).
pub fn force_foreground(h: HWND) {
    unsafe {
        unminimize(h);
        let fg = GetForegroundWindow();
        if fg == h {
            return;
        }
        let fg_thread = GetWindowThreadProcessId(fg, None);
        let me = GetCurrentThreadId();
        // Never attach to a hung thread: our UI thread would hang with it.
        let attached = fg_thread != 0 && fg_thread != me && !IsHungAppWindow(fg).as_bool() && AttachThreadInput(me, fg_thread, true).as_bool();
        // Any synthetic key from us satisfies the "last input" rule for SetForegroundWindow.
        // Use an unassigned key, never Alt: an Alt tap reaches the focused app and pops Office
        // KeyTips / menu bars.
        keybd_event(0xE8, 0, KEYBD_EVENT_FLAGS(0), crate::input::NEXUS_TAG);
        keybd_event(0xE8, 0, KEYEVENTF_KEYUP, crate::input::NEXUS_TAG);
        let _ = SetForegroundWindow(h);
        let _ = BringWindowToTop(h);
        if attached {
            let _ = AttachThreadInput(me, fg_thread, false);
        }
    }
}

// ───────────────────────────── monitors ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Monitor {
    pub handle: isize,
    pub rect: Rect,
    pub work: Rect,
    pub scale: f64,
}

fn monitor_info(hm: HMONITOR) -> Monitor {
    unsafe {
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(hm, &mut mi);
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(hm, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        Monitor { handle: hm.0 as isize, rect: rect_of(mi.rcMonitor), work: rect_of(mi.rcWork), scale: dx as f64 / 96.0 }
    }
}

pub fn primary_monitor() -> Monitor {
    unsafe { monitor_info(MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)) }
}
pub fn monitor_at(x: i32, y: i32) -> Monitor {
    unsafe { monitor_info(MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST)) }
}
pub fn monitor_of(h: HWND) -> Monitor {
    unsafe { monitor_info(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST)) }
}
/// The pointer is over `h` (its own pixels, not a window on top).
pub fn cursor_over(h: HWND) -> bool {
    unsafe {
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        GetAncestor(WindowFromPoint(p), GA_ROOT) == h
    }
}

pub fn cursor_pos() -> (i32, i32) {
    unsafe {
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        (p.x, p.y)
    }
}
pub fn monitor_under_cursor() -> Monitor {
    let (x, y) = cursor_pos();
    monitor_at(x, y)
}
/// Bounding rect of all monitors.
pub fn virtual_screen() -> Rect {
    unsafe {
        Rect::new(
            GetSystemMetrics(SM_XVIRTUALSCREEN) as f64,
            GetSystemMetrics(SM_YVIRTUALSCREEN) as f64,
            GetSystemMetrics(SM_CXVIRTUALSCREEN) as f64,
            GetSystemMetrics(SM_CYVIRTUALSCREEN) as f64,
        )
    }
}

/// A compositor on this thread, for tests that draw off screen.
#[cfg(test)]
pub fn test_stage() -> windows::System::DispatcherQueueController {
    use windows::Win32::System::WinRT::{CreateDispatcherQueueController, DispatcherQueueOptions, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT};
    assert!(!std::path::Path::new(&std::env::var("APPDATA").unwrap()).join("LumiBar/settings.json").exists(), "use an empty APPDATA, not your own settings");
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
    }
    let q = unsafe { CreateDispatcherQueueController(DispatcherQueueOptions { dwSize: std::mem::size_of::<DispatcherQueueOptions>() as u32, threadType: DQTYPE_THREAD_CURRENT, apartmentType: DQTAT_COM_STA }) }.unwrap();
    crate::gfx::init().unwrap();
    crate::gfx::set_scale(std::env::var("SCALE").ok().and_then(|v| v.parse().ok()).unwrap_or(1.0));
    crate::theme::init();
    if std::env::var_os("LIGHT").is_some() {
        crate::theme::update(|s| s.preset = "Pure Light".into());
    }
    q
}

/// Keep the windows alive for `secs`, calling `f` every frame.
#[cfg(test)]
pub fn test_run(secs: f64, mut f: impl FnMut(f64)) {
    let t = std::time::Instant::now();
    while t.elapsed().as_secs_f64() < secs {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = DispatchMessageW(&msg);
            }
        }
        f(0.016);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// A picture of the window, as a .bmp.
#[cfg(test)]
pub fn test_shot(h: HWND, w: i32, hgt: i32, to: &std::path::Path) {
    use windows::Win32::Graphics::Gdi::*;
    unsafe {
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, hgt);
        let old = SelectObject(dc, bmp);
        let _ = windows::Win32::Storage::Xps::PrintWindow(h, dc, windows::Win32::Storage::Xps::PRINT_WINDOW_FLAGS(2));
        SelectObject(dc, old);
        let mut px = vec![0u8; (w * hgt * 4) as usize];
        let mut bi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: w, biHeight: hgt, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
        GetDIBits(dc, bmp, 0, hgt as u32, Some(px.as_mut_ptr() as *mut _), &mut bi, DIB_RGB_COLORS);
        let mut f = b"BM".to_vec();
        for v in [54 + px.len() as u32, 0, 54, 40, w as u32, hgt as u32, 0x0020_0001, 0, px.len() as u32, 0, 0, 0, 0] {
            f.extend(v.to_le_bytes());
        }
        f.extend(px);
        std::fs::write(to, f).unwrap();
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);
    }
}
