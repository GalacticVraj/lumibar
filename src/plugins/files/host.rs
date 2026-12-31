//! The Lumi Files window: a normal app window (taskbar, dock, Alt+Tab, Snap, resizable) with no
//! system caption. The page draws its own title bar and asks the host to move, resize, minimise,
//! maximise or close. The WebView's background is transparent over the system's acrylic.
//!
//! Memory: closing hides the window and suspends the page (low memory target); after 5 minutes
//! hidden the WebView is released entirely, and the next open starts it again.

use std::cell::{Cell, RefCell};

use webview2_com::{CreateCoreWebView2ControllerCompletedHandler, NavigationStartingEventHandler, NewWindowRequestedEventHandler, ProcessFailedEventHandler, WebMessageReceivedEventHandler};
use windows::core::{w, Error, Interface, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, ReleaseCapture, VK_ESCAPE};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow, PROPERTYKEY};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::event::{self, Event};
use crate::motion::Rect;
use crate::plugins::webview::{self, *};
use crate::win;

/// `LumiBar --files` (via win::poke): open the window.
pub const TIMER_OPEN: usize = 0xF11E;
/// Release the hidden WebView after this long.
pub const TIMER_RELEASE: usize = 0xF11F;
/// Long enough that opening folders on and off is instant (the page is kept, suspended), short
/// enough that an idle LumiBar gives the memory back.
/// Three times as long as other pages: it's opened again and again, and starting it takes a second.
const RELEASE_MS: u32 = 3 * webview::IDLE_RELEASE_MS;
/// Show the window anyway if the page hasn't said it painted the new place by then.
pub const TIMER_PAINT: usize = 0xF122;
/// While files are dragged from the window: has the pointer left it?
pub const TIMER_DRAG: usize = 0xF123;
/// The page must say "ready" this long after an open, or Explorer opens instead.
pub const TIMER_DEADLINE: usize = 0xF120;
const CLASS: PCWSTR = w!("LumiFilesWindow");

thread_local! {
    static HWND_: Cell<isize> = const { Cell::new(0) };
    static CTL: RefCell<Option<ICoreWebView2Controller>> = const { RefCell::new(None) };
    static WANT: Cell<bool> = const { Cell::new(false) };
    static LOADED: Cell<bool> = const { Cell::new(false) };
    static CREATING: Cell<bool> = const { Cell::new(false) };
    /// TIMER_RELEASE is set.
    static RELEASE_ARMED: Cell<bool> = const { Cell::new(false) };
    /// A folder to show once the page is up.
    static PENDING: RefCell<Option<String>> = const { RefCell::new(None) };
    /// When the last open was asked for (the trace times each step of an open from it).
    static OPENED_AT: Cell<Option<std::time::Instant>> = const { Cell::new(None) };
}

/// A trace line timed from the last open.
fn trace(what: &str) {
    let ms = OPENED_AT.with(|t| t.get()).map(|t| t.elapsed().as_millis()).unwrap_or(0);
    crate::dlog(&format!("files: +{ms}ms {what}"));
}

// No RefCell borrow is held across a Win32 / WebView2 call.

fn hwnd() -> HWND {
    win::hwnd_of(HWND_.with(|c| c.get()))
}
fn ctl() -> Option<ICoreWebView2Controller> {
    CTL.with(|c| c.borrow().clone())
}

fn arm_release(on: bool) {
    RELEASE_ARMED.with(|r| r.set(on));
    if on {
        win::set_timer(TIMER_RELEASE, RELEASE_MS);
    } else {
        win::kill_timer(TIMER_RELEASE);
    }
}

/// Tell the dock and Alt+Tab to look again (they skip LumiBar's own window events).
fn dock_refresh() {
    event::post(Event::Timer(crate::shell::TIMER_REFRESH));
}

/// Open the window, showing `path` (or Home).
pub fn open(path: Option<String>) {
    OPENED_AT.with(|t| t.set(Some(std::time::Instant::now())));
    trace(&format!("open {:?} (page loaded: {}, window shown: {})", path, LOADED.with(|l| l.get()), unsafe { IsWindowVisible(hwnd()).as_bool() }));
    arm_release(false);
    WANT.with(|c| c.set(true));
    if let Some(p) = path {
        PENDING.with(|x| *x.borrow_mut() = Some(p));
    }
    if let Err(e) = ensure() {
        return failed(e);
    }
    if LOADED.with(|l| l.get()) {
        let shown = unsafe { IsWindowVisible(hwnd()).as_bool() };
        if let Some(c) = ctl() {
            webview::set_hidden(&c, false);
        }
        send_pending();
        if shown {
            reveal();
        } else {
            // Draw the new place first, then show the window: never a flash of the last folder.
            post(r#"{"cmd":"reveal"}"#);
            win::set_timer(TIMER_PAINT, 400);
        }
    } else {
        win::set_timer(TIMER_DEADLINE, 10_000);
    }
}

/// Close: hide, suspend, and release after a while.
pub fn hide() {
    WANT.with(|c| c.set(false));
    let h = hwnd();
    unsafe {
        if IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() && !IsZoomed(h).as_bool() {
            let mut r = RECT::default();
            if GetWindowRect(h, &mut r).is_ok() {
                crate::theme::update(|s| s.files_rect = Some([r.left, r.top, r.right - r.left, r.bottom - r.top]));
            }
        }
        let _ = ShowWindow(h, SW_HIDE);
    }
    // LumiBar's window animations skip its own windows' events: say it's gone (the dust plays).
    event::post(Event::Shell(crate::event::ShellEv::Gone(h.0 as isize)));
    super::selection::publish(&[]);
    sleep_page();
    dock_refresh();
}

/// The page stops watching folders, then sleeps; released after a while.
fn sleep_page() {
    post(r#"{"cmd":"hidden"}"#);
    if let Some(c) = ctl() {
        webview::set_hidden(&c, true);
    }
    arm_release(true);
}

/// Free the WebView (its renderer exits). The next open starts it again.
pub(super) fn release() {
    arm_release(false);
    if WANT.with(|c| c.get()) {
        return;
    }
    if let Some(c) = CTL.with(|c| c.borrow_mut().take()) {
        unsafe {
            let _ = c.Close();
        }
    }
    LOADED.with(|l| l.set(false));
    // The browser exits with its last page: the next open starts from a fresh environment.
    webview::forget_env();
}

/// The page didn't say "ready" in time: Explorer this once, so a folder still opens.
pub(super) fn deadline() {
    win::kill_timer(TIMER_DEADLINE);
    if WANT.with(|c| c.replace(false)) && !LOADED.with(|l| l.get()) {
        crate::dlog("files: the page didn't load in 10 s; Explorer this once");
        let path = PENDING.with(|x| x.borrow_mut().take()).unwrap_or_default();
        super::shell::open_in_explorer(&path, false);
    }
}

pub(super) fn shutdown() {
    if let Some(c) = CTL.with(|c| c.borrow_mut().take()) {
        unsafe {
            let _ = c.Close();
        }
    }
}

/// The page drew the place it was asked to open (or TIMER_PAINT ran out): show the window.
pub(super) fn painted() {
    trace("painted");
    win::kill_timer(TIMER_PAINT);
    reveal();
}

fn reveal() {
    let h = hwnd();
    if !WANT.with(|c| c.get()) {
        return;
    }
    win::kill_timer(TIMER_DEADLINE);
    unsafe {
        if !IsWindowVisible(h).as_bool() {
            let (x, y, w, hh) = start_rect();
            let _ = SetWindowPos(h, HWND_TOP, x, y, w, hh, SWP_FRAMECHANGED);
            // The content takes the window's size before it appears: no jump on the first frame.
            fit();
            let _ = ShowWindow(h, SW_SHOWNORMAL);
            // …and that it's shown (opened from the dock, it zooms up out of the icon).
            event::post(Event::Shell(crate::event::ShellEv::Shown(h.0 as isize)));
        } else if IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        }
    }
    win::force_foreground(h);
    fit();
    if let Some(c) = ctl() {
        webview::set_hidden(&c, false);
        unsafe {
            let _ = c.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        }
    }
    post(r#"{"cmd":"shown"}"#);
    trace("shown");
    dock_refresh();
}

/// 1200×780 DIPs, shrunk to fit with a 24-DIP margin, centred in the work area.
fn default_rect(work: Rect, scale: f64) -> (i32, i32, i32, i32) {
    let m = 24.0 * scale;
    let w = (1200.0 * scale).min(work.w - 2.0 * m).max(1.0);
    let h = (780.0 * scale).min(work.h - 2.0 * m).max(1.0);
    let x = work.x + (work.w - w) / 2.0;
    let y = work.y + (work.h - h) / 2.0;
    (x.round() as i32, y.round() as i32, w.round() as i32, h.round() as i32)
}

/// Where the window was last closed, if that's still on a screen; else centred on the pointer's.
fn start_rect() -> (i32, i32, i32, i32) {
    if let Some([x, y, w, h]) = crate::theme::settings().files_rect {
        let r = RECT { left: x, top: y, right: x + w, bottom: y + h };
        if w > 200 && h > 200 && !unsafe { windows::Win32::Graphics::Gdi::MonitorFromRect(&r, windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONULL) }.is_invalid() {
            return (x, y, w, h);
        }
    }
    let (cx, cy) = win::cursor_pos();
    let m = win::monitor_at(cx, cy);
    default_rect(m.work, m.scale)
}

fn fit() {
    let Some(c) = ctl() else { return };
    unsafe {
        let mut r = RECT::default();
        let _ = GetClientRect(hwnd(), &mut r);
        let _ = c.SetBounds(r);
    }
}

/// Maximized or restored: the page switches its button and plays its effect, once per change.
fn win_state(max: bool) {
    thread_local!(static LAST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) });
    if LAST.with(|l| l.replace(Some(max))) != Some(max) {
        post(&format!(r#"{{"cmd":"win","max":{max}}}"#));
    }
}

fn post(json: &str) {
    if let Some(c) = ctl() {
        unsafe {
            if let Ok(wv) = c.CoreWebView2() {
                let _ = wv.PostWebMessageAsJson(&HSTRING::from(json));
            }
        }
    }
}

fn send_pending() {
    if let Some(p) = PENDING.with(|x| x.borrow_mut().take()) {
        post(&serde_json::json!({"cmd": "open", "path": p}).to_string());
    }
}

fn loaded() {
    trace("page loaded");
    LOADED.with(|l| l.set(true));
    if !WANT.with(|c| c.get()) {
        sleep_page();
        return;
    }
    send_pending();
    reveal();
}

/// WebView2 can't run: never leave the user without a folder window.
fn failed(e: Error) {
    crate::dlog(&format!("files: WebView2 unavailable ({e}); opening Explorer"));
    win::kill_timer(TIMER_DEADLINE);
    CREATING.with(|c| c.set(false));
    let want = WANT.with(|c| c.replace(false));
    let path = PENDING.with(|x| x.borrow_mut().take()).unwrap_or_default();
    if want {
        super::shell::open_in_explorer(&path, false);
    }
}

/// A WebView2 process died: drop the controller; the next open builds a new one.
fn reset() {
    if let Some(c) = CTL.with(|c| c.borrow_mut().take()) {
        unsafe {
            let _ = c.Close();
        }
    }
    LOADED.with(|l| l.set(false));
    webview::forget_env();
    if WANT.with(|c| c.get()) {
        let _ = ensure();
    }
}

fn ensure() -> windows::core::Result<()> {
    if HWND_.with(|c| c.get()) == 0 {
        let h = make_window()?;
        HWND_.with(|c| c.set(h.0 as isize));
    }
    if ctl().is_none() && !CREATING.with(|c| c.replace(true)) {
        webview::start_env(Box::new(on_env)).inspect_err(|_| CREATING.with(|c| c.set(false)))?;
    }
    Ok(())
}

fn on_env(env: windows::core::Result<ICoreWebView2Environment>) {
    let r = (|| -> windows::core::Result<()> {
        let env = env?;
        let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(|hr, c| {
            on_controller(hr.and_then(|_| c.ok_or_else(|| Error::from(E_POINTER))));
            Ok(())
        }));
        unsafe { env.CreateCoreWebView2Controller(hwnd(), &handler) }
    })();
    if let Err(e) = r {
        event::run_on_ui(move || failed(e));
    }
}

thread_local! {
    /// The WebView failed to start once this time: the next failure goes to Explorer.
    static RETRIED: Cell<bool> = const { Cell::new(false) };
}
#[cfg(test)]
thread_local! {
    /// Tests: make the next controller fail, as a stale environment does.
    static FAIL_NEXT: Cell<bool> = const { Cell::new(false) };
}

fn on_controller(c: windows::core::Result<ICoreWebView2Controller>) {
    CREATING.with(|x| x.set(false));
    #[cfg(test)]
    let c = if FAIL_NEXT.with(|f| f.replace(false)) { Err(Error::from(windows::core::HRESULT::from_win32(0x139F))) } else { c };
    match c.and_then(|c| setup(&c).map(|_| c)) {
        Ok(c) => {
            RETRIED.with(|r| r.set(false));
            CTL.with(|x| *x.borrow_mut() = Some(c.clone()));
            fit();
            // Draw while the window is still hidden: it appears with its content already there.
            unsafe {
                let _ = c.SetIsVisible(true);
            }
            if let Some(u) = super::api::url() {
                unsafe {
                    if let Ok(wv) = c.CoreWebView2() {
                        let _ = wv.Navigate(&HSTRING::from(u));
                    }
                }
            }
        }
        // The cached environment can go stale (its browser process gone or shutting down:
        // 0x8007139F). Start a fresh one once before falling back to Explorer.
        Err(_) if !RETRIED.with(|r| r.replace(true)) => {
            webview::forget_env();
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
    let mut tok = windows::Win32::System::WinRT::EventRegistrationToken::default();
    unsafe {
        if let Ok(c2) = c.cast::<ICoreWebView2Controller2>() {
            let _ = c2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 0, R: 0, G: 0, B: 0 });
        }
        let wv = c.CoreWebView2()?;
        // LumiBar up to 1.3.1 had WhatsApp Web in this profile: clear its chats and login.
        // ponytail: runs on every start of the page (a no-op once clean); drop it in a few versions.
        let _ = wv.CallDevToolsProtocolMethod(w!("Storage.clearDataForOrigin"), w!(r#"{"origin":"https://web.whatsapp.com","storageTypes":"all"}"#), None);
        let st = wv.Settings()?;
        let _ = st.SetAreDefaultContextMenusEnabled(false);
        let _ = st.SetIsStatusBarEnabled(false);
        let _ = st.SetIsZoomControlEnabled(false);
        if let Ok(c4) = c.cast::<ICoreWebView2Controller4>() {
            // Files dropped from anywhere reach the page, which hands them back with their paths
            // ("drop" below); the page cancels every drop's default, and navigation is guarded.
            let _ = c4.SetAllowExternalDrop(true);
        }
        wv.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(|_, a| {
                if let Some(a) = a {
                    let mut uri = PWSTR::null();
                    let _ = a.Uri(&mut uri);
                    let u = uri.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(uri.0 as _));
                    let ours = super::api::url().map(|x| x.split("/files").next().unwrap_or_default().to_string()).is_some_and(|o| u.starts_with(&(o + "/")));
                    if !ours {
                        let _ = a.SetCancel(true);
                    }
                }
                Ok(())
            })),
            &mut tok,
        )?;
        wv.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(|_, a| {
                if let Some(a) = a {
                    let _ = a.SetHandled(true);
                }
                Ok(())
            })),
            &mut tok,
        )?;
        wv.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(|_, a| {
                if let Some(a) = a {
                    let mut p = PWSTR::null();
                    if a.TryGetWebMessageAsString(&mut p).is_ok() && !p.is_null() {
                        let s = p.to_string().unwrap_or_default();
                        CoTaskMemFree(Some(p.0 as _));
                        let files = dropped_paths(&a);
                        event::run_on_ui(move || on_message(&s, files));
                    }
                }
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

/// Start a system move or resize as if the caption or an edge had been grabbed.
fn grab(hit: u32) {
    let h = hwnd();
    let (x, y) = win::cursor_pos();
    unsafe {
        let _ = ReleaseCapture();
        let _ = PostMessageW(h, WM_NCLBUTTONDOWN, WPARAM(hit as usize), LPARAM(((y as i16 as u16 as isize) << 16) | (x as i16 as u16 as isize)));
    }
}

/// The paths of files the page sent along with a message (a drop).
fn dropped_paths(a: &ICoreWebView2WebMessageReceivedEventArgs) -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let Ok(objs) = a.cast::<ICoreWebView2WebMessageReceivedEventArgs2>().and_then(|a2| a2.AdditionalObjects()) else { return out };
        let mut n = 0u32;
        let _ = objs.Count(&mut n);
        for i in 0..n {
            let Ok(f) = objs.GetValueAtIndex(i).and_then(|o| o.cast::<ICoreWebView2File>()) else { continue };
            let mut p = PWSTR::null();
            if f.Path(&mut p).is_ok() && !p.is_null() {
                out.push(p.to_string().unwrap_or_default());
                CoTaskMemFree(Some(p.0 as _));
            }
        }
    }
    out
}

fn strs(v: &serde_json::Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

/// Show one of Windows' own menus or dialogs, after the current event so LumiBar (dock, island,
/// this window) keeps running behind it. The page then does the verb it returns, if any.
fn windows_ui(f: impl FnOnce() -> Option<String> + 'static) {
    crate::later(move || {
        if let Some(verb) = crate::modal(f) {
            post(&serde_json::json!({"cmd": "verb", "verb": verb}).to_string());
        }
    });
}

/// A drag out of the window: once the pointer has been outside for a moment the window steps
/// aside, so what's behind it can take the files. Once per exit: brought back with the drag still
/// going (hovering its dock icon), it stays until the pointer has been in it again.
#[derive(Clone, Copy)]
struct Aside {
    armed: bool,
    out: u32,
}

impl Aside {
    /// Ticks (40 ms each) outside before it goes: crossing a corner doesn't count.
    const WAIT: u32 = 3;
    const NEW: Aside = Aside { armed: true, out: 0 };
    /// True = minimize now.
    fn step(&mut self, inside: bool) -> bool {
        if inside {
            *self = Aside::NEW;
            return false;
        }
        self.out += 1;
        let go = self.armed && self.out >= Self::WAIT;
        self.armed &= !go;
        go
    }
}

/// Is the pointer in the window? A maximized one has no outside: there, the screen's edge is.
fn drag_inside(p: (i32, i32), win: RECT, screen: Option<RECT>) -> bool {
    let within = |r: RECT| p.0 >= r.left && p.0 < r.right && p.1 >= r.top && p.1 < r.bottom;
    match screen {
        Some(s) => within(RECT { left: s.left + 2, top: s.top + 2, right: s.right - 2, bottom: s.bottom - 2 }),
        None => within(win),
    }
}

thread_local!(static ASIDE: Cell<Option<Aside>> = const { Cell::new(None) });

/// Windows' drag of files from the window starts.
pub(super) fn drag_start() {
    ASIDE.with(|a| a.set(Some(Aside::NEW)));
    win::set_timer(TIMER_DRAG, 40);
}

pub(super) fn drag_tick() {
    let h = hwnd();
    let Some(mut a) = ASIDE.with(|a| a.get()) else { return win::kill_timer(TIMER_DRAG) };
    unsafe {
        let mut r = RECT::default();
        if IsIconic(h).as_bool() || GetWindowRect(h, &mut r).is_err() {
            return;
        }
        let p = win::cursor_pos();
        let screen = IsZoomed(h).as_bool().then(|| {
            let m = win::monitor_at(p.0, p.1).rect;
            RECT { left: m.x as i32, top: m.y as i32, right: (m.x + m.w) as i32, bottom: (m.y + m.h) as i32 }
        });
        let go = a.step(drag_inside(p, r, screen));
        ASIDE.with(|c| c.set(Some(a)));
        if go {
            crate::dlog("files: a drag left the window: minimized");
            // Without activating another window: Esc still reaches the drag.
            let _ = ShowWindow(h, SW_SHOWMINNOACTIVE);
        }
    }
}

/// The drag ended. Called off with Esc, the window comes back; after a drop it stays out of the way.
pub(super) fn drag_done() {
    win::kill_timer(TIMER_DRAG);
    let went = ASIDE.with(|a| a.take()).is_some_and(|a| !a.armed);
    let h = hwnd();
    unsafe {
        if went && IsIconic(h).as_bool() && GetAsyncKeyState(VK_ESCAPE.0 as i32) < 0 {
            let _ = ShowWindow(h, SW_RESTORE);
            win::force_foreground(h);
        }
    }
    post(r#"{"cmd":"dragend"}"#);
}

fn on_message(s: &str, files: Vec<String>) {
    let v: serde_json::Value = serde_json::from_str(s).unwrap_or_default();
    let h = hwnd();
    match v["cmd"].as_str().unwrap_or_default() {
        "ready" => loaded(),
        "painted" => painted(),
        // the opening's frames, measured by the page (trace only)
        "perf" => trace(&format!("opening frames: {} in 1.2 s, slowest {} ms, {} over 34 ms ({})", v["frames"], v["worst"], v["long"], v["loc"].as_str().unwrap_or(""))),
        // The page's light or dark: the window's Mica and frame follow it.
        "dark" => unsafe {
            let dark = BOOL::from(v["on"].as_bool().unwrap_or(true));
            let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as _, 4);
        },
        "shellmenu" => {
            let (paths, ext) = (strs(&v["paths"]), v["extended"].as_bool().unwrap_or(false));
            windows_ui(move || super::ops::shell_menu(&paths, ext));
        }
        // One of Windows' own commands (Print, Run as administrator, …), without its menu.
        "run" => {
            let (paths, verb) = (strs(&v["paths"]), v["verb"].as_str().unwrap_or_default().to_string());
            windows_ui(move || {
                let ok = super::ops::run_verb(&paths, &verb);
                if verb.contains("pin") {
                    super::api::forget_pins();
                }
                Some(format!("{}:{verb}", if ok { "did" } else { "failed" }))
            });
        }
        "props" => super::ops::properties(&strs(&v["paths"])),
        // What's selected, for Orbit's Alt+Q and any other app that asks.
        "sel" => super::selection::publish(&strs(&v["paths"])),
        "bgmenu" => {
            if let Some(p) = v["path"].as_str() {
                let p = p.to_string();
                windows_ui(move || super::ops::bg_menu(&p));
            }
        }
        "orbit" => crate::plugins::companions::ring(&strs(&v["paths"])),
        "openwith" => {
            if let Some(p) = v["path"].as_str() {
                let p = p.to_string();
                windows_ui(move || {
                    super::ops::open_with(&p);
                    None
                });
            }
        }
        "dragout" => {
            let paths: Vec<String> = v["paths"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            if !paths.is_empty() {
                super::ops::drag_out(&paths);
            }
        }
        "drop" if !files.is_empty() => post(&serde_json::json!({"cmd": "dropped", "paths": files, "dest": v["dest"], "copy": v["copy"], "move": v["move"]}).to_string()),
        "drag" => grab(HTCAPTION),
        "resize" => grab(match v["edge"].as_str() {
            Some("topleft") => HTTOPLEFT,
            Some("topright") => HTTOPRIGHT,
            _ => HTTOP,
        }),
        "min" => unsafe {
            let _ = ShowWindow(h, SW_MINIMIZE);
        },
        "max" => unsafe {
            let _ = ShowWindow(h, if IsZoomed(h).as_bool() { SW_RESTORE } else { SW_MAXIMIZE });
        },
        // Close like any app LumiBar animates: its picture first (the dust), then the close.
        "close" => event::action(crate::event::Action::Close(h.0 as isize)),
        "title" => {
            let t = format!("{} - Lumi Files", v["text"].as_str().unwrap_or_default());
            unsafe {
                let _ = SetWindowTextW(h, &HSTRING::from(t));
            }
            dock_refresh();
        }
        _ => {}
    }
}

fn dark_mode() -> bool {
    let mut v = 1u32;
    let mut n = 4u32;
    unsafe {
        let _ = windows::Win32::System::Registry::RegGetValueW(
            windows::Win32::System::Registry::HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            windows::Win32::System::Registry::RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut _ as _),
            Some(&mut n),
        );
    }
    v == 0
}

fn make_window() -> windows::core::Result<HWND> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: LoadIconW(hinst, PCWSTR(1 as _)).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let h = CreateWindowExW(WINDOW_EX_STYLE(0), CLASS, w!("Lumi Files"), WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, 0, 0, 1200, 780, None, None, hinst, None)?;
        // Windows' own Mica behind a transparent page, the frame extended over it all.
        let _ = DwmExtendFrameIntoClientArea(h, &MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 });
        let backdrop = DWMSBT_MAINWINDOW;
        let _ = DwmSetWindowAttribute(h, DWMWA_SYSTEMBACKDROP_TYPE, &backdrop as *const _ as _, 4);
        let dark = BOOL::from(dark_mode());
        let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as _, 4);
        let round = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(h, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as _, 4);
        set_app_id(h);
        super::ops::OWNER.store(h.0 as isize, std::sync::atomic::Ordering::Relaxed);
        let _ = SetWindowPos(h, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
        Ok(h)
    }
}

/// Its own taskbar identity, so it groups as "Lumi Files" and not with LumiBar.
fn set_app_id(h: HWND) {
    // PKEY_AppUserModel_ID
    let key = PROPERTYKEY { fmtid: windows::core::GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3), pid: 5 };
    unsafe {
        if let Ok(store) = SHGetPropertyStoreForWindow::<_, IPropertyStore>(h) {
            let _ = store.SetValue(&key, &windows::core::PROPVARIANT::from("LumiBar.Files"));
            let _ = store.Commit();
        }
    }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if matches!(msg, WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR) {
        if let Some(r) = super::ops::menu_msg(msg, wp, lp) {
            return r;
        }
    }
    match msg {
        // No caption: keep the side and bottom frame (resizing, Snap, shadow), drop the top.
        WM_NCCALCSIZE if wp.0 != 0 => {
            let p = &mut *(lp.0 as *mut NCCALCSIZE_PARAMS);
            let top = p.rgrc[0].top;
            let r = DefWindowProcW(h, msg, wp, lp);
            p.rgrc[0].top = top;
            if IsZoomed(h).as_bool() {
                let dpi = GetDpiForWindow(h);
                p.rgrc[0].top += GetSystemMetricsForDpi(SM_CYFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
            }
            return r;
        }
        WM_GETMINMAXINFO => {
            let m = &mut *(lp.0 as *mut MINMAXINFO);
            let s = GetDpiForWindow(h).max(96) as f64 / 96.0;
            m.ptMinTrackSize = POINT { x: (640.0 * s) as i32, y: (420.0 * s) as i32 };
            return LRESULT(0);
        }
        WM_CLOSE => {
            event::run_on_ui(hide);
            return LRESULT(0);
        }
        WM_SIZE => {
            fit();
            let state = if IsIconic(h).as_bool() { None } else { Some(IsZoomed(h).as_bool()) };
            if let Some(max) = state {
                event::run_on_ui(move || win_state(max));
            }
        }
        WM_MOVE => event::run_on_ui(|| {
            if let Some(c) = ctl() {
                let _ = c.NotifyParentWindowPositionChanged();
            }
        }),
        // The window got the keyboard (Alt+Tab, the dock, a Windows dialog closing): it belongs to
        // the page. Without this F2, Del, Ctrl+C and the rest go nowhere until you click.
        WM_SETFOCUS => {
            if let Some(c) = ctl() {
                let _ = c.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
            }
            return LRESULT(0);
        }
        // A drive we're watching is about to be removed ("Safely remove"): let go of it first.
        WM_DEVICECHANGE if wp.0 == DBT_DEVICEQUERYREMOVE as usize && lp.0 != 0 => {
            let d = lp.0 as *const DEV_BROADCAST_HANDLE;
            if (*d).dbch_devicetype == DBT_DEVTYP_HANDLE.0 {
                super::fsx::let_go((*d).dbch_hdevnotify.0 as isize);
            }
            return LRESULT(1);
        }
        // A drive arrived or left: the page re-reads the sidebar.
        WM_DEVICECHANGE if wp.0 == 0x8000 || wp.0 == 0x8004 => event::run_on_ui(|| post(r#"{"cmd":"drives"}"#)),
        _ => {}
    }
    DefWindowProcW(h, msg, wp, lp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::webview::pump;

    /// Loads the page in a window that is never shown, then checks the release after hiding.
    /// `cargo test --bin LumiBar -- --ignored files::host`
    #[test]
    #[ignore = "starts the WebView2 runtime"]
    fn window_loads_offscreen() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        super::super::api::start();
        pump(&|| super::super::api::url().is_some(), 5);
        ensure().expect("window and WebView2 started");
        pump(&|| LOADED.with(|l| l.get()), 20);
        assert!(LOADED.with(|l| l.get()), "the page loaded and said ready");
        let h = hwnd();
        unsafe {
            assert!(!IsWindowVisible(h).as_bool(), "never shown without an open");
            let mut cls = [0u16; 64];
            let n = GetClassNameW(h, &mut cls);
            assert_eq!(String::from_utf16_lossy(&cls[..n as usize]), "LumiFilesWindow");
            let style = GetWindowLongW(h, GWL_STYLE) as u32;
            assert!(style & WS_THICKFRAME.0 != 0, "resizable");
        }
        // Loaded while nobody wants the window (an open that gave up): it must still go to sleep.
        unsafe {
            let mut v = BOOL::default();
            let _ = ctl().unwrap().IsVisible(&mut v);
            assert!(!v.as_bool(), "a page nobody asked to see is hidden and suspended");
        }
        assert!(RELEASE_ARMED.with(|r| r.get()), "and will be released");
        // Dropped files or a script can't navigate the app away.
        unsafe {
            let wv = ctl().unwrap().CoreWebView2().unwrap();
            let _ = wv.Navigate(&HSTRING::from("file:///C:/"));
        }
        pump(&|| false, 2);
        let mut uri = PWSTR::null();
        unsafe {
            let _ = ctl().unwrap().CoreWebView2().unwrap().Source(&mut uri);
        }
        let src = unsafe { uri.to_string().unwrap_or_default() };
        assert!(src.starts_with("http://127.0.0.1:"), "still the app: {src}");
        // Opening a folder while the page is loaded but hidden shows the window (after the page
        // has drawn the folder, or at the latest when TIMER_PAINT runs out).
        open(Some(r"C:\Windows".into()));
        pump(&|| unsafe { IsWindowVisible(hwnd()).as_bool() }, 3);
        assert!(unsafe { IsWindowVisible(hwnd()).as_bool() }, "an open shows the window");
        unsafe {
            let _ = SetWindowPos(hwnd(), None, -30000, -30000, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
        hide();
        assert!(ctl().is_some(), "kept warm right after closing");
        release();
        assert!(ctl().is_none(), "released after the hidden timeout");
        assert!(!LOADED.with(|l| l.get()));
        // And it comes back after a release, even once WebView2's browser has exited (nothing
        // else in this run uses it): a stale environment must not leave the window unopenable.
        pump(&|| false, 6);
        ensure().expect("started again");
        pump(&|| LOADED.with(|l| l.get()), 20);
        assert!(LOADED.with(|l| l.get()), "reopens after a release");
        // A WebView that fails to start (0x8007139F on a stale environment) is retried with a
        // fresh one before giving up to Explorer.
        release();
        FAIL_NEXT.with(|f| f.set(true));
        ensure().expect("starting");
        pump(&|| LOADED.with(|l| l.get()), 20);
        assert!(LOADED.with(|l| l.get()), "a failed start is retried with a fresh environment");
        shutdown();
    }

    /// Back from another app or a Windows dialog, the window is given the keyboard: the page must
    /// get it, or F2, Del and Ctrl+C do nothing until you click.
    #[test]
    #[ignore = "starts the WebView2 runtime"]
    fn the_page_gets_the_keyboard() {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        super::super::api::start();
        pump(&|| super::super::api::url().is_some(), 5);
        ensure().expect("window and WebView2 started");
        pump(&|| LOADED.with(|l| l.get()), 20);
        let h = hwnd();
        unsafe {
            let _ = SetWindowPos(h, None, -30000, -30000, 900, 600, SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
        fit();
        webview::set_hidden(&ctl().unwrap(), false);
        pump(&|| false, 1);
        unsafe {
            let _ = SetFocus(h);
        }
        pump(&|| unsafe { GetFocus() != h }, 3);
        let f = unsafe { GetFocus() };
        assert!(f != h && unsafe { IsChild(h, f).as_bool() }, "the page has the keyboard, not the empty window behind it");
        shutdown();
    }

    /// Timing and memory against the spec's targets, with the real WebView2 in a window that is
    /// never shown. `cargo test --bin LumiBar -- --ignored --nocapture files::host::tests::measure`
    #[test]
    #[ignore = "measures memory and timing with the real WebView2 (about a minute)"]
    fn measure() {
        use std::time::{Duration, Instant};
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        let base = std::env::temp_dir().join("lumifiles-measure");
        let (big, imgs) = (base.join("big"), base.join("imgs"));
        if !big.join("file_09999.txt").exists() {
            std::fs::create_dir_all(&big).unwrap();
            for i in 0..10_000 {
                std::fs::write(big.join(format!("file_{i:05}.txt")), b"lumi").unwrap();
            }
        }
        if !imgs.join("img_1999.bmp").exists() {
            std::fs::create_dir_all(&imgs).unwrap();
            let b = super::super::shell::tests::bmp();
            for i in 0..2_000 {
                std::fs::write(imgs.join(format!("img_{i:04}.bmp")), &b).unwrap();
            }
        }
        let mem = super::super::api::memory;
        let js = |code: &str| -> String {
            let out = std::rc::Rc::new(RefCell::new(None::<String>));
            let o = out.clone();
            let h = webview2_com::ExecuteScriptCompletedHandler::create(Box::new(move |_, r| {
                *o.borrow_mut() = Some(r);
                Ok(())
            }));
            unsafe {
                let _ = ctl().unwrap().CoreWebView2().unwrap().ExecuteScript(&HSTRING::from(code), &h);
            }
            pump(&|| out.borrow().is_some(), 10);
            let r = out.borrow().clone().unwrap_or_default();
            r
        };
        super::super::api::start();
        pump(&|| super::super::api::url().is_some(), 5);
        let (lb0, wv0) = mem();
        let t0 = Instant::now();
        ensure().expect("WebView2 started");
        pump(&|| LOADED.with(|l| l.get()), 30);
        let cold = t0.elapsed();
        pump(&|| false, 2);
        let (lbh, wvh) = mem();
        println!("MEASURE memory MB with Home open, LumiBar / WebView2: {lbh} / {wvh}");
        if let Some(c) = ctl() {
            unsafe {
                let _ = SetWindowPos(hwnd(), None, -30000, -30000, 1440, 900, SWP_NOACTIVATE | SWP_NOZORDER);
            }
            fit();
            webview::set_hidden(&c, false); // renders while the window itself stays hidden
        }
        let open = |p: &std::path::Path, wait: u64| {
            post(&serde_json::json!({"cmd": "open", "path": p.to_string_lossy()}).to_string());
            pump(&|| false, wait);
        };
        open(&big, 3);
        let big_ms = js("window.__lumi.lastOpenMs()");
        let scroll = "(() => { const s = document.querySelector('#stack .sheet'); s.scrollTop = s.scrollHeight / 2; return s.querySelectorAll('[data-id]').length })()";
        let big_dom = js(scroll);
        open(&imgs, 10);
        let imgs_ms = js("window.__lumi.lastOpenMs()");
        println!("MEASURE page JS heap MB: {}", js("(performance.memory.usedJSHeapSize / 1048576).toFixed(1)"));
        let (lb1, wv1) = mem();
        open(&big, 2);
        let warm_ms = js("window.__lumi.lastOpenMs()");
        hide();
        pump(&|| false, 4);
        let (lb2, wv2) = mem();
        release();
        let t1 = Instant::now();
        while t1.elapsed() < Duration::from_secs(6) {
            pump(&|| false, 1);
        }
        let (lb3, wv3) = mem();
        let t2 = Instant::now();
        ensure().expect("WebView2 started again");
        pump(&|| LOADED.with(|l| l.get()), 30);
        println!("MEASURE open after a release (browser gone, profile warm): {} ms", t2.elapsed().as_millis());
        println!("MEASURE cold open (WebView2 start to page ready): {} ms", cold.as_millis());
        println!("MEASURE 10,000-file folder, first items: {big_ms} ms; items in the page after scrolling: {big_dom}");
        println!("MEASURE 2,000-image folder, first items: {imgs_ms} ms");
        println!("MEASURE warm re-open of the 10,000-file folder: {warm_ms} ms");
        println!("MEASURE memory MB, LumiBar / WebView2: before {lb0} / {wv0}; 2,000 images open {lb1} / {wv1}; closed (suspended) {lb2} / {wv2}; released {lb3} / {wv3}");
    }

    #[test]
    fn a_drag_out_minimizes_once_per_exit() {
        let mut a = Aside::NEW;
        let run = |a: &mut Aside, v: &[bool]| v.iter().map(|&i| a.step(i)).collect::<Vec<_>>();
        assert_eq!(run(&mut a, &[true, false, false, true]), [false; 4], "brushing the edge is nothing");
        assert_eq!(run(&mut a, &[false, false, false, false, false]), [false, false, true, false, false], "out for a moment: once");
        assert_eq!(run(&mut a, &[true, false, false, false]), [false, false, false, true], "back in, then out again");
        let (w, s) = (RECT { left: 100, top: 100, right: 500, bottom: 400 }, RECT { left: 0, top: 0, right: 1000, bottom: 800 });
        assert!(drag_inside((100, 399), w, None) && !drag_inside((500, 200), w, None) && !drag_inside((200, 99), w, None));
        assert!(drag_inside((600, 600), w, Some(s)) && !drag_inside((999, 300), w, Some(s)) && !drag_inside((300, 799), w, Some(s)), "maximized: the screen's edge");
    }

    #[test]
    fn default_rect_fits_and_centres() {
        use crate::motion::Rect;
        let work = Rect::new(0.0, 0.0, 1920.0, 1040.0);
        assert_eq!(default_rect(work, 1.0), (360, 130, 1200, 780));
        // Small screen at 150 %: shrunk to fit with a margin.
        let (x, y, w, h) = default_rect(Rect::new(0.0, 0.0, 1366.0, 728.0), 1.5);
        assert!(x >= 0 && y >= 0 && x + w <= 1366 && y + h <= 728);
    }
}
