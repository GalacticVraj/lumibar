//! Board window host: shows the board page (served by `api`) in a frameless, rounded window
//! hosting WebView2, centred under the island. One window, kept warm for a
//! few minutes after it's hidden, then its page is closed to free the memory; Esc, the page's `window.close()`, Alt+F4 and clicking away hide
//! it. It only ever appears, and takes focus, because the user asked for it.
//!
//! WebView2 is started by calling the installed runtime's `EmbeddedBrowserWebView.dll`
//! directly (what WebView2Loader does), so LumiBar stays one exe on the GNU toolchain with no
//! loader DLL to ship. If the runtime can't be used, the page opens in an Edge app window.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    AcceleratorKeyPressedEventHandler, CreateCoreWebView2ControllerCompletedHandler, NavigationCompletedEventHandler,
    ProcessFailedEventHandler, WindowCloseRequestedEventHandler,
};
use windows::core::{w, Error, Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND};
use windows::Win32::Graphics::Gdi::CreateSolidBrush;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use windows::Win32::System::WinRT::EventRegistrationToken;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::*;

use super::super::Plugin;
use crate::event::{self, Event, ShellEv};
use crate::motion::Rect;
use crate::win;

/// Give up on WebView2 (and use Edge) if the page hasn't loaded this long after an open.
const TIMER_DEADLINE: usize = 0xB0A2;
/// `LumiBar --dashboard` (via win::poke): open the dashboard.
pub const TIMER_OPEN: usize = 0xB0A3;
/// Close the hidden page (webview::IDLE_RELEASE_MS after it was hidden).
const TIMER_RELEASE: usize = 0xB0A4;
/// The page's dark background, painted until the page draws (no white flash).
const BG: (u8, u8, u8) = (0x16, 0x1A, 0x2B);

thread_local! {
    static HWND_: Cell<isize> = const { Cell::new(0) };
    static CTL: RefCell<Option<ICoreWebView2Controller>> = const { RefCell::new(None) };
    /// The URL the webview was last sent to.
    static URL: RefCell<String> = const { RefCell::new(String::new()) };
    /// The user asked for the board and it isn't hidden yet: show it once the page loads.
    static WANT: Cell<bool> = const { Cell::new(false) };
    static LOADED: Cell<bool> = const { Cell::new(false) };
    static CREATING: Cell<bool> = const { Cell::new(false) };
    /// WebView2 failed to start once this time: the next failure goes to Edge.
    static RETRIED: Cell<bool> = const { Cell::new(false) };
    /// WebView2 failed: use the Edge app window from now on.
    static BROKEN: Cell<bool> = const { Cell::new(false) };
    /// Fallback Edge browser process, and whether its window has been in front.
    static EDGE: Cell<u32> = const { Cell::new(0) };
    static EDGE_FG: Cell<bool> = const { Cell::new(false) };
}

// No RefCell borrow is ever held across a Win32 / WebView2 call: those can re-enter through
// window messages. Every callback defers to `event::run_on_ui`.

fn hwnd() -> HWND {
    win::hwnd_of(HWND_.with(|c| c.get()))
}
fn ctl() -> Option<ICoreWebView2Controller> {
    CTL.with(|c| c.borrow().clone())
}

/// Open the island dashboard. Without this run's server, the Settings window opens instead.
pub fn open() {
    let Some(url) = super::api::url() else {
        crate::plugins::settings_ui::open_old_settings();
        return;
    };
    if BROKEN.with(|b| b.get()) {
        edge_open(&url);
        return;
    }
    WANT.with(|c| c.set(true));
    win::kill_timer(TIMER_RELEASE);
    if let Err(e) = ensure() {
        failed(e);
        return;
    }
    let Some(c) = ctl() else { return }; // shown when the controller is up and the page loaded
    if URL.with(|u| *u.borrow() != url) {
        navigate(&c, &url);
    }
    if LOADED.with(|l| l.get()) {
        reveal();
    } else {
        win::set_timer(TIMER_DEADLINE, 10_000);
    }
}

pub(crate) fn hide() {
    WANT.with(|c| c.set(false));
    unsafe {
        let _ = ShowWindow(hwnd(), SW_HIDE);
        if let Some(c) = ctl() {
            crate::plugins::webview::set_hidden(&c, true); // throttled, low memory, suspended
            win::set_timer(TIMER_RELEASE, crate::plugins::webview::IDLE_RELEASE_MS);
        }
    }
}

/// Show and focus the window (only reached from a user's open).
fn reveal() {
    let h = hwnd();
    if !WANT.with(|c| c.get()) || unsafe { IsWindowVisible(h).as_bool() } {
        if WANT.with(|c| c.get()) {
            win::force_foreground(h);
        }
        return;
    }
    let (cx, cy) = win::cursor_pos();
    let m = win::monitor_at(cx, cy);
    let (x, y, w, hh) = board_rect(m.work, m.scale, cx as f64, cy as f64);
    unsafe {
        let _ = SetWindowPos(h, HWND_TOP, x, y, w, hh, SWP_SHOWWINDOW);
    }
    win::force_foreground(h);
    fit();
    if let Some(c) = ctl() {
        crate::plugins::webview::set_hidden(&c, false);
        unsafe {
            let _ = c.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        }
    }
}

/// 1100×740 DIPs (shrunk to fit the work area), centred on the island (`ax`, the pointer at
/// open) and against the dock's edge of the screen.
fn board_rect(work: Rect, scale: f64, ax: f64, ay: f64) -> (i32, i32, i32, i32) {
    let gap = 12.0 * scale;
    let w = (1100.0 * scale).min(work.w - 2.0 * gap).max(1.0);
    let h = (740.0 * scale).min(work.h - 2.0 * gap).max(1.0);
    let x = (ax - w / 2.0).min(work.right() - gap - w).max(work.x + gap);
    let y = if ay < work.cy() { work.y + gap } else { work.bottom() - gap - h };
    (x.round() as i32, y.round() as i32, w.round() as i32, h.round() as i32)
}

fn navigate(c: &ICoreWebView2Controller, url: &str) {
    LOADED.with(|l| l.set(false));
    URL.with(|u| *u.borrow_mut() = url.to_string());
    unsafe {
        if let Ok(wv) = c.CoreWebView2() {
            let _ = wv.Navigate(&HSTRING::from(url));
        }
    }
}

fn loaded() {
    LOADED.with(|l| l.set(true));
    win::kill_timer(TIMER_DEADLINE);
    if WANT.with(|c| c.get()) {
        reveal();
    } else {
        hide(); // the open was dropped meanwhile: asleep, then released
    }
}

/// Hidden long enough: close the page (the browser exits with its last one).
fn release() {
    win::kill_timer(TIMER_RELEASE);
    if !WANT.with(|c| c.get()) {
        reset();
        win::kill_timer(TIMER_RELEASE); // reset() hides, which arms it again
    }
}

/// WebView2 couldn't start (or never loaded): Edge from now on.
fn failed(e: Error) {
    crate::dlog(&format!("board: WebView2 unavailable ({e}), using an Edge app window"));
    win::kill_timer(TIMER_DEADLINE);
    let want = WANT.with(|c| c.get());
    CREATING.with(|c| c.set(false));
    BROKEN.with(|b| b.set(true));
    hide();
    if let Some(c) = CTL.with(|c| c.borrow_mut().take()) {
        unsafe {
            let _ = c.Close();
        }
    }
    if want {
        if let Some(u) = super::api::url() {
            edge_open(&u);
        }
    }
}

/// The browser or a renderer died: drop the controller; the next open builds a new one.
fn reset() {
    hide();
    crate::plugins::webview::forget_env();
    if let Some(c) = CTL.with(|c| c.borrow_mut().take()) {
        unsafe {
            let _ = c.Close();
        }
    }
    LOADED.with(|l| l.set(false));
    URL.with(|u| u.borrow_mut().clear());
}

fn fit() {
    let Some(c) = ctl() else { return };
    unsafe {
        let mut r = RECT::default();
        let _ = GetClientRect(hwnd(), &mut r);
        let _ = c.SetBounds(r);
    }
}

// ───────────────────────────── WebView2 ─────────────────────────────

fn ensure() -> windows::core::Result<()> {
    if HWND_.with(|c| c.get()) == 0 {
        let h = make_window()?;
        HWND_.with(|c| c.set(h.0 as isize));
    }
    if ctl().is_none() && !CREATING.with(|c| c.replace(true)) {
        win::set_timer(TIMER_DEADLINE, 10_000);
        start_env().inspect_err(|_| CREATING.with(|c| c.set(false)))?;
    }
    Ok(())
}

fn start_env() -> windows::core::Result<()> {
    crate::plugins::webview::start_env(Box::new(on_env))
}

fn on_env(env: windows::core::Result<ICoreWebView2Environment>) {
    let r = (|| -> windows::core::Result<()> {
        let env = env?;
        let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(|hr, c| {
            on_controller(hr, c);
            Ok(())
        }));
        unsafe { env.CreateCoreWebView2Controller(hwnd(), &handler) }
    })();
    if let Err(e) = r {
        event::run_on_ui(move || failed(e));
    }
}

fn on_controller(hr: windows::core::Result<()>, c: Option<ICoreWebView2Controller>) {
    CREATING.with(|x| x.set(false));
    let r = (|| -> windows::core::Result<ICoreWebView2Controller> {
        hr?;
        let c = c.ok_or_else(|| Error::from(E_POINTER))?;
        setup(&c)?;
        Ok(c)
    })();
    match r {
        Ok(c) => {
            CTL.with(|x| *x.borrow_mut() = Some(c.clone()));
            RETRIED.with(|r| r.set(false));
            BROKEN.with(|b| b.set(false)); // up after all (a slow first start): back to WebView2
            fit();
            if let Some(u) = super::api::url() {
                navigate(&c, &u);
            }
        }
        // Opened just as the browser was exiting (0x8007139F): once more with a fresh environment.
        Err(_) if !RETRIED.with(|r| r.replace(true)) => {
            crate::plugins::webview::forget_env();
            if let Err(e) = ensure() {
                event::run_on_ui(move || failed(e));
            }
        }
        Err(e) => {
            RETRIED.with(|r| r.set(false));
            event::run_on_ui(move || failed(e));
        }
    }
}

fn setup(c: &ICoreWebView2Controller) -> windows::core::Result<()> {
    let mut tok = EventRegistrationToken::default();
    unsafe {
        if let Ok(c2) = c.cast::<ICoreWebView2Controller2>() {
            let _ = c2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 255, R: BG.0, G: BG.1, B: BG.2 });
        }
        let wv = c.CoreWebView2()?;
        let st = wv.Settings()?;
        let _ = st.SetAreDefaultContextMenusEnabled(false);
        let _ = st.SetIsStatusBarEnabled(false);
        let _ = st.SetIsZoomControlEnabled(false);
        // Esc closes the board; the page sees the key too (it may also call window.close()).
        c.add_AcceleratorKeyPressed(
            &AcceleratorKeyPressedEventHandler::create(Box::new(|_, a| {
                if let Some(a) = a {
                    let (mut kind, mut vk) = (COREWEBVIEW2_KEY_EVENT_KIND::default(), 0u32);
                    a.KeyEventKind(&mut kind)?;
                    a.VirtualKey(&mut vk)?;
                    if kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN && vk == VK_ESCAPE.0 as u32 {
                        event::run_on_ui(hide);
                    }
                }
                Ok(())
            })),
            &mut tok,
        )?;
        wv.add_WindowCloseRequested(
            &WindowCloseRequestedEventHandler::create(Box::new(|_, _| {
                event::run_on_ui(hide);
                Ok(())
            })),
            &mut tok,
        )?;
        wv.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(|_, _| {
                event::run_on_ui(loaded);
                Ok(())
            })),
            &mut tok,
        )?;
        wv.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(|_, _| {
                event::run_on_ui(reset);
                Ok(())
            })),
            &mut tok,
        )?;
    }
    Ok(())
}

// ───────────────────────────── window ─────────────────────────────

fn make_window() -> windows::core::Result<HWND> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: LoadIconW(hinst, PCWSTR(1 as _)).unwrap_or_default(),
            hbrBackground: CreateSolidBrush(COLORREF(BG.0 as u32 | (BG.1 as u32) << 8 | (BG.2 as u32) << 16)),
            lpszClassName: w!("LumiBarBoard"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        // Tool window: no taskbar button, not one of the dock's apps.
        let h = CreateWindowExW(WS_EX_TOOLWINDOW, w!("LumiBarBoard"), w!("LumiBar"), WS_POPUP | WS_CLIPCHILDREN, 0, 0, 1, 1, None, None, hinst, None)?;
        let round = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(h, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as _, 4);
        Ok(h)
    }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        // Click-away (another window activated).
        WM_ACTIVATE if (wp.0 & 0xFFFF) as u32 == WA_INACTIVE => event::run_on_ui(hide),
        WM_CLOSE => {
            event::run_on_ui(hide);
            return LRESULT(0);
        }
        WM_KEYDOWN if wp.0 == VK_ESCAPE.0 as usize => event::run_on_ui(hide),
        WM_SIZE => event::run_on_ui(fit),
        // Keeps WebView2's popups (<select> lists, tooltips) attached to the window.
        WM_MOVE => event::run_on_ui(|| {
            if let Some(c) = ctl() {
                unsafe {
                    let _ = c.NotifyParentWindowPositionChanged();
                }
            }
        }),
        _ => {}
    }
    DefWindowProcW(h, msg, wp, lp)
}

// ───────────────────────────── Edge fallback ─────────────────────────────

fn msedge() -> Option<PathBuf> {
    const APP: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\msedge.exe";
    let reg = [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER].into_iter().filter_map(|root| crate::plugins::webview::reg_sz(root, APP, "")).map(PathBuf::from);
    let dirs = ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(|d| PathBuf::from(d).join(r"Microsoft\Edge\Application\msedge.exe"));
    reg.chain(dirs).find(|p| p.exists())
}

/// The fallback Edge window, if it's still open.
fn edge_window() -> Option<HWND> {
    let pid = EDGE.with(|c| c.get());
    if pid == 0 {
        return None;
    }
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
        let f = &mut *(lp.0 as *mut (u32, HWND));
        let mut p = 0;
        GetWindowThreadProcessId(h, Some(&mut p));
        if p == f.0 && IsWindowVisible(h).as_bool() && GetWindowTextLengthW(h) > 0 {
            f.1 = h;
            return FALSE;
        }
        TRUE
    }
    let mut found = (pid, HWND::default());
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut found as *mut _ as isize));
    }
    (!found.1.is_invalid()).then_some(found.1)
}

fn edge_open(url: &str) {
    if let Some(h) = edge_window() {
        win::force_foreground(h);
        return;
    }
    let Some(exe) = msedge() else {
        crate::plugins::settings_ui::open_old_settings();
        return;
    };
    let (cx, cy) = win::cursor_pos();
    let m = win::monitor_at(cx, cy);
    let (x, y, w, h) = board_rect(m.work, m.scale, cx as f64, cy as f64);
    // ponytail: Edge takes DIPs here; dividing by this monitor's scale is right for a single
    // monitor and close enough across mixed-DPI ones.
    let d = |v: i32| (v as f64 / m.scale).round() as i32;
    let data = PathBuf::from(crate::install::data_root("LOCALAPPDATA").unwrap_or_default()).join(crate::DATA_DIR).join("board-edge");
    let child = std::process::Command::new(exe)
        .arg(format!("--app={url}"))
        .arg(format!("--window-size={},{}", d(w), d(h)))
        .arg(format!("--window-position={},{}", d(x), d(y)))
        .arg(format!("--user-data-dir={}", data.display()))
        .arg("--no-first-run")
        .spawn();
    match child {
        Ok(c) => {
            EDGE.with(|e| e.set(c.id()));
            EDGE_FG.with(|f| f.set(false));
        }
        Err(_) => crate::plugins::settings_ui::open_old_settings(),
    }
}

/// Click-away for the Edge window: once it has been in front, anything else coming to the
/// front closes it.
fn edge_foreground(fg: isize) {
    let Some(e) = edge_window() else { return };
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(win::hwnd_of(fg), Some(&mut pid)) };
    if pid == EDGE.with(|c| c.get()) {
        EDGE_FG.with(|f| f.set(true));
    } else if EDGE_FG.with(|f| f.replace(false)) {
        unsafe {
            let _ = PostMessageW(e, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

// ───────────────────────────── plugin ─────────────────────────────

struct Host;

impl Plugin for Host {
    fn name(&self) -> &'static str {
        "board"
    }
    fn init(&mut self) {
        super::api::start();
    }
    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Timer(TIMER_OPEN) => open(),
            Event::Timer(TIMER_RELEASE) => release(),
            Event::Timer(TIMER_DEADLINE) => {
                win::kill_timer(TIMER_DEADLINE);
                // Too late to pop anything up now (the user has moved on): drop this open. With
                // no controller yet, the next open uses Edge until WebView2 does come up.
                if WANT.with(|c| c.replace(false)) && !LOADED.with(|l| l.get()) {
                    crate::dlog("board: the page didn't load in 10 s; this open is dropped");
                    if ctl().is_none() {
                        BROKEN.with(|b| b.set(true));
                    }
                }
            }
            Event::Shell(ShellEv::Foreground(h)) => edge_foreground(*h),
            _ => {}
        }
    }
    fn shutdown(&mut self) {
        if let Some(c) = CTL.with(|c| c.borrow_mut().take()) {
            unsafe {
                let _ = c.Close();
            }
        }
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn board_rect_fits_and_follows_the_island() {
        // 1920×1080 at 150 %, dock reserved at the top (work area starts at 60).
        let work = Rect::new(0.0, 60.0, 1920.0, 1020.0);
        // DPI-scaled, the height shrunk to the work area, under the island near the top.
        assert_eq!(board_rect(work, 1.5, 960.0, 30.0), (135, 78, 1650, 1020 - 36));
        // Too wide for the screen: shrunk and kept on it.
        assert_eq!(board_rect(work, 2.0, 100.0, 30.0), (24, 84, 1920 - 48, 1020 - 48));
        // 100 %: full size, centred on the island, clamped at the screen edge.
        let (x, y, w, h) = board_rect(work, 1.0, 960.0, 30.0);
        assert_eq!((x, y, w, h), (410, 72, 1100, 740));
        let (x, _, _, _) = board_rect(work, 1.0, 1900.0, 30.0);
        assert_eq!(x, 1920 - 12 - 1100);
        // Dock at the bottom: sits against the bottom edge.
        let (_, y, _, h) = board_rect(Rect::new(0.0, 0.0, 1920.0, 1020.0), 1.0, 960.0, 1050.0);
        assert_eq!(y + h, 1020 - 12);
    }

    /// Starts the real WebView2 runtime in the (never shown) board window, loads the served
    /// board page and saves what it rendered. Opens nothing on screen.
    /// `cargo test --bin LumiBar webview2_loads -- --ignored --nocapture`
    #[test]
    #[ignore = "starts the WebView2 runtime"]
    fn webview2_loads_the_board_offscreen() {
        use windows::Win32::System::Com::{CoInitializeEx, STGM_CREATE, STGM_WRITE, COINIT_APARTMENTTHREADED};
        use windows::Win32::UI::Shell::SHCreateStreamOnFileEx;
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let pump = |until: &dyn Fn() -> bool, secs: u64| {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
            while !until() && std::time::Instant::now() < end {
                unsafe {
                    let mut m = MSG::default();
                    while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&m);
                        DispatchMessageW(&m);
                    }
                }
                while let Some(ev) = event::pop() {
                    if let Event::Run(f) = ev {
                        f();
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        super::super::api::start();
        pump(&|| super::super::api::url().is_some(), 5);
        let url = super::super::api::url().expect("board api listening");
        ensure().expect("WebView2 environment started");
        pump(&|| ctl().is_some() || BROKEN.with(|b| b.get()), 20);
        let c = ctl().expect("WebView2 controller created");
        unsafe {
            let _ = SetWindowPos(hwnd(), None, -30000, -30000, 1100, 740, SWP_NOACTIVATE | SWP_NOZORDER);
            assert!(!IsWindowVisible(hwnd()).as_bool());
        }
        fit();
        navigate(&c, &url);
        pump(&|| LOADED.with(|l| l.get()), 20);
        assert!(LOADED.with(|l| l.get()), "the board page loaded");
        // Save what it drew (it renders while the window stays hidden).
        let png = std::env::temp_dir().join("lumibar-board-webview2.png");
        let done = std::rc::Rc::new(Cell::new(false));
        unsafe {
            let _ = c.SetIsVisible(true);
            let stream = SHCreateStreamOnFileEx(&HSTRING::from(png.as_path()), (STGM_CREATE | STGM_WRITE).0, 0, true, None).unwrap();
            let d = done.clone();
            let h = webview2_com::CapturePreviewCompletedHandler::create(Box::new(move |_| {
                d.set(true);
                Ok(())
            }));
            pump(&|| false, 2); // let it paint
            c.CoreWebView2().unwrap().CapturePreview(COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG, &stream, &h).unwrap();
        }
        pump(&|| done.get(), 10);
        println!("board screenshot: {}", png.display());
        // Idle: the page goes, and the browser with it; the next open brings both back.
        hide();
        release();
        let t = std::time::Instant::now();
        assert!(ctl().is_none() && !LOADED.with(|l| l.get()), "released");
        pump(&|| crate::plugins::files::api::memory().1 == 0.0, 60); // seconds on a busy PC
        assert_eq!(crate::plugins::files::api::memory().1, 0.0, "no WebView2 process left");
        println!("MEASURE browser gone after {} ms", t.elapsed().as_millis());
        ensure().expect("started again");
        pump(&|| LOADED.with(|l| l.get()), 20);
        assert!(LOADED.with(|l| l.get()), "reopens after a release");
        reset();
    }
}
