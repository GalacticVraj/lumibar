//! Presenter remote: control a PowerPoint slideshow from the phone's browser, like a clicker —
//! big Next/Back, notes, slide thumbnails, overview, black screen and a laser pointer that
//! glows on the slideshow's screen. The page and its API live on Phone Drop's LAN server under
//! `/<token>/p/` (same token check, LAN address only).
//!
//! PowerPoint is driven by COM late binding (IDispatch on the running PowerPoint.Application)
//! on one STA worker thread; every call has a deadline so a busy PowerPoint never stalls an HTTP
//! thread for long, and the UI thread never touches COM. Without PowerPoint (a PDF or Google
//! Slides in fullscreen) the remote drops to "basic mode": arrow / B keys posted to the
//! foreground window.

use std::cell::{Cell, RefCell};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use windows::core::{w, Interface, BSTR, GUID, PCWSTR, VARIANT};
use windows::Foundation::TimeSpan;
use windows::Win32::Foundation::{COLORREF, E_FAIL, HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CLSIDFromProgID, CoInitializeEx, IDispatch, COINIT_APARTMENTTHREADED, DISPATCH_FLAGS, DISPATCH_METHOD, DISPATCH_PROPERTYGET, DISPATCH_PROPERTYPUT, DISPPARAMS};
use windows::Win32::System::Ole::{GetActiveObject, DISPID_PROPERTYPUT};
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::Input::KeyboardAndMouse::{MapVirtualKeyW, MAPVK_VK_TO_VSC};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, FindWindowW, GetForegroundWindow, GetGUIThreadInfo, GetWindowLongPtrW, GetWindowThreadProcessId, IsWindowVisible, PeekMessageW, PostMessageW, SetLayeredWindowAttributes, SetWindowLongPtrW, TranslateMessage, GUITHREADINFO, GWL_EXSTYLE, LWA_ALPHA, MSG, PM_REMOVE, WM_KEYDOWN, WM_KEYUP,
    WS_EX_LAYERED, WS_EX_TRANSPARENT,
};
use windows::UI::Composition::{ContainerVisual, Desktop::DesktopWindowTarget, SpriteVisual, Visual};

use super::phonedrop::{query_param, respond, Line};
use super::Plugin;
use crate::event::{self, Btn, Event, MouseEv, MouseKind, ShellEv};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion::{self, Rect, Spring, SpringSpec};
use crate::theme::palette;
use crate::toast::Toast;
use crate::ui::{self, Button, Label, View};
use crate::win;

const TIMER_TOAST: usize = 0xB7E1;
const TIMER_LASER_FADE: usize = 0xB7E2;
const TIMER_LASER_HIDE: usize = 0xB7E3;
/// Pen ink fades away this long after the finger lifts, then is gone.
const TIMER_INK_FADE: usize = 0xB7E5;
const TIMER_INK_GONE: usize = 0xB7E6;
const INK_LINGER_MS: u32 = 2500;
/// PowerPoint's slideshow window class.
const SHOW_CLASS: &str = "screenClass";
/// The phone polls every second; quiet this long = gone.
const PHONE_GONE: Duration = Duration::from_secs(10);
const CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src 'self'";

// ───────────────────────────── requests (pure) ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
enum Act {
    Next,
    Prev,
    Goto(i32),
    Black,
    End,
    First,
    Last,
}

impl Act {
    fn parse(q: &str) -> Option<Act> {
        Some(match query_param(q, "a")?.as_str() {
            "next" => Act::Next,
            "prev" => Act::Prev,
            "black" => Act::Black,
            "end" => Act::End,
            "first" => Act::First,
            "last" => Act::Last,
            "goto" => Act::Goto(query_param(q, "n")?.parse().ok().filter(|n| *n >= 1)?),
            _ => return None,
        })
    }
    /// The key that does the same in any slideshow / fullscreen viewer (basic mode).
    fn key(self) -> Option<u16> {
        match self {
            Act::Next => Some(0x27), // VK_RIGHT
            Act::Prev => Some(0x25), // VK_LEFT
            Act::Black => Some(0x42), // 'B'
            Act::First => Some(0x24), // VK_HOME
            Act::Last => Some(0x23),  // VK_END
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq)]
enum Req {
    Page,
    State,
    Titles,
    /// (1-based slide, deck key the phone saw — lets a cached PNG skip COM entirely).
    Thumb(i32, Option<String>),
    Cmd(Act),
    /// Pad input; None = finger lifted.
    Point(Option<Pointer>),
    /// Pen: true = undo the last stroke, false = clear all ink.
    Ink(bool),
    NotFound,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Laser,
    Spot,
    Pen,
}

/// A batch of pad samples from the phone (normalized 0..1, in order).
#[derive(Debug, PartialEq)]
struct Pointer {
    mode: Mode,
    color: u8,
    /// First batch of a new touch (a new pen stroke).
    start: bool,
    pts: Vec<(f64, f64)>,
}

/// Laser colours (red, green, blue) are the first three; the pen has all five.
const COLORS: [(u8, u8, u8); 5] = [(255, 59, 48), (48, 209, 88), (61, 139, 255), (255, 214, 10), (255, 255, 255)];
const MAX_BATCH: usize = 256;

/// "x,y;x,y;…" → clamped points. Any malformed or non-finite pair rejects the batch.
fn parse_points(raw: &str) -> Option<Vec<(f64, f64)>> {
    let pts = raw
        .split(';')
        .take(MAX_BATCH + 1)
        .map(|p| {
            let (x, y) = p.split_once(',')?;
            let (x, y) = (x.trim().parse::<f64>().ok()?, y.trim().parse::<f64>().ok()?);
            (x.is_finite() && y.is_finite()).then(|| (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
        })
        .collect::<Option<Vec<_>>>()?;
    (!pts.is_empty() && pts.len() <= MAX_BATCH).then_some(pts)
}

fn parse_pointer(q: &str) -> Option<Pointer> {
    let mode = match query_param(q, "m")?.as_str() {
        "l" => Mode::Laser,
        "s" => Mode::Spot,
        "p" => Mode::Pen,
        _ => return None,
    };
    let color = query_param(q, "c").and_then(|c| c.parse::<u8>().ok()).unwrap_or(0).min(COLORS.len() as u8 - 1);
    Some(Pointer { mode, color, start: query_param(q, "s").is_some(), pts: parse_points(&query_param(q, "p")?)? })
}

/// Deck keys are our own hex hashes; anything else never reaches a file path.
fn valid_key(k: &str) -> bool {
    (1..=32).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse(method: &str, sub: &str, q: &str) -> Req {
    let (get, post) = (method == "GET", method == "POST");
    match sub {
        "" if get => Req::Page,
        "state" if get => Req::State,
        "titles" if get => Req::Titles,
        "cmd" if post => Act::parse(q).map_or(Req::NotFound, Req::Cmd),
        "laser" if post && query_param(q, "up").is_some() => Req::Point(None),
        "laser" if post => parse_pointer(q).map_or(Req::NotFound, |p| Req::Point(Some(p))),
        "ink" if post => match query_param(q, "a").as_deref() {
            Some("undo") => Req::Ink(true),
            Some("clear") => Req::Ink(false),
            _ => Req::NotFound,
        },
        t if get => match t.strip_prefix("thumb/").and_then(|n| n.parse::<i32>().ok()).filter(|n| *n >= 1) {
            Some(n) => Req::Thumb(n, query_param(q, "k").filter(|k| valid_key(k))),
            None => Req::NotFound,
        },
        _ => Req::NotFound,
    }
}

/// PowerPoint notes text → plain text: paragraph (\r) and line (\v) breaks become \n, other
/// control characters go, and runs of blank lines collapse to one.
fn clean_notes(raw: &str) -> String {
    let text: String = raw.replace("\r\n", "\n").chars().map(|c| if c == '\r' || c == '\u{b}' { '\n' } else { c }).filter(|c| *c == '\n' || *c == '\t' || !c.is_control()).collect();
    let mut out = String::new();
    let mut blank = 0;
    for line in text.lines().map(str::trim_end) {
        blank = if line.is_empty() { blank + 1 } else { 0 };
        if blank < 2 {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

/// Pad position (0..1, clamped) → px inside a `w`×`h` monitor. With a slide `aspect`
/// (width / height), the pad maps onto the letterboxed slide, not the black bars.
fn laser_point(nx: f64, ny: f64, w: f64, h: f64, aspect: f64) -> (f64, f64) {
    let c = |v: f64| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.5 };
    let (mut sx, mut sy, mut sw, mut sh) = (0.0, 0.0, w, h);
    if aspect.is_finite() && aspect > 0.1 && h > 0.0 {
        if w / h > aspect {
            sw = h * aspect;
            sx = (w - sw) / 2.0;
        } else {
            sh = w / aspect;
            sy = (h - sh) / 2.0;
        }
    }
    (sx + c(nx) * sw, sy + c(ny) * sh)
}

/// WM_KEYDOWN / WM_KEYUP lParam: repeat 1, scan code, extended flag, transition bits.
fn key_lparam(scan: u32, extended: bool, up: bool) -> isize {
    let mut l = 1 | ((scan as isize & 0xFF) << 16);
    if extended {
        l |= 1 << 24;
    }
    if up {
        l |= 0xC000_0000;
    }
    l
}

/// Names a deck's pictures; a saved edit gives a new one.
// ponytail: edits not saved yet keep the old pictures.
fn deck_key(full_name: &str, count: i32) -> String {
    use std::hash::{Hash, Hasher};
    use std::time::SystemTime;
    // A deck opened from the cloud has no file here: its pictures last while LumiBar runs.
    static RUN: std::sync::LazyLock<SystemTime> = std::sync::LazyLock::new(SystemTime::now);
    let saved = std::fs::metadata(full_name).and_then(|m| m.modified()).unwrap_or_else(|_| *RUN);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (full_name, count, saved).hash(&mut h);
    format!("{:016x}", h.finish())
}

fn thumb_path(key: &str, n: i32) -> PathBuf {
    std::env::temp_dir().join("LumiBarPresenter").join(key).join(format!("{n}.png"))
}

// ───────────────────────────── HTTP (server threads) ─────────────────────────────

static LAST_POLL: Mutex<Option<Instant>> = Mutex::new(None);
/// Slide aspect of the running deck (f64 bits), for the laser mapping. 0 = unknown.
static ASPECT: AtomicU64 = AtomicU64::new(0);

/// Called by Phone Drop's server for `/<token>/p/<sub>` (token already checked).
pub(super) fn handle(s: &mut TcpStream, method: &str, sub: &str, query: &str) {
    const JSON: &str = "application/json";
    match parse(method, sub, query) {
        Req::Page => respond(s, "200 OK", "text/html; charset=utf-8", &[("Content-Security-Policy", CSP)], PAGE.as_bytes()),
        Req::State => {
            seen();
            respond(s, "200 OK", JSON, &[], state().to_string().as_bytes());
        }
        Req::Titles => {
            let t = on_com(5000, titles).flatten().unwrap_or_default();
            respond(s, "200 OK", JSON, &[], json!(t).to_string().as_bytes());
        }
        Req::Cmd(a) => {
            let ok = on_com(1500, move || com_act(a).is_ok()) == Some(true);
            if !ok {
                if let Some(vk) = a.key() {
                    if fullscreen_fg() {
                        post_key(vk);
                        if vk != 0x42 {
                            event::run_on_ui(clear_ink); // basic mode: no slide number to watch
                        }
                    }
                }
            }
            respond(s, "200 OK", JSON, &[], state().to_string().as_bytes());
        }
        Req::Point(p) => {
            push_input(match p {
                Some(p) => Input::Point(p),
                None => Input::Up,
            });
            respond(s, "204 No Content", "text/plain", &[], b"");
        }
        Req::Ink(undo) => {
            push_input(if undo { Input::Undo } else { Input::Clear });
            respond(s, "204 No Content", "text/plain", &[], b"");
        }
        Req::Thumb(n, k) => match thumb(n, k) {
            Some(png) => respond(s, "200 OK", "image/png", &[], &png),
            None => respond(s, "404 Not Found", "text/plain", &[], b"Not found"),
        },
        Req::NotFound => respond(s, "404 Not Found", "text/plain; charset=utf-8", &[], b"Not found"),
    }
}

/// A phone poll: the first one after a quiet spell is a (re)connect.
fn seen() {
    let fresh = {
        let mut g = LAST_POLL.lock().unwrap();
        let fresh = g.map_or(true, |t| t.elapsed() > PHONE_GONE);
        *g = Some(Instant::now());
        fresh
    };
    if fresh {
        event::run_on_ui(connected);
    }
}

fn phone_active() -> bool {
    LAST_POLL.lock().unwrap().is_some_and(|t| t.elapsed() < PHONE_GONE)
}

fn fullscreen_fg() -> bool {
    crate::shell::is_fullscreen(unsafe { GetForegroundWindow() })
}

/// Slide last reported to the phone; ink is cleared when it changes.
static LAST_POS: AtomicI64 = AtomicI64::new(0);

fn state() -> Value {
    match on_com(1500, || snapshot().ok()).flatten() {
        Some(v) => {
            let pos = v["pos"].as_i64().unwrap_or(0);
            let was = LAST_POS.swap(pos, Ordering::Relaxed);
            if was != 0 && was != pos {
                event::run_on_ui(clear_ink);
            }
            v
        }
        None => {
            ASPECT.store(0, Ordering::Relaxed); // basic mode: the laser spans the whole screen
            json!({ "mode": if fullscreen_fg() { "basic" } else { "none" } })
        }
    }
}

fn thumb(n: i32, k: Option<String>) -> Option<Vec<u8>> {
    if let Some(png) = k.and_then(|k| std::fs::read(thumb_path(&k, n)).ok()) {
        return Some(png);
    }
    std::fs::read(on_com(8000, move || export(n)).flatten()?).ok()
}

/// Post a key press to the foreground window's focused control (a PDF viewer, a browser tab
/// in fullscreen, a slideshow PowerPoint wouldn't talk COM about).
fn post_key(vk: u16) {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return;
        }
        let mut gi = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        let tid = GetWindowThreadProcessId(fg, None);
        let target = if GetGUIThreadInfo(tid, &mut gi).is_ok() && !gi.hwndFocus.is_invalid() { gi.hwndFocus } else { fg };
        let scan = MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC);
        let ext = matches!(vk, 0x21..=0x28); // page/arrow keys are extended
        let _ = PostMessageW(target, WM_KEYDOWN, WPARAM(vk as usize), LPARAM(key_lparam(scan, ext, false)));
        let _ = PostMessageW(target, WM_KEYUP, WPARAM(vk as usize), LPARAM(key_lparam(scan, ext, true)));
    }
}

// ───────────────────────────── COM worker ─────────────────────────────

type Job = Box<dyn FnOnce() + Send>;
static COM: Mutex<Option<mpsc::Sender<(Instant, Job)>>> = Mutex::new(None);

/// Run `f` on the COM thread and wait at most `ms`. A job that only gets its turn after its
/// deadline is dropped (so a late "next" never fires after the key fallback already did).
fn on_com<T: Send + 'static>(ms: u64, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let deadline = Instant::now() + Duration::from_millis(ms);
    let (tx, rx) = mpsc::channel();
    let mut job: (Instant, Job) = (
        deadline,
        Box::new(move || {
            let _ = tx.send(f());
        }),
    );
    {
        let mut g = COM.lock().unwrap();
        // The worker exits when idle; a failed send hands the job back, so start a new one.
        for _ in 0..2 {
            if g.is_none() {
                *g = Some(spawn_worker()?);
            }
            match g.as_ref()?.send(job) {
                Ok(()) => break,
                Err(e) => {
                    job = e.0;
                    *g = None;
                }
            }
        }
    }
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok()
}

fn spawn_worker() -> Option<mpsc::Sender<(Instant, Job)>> {
    let (tx, rx) = mpsc::channel::<(Instant, Job)>();
    std::thread::Builder::new()
        .name("presenter-com".into())
        .spawn(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let mut idle = 0;
            loop {
                match rx.recv_timeout(Duration::from_millis(500)) {
                    Ok((deadline, job)) => {
                        idle = 0;
                        if Instant::now() < deadline {
                            job();
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        // An STA must pump now and then; after ~30 s with no phone, retire.
                        let mut m = MSG::default();
                        while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                            let _ = TranslateMessage(&m);
                            DispatchMessageW(&m);
                        }
                        idle += 1;
                        if idle > 60 {
                            break; // dropping `rx` makes the next send fail → respawn
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .ok()?;
    Some(tx)
}

const LCID: u32 = 0x0400; // LOCALE_USER_DEFAULT

/// IDispatch::Invoke by name. `args` in natural order.
fn invoke(d: &IDispatch, name: &str, flags: DISPATCH_FLAGS, args: &[VARIANT]) -> windows::core::Result<VARIANT> {
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let mut id = 0i32;
    let mut rev: Vec<VARIANT> = args.iter().rev().cloned().collect();
    let mut put = DISPID_PROPERTYPUT;
    let is_put = flags == DISPATCH_PROPERTYPUT;
    let dp = DISPPARAMS {
        rgvarg: rev.as_mut_ptr(),
        rgdispidNamedArgs: if is_put { &mut put } else { std::ptr::null_mut() },
        cArgs: rev.len() as u32,
        cNamedArgs: is_put as u32,
    };
    let mut out = VARIANT::new();
    unsafe {
        d.GetIDsOfNames(&GUID::zeroed(), &PCWSTR(wide.as_ptr()), 1, LCID, &mut id)?;
        d.Invoke(id, &GUID::zeroed(), LCID, flags, &dp, Some(&mut out), None, None)?;
    }
    Ok(out)
}

/// Property get or method call.
fn call(d: &IDispatch, name: &str, args: &[VARIANT]) -> windows::core::Result<VARIANT> {
    invoke(d, name, DISPATCH_FLAGS(DISPATCH_METHOD.0 | DISPATCH_PROPERTYGET.0), args)
}

fn obj(v: &VARIANT) -> windows::core::Result<IDispatch> {
    let raw = v.as_raw();
    unsafe {
        let vt = raw.Anonymous.Anonymous.vt;
        let p = raw.Anonymous.Anonymous.Anonymous.pdispVal;
        if (vt == 9 || vt == 13) && !p.is_null() {
            // VT_DISPATCH / VT_UNKNOWN share the pointer slot.
            let unk = windows::core::IUnknown::from_raw_borrowed(&p).ok_or(windows::core::Error::from(E_FAIL))?;
            return unk.cast();
        }
    }
    Err(E_FAIL.into())
}

fn o(d: &IDispatch, name: &str) -> windows::core::Result<IDispatch> {
    obj(&call(d, name, &[])?)
}
fn item(d: &IDispatch, i: i32) -> windows::core::Result<IDispatch> {
    obj(&call(d, "Item", &[i.into()])?)
}
fn int(d: &IDispatch, name: &str) -> windows::core::Result<i32> {
    i32::try_from(&call(d, name, &[])?)
}
fn text(d: &IDispatch, name: &str) -> String {
    call(d, name, &[]).ok().and_then(|v| BSTR::try_from(&v).ok()).map(|b| b.to_string()).unwrap_or_default()
}

/// (slideshow view, its presentation) of the first running slideshow.
fn show() -> windows::core::Result<(IDispatch, IDispatch)> {
    let app: IDispatch = unsafe {
        let clsid = CLSIDFromProgID(w!("PowerPoint.Application"))?;
        let mut unk = None;
        GetActiveObject(&clsid, None, &mut unk)?;
        unk.ok_or(windows::core::Error::from(E_FAIL))?.cast()?
    };
    let wins = o(&app, "SlideShowWindows")?;
    if int(&wins, "Count")? < 1 {
        return Err(E_FAIL.into());
    }
    let w = item(&wins, 1)?;
    Ok((o(&w, "View")?, o(&w, "Presentation")?))
}

fn slide_text(slide: &IDispatch, path: &[&str]) -> String {
    let mut d = slide.clone();
    for p in path {
        let next = match p.parse::<i32>() {
            Ok(i) => item(&d, i),
            Err(_) => o(&d, p),
        };
        match next {
            Ok(n) => d = n,
            Err(_) => return String::new(),
        }
    }
    text(&d, "Text")
}

fn notes(slide: &IDispatch) -> String {
    clean_notes(&slide_text(slide, &["NotesPage", "Shapes", "Placeholders", "2", "TextFrame", "TextRange"]))
}
fn title(slide: &IDispatch) -> String {
    let t = slide_text(slide, &["Shapes", "Title", "TextFrame", "TextRange"]);
    t.split(['\r', '\u{b}', '\n']).map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ")
}

fn aspect(pres: &IDispatch) -> f64 {
    let ps = o(pres, "PageSetup").ok();
    let dim = |n| ps.as_ref().and_then(|p| call(p, n, &[]).ok()).and_then(|v| f64::try_from(&v).ok());
    match (dim("SlideWidth"), dim("SlideHeight")) {
        (Some(w), Some(h)) if h > 0.0 => w / h,
        _ => 16.0 / 9.0,
    }
}

/// The running show as the phone sees it.
fn snapshot() -> windows::core::Result<Value> {
    let (view, pres) = show()?;
    let slides = o(&pres, "Slides")?;
    let count = int(&slides, "Count")?;
    let st = int(&view, "State").unwrap_or(1);
    let idx = o(&view, "Slide").and_then(|s| int(&s, "SlideIndex")).ok();
    let cur = idx.and_then(|i| item(&slides, i).ok());
    let next = idx.filter(|i| *i < count).and_then(|i| item(&slides, i + 1).ok());
    let a = aspect(&pres);
    ASPECT.store(a.to_bits(), Ordering::Relaxed);
    Ok(json!({
        "mode": "full",
        "pos": idx.unwrap_or(count),
        "count": count,
        "black": st == 3,
        "ended": st == 5 || idx.is_none(),
        "notes": cur.as_ref().map(notes).unwrap_or_default(),
        "title": cur.as_ref().map(title).unwrap_or_default(),
        "next_title": next.as_ref().map(title).unwrap_or_default(),
        "key": deck_key(&text(&pres, "FullName"), count),
        "aspect": a,
    }))
}

fn com_act(a: Act) -> windows::core::Result<()> {
    let (view, _) = show()?;
    match a {
        Act::Next => call(&view, "Next", &[])?,
        Act::Prev => call(&view, "Previous", &[])?,
        Act::Goto(n) => call(&view, "GotoSlide", &[n.into()])?,
        Act::End => call(&view, "Exit", &[])?,
        Act::First => call(&view, "First", &[])?,
        Act::Last => call(&view, "Last", &[])?,
        Act::Black => {
            // ppSlideShowBlackScreen = 3, ppSlideShowRunning = 1.
            let next = if int(&view, "State")? == 3 { 1 } else { 3 };
            invoke(&view, "State", DISPATCH_PROPERTYPUT, &[next.into()])?
        }
    };
    Ok(())
}

/// Slide `n` as a PNG in %TEMP%\LumiBarPresenter\<deck key>\ (exported once per deck).
fn export(n: i32) -> Option<PathBuf> {
    let (_, pres) = show().ok()?;
    let slides = o(&pres, "Slides").ok()?;
    let count = int(&slides, "Count").ok()?;
    if n > count {
        return None;
    }
    let path = thumb_path(&deck_key(&text(&pres, "FullName"), count), n);
    if path.exists() {
        return Some(path);
    }
    let dir = path.parent()?;
    if !dir.exists() {
        let _ = std::fs::remove_dir_all(dir.parent()?); // earlier decks' pictures
    }
    std::fs::create_dir_all(dir).ok()?;
    let h = (480.0 / aspect(&pres)).round().clamp(120.0, 480.0) as i32;
    let p = path.to_string_lossy().into_owned();
    call(&item(&slides, n).ok()?, "Export", &[p.as_str().into(), "PNG".into(), 480.into(), h.into()]).ok()?;
    path.exists().then_some(path)
}

fn titles() -> Option<Vec<String>> {
    let (_, pres) = show().ok()?;
    let slides = o(&pres, "Slides").ok()?;
    let count = int(&slides, "Count").ok()?;
    Some((1..=count).map(|i| item(&slides, i).map(|s| title(&s)).unwrap_or_default()).collect())
}

// ───────────────────────────── pointer board (server → UI) ─────────────────────────────

enum Input {
    Point(Pointer),
    Up,
    Undo,
    Clear,
}

/// Pad input waiting for the UI thread; one wake-up per batch, however many requests arrive.
static INPUT: Mutex<Vec<Input>> = Mutex::new(Vec::new());
static INPUT_QUEUED: AtomicBool = AtomicBool::new(false);

fn push_input(i: Input) {
    {
        let mut q = INPUT.lock().unwrap();
        if q.len() < 512 {
            q.push(i);
        }
    }
    if !INPUT_QUEUED.swap(true, Ordering::SeqCst) {
        event::run_on_ui(apply_input);
    }
}

fn apply_input() {
    INPUT_QUEUED.store(false, Ordering::SeqCst);
    let q = std::mem::take(&mut *INPUT.lock().unwrap());
    BOARD.with(|b| {
        let mut b = b.borrow_mut();
        if b.is_none() {
            if !q.iter().any(|i| matches!(i, Input::Point(_))) {
                return;
            }
            *b = Board::new().ok();
        }
        if let Some(b) = b.as_mut() {
            for i in q {
                b.input(i);
            }
            b.settle();
        }
    });
}

/// The slide changed: ink belongs to the slide it was drawn on.
fn clear_ink() {
    BOARD.with(|b| {
        if let Some(b) = b.borrow_mut().as_mut() {
            if !b.strokes.is_empty() {
                b.input(Input::Clear);
                b.settle();
            }
        }
    });
}

fn color(i: u8, a: f64) -> windows::UI::Color {
    let (r, g, b) = COLORS[(i as usize).min(COLORS.len() - 1)];
    with_alpha(rgba(r, g, b, 255), a)
}

struct Stroke {
    color: u8,
    pts: Vec<(f32, f32)>,
}

/// Topmost, click-through, full-monitor overlay on the slideshow's screen: a glowing laser dot
/// with a short trail, a spotlight that dims everything else, and pen ink. Hidden (and no
/// frames) whenever there's nothing to show.
struct Board {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    ink_v: SpriteVisual,
    ink: Option<Surface>,
    strokes: Vec<Stroke>,
    pen_up: bool,
    dirty: bool,
    /// Laser dot + trail + spotlight; fades as one.
    pointer: ContainerVisual,
    spot: SpriteVisual,
    dot: ContainerVisual,
    glow: SpriteVisual,
    core: SpriteVisual,
    trail: Vec<SpriteVisual>,
    hist: Vec<(f32, f32)>,
    x: Spring,
    y: Spring,
    mon: Rect,
    shown: bool,
    live: bool,
    mode: Mode,
    color: u8,
}

const GLOW: f64 = 64.0;
const TRAIL: usize = 9;
const FOLLOW: SpringSpec = SpringSpec { response: 0.09, damping: 0.9 };

fn slideshow_monitor() -> win::Monitor {
    unsafe {
        match FindWindowW(PCWSTR(w!("screenClass").0), PCWSTR::null()) {
            Ok(h) if !h.is_invalid() && IsWindowVisible(h).as_bool() => win::monitor_of(h),
            _ => win::monitor_of(GetForegroundWindow()),
        }
    }
}

fn fade_to(v: &Visual, from: f32, to: f32, ms: i64) {
    if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
        let _ = a.InsertKeyFrame(0.0, from);
        let _ = a.InsertKeyFrame(1.0, to);
        let _ = a.SetDuration(TimeSpan { Duration: ms * 10_000 });
        let _ = v.StartAnimation(&"Opacity".into(), &a);
    }
}

impl Board {
    fn new() -> windows::core::Result<Board> {
        let hwnd = win::create(win::WinCfg { id: win::new_id(), ..Default::default() }, "LumiBar Presenter Board")?;
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize);
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        }
        let interop: ICompositorDesktopInterop = comp().cast()?;
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root = container();
        target.SetRoot(&root)?;
        let ink_v = sprite();
        add(&root, &ink_v);
        let pointer = container();
        add(&root, &pointer);
        let spot = sprite();
        add(&pointer, &spot);
        let trail: Vec<SpriteVisual> = (0..TRAIL).map(|_| sprite()).collect();
        for t in trail.iter().rev() {
            add(&pointer, t);
        }
        let dot = container();
        add(&pointer, &dot);
        let (glow, core) = (sprite(), sprite());
        let (g, c) = (s(GLOW), s(13.0));
        glow.frame(0.0, 0.0, g, g);
        core.frame((g - c) / 2.0, (g - c) / 2.0, c, c);
        add(&dot, &glow);
        add(&dot, &core);
        let mut b = Board {
            hwnd,
            _target: target,
            ink_v,
            ink: None,
            strokes: Vec::new(),
            pen_up: true,
            dirty: false,
            pointer,
            spot,
            dot,
            glow,
            core,
            trail,
            hist: Vec::new(),
            x: Spring::px(0.0, FOLLOW),
            y: Spring::px(0.0, FOLLOW),
            mon: Rect::default(),
            shown: false,
            live: false,
            mode: Mode::Laser,
            color: 0,
        };
        b.set_color(0);
        Ok(b)
    }

    fn set_color(&mut self, i: u8) {
        use super::charge::radial;
        self.color = i;
        let (c, white) = (color(i, 1.0), rgba(255, 255, 255, 255));
        if let Some(br) = radial(&[(0.0, color(i, 0.75)), (0.2, color(i, 0.45)), (0.5, color(i, 0.12)), (1.0, color(i, 0.0))]) {
            let _ = self.glow.SetBrush(&br);
        }
        if let Some(br) = radial(&[(0.0, white), (0.35, mix(white, c, 0.45)), (0.8, c), (1.0, color(i, 0.0))]) {
            let _ = self.core.SetBrush(&br);
        }
        for (k, t) in self.trail.iter().enumerate() {
            let f = 1.0 - (k as f64 + 1.0) / (TRAIL as f64 + 1.0);
            if let Some(br) = radial(&[(0.0, color(i, 0.8 * f)), (0.45, color(i, 0.35 * f)), (1.0, color(i, 0.0))]) {
                let _ = t.SetBrush(&br);
            }
            let d = s(8.0 + 12.0 * f);
            let _ = t.SetSize(v2(d, d));
        }
    }

    /// Put the window on the slideshow's monitor (first input after being hidden).
    fn ensure_shown(&mut self) {
        if self.shown {
            return;
        }
        let m = slideshow_monitor().rect;
        self.mon = m;
        // Spotlight: one huge sprite whose radial gradient is clear in the middle and dim
        // everywhere else; big enough to cover the screen from any position.
        let d = 2.0 * (m.w + m.h) as f32;
        let r = (m.h as f32 * 0.17) / (d / 2.0);
        let dim = rgba(0, 0, 0, 255);
        if let Some(br) = super::charge::radial(&[(0.0, with_alpha(dim, 0.0)), (r * 0.72, with_alpha(dim, 0.0)), (r, with_alpha(dim, 0.74)), (1.0, with_alpha(dim, 0.74))]) {
            let _ = self.spot.SetBrush(&br);
        }
        let _ = self.spot.SetSize(v2(d, d));
        win::place(self.hwnd, m.x as i32, m.y as i32, m.w as i32, m.h as i32);
        win::show(self.hwnd, true);
        self.shown = true;
    }

    fn input(&mut self, i: Input) {
        match i {
            Input::Point(p) => {
                self.ensure_shown();
                let a = f64::from_bits(ASPECT.load(Ordering::Relaxed));
                let pts: Vec<(f32, f32)> = p.pts.iter().map(|&(x, y)| laser_point(x, y, self.mon.w, self.mon.h, a)).map(|(x, y)| (x as f32, y as f32)).collect();
                if p.mode == Mode::Pen {
                    win::kill_timer(TIMER_INK_FADE);
                    win::kill_timer(TIMER_INK_GONE);
                    let iv: Visual = self.ink_v.cast().unwrap();
                    let _ = iv.StopAnimation(&"Opacity".into());
                    iv.opacity(1.0);
                    if self.live {
                        self.fade();
                    }
                    if p.start || self.pen_up || self.strokes.is_empty() {
                        self.strokes.push(Stroke { color: p.color, pts: Vec::new() });
                    }
                    if let Some(st) = self.strokes.last_mut() {
                        st.pts.extend(pts);
                    }
                    self.pen_up = false;
                    self.dirty = true;
                } else if let Some(&(x, y)) = pts.last() {
                    self.aim(p.mode, p.color, x as f64, y as f64);
                }
                self.mode = p.mode;
            }
            Input::Up => {
                self.pen_up = true;
                if !self.strokes.is_empty() {
                    win::set_timer(TIMER_INK_FADE, INK_LINGER_MS);
                }
                if self.live {
                    win::set_timer(TIMER_LASER_FADE, 1500);
                }
            }
            Input::Undo => {
                self.strokes.pop();
                self.dirty = true;
            }
            Input::Clear => {
                self.strokes.clear();
                self.dirty = true;
            }
        }
    }

    /// Laser / spotlight follows (x, y) px.
    fn aim(&mut self, mode: Mode, col: u8, x: f64, y: f64) {
        if col != self.color && mode == Mode::Laser {
            self.set_color(col);
        }
        win::kill_timer(TIMER_LASER_HIDE);
        let v: Visual = self.pointer.vis();
        let _ = v.StopAnimation(&"Opacity".into());
        if !self.live || mode != self.mode {
            self.x.snap(x);
            self.y.snap(y);
            self.hist.clear();
            self.spot.visible(mode == Mode::Spot);
            self.dot.visible(mode == Mode::Laser);
            for t in &self.trail {
                t.visible(mode == Mode::Laser);
            }
            self.pointer.visible(true);
            self.place();
            fade_to(&v, 0.0, 1.0, if mode == Mode::Spot { 260 } else { 90 });
            self.live = true;
        } else {
            self.pointer.opacity(1.0);
        }
        self.x.set(x);
        self.y.set(y);
        // Safety net if the "lifted" never arrives (phone slept mid-touch).
        win::set_timer(TIMER_LASER_FADE, 4000);
        motion::request_frame();
    }

    fn place(&self) {
        let (x, y) = (self.x.f(), self.y.f());
        let g = s(GLOW);
        self.dot.pos(x - g / 2.0, y - g / 2.0);
        let d = 2.0 * (self.mon.w + self.mon.h) as f32;
        self.spot.pos(x - d / 2.0, y - d / 2.0);
        for (k, t) in self.trail.iter().enumerate() {
            let (hx, hy) = self.hist.get(k + 1).copied().unwrap_or((x, y));
            let sz = t.Size().map(|v| v.X).unwrap_or(0.0);
            t.pos(hx - sz / 2.0, hy - sz / 2.0);
        }
    }

    fn fade(&mut self) {
        win::kill_timer(TIMER_LASER_FADE);
        if self.live {
            fade_to(&self.pointer.vis(), 1.0, 0.0, if self.mode == Mode::Spot { 400 } else { 300 });
            win::set_timer(TIMER_LASER_HIDE, 450);
        }
    }

    /// Ink lingered long enough: fade it out, then drop it.
    fn ink_fade(&mut self) {
        win::kill_timer(TIMER_INK_FADE);
        if !self.strokes.is_empty() {
            fade_to(&self.ink_v.cast().unwrap(), 1.0, 0.0, 600);
            win::set_timer(TIMER_INK_GONE, 650);
        }
    }

    fn ink_gone(&mut self) {
        win::kill_timer(TIMER_INK_GONE);
        self.strokes.clear();
        self.dirty = true;
        self.ink_v.opacity(1.0);
        self.settle();
    }

    fn pointer_gone(&mut self) {
        win::kill_timer(TIMER_LASER_HIDE);
        self.live = false;
        self.pointer.visible(false);
        self.settle();
    }

    /// Redraw ink if it changed; hide the window when there's nothing left on it.
    fn settle(&mut self) {
        if self.dirty {
            self.dirty = false;
            self.draw_ink();
        }
        if self.shown && !self.live && self.strokes.is_empty() {
            win::show(self.hwnd, false);
            self.shown = false;
        }
    }

    fn draw_ink(&mut self) {
        use windows::Win32::Graphics::Direct2D::{Common::D2D_POINT_2F, ID2D1StrokeStyle, D2D1_ELLIPSE};
        self.ink_v.visible(!self.strokes.is_empty());
        if self.strokes.is_empty() {
            self.ink = None; // free the full-screen surface
            return;
        }
        let (w, h) = (self.mon.w as f32, self.mon.h as f32);
        if self.ink.is_none() {
            self.ink = Surface::new(w, h).ok();
            if let Some(sf) = &self.ink {
                let _ = self.ink_v.SetBrush(&sf.brush);
                let _ = self.ink_v.SetSize(v2(sf.w, sf.h));
            }
        }
        let width = (w * 0.0035).max(s(4.0));
        let strokes = &self.strokes;
        if let Some(sf) = self.ink.as_mut() {
            let _ = sf.draw(w, h, |dc| unsafe {
                for st in strokes {
                    let b = brush(dc, color(st.color, 1.0));
                    let pt = |p: &(f32, f32)| D2D_POINT_2F { x: p.0, y: p.1 };
                    for seg in st.pts.windows(2) {
                        dc.DrawLine(pt(&seg[0]), pt(&seg[1]), &b, width, None::<&ID2D1StrokeStyle>);
                    }
                    // Round caps and joins.
                    for p in &st.pts {
                        dc.FillEllipse(&D2D1_ELLIPSE { point: pt(p), radiusX: width / 2.0, radiusY: width / 2.0 }, &b);
                    }
                }
            });
        }
    }

    fn tick(&mut self, dt: f64) -> bool {
        if !self.live {
            return false;
        }
        let m = self.x.step(dt) | self.y.step(dt);
        self.hist.insert(0, (self.x.f(), self.y.f()));
        self.hist.truncate(TRAIL + 1);
        self.place();
        // Keep going until the trail has caught up with the dot.
        m || self.hist.iter().any(|p| *p != self.hist[0])
    }
}
// ───────────────────────────── laptop UI (UI thread) ─────────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum Showing {
    Nothing,
    Offer,
    Qr,
    Connected,
}

thread_local! {
    static BOARD: RefCell<Option<Board>> = const { RefCell::new(None) };
    static TOAST: RefCell<Option<Toast>> = const { RefCell::new(None) };
    static SHOWING: Cell<Showing> = const { Cell::new(Showing::Nothing) };
    static CLOSE: Cell<bool> = const { Cell::new(false) };
}

/// Palette "Presenter remote": the QR in a topmost card (shows over a running slideshow).
pub fn open() {
    let Some(base) = super::phonedrop::ensure_session() else { return };
    toast(Box::new(QrView::new("Presenter remote", "Same Wi\u{2011}Fi \u{00B7} Next/Back, notes, laser pointer", &format!("{base}p/"), || CLOSE.with(|c| c.set(true)))), Showing::Qr, Some(s(24.0)), 180);
}

fn toast(v: Box<dyn View>, what: Showing, radius: Option<f32>, secs: u32) {
    TOAST.with(|t| {
        let mut t = t.borrow_mut();
        if t.is_none() {
            *t = Toast::new().ok();
        }
        if let Some(t) = t.as_mut() {
            t.show_with_radius(v, radius);
        }
    });
    SHOWING.with(|c| c.set(what));
    win::set_timer(TIMER_TOAST, secs * 1000);
    motion::request_frame();
}

fn hide_toast() {
    win::kill_timer(TIMER_TOAST);
    TOAST.with(|t| t.borrow_mut().as_mut().map(|t| t.hide()));
    SHOWING.with(|c| c.set(Showing::Nothing));
}

fn connected() {
    island::show(Activity { key: "presenter-connected".into(), priority: 50, view: ui::view(Line::new(Some("Remote connected"))), expanded: None, duration: Some(3.0), on_click: None });
    if matches!(SHOWING.with(|c| c.get()), Showing::Qr | Showing::Offer) {
        toast(Box::new(Line::new(Some("Remote connected"))), Showing::Connected, None, 3);
    }
}

/// QR card for the toast: title + close, the code, and how to use it.
pub(super) struct QrView {
    root: ContainerVisual,
    _labels: Vec<Label>,
    close: Button,
    _card: SpriteVisual,
    _surf: Option<Surface>,
    w: f32,
    h: f32,
    on_close: fn(),
}

impl QrView {
    pub(super) fn new(title: &str, line: &str, url: &str, on_close: fn()) -> QrView {
        let p = palette();
        let root = container();
        let w = s(300.0);
        let mut labels = Vec::new();
        let title = Label::new(title, Font::semibold(15.0), p.text, w - s(40.0));
        add(&root, &title.visual);
        labels.push(title);
        let mut close = Button::glyph("\u{E711}", 11.0);
        close.set_rect(Rect::new(w as f64 - sd(28.0), -sd(4.0), sd(28.0), sd(28.0)), s(14.0));
        add(&root, &close.root);
        let mut y = s(34.0);
        let (card, surf, size) = super::phonedrop::qr_card(url, s(200.0));
        card.pos(((w - size) / 2.0).round(), y);
        add(&root, &card);
        y += size + s(12.0);
        for (t, font, color) in [
            ("Scan with your phone camera", Font::semibold(13.5), p.text),
            (line, Font::text(12.0), p.subtext),
            (url, Font::text(11.0), with_alpha(p.subtext, 0.75)),
        ] {
            let l = Label::new(t, font, color, w);
            l.pos(((w - l.w) / 2.0).round(), y);
            add(&root, &l.visual);
            y += l.h + s(3.0);
            labels.push(l);
        }
        QrView { root, _labels: labels, close, _card: card, _surf: surf, w, h: y, on_close }
    }
}

impl View for QrView {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        if self.close.mouse(ev) && ev.kind == MouseKind::Up(Btn::Left) {
            (self.on_close)();
        }
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        self.close.tick(dt)
    }
    fn theme_changed(&mut self) {
        self.close.theme_changed();
    }
}

// ───────────────────────────── plugin ─────────────────────────────

struct Presenter {
    /// Slideshow window we last offered the remote for (offer once per show).
    offered: isize,
}

impl Presenter {
    fn maybe_offer(&mut self, h: isize) {
        if h == self.offered || SHOWING.with(|c| c.get()) != Showing::Nothing || crate::shell::class_name(win::hwnd_of(h)) != SHOW_CLASS || phone_active() {
            return;
        }
        self.offered = h;
        toast(Box::new(Line::new(Some("Control from your phone? \u{00B7} Show QR"))), Showing::Offer, None, 10);
    }
}

impl Plugin for Presenter {
    fn name(&self) -> &'static str {
        "presenter"
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Shell(ShellEv::Foreground(h) | ShellEv::Shown(h)) => self.maybe_offer(*h),
            Event::Mouse { win: id, ev } if TOAST.with(|t| t.borrow().as_ref().map(|t| t.id())) == Some(*id) => {
                TOAST.with(|t| t.borrow_mut().as_mut().map(|t| t.mouse(*ev)));
                motion::request_frame();
                let showing = SHOWING.with(|c| c.get());
                if CLOSE.with(|c| c.replace(false)) {
                    hide_toast();
                } else if showing == Showing::Offer && ev.kind == MouseKind::Up(Btn::Left) {
                    open();
                }
            }
            Event::Timer(TIMER_TOAST) => hide_toast(),
            Event::Timer(TIMER_LASER_FADE) => BOARD.with(|b| b.borrow_mut().as_mut().map(|b| b.fade())).unwrap_or(()),
            Event::Timer(TIMER_INK_FADE) => BOARD.with(|b| b.borrow_mut().as_mut().map(|b| b.ink_fade())).unwrap_or(()),
            Event::Timer(TIMER_INK_GONE) => BOARD.with(|b| b.borrow_mut().as_mut().map(|b| b.ink_gone())).unwrap_or(()),
            Event::Timer(TIMER_LASER_HIDE) => BOARD.with(|b| b.borrow_mut().as_mut().map(|b| b.pointer_gone())).unwrap_or(()),
            _ => {}
        }
    }

    fn tick(&mut self, dt: f64) -> bool {
        let t = TOAST.with(|t| t.borrow_mut().as_mut().is_some_and(|t| t.tick(dt)));
        let l = BOARD.with(|b| b.borrow_mut().as_mut().is_some_and(|b| b.tick(dt)));
        t | l
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Presenter { offered: 0 })
}

// ───────────────────────────── phone page ─────────────────────────────

const PAGE: &str = r##"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,viewport-fit=cover,user-scalable=no"><meta name="theme-color" content="#000000"><meta name="apple-mobile-web-app-capable" content="yes"><meta name="apple-mobile-web-app-status-bar-style" content="black-translucent"><title>Presenter · LumiBar</title>
<style>
:root{color-scheme:dark;--bg:#000;--card:#101216;--card2:#1b1e25;--line:rgba(255,255,255,.07);--tx:#f5f7fa;--sub:#8b92a3;--dim:#5c6273;--acc:#5b7cff;--acc2:#8b5cf6;--amber:#ffb020;--red:#ff453a;--green:#30d158;--fs:20px;--ar:1.7778;--st:env(safe-area-inset-top);--sb:env(safe-area-inset-bottom);--sl:env(safe-area-inset-left);--sr:env(safe-area-inset-right);--ease:cubic-bezier(.2,.8,.2,1)}
*{box-sizing:border-box;margin:0;-webkit-tap-highlight-color:transparent;-webkit-user-select:none;user-select:none;-webkit-touch-callout:none}
html,body{height:100%;background:var(--bg);overscroll-behavior:none;overflow:hidden}
body{position:fixed;inset:0;font:16px/1.35 -apple-system,BlinkMacSystemFont,"SF Pro Text",system-ui,"Segoe UI",Roboto,sans-serif;color:var(--tx);touch-action:manipulation;-webkit-font-smoothing:antialiased}
button{font:inherit;color:inherit;border:0;background:none;padding:0;cursor:pointer;touch-action:manipulation}
button:disabled{opacity:.3;pointer-events:none}
svg{width:22px;height:22px;fill:none;stroke:currentColor;stroke-width:2;stroke-linecap:round;stroke-linejoin:round;flex:none}
.press{transition:transform .16s var(--ease),filter .16s,background .2s,color .2s}
.press:active{transform:scale(.96);filter:brightness(1.18)}
[hidden]{display:none!important}
#app{height:100%;display:grid;gap:10px;padding:calc(var(--st) + 10px) calc(var(--sr) + 14px) calc(var(--sb) + 12px) calc(var(--sl) + 14px);grid-template-columns:minmax(0,1fr);grid-template-rows:auto auto minmax(0,1fr) auto 41%;grid-template-areas:"top" "info" "stage" "tools" "nav";transition:filter .3s}
/* top */
#top{grid-area:top;display:flex;align-items:center;gap:10px}
#count{flex:1;display:flex;align-items:baseline;gap:5px;font-variant-numeric:tabular-nums;white-space:nowrap;min-width:0}
#pos{font-size:42px;font-weight:800;letter-spacing:-.04em;line-height:1}
#of{font-size:19px;color:var(--sub);font-weight:650}
#timer{display:flex;flex-direction:column;align-items:center;padding:6px 14px 5px;border-radius:16px;background:var(--card);border:1px solid var(--line);min-width:100px}
#tmain{font-size:25px;font-weight:750;font-variant-numeric:tabular-nums;line-height:1.05;letter-spacing:-.01em}
#tsub{font-size:9.5px;letter-spacing:.12em;text-transform:uppercase;color:var(--sub);font-weight:700}
#timer.warn{background:rgba(255,176,32,.14);border-color:rgba(255,176,32,.45);color:var(--amber)}
#timer.over{background:rgba(255,69,58,.16);border-color:rgba(255,69,58,.55);color:var(--red);animation:pulse 1.6s ease-in-out infinite}
#timer.warn #tsub,#timer.over #tsub{color:inherit;opacity:.8}
@keyframes pulse{50%{box-shadow:0 0 0 6px rgba(255,69,58,.12)}}
#clock{flex:1;text-align:right;color:var(--sub);font-size:17px;font-weight:650;font-variant-numeric:tabular-nums}
/* info */
#info{grid-area:info}
.bar{height:4px;border-radius:2px;background:var(--card2);overflow:hidden}
.bar i{display:block;height:100%;width:0;border-radius:2px;background:linear-gradient(90deg,var(--acc),var(--acc2));transition:width .45s var(--ease)}
#meta{display:flex;align-items:center;gap:8px;margin-top:7px;height:22px;font-size:12.5px;color:var(--sub);white-space:nowrap}
#stat{flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis;font-variant-numeric:tabular-nums}
.chip{flex:none;display:inline-flex;align-items:center;gap:6px;height:22px;padding:0 10px;border-radius:999px;background:var(--card2);color:var(--tx);font-weight:650;font-size:12px}
.chip::before{content:"";width:6px;height:6px;border-radius:50%;background:var(--dim)}
.chip.warn::before{background:var(--amber)}.chip.bad{background:rgba(255,69,58,.18);color:#ff8a80}.chip.bad::before{background:var(--red)}
.chip.idle::before{animation:blink 1.4s infinite}
@keyframes blink{50%{opacity:.25}}
#ret{background:rgba(91,124,255,.18);color:#aebdff}#ret::before{display:none}
/* stage */
#stage{grid-area:stage;min-height:0;display:flex;flex-direction:column}
#view{flex:1;min-height:0;display:flex;flex-direction:column;gap:10px}
#slides{display:flex;gap:10px;flex:none}
.th{position:relative;border-radius:12px;overflow:hidden;background:var(--card);aspect-ratio:var(--ar);box-shadow:inset 0 0 0 1px var(--line)}
.th img{position:absolute;inset:0;width:100%;height:100%;object-fit:contain;opacity:0;transition:opacity .3s ease,transform .4s var(--ease)}
.th img.on{opacity:1}
.th .ph{position:absolute;inset:0;display:flex;align-items:center;justify-content:center;color:var(--dim);font-size:12px;font-weight:600}
#cur{flex:0 0 60%}
#side{flex:1;min-width:0;display:flex;flex-direction:column;gap:6px}
.cap{font-size:10px;font-weight:750;letter-spacing:.12em;text-transform:uppercase;color:var(--dim)}
#nxt{opacity:.8}
#ntitle{font-size:13px;line-height:1.25;color:#c4cad6;display:-webkit-box;-webkit-line-clamp:3;-webkit-box-orient:vertical;overflow:hidden}
#notesw{position:relative;flex:1;min-height:0;border-radius:16px;background:var(--card);border:1px solid var(--line);overflow:hidden}
#notes{position:absolute;inset:0;overflow-y:auto;padding:14px 16px 50px;font-size:var(--fs);line-height:1.45;white-space:pre-wrap;overscroll-behavior:contain;-webkit-overflow-scrolling:touch;letter-spacing:.005em}
#notes.empty{color:var(--dim);font-size:15px}
#notesw::after{content:"";position:absolute;left:0;right:0;bottom:0;height:46px;background:linear-gradient(transparent,var(--card) 70%);pointer-events:none}
#fs{position:absolute;right:8px;bottom:8px;display:flex;gap:6px;z-index:1}
#fs button{width:38px;height:32px;border-radius:10px;background:var(--card2);font-size:13px;font-weight:750;color:#c4cad6;border:1px solid var(--line)}
/* pointer panel */
#ptr{display:none;flex:1;min-height:0;flex-direction:column;gap:10px}
body.ptr #view{display:none}body.ptr #ptr{display:flex}
.seg{display:flex;flex:none;background:var(--card);border:1px solid var(--line);border-radius:13px;padding:3px}
.seg button{flex:1;height:36px;border-radius:10px;font-size:14px;font-weight:650;color:var(--sub);display:flex;align-items:center;justify-content:center;gap:6px}
.seg button svg{width:17px;height:17px}
.seg button.on{background:var(--card2);color:var(--tx);box-shadow:0 1px 8px rgba(0,0,0,.6)}
#padw{flex:1;min-height:0;display:flex;align-items:center;justify-content:center}
#pad{position:relative;width:100%;aspect-ratio:var(--ar);border-radius:14px;background:#07080b;box-shadow:inset 0 0 0 1px rgba(255,255,255,.12);touch-action:none;overflow:hidden}
#pimg{position:absolute;inset:0;width:100%;height:100%;object-fit:contain;opacity:.5;pointer-events:none}
#pimg:not([src]){display:none}
#ink{position:absolute;inset:0;width:100%;height:100%;pointer-events:none}
#padhint{position:absolute;inset:0;display:flex;align-items:center;justify-content:center;color:rgba(255,255,255,.45);font-size:14px;font-weight:600;pointer-events:none;text-shadow:0 1px 6px #000;transition:opacity .2s}
#pad.touch #padhint,#pad.inked #padhint{opacity:0}
#pdot{position:absolute;width:24px;height:24px;margin:-12px 0 0 -12px;border-radius:50%;background:radial-gradient(#fff,var(--pc) 42%,transparent 72%);opacity:0;pointer-events:none;transition:opacity .15s}
#pdot.on{opacity:1}
#pad[data-m=s] #pdot{width:90px;height:90px;margin:-45px 0 0 -45px;background:none;box-shadow:0 0 0 2000px rgba(0,0,0,.55),inset 0 0 0 2px rgba(255,255,255,.5)}
#pad[data-m=p] #pdot{width:10px;height:10px;margin:-5px 0 0 -5px;background:var(--pc)}
#pbar{flex:none;display:flex;align-items:center;gap:10px;height:40px}
#sw{display:flex;gap:10px}
.sw{width:30px;height:30px;border-radius:50%;box-shadow:inset 0 0 0 2px rgba(0,0,0,.35);transition:transform .15s var(--ease)}
.sw.on{box-shadow:0 0 0 2px var(--bg),0 0 0 4px #fff;transform:scale(1.05)}
.tb{height:36px;padding:0 14px;border-radius:11px;background:var(--card2);font-size:13.5px;font-weight:650;display:flex;align-items:center;gap:6px}
.tb svg{width:16px;height:16px}
#undo{margin-left:auto}
/* tools */
#tools{grid-area:tools;display:grid;grid-template-columns:repeat(5,minmax(0,1fr));gap:8px}
.tool{height:58px;border-radius:15px;background:var(--card);border:1px solid var(--line);display:flex;flex-direction:column;align-items:center;justify-content:center;gap:4px;font-size:10.5px;font-weight:700;letter-spacing:.02em;color:#c4cad6}
.tool.on{background:#f2f4f8;color:#000;border-color:transparent}
#bb.on{background:var(--red);color:#fff}
/* nav */
#nav{grid-area:nav;display:flex;gap:10px;min-height:0}
#back{flex:0 0 29%;border-radius:26px;background:var(--card);border:1px solid var(--line);display:flex;flex-direction:column;align-items:center;justify-content:center;gap:8px;font-size:15px;font-weight:700;color:#c4cad6}
#next{flex:1;min-width:0;position:relative;overflow:hidden;border-radius:30px;background:linear-gradient(155deg,#6d8dff 0%,#5a5ff5 52%,#8456f0 100%);color:#fff;display:flex;flex-direction:column;align-items:center;justify-content:center;gap:4px;box-shadow:0 14px 44px -10px rgba(91,92,246,.55),inset 0 1px 0 rgba(255,255,255,.28)}
#next b{font-size:44px;font-weight:800;letter-spacing:-.03em;display:flex;align-items:center;gap:4px}
#next b svg{width:34px;height:34px;stroke-width:3}
#nhint{font-size:13px;font-weight:600;opacity:.82;max-width:86%;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;min-height:18px}
#back svg{width:28px;height:28px;stroke-width:2.5}
.rip{position:absolute;width:20px;height:20px;margin:-10px 0 0 -10px;border-radius:50%;background:rgba(255,255,255,.35);pointer-events:none;animation:rip .55s ease-out forwards}
@keyframes rip{to{transform:scale(28);opacity:0}}
/* sheet */
#scrim{position:fixed;inset:0;z-index:20;background:rgba(0,0,0,.6);opacity:0;pointer-events:none;transition:opacity .25s}
.sheet{position:fixed;left:0;right:0;bottom:0;z-index:21;max-height:88%;overflow-y:auto;overscroll-behavior:contain;background:#14161c;border-radius:24px 24px 0 0;border-top:1px solid var(--line);padding:10px calc(var(--sr) + 16px) calc(var(--sb) + 18px) calc(var(--sl) + 16px);transform:translateY(105%);transition:transform .34s var(--ease)}
body.sheet-on #scrim{opacity:1;pointer-events:auto}body.sheet-on .sheet{transform:none}
.grab{width:40px;height:5px;border-radius:3px;background:#3a3f4b;margin:0 auto 6px}
.sheet h3{font-size:11px;letter-spacing:.12em;text-transform:uppercase;color:var(--dim);margin:16px 2px 8px;font-weight:750}
.chips{display:flex;gap:8px}
.chips button{flex:1;height:46px;border-radius:13px;background:var(--card2);font-weight:750;font-size:15px}
.chips button small{font-size:10px;font-weight:650;opacity:.6;margin-left:1px}
.chips button.on{background:var(--acc);color:#fff}
.g2{display:grid;grid-template-columns:1fr 1fr;gap:8px}
.big{position:relative;overflow:hidden;height:54px;border-radius:15px;background:var(--card2);font-weight:650;font-size:15px;display:flex;align-items:center;justify-content:center;gap:9px;width:100%}
.sheet>.big{margin-top:8px}
.hold{background:rgba(255,69,58,.13);color:#ff7b72}
.hold i,#lockp i{position:absolute;left:0;top:0;bottom:0;width:0;background:rgba(255,69,58,.32)}
.hold.go i{width:100%;transition:width 1.2s linear}
.hold span,.hold svg{position:relative}
.note{font-size:12px;color:var(--dim);margin:14px 2px 0;line-height:1.4}
/* overview */
#ov{position:fixed;inset:0;z-index:15;background:var(--bg);display:flex;flex-direction:column;padding:calc(var(--st) + 10px) calc(var(--sr) + 14px) 0 calc(var(--sl) + 14px);transform:translateY(100%);transition:transform .38s var(--ease);visibility:hidden}
body.ov-on #ov{transform:none;visibility:visible}
#ovh{display:flex;align-items:center;gap:8px;margin-bottom:12px}
#ovh b{flex:1;font-size:20px;font-weight:750;letter-spacing:-.01em}
#grid{flex:1;overflow-y:auto;display:grid;grid-template-columns:repeat(auto-fill,minmax(150px,1fr));gap:12px 10px;align-content:start;padding-bottom:calc(var(--sb) + 16px);overscroll-behavior:contain}
.cell{text-align:left;font-size:12px;color:var(--sub);display:flex;flex-direction:column;gap:5px}
.cell .th img{opacity:1}
.cell.cur .th{box-shadow:0 0 0 2px var(--acc)}
.cell.cur{color:#aebdff}
.cell span{white-space:nowrap;overflow:hidden;text-overflow:ellipsis;padding:0 2px}
/* easy */
#easy{position:fixed;inset:0;z-index:12;background:#000;display:none;flex-direction:column;align-items:center;justify-content:center;gap:14px;touch-action:none;overflow:hidden;padding:calc(var(--st) + 60px) 24px calc(var(--sb) + 140px)}
body.easy #easy{display:flex}
#ex{position:absolute;top:calc(var(--st) + 12px);left:calc(var(--sl) + 14px);height:40px;padding:0 14px;border-radius:999px;background:var(--card2);display:flex;align-items:center;gap:6px;font-size:13px;font-weight:700;color:#c4cad6}
#ex svg{width:16px;height:16px}
#eclock{position:absolute;top:calc(var(--st) + 20px);right:calc(var(--sr) + 20px);color:var(--sub);font-weight:650;font-variant-numeric:tabular-nums}
#ecount{display:flex;align-items:baseline;gap:8px;font-variant-numeric:tabular-nums}
#epos{font-size:min(36vw,30vh);font-weight:800;letter-spacing:-.06em;line-height:.85}
#eof{font-size:min(9vw,7vh);color:var(--dim);font-weight:750}
#eprog{width:min(70%,420px)}
#enext{font-size:20px;line-height:1.3;color:#c4cad6;text-align:center;max-width:92%;display:-webkit-box;-webkit-line-clamp:2;-webkit-box-orient:vertical;overflow:hidden;min-height:26px}
#enext b{color:var(--dim);font-weight:700}
#etimer{position:absolute;bottom:calc(var(--sb) + 52px);display:flex;flex-direction:column;align-items:center}
#etime{font-size:52px;font-weight:800;font-variant-numeric:tabular-nums;letter-spacing:-.02em;line-height:1}
#etsub{font-size:10px;letter-spacing:.14em;text-transform:uppercase;color:var(--dim);font-weight:750;margin-top:4px}
#easy[data-t=warn] #etime{color:var(--amber)}#easy[data-t=over] #etime{color:var(--red)}
#ehint{position:absolute;bottom:calc(var(--sb) + 18px);font-size:12px;color:#454b59;font-weight:600}
#easy .rip{background:rgba(91,124,255,.3)}
/* lock, flash, toast */
#lock{position:fixed;inset:0;z-index:30;display:none;touch-action:none}
body.locked #lock{display:block}body.locked #app{filter:brightness(.45) saturate(.5)}
#lockp{position:absolute;left:50%;bottom:calc(var(--sb) + 28px);transform:translateX(-50%);overflow:hidden;height:52px;padding:0 22px;border-radius:999px;background:rgba(24,26,33,.96);border:1px solid rgba(255,255,255,.12);font-weight:700;font-size:14.5px;display:flex;gap:10px;align-items:center;white-space:nowrap;box-shadow:0 10px 40px rgba(0,0,0,.6)}
#lockp i{background:rgba(91,124,255,.4)}#lockp.go i{width:100%;transition:width .7s linear}
#lockp span,#lockp svg{position:relative}
#flash{position:fixed;inset:0;z-index:40;pointer-events:none;opacity:0;background:#fff}
#flash.go{animation:fl .4s ease-out}
@keyframes fl{from{opacity:var(--fo,.12)}to{opacity:0}}
#toast{position:fixed;left:50%;top:calc(var(--st) + 10px);z-index:35;transform:translate(-50%,-160%);background:rgba(30,33,41,.97);border:1px solid rgba(255,255,255,.1);padding:11px 18px;border-radius:999px;font-weight:650;font-size:14px;transition:transform .32s var(--ease);white-space:nowrap;box-shadow:0 10px 30px rgba(0,0,0,.5);pointer-events:none}
#toast.on{transform:translate(-50%,0)}
/* landscape: content left, controls under the right thumb */
@media (orientation:landscape){
#app{gap:8px;padding-top:calc(var(--st) + 8px);padding-bottom:calc(var(--sb) + 8px);grid-template-columns:minmax(0,1.5fr) minmax(0,1fr);grid-template-rows:auto auto minmax(0,1fr) auto;grid-template-areas:"top nav" "info nav" "stage nav" "tools nav"}
#nav{flex-direction:column}#back{flex:0 0 31%}
#pos{font-size:32px}#tmain{font-size:21px}#timer{padding:4px 12px}
#view{flex-direction:row}#slides{flex-direction:column;width:38%;gap:6px}#cur{flex:none}#side{flex-direction:row;align-items:flex-start;gap:8px}#side .cap{display:none}#nxt{width:44%;flex:none}#ntitle{font-size:12px}
.tool{height:46px;flex-direction:row;gap:6px}.tool svg{width:18px;height:18px}
#easy{padding-top:calc(var(--st) + 50px);padding-bottom:calc(var(--sb) + 90px)}#epos{font-size:min(22vw,40vh)}#etimer{bottom:calc(var(--sb) + 34px);flex-direction:row;gap:10px;align-items:baseline}#etime{font-size:34px}#ehint{bottom:calc(var(--sb) + 10px)}
.sheet{left:50%;right:auto;width:min(560px,100%);transform:translate(-50%,105%)}body.sheet-on .sheet{transform:translate(-50%,0)}
}
</style></head><body>
<div id="app">
 <header id="top">
  <div id="count"><span id="pos">&ndash;</span><span id="of"></span></div>
  <button id="timer" class="press"><span id="tmain">0:00</span><span id="tsub">elapsed</span></button>
  <div id="clock"></div>
 </header>
 <div id="info"><div class="bar" id="prog"><i></i></div><div id="meta"><span id="msg" class="chip" hidden></span><span id="stat"></span><button id="ret" class="chip press" hidden></button></div></div>
 <main id="stage">
  <section id="view">
   <div id="slides">
    <div id="cur" class="th"><img alt=""><img alt=""><span class="ph" id="cph"></span></div>
    <div id="side"><span class="cap">Up next</span><div id="nxt" class="th"><img alt=""><img alt=""></div><div id="ntitle"></div></div>
   </div>
   <div id="notesw"><div id="notes" class="empty"></div><div id="fs"><button id="fsm" class="press" aria-label="Smaller notes">A&minus;</button><button id="fsp" class="press" aria-label="Larger notes">A+</button></div></div>
  </section>
  <section id="ptr">
   <div class="seg" id="pmode">
    <button data-m="l"><svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="3"/><circle cx="12" cy="12" r="8" opacity=".45"/></svg>Laser</button>
    <button data-m="s"><svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="5"/><path d="M12 2v2M12 20v2M2 12h2M20 12h2M5 5l1.4 1.4M17.6 17.6 19 19M5 19l1.4-1.4M17.6 6.4 19 5"/></svg>Spotlight</button>
    <button data-m="p"><svg viewBox="0 0 24 24"><path d="M4 20l4-1L19 8a2.1 2.1 0 0 0-3-3L5 16z"/></svg>Pen</button>
   </div>
   <div id="padw"><div id="pad"><img id="pimg" alt=""><canvas id="ink"></canvas><span id="padhint"></span><i id="pdot"></i></div></div>
   <div id="pbar"><div id="sw"></div><button id="undo" class="tb press"><svg viewBox="0 0 24 24"><path d="M9 14 4 9l5-5"/><path d="M4 9h11a5 5 0 0 1 0 10h-3"/></svg>Undo</button><button id="clr" class="tb press">Clear</button></div>
  </section>
 </main>
 <nav id="tools">
  <button class="tool press" id="bptr"><svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="3"/><circle cx="12" cy="12" r="8.5"/></svg>Pointer</button>
  <button class="tool press" id="bov"><svg viewBox="0 0 24 24"><rect x="3" y="4" width="8" height="6.5" rx="1.5"/><rect x="13" y="4" width="8" height="6.5" rx="1.5"/><rect x="3" y="13.5" width="8" height="6.5" rx="1.5"/><rect x="13" y="13.5" width="8" height="6.5" rx="1.5"/></svg>Slides</button>
  <button class="tool press" id="bb"><svg viewBox="0 0 24 24"><rect x="3" y="4" width="18" height="13" rx="2"/><path d="M9 21h6M12 17v4"/></svg>Black</button>
  <button class="tool press" id="beasy"><svg viewBox="0 0 24 24"><path d="M4 9V4h5M20 9V4h-5M4 15v5h5M20 15v5h-5"/></svg>Easy</button>
  <button class="tool press" id="bmore"><svg viewBox="0 0 24 24"><circle cx="5" cy="12" r="1.3"/><circle cx="12" cy="12" r="1.3"/><circle cx="19" cy="12" r="1.3"/></svg>More</button>
 </nav>
 <div id="nav">
  <button id="back" class="press"><svg viewBox="0 0 24 24"><path d="M15 5l-7 7 7 7"/></svg>Back</button>
  <button id="next" class="press"><b>Next<svg viewBox="0 0 24 24"><path d="M9 5l7 7-7 7"/></svg></b><span id="nhint"></span></button>
 </div>
</div>
<div id="scrim"></div>
<div class="sheet" id="sheet">
 <div class="grab"></div>
 <h3>Talk timer</h3>
 <div class="chips" id="targets"><button data-t="0" class="press">Off</button><button data-t="5" class="press">5<small>m</small></button><button data-t="10" class="press">10<small>m</small></button><button data-t="15" class="press">15<small>m</small></button><button data-t="20" class="press">20<small>m</small></button><button data-t="c" class="press">&hellip;</button></div>
 <button class="big press" id="treset"><svg viewBox="0 0 24 24"><path d="M3 12a9 9 0 1 0 3-6.7L3 8"/><path d="M3 3v5h5"/></svg>Restart timer</button>
 <h3>Jump</h3>
 <div class="g2"><button class="big press" id="jfirst"><svg viewBox="0 0 24 24"><path d="M6 5v14M18 5l-7 7 7 7"/></svg>First slide</button><button class="big press" id="jlast">Last slide<svg viewBox="0 0 24 24"><path d="M18 5v14M6 5l7 7-7 7"/></svg></button></div>
 <button class="big press" id="jret" hidden><svg viewBox="0 0 24 24"><path d="M9 14 4 9l5-5"/><path d="M4 9h11a5 5 0 0 1 0 10h-3"/></svg><span></span></button>
 <h3>Safety</h3>
 <div class="g2"><button class="big press" id="block"><svg viewBox="0 0 24 24"><rect x="5" y="11" width="14" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/></svg>Lock remote</button><button class="big hold" id="bend"><i></i><svg viewBox="0 0 24 24"><rect x="6" y="6" width="12" height="12" rx="2"/></svg><span>Hold to end</span></button></div>
 <h3>More control</h3>
 <a class="big press" href="../r/" style="color:inherit;text-decoration:none"><svg viewBox="0 0 24 24"><rect x="2" y="4" width="14" height="10" rx="2"/><rect x="15" y="9" width="7" height="12" rx="1.5"/><path d="M6 18h6"/></svg>Full remote &middot; see &amp; control the PC</a>
 <p class="note" id="wnote"></p>
</div>
<div id="ov"><div id="ovh"><b>All slides</b><button class="tb press" id="ovx">Done</button></div><div id="grid"></div></div>
<div id="easy"><button id="ex"><svg viewBox="0 0 24 24"><path d="M18 6 6 18M6 6l12 12"/></svg>Exit</button><span id="eclock"></span><div id="ecount"><span id="epos">&ndash;</span><span id="eof"></span></div><div class="bar" id="eprog"><i></i></div><div id="enext"></div><div id="etimer"><span id="etime">0:00</span><span id="etsub">elapsed</span></div><div id="ehint">Tap anywhere for next &middot; swipe right to go back</div></div>
<div id="lock"><div id="lockp"><i></i><svg viewBox="0 0 24 24"><rect x="5" y="11" width="14" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/></svg><span>Locked &middot; hold to unlock</span></div></div>
<div id="flash"></div><div id="toast"></div>
<script>
'use strict';
const $=id=>document.getElementById(id),B=document.body,R=document.documentElement,now=()=>Date.now();
// fetch with a deadline: a hung request (Wi-Fi blip, phone waking up) must not stall polling
// or the pointer queue forever.
function tf(u,o,ms){if(typeof AbortController!='function')return fetch(u,o);const c=new AbortController(),t=setTimeout(()=>c.abort(),ms||5000);return fetch(u,Object.assign({signal:c.signal},o)).finally(()=>clearTimeout(t))}
const LS={get(k,d){try{const v=localStorage.getItem('nxp.'+k);return v==null?d:JSON.parse(v)}catch(e){return d}},set(k,v){try{localStorage.setItem('nxp.'+k,JSON.stringify(v))}catch(e){}}};
/*pure*/
const two=n=>String(n).padStart(2,'0');
function fmt(ms){const s=Math.floor(Math.max(0,ms)/1000),h=Math.floor(s/3600),m=Math.floor(s/60)%60;return(h?h+':'+two(m):m)+':'+two(s%60)}
// Talk timer: elapsed ms + target ms (0 = none) -> what to show.
function timerState(el,tg){if(!tg)return{text:fmt(el),sub:'elapsed',cls:''};const l=tg-el;return{text:l>0?fmt(l+999):'+'+fmt(-l),sub:l>0?'left':'over',cls:l<=0?'over':l<=120000?'warn':''}}
// Alerts crossed between two elapsed readings.
function timerAlerts(a,b,tg){const r=[];if(tg)for(const[t,n]of[[120000,'2m'],[60000,'1m'],[0,'up']])if(tg-a>t&&tg-b<=t)r.push(n);return r}
/*end*/
// ── haptics (Android vibrates; iOS has no vibrate: flash instead) ──
const canVib=typeof navigator.vibrate=='function';
const HP={tick:[8],next:[14],back:[12,70,12],last:[260],warn:[90,90,90],min:[90,90,90,90,90],up:[450,150,450]};
function flash(c,o){const f=$('flash');f.style.background=c;f.style.setProperty('--fo',o);f.classList.remove('go');void f.offsetWidth;f.classList.add('go')}
function buzz(k){if(canVib){try{navigator.vibrate(HP[k])}catch(e){}}else if(k!='tick')flash('#fff',k=='next'||k=='back'?.06:.14)}
let toastT=0;function toast(t,ms){const e=$('toast');e.textContent=t;e.classList.add('on');clearTimeout(toastT);toastT=setTimeout(()=>e.classList.remove('on'),ms||1700)}
// ── state ──
let st={mode:'none'},pos=0,fails=0,swiped=0,blackLocal=false,ret=0,sawNone=false,locked=false;
let t0=LS.get('t0',0),target=LS.get('target',0),manual=LS.get('manual',false);
if(!t0||now()-t0>8*3600e3){t0=now();manual=false;LS.set('t0',t0);LS.set('manual',false)}
let lastEl=now()-t0;
function restart(m){t0=now();manual=m;lastEl=0;LS.set('t0',t0);LS.set('manual',m);tick()}
const hm=ms=>{const d=new Date(ms);return d.getHours()+':'+two(d.getMinutes())};
const set=(id,t)=>{const e=$(id);if(e.textContent!==t)e.textContent=t};
function tick(){const el=now()-t0,tg=target*60000,ts=timerState(el,tg);
 set('tmain',ts.text);set('tsub',ts.sub);$('timer').className='press '+ts.cls;set('etime',ts.text);set('etsub',ts.sub);$('easy').dataset.t=ts.cls;
 for(const a of timerAlerts(lastEl,el,tg)){if(a=='up'){buzz('up');flash('#ff453a',.35);toast("Time’s up",3000)}else{buzz(a=='2m'?'warn':'min');flash('#ffb020',.28);toast(a=='2m'?'2 minutes left':'1 minute left',2500)}}
 lastEl=el;const c=hm(now());set('clock',c);set('eclock',c);stats(el)}
function stats(el){let t='';const s=st;
 if(s.mode=='full'&&s.count&&!s.ended){const done=s.pos-1,left=s.count-s.pos;t='Since '+hm(t0)+' · '+(left?left+' left':'last slide');
  if(done>0&&el>=60000){const per=el/done;t+=' · ~'+fmt(per)+'/slide';if(left)t+=' · ~'+Math.max(1,Math.round(per*left/60000))+' min to go'}}
 else if(s.mode=='full'&&s.ended)t='Presented for '+fmt(el);
 else if(s.mode=='basic')t='Next, Back & Black work in any fullscreen app';
 set('stat',t)}
// ── rendering ──
const thumb=n=>'thumb/'+n+'?k='+st.key;
function setThumb(box,src,dir){const im=box.querySelectorAll('img'),a=im[0].classList.contains('on')?im[0]:im[1],b=a===im[0]?im[1]:im[0];
 if(!src){a.classList.remove('on');b.classList.remove('on');box.dataset.src='';return}
 if(box.dataset.src===src)return;box.dataset.src=src;
 b.onload=()=>{if(box.dataset.src!==src)return;b.style.transition='none';b.style.transform='translateX('+dir*12+'%)';void b.offsetWidth;b.style.transition='';b.style.transform='';b.classList.add('on');a.classList.remove('on');a.style.transform='translateX('+(-dir*12)+'%)'};
 b.src=src}
let arNow=0;
function render(s){const prev=st;st=s;const full=s.mode=='full',live=s.mode!='none',on=full&&!s.ended;
 if(s.mode=='none')sawNone=true;
 if(live&&prev.mode=='none'&&sawNone&&!manual)restart(false);
 B.dataset.mode=s.mode;
 const ar=full&&s.aspect?s.aspect:16/9;if(ar!==arNow){arNow=ar;R.style.setProperty('--ar',ar);fitPad()}
 const p=full?(s.ended?'End':String(s.pos)):'–',of=on?'/ '+s.count:'';set('pos',p);set('of',of);set('epos',p);set('eof',of);
 const w=(full?(s.ended?100:s.pos/s.count*100):0)+'%';$('prog').firstChild.style.width=w;$('eprog').firstChild.style.width=w;
 let m='',mc='';if(!live){m='Waiting for slideshow';mc='idle'}else if(s.mode=='basic'){m='Basic mode';mc='warn'}else if(s.ended){m='End of show';mc=''}else if(s.black){m='Screen is black';mc='bad'}
 const ch=$('msg');set('msg',m);ch.className='chip '+mc;ch.hidden=!m;
 if(on&&s.pos!==pos){const was=pos,dir=s.pos>=pos?1:-1;pos=s.pos;setThumb($('cur'),thumb(s.pos),dir);setThumb($('nxt'),s.pos<s.count?thumb(s.pos+1):null,dir);$('pimg').src=thumb(s.pos);$('notes').scrollTop=0;clearLocalInk();if(was&&s.pos==s.count)buzz('last')}
 if(!on&&pos){pos=0;setThumb($('cur'),null,1);setThumb($('nxt'),null,1);$('pimg').removeAttribute('src')}
 set('cph',on?'':full?'End of show':live?'No preview in basic mode':'No slideshow');
 const n=$('notes'),nt=on?(s.notes||'No speaker notes for this slide.'):full?'The slideshow has ended.':live?'Speaker notes and slide previews need PowerPoint. Next, Back and Black still work.':'Start the slideshow on your PC — this remote connects to it automatically.';
 n.classList.toggle('empty',!(on&&s.notes));if(n.textContent!==nt){n.textContent=nt;n.scrollTop=0}
 const nx=on?(s.pos<s.count?(s.next_title||'Slide '+(s.pos+1)):'End of deck'):'';
 set('ntitle',nx);set('nhint',on?(s.pos<s.count?nx:'Ends the show'):'');
 $('enext').innerHTML='';if(on){const b=document.createElement('b');b.textContent=s.pos<s.count?'Next  ':'';$('enext').append(b,s.pos<s.count?nx:'Last slide')}else $('enext').textContent=live?'':'Waiting for slideshow…';
 for(const id of['next','back','bb','jfirst','jlast'])$(id).disabled=!live;$('bov').disabled=!full;$('bend').disabled=!full;
 $('bb').classList.toggle('on',full?!!s.black:live&&blackLocal);
 showRet();stats(now()-t0)}
function showRet(){const r=$('ret'),j=$('jret'),ok=ret&&st.mode=='full'&&ret!==st.pos;r.hidden=j.hidden=!ok;if(ok){r.textContent='↩ Slide '+ret;j.lastChild.textContent='Back to slide '+ret}}
// ── server ──
async function poll(){try{const r=await tf('state',{cache:'no-store'},5000);if(!r.ok)throw 0;render(await r.json());if(fails>1)toast('Reconnected');fails=0}catch(e){fails++;if(fails>1){set('msg','Reconnecting…');$('msg').className='chip warn';$('msg').hidden=false}}setTimeout(poll,fails?1500:1000)}
async function cmd(q){try{const r=await tf('cmd?a='+q,{method:'POST'},6000);if(r.ok)render(await r.json())}catch(e){toast('Not connected to your PC')}}
function rip(el,e){const r=el.getBoundingClientRect(),i=document.createElement('i');i.className='rip';i.style.left=(e.clientX-r.left)+'px';i.style.top=(e.clientY-r.top)+'px';el.append(i);setTimeout(()=>i.remove(),600)}
function go(d){if(st.mode=='none'||locked)return;buzz(d>0?'next':'back');cmd(d>0?'next':'prev')}
const tap=f=>e=>{if(now()-swiped<450)return;f(e)};
$('next').addEventListener('click',tap(e=>{rip($('next'),e);go(1)}));
$('back').addEventListener('click',tap(()=>go(-1)));
// Swipe anywhere (not on the pad): left = next, right = back.
let sx=null,sy=0;
$('app').addEventListener('touchstart',e=>{if(e.target.closest('#padw,#pbar,#pmode')||e.touches.length>1){sx=null;return}sx=e.touches[0].clientX;sy=e.touches[0].clientY},{passive:true});
$('app').addEventListener('touchend',e=>{if(sx==null)return;const t=e.changedTouches[0],dx=t.clientX-sx,dy=t.clientY-sy;sx=null;if(Math.abs(dx)>60&&Math.abs(dx)>2*Math.abs(dy)){swiped=now();go(dx<0?1:-1)}},{passive:true});
// ── notes size ──
let fs=LS.get('fs',20);function setFs(v){fs=Math.min(40,Math.max(14,v));R.style.setProperty('--fs',fs+'px');LS.set('fs',fs)}setFs(fs);
$('fsm').onclick=()=>{setFs(fs-2);buzz('tick')};$('fsp').onclick=()=>{setFs(fs+2);buzz('tick')};
// ── tools ──
$('bptr').onclick=()=>{const on=B.classList.toggle('ptr');$('bptr').classList.toggle('on',on);buzz('tick');if(on)fitPad()};
$('bb').onclick=()=>{blackLocal=!blackLocal;buzz('tick');cmd('black')};
$('beasy').onclick=()=>{B.classList.add('easy');buzz('tick')};
$('bmore').onclick=$('timer').onclick=()=>{B.classList.add('sheet-on');syncSheet();buzz('tick')};
$('scrim').onclick=closeSheet;function closeSheet(){B.classList.remove('sheet-on')}
function syncSheet(){document.querySelectorAll('#targets button').forEach(b=>b.classList.toggle('on',b.dataset.t=='c'?![0,5,10,15,20].includes(target):+b.dataset.t===target));const c=$('targets').lastChild;c.innerHTML=[0,5,10,15,20].includes(target)?'&hellip;':target+'<small>m</small>';showRet()}
$('targets').onclick=e=>{const b=e.target.closest('button');if(!b)return;let t=b.dataset.t;if(t=='c'){const v=parseFloat(prompt('Talk length in minutes',target||30));if(!(v>0&&v<600))return;t=v}target=+t;LS.set('target',target);lastEl=now()-t0;buzz('tick');toast(target?target+' min talk · alerts at 2 and 1 min left':'Timer counts up');syncSheet();tick()};
$('treset').onclick=()=>{restart(true);buzz('tick');toast('Timer restarted')};
function jump(a){if(st.mode=='full'&&!st.ended)ret=st.pos;buzz('next');cmd(a);closeSheet()}
$('jfirst').onclick=()=>jump('first');$('jlast').onclick=()=>jump('last');
function goRet(){if(!ret)return;const r=ret;ret=st.pos;buzz('back');cmd('goto&n='+r);toast('Back to slide '+r);closeSheet()}
$('ret').onclick=$('jret').onclick=goRet;
// Hold to end: no accidental endings.
const be=$('bend');let endT=0;
be.addEventListener('pointerdown',()=>{be.classList.add('go');buzz('tick');endT=setTimeout(()=>{be.classList.remove('go');buzz('up');closeSheet();cmd('end');toast('Slideshow ended')},1200)});
const endUp=()=>{clearTimeout(endT);be.classList.remove('go')};for(const ev of['pointerup','pointercancel','pointerleave'])be.addEventListener(ev,endUp);
// Lock: everything ignored until a long press.
$('block').onclick=()=>{closeSheet();locked=true;B.classList.add('locked');buzz('back');toast('Locked · hold to unlock')};
const lp=$('lockp');let lockT=0;
$('lock').addEventListener('pointerdown',e=>{e.preventDefault();lp.classList.add('go');lockT=setTimeout(()=>{locked=false;B.classList.remove('locked');lp.classList.remove('go');buzz('next');toast('Unlocked')},700)});
const lockUp=()=>{clearTimeout(lockT);lp.classList.remove('go')};for(const ev of['pointerup','pointercancel'])$('lock').addEventListener(ev,lockUp);
// ── easy view: the whole screen is Next ──
const ez=$('easy');let ex0=null,ey0=0;
ez.addEventListener('pointerdown',e=>{if(e.target.closest('#ex'))return;ex0=e.clientX;ey0=e.clientY});
ez.addEventListener('pointerup',e=>{if(ex0==null)return;const dx=e.clientX-ex0,dy=e.clientY-ey0;ex0=null;if(Math.abs(dx)>50&&Math.abs(dx)>1.5*Math.abs(dy))go(dx>0?-1:1);else if(Math.abs(dx)<24&&Math.abs(dy)<24){rip(ez,e);go(1)}});
$('ex').onclick=()=>{B.classList.remove('easy');buzz('tick')};
// ── overview ──
$('bov').onclick=async()=>{B.classList.add('ov-on');buzz('tick');const g=$('grid');g.textContent='';let tl=[];try{tl=await(await tf('titles',{},8000)).json()}catch(e){}let cur=null;
 for(let i=1;i<=st.count;i++){const b=document.createElement('button');b.className='cell press'+(i==st.pos?' cur':'');const th=document.createElement('div');th.className='th';const im=new Image();im.loading='lazy';im.alt='';im.src=thumb(i);th.append(im);const c=document.createElement('span');c.textContent=i+(tl[i-1]?'  '+tl[i-1]:'');b.append(th,c);
  b.onclick=()=>{if(i!=st.pos)ret=st.pos;B.classList.remove('ov-on');buzz('next');cmd('goto&n='+i)};g.append(b);if(i==st.pos)cur=b}
 if(cur)cur.scrollIntoView({block:'center'})};
$('ovx').onclick=()=>B.classList.remove('ov-on');
// ── pointer pad: laser / spotlight / pen ──
const LC=['#ff3b30','#30d158','#3d8bff'],PC=['#ff3b30','#ffd60a','#30d158','#3d8bff','#ffffff'];
let pm=LS.get('pm','l'),lcol=LS.get('lcol',0),pcol=LS.get('pcol',0);
const pad=$('pad'),pdot=$('pdot'),cv=$('ink'),cx=cv.getContext('2d');
function paintMode(){pad.dataset.m=pm;document.querySelectorAll('#pmode button').forEach(x=>x.classList.toggle('on',x.dataset.m==pm));const list=pm=='p'?PC:LC,cur=pm=='p'?pcol:lcol,w=$('sw');w.textContent='';
 list.forEach((c,i)=>{const b=document.createElement('button');b.className='sw press'+(i==cur?' on':'');b.style.background=c;b.setAttribute('aria-label','Colour '+(i+1));b.onclick=()=>{if(pm=='p'){pcol=i;LS.set('pcol',i)}else{lcol=i;LS.set('lcol',i)}buzz('tick');paintMode()};w.append(b)});
 w.style.visibility=pm=='s'?'hidden':'';$('undo').hidden=$('clr').hidden=pm!='p';pad.style.setProperty('--pc',pm=='p'?PC[pcol]:LC[lcol]);
 set('padhint',pm=='p'?'Draw on the slide':pm=='s'?'Hold to spotlight':'Hold & move to point')}
$('pmode').onclick=e=>{const b=e.target.closest('button');if(!b)return;pm=b.dataset.m;LS.set('pm',pm);buzz('tick');paintMode()};
function fitPad(){if(!B.classList.contains('ptr'))return;const w=$('padw'),W=w.clientWidth,H=w.clientHeight;let pw=W,ph=W/arNow||W/1.7778;if(ph>H){ph=H;pw=H*(arNow||1.7778)}pad.style.width=pw+'px';pad.style.height=ph+'px';const d=devicePixelRatio||1;cv.width=pw*d;cv.height=ph*d;drawLocal()}
addEventListener('resize',fitPad);
// Ink preview on the pad mirrors what the PC draws.
let local=[];
function drawStroke(s,from){const W=cv.width,H=cv.height,p=s.pts,i0=Math.max(0,from-1);cx.strokeStyle=s.c;cx.lineWidth=Math.max(2,W*.0035);cx.lineCap=cx.lineJoin='round';cx.beginPath();cx.moveTo(p[i0][0]*W,p[i0][1]*H);for(let i=i0+1;i<p.length;i++)cx.lineTo(p[i][0]*W,p[i][1]*H);if(p.length==1)cx.lineTo(p[0][0]*W+.1,p[0][1]*H);cx.stroke()}
function drawLocal(){cx.clearRect(0,0,cv.width,cv.height);for(const s of local)drawStroke(s,0);pad.classList.toggle('inked',local.length>0)}
function clearLocalInk(){if(local.length){local=[];drawLocal()}}
// Send queue: one request in flight, ~30/s; laser keeps only the latest point, pen keeps all.
let out=[],busy=false,last=0,ft=0,down=false,lastPt=null;
function enqueue(pt,start){const l=out[out.length-1];if(!start&&l&&l!=='up'){if(l.m=='p')l.pts.push(pt);else l.pts=[pt]}else out.push({s:start,m:pm,c:pm=='p'?pcol:lcol,pts:[pt]});flush()}
function flush(){if(busy||ft||!out.length)return;const w=33-(now()-last);if(w>0){ft=setTimeout(()=>{ft=0;flush()},w);return}
 const m=out[0];let u;if(m==='up'){out.shift();u='laser?up=1'}else{const pts=m.pts.splice(0,120);u='laser?m='+m.m+'&c='+m.c+(m.s?'&s=1':'')+'&p='+pts.map(p=>p[0].toFixed(4)+','+p[1].toFixed(4)).join(';');m.s=false;if(!m.pts.length)out.shift()}
 busy=true;last=now();tf(u,{method:'POST'},3000).catch(()=>{}).finally(()=>{busy=false;flush()})}
function norm(e){const r=pad.getBoundingClientRect();return[Math.min(1,Math.max(0,(e.clientX-r.left)/r.width)),Math.min(1,Math.max(0,(e.clientY-r.top)/r.height))]}
function dotAt(p){pdot.style.left=p[0]*100+'%';pdot.style.top=p[1]*100+'%'}
let inkT;pad.addEventListener('pointerdown',e=>{if(locked)return;e.preventDefault();clearTimeout(inkT);down=true;try{pad.setPointerCapture(e.pointerId)}catch(_){}const p=norm(e);lastPt=p;dotAt(p);pdot.classList.add('on');pad.classList.add('touch');buzz('tick');if(pm=='p'){local.push({c:PC[pcol],pts:[p]});drawStroke(local[local.length-1],0);pad.classList.add('inked')}enqueue(p,true)});
pad.addEventListener('pointermove',e=>{if(!down)return;const evs=(e.getCoalescedEvents&&e.getCoalescedEvents().length)?e.getCoalescedEvents():[e];const s=pm=='p'?local[local.length-1]:null;for(const ev of evs){const p=norm(ev);lastPt=p;if(s)s.pts.push(p);enqueue(p,false)}if(s)drawStroke(s,s.pts.length-evs.length);dotAt(lastPt)});
const lift=()=>{if(!down)return;down=false;if(pm=='p'){clearTimeout(inkT);inkT=setTimeout(clearLocalInk,3100)}pdot.classList.remove('on');pad.classList.remove('touch');out.push('up');flush()};
pad.addEventListener('pointerup',lift);pad.addEventListener('pointercancel',lift);
setInterval(()=>{if(down&&pm!='p'&&lastPt&&now()-last>900)enqueue(lastPt,false)},450);
$('undo').onclick=()=>{local.pop();drawLocal();buzz('tick');fetch('ink?a=undo',{method:'POST'}).catch(()=>{})};
$('clr').onclick=()=>{clearLocalInk();buzz('back');fetch('ink?a=clear',{method:'POST'}).catch(()=>{})};
paintMode();
// ── keep awake where allowed (https only); otherwise a hint ──
async function wake(){try{if(!('wakeLock' in navigator))throw 0;await navigator.wakeLock.request('screen');set('wnote','Your screen stays on while this page is open.')}catch(e){set('wnote','Tip: raise your phone’s screen timeout before you present, so it doesn’t lock mid-talk.');if(!sessionStorage.getItem('wt')){try{sessionStorage.setItem('wt','1')}catch(_){}setTimeout(()=>toast('Tip: set a longer screen timeout',3500),1200)}}}
document.addEventListener('visibilitychange',()=>{if(document.visibilityState=='visible'){wake();tick()}});
document.addEventListener('touchstart',()=>{},{passive:true});
document.addEventListener('contextmenu',e=>e.preventDefault());
document.addEventListener('gesturestart',e=>e.preventDefault());
document.addEventListener('dblclick',e=>e.preventDefault());
setInterval(tick,500);tick();wake();poll();
</script></body></html>"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_presenter_requests() {
        assert_eq!(parse("GET", "", ""), Req::Page);
        assert_eq!(parse("GET", "state", ""), Req::State);
        assert_eq!(parse("POST", "state", ""), Req::NotFound);
        assert_eq!(parse("GET", "titles", ""), Req::Titles);
        assert_eq!(parse("POST", "cmd", "a=next"), Req::Cmd(Act::Next));
        assert_eq!(parse("POST", "cmd", "a=prev"), Req::Cmd(Act::Prev));
        assert_eq!(parse("POST", "cmd", "a=goto&n=7"), Req::Cmd(Act::Goto(7)));
        assert_eq!(parse("POST", "cmd", "a=goto&n=0"), Req::NotFound);
        assert_eq!(parse("POST", "cmd", "a=goto"), Req::NotFound);
        assert_eq!(parse("POST", "cmd", "a=format"), Req::NotFound);
        assert_eq!(parse("GET", "cmd", "a=next"), Req::NotFound);
        assert_eq!(parse("POST", "cmd", "a=first"), Req::Cmd(Act::First));
        assert_eq!(parse("POST", "cmd", "a=last"), Req::Cmd(Act::Last));
        assert_eq!(parse("POST", "laser", "m=l&c=2&p=0.25,0.5"), Req::Point(Some(Pointer { mode: Mode::Laser, color: 2, start: false, pts: vec![(0.25, 0.5)] })));
        assert_eq!(parse("POST", "laser", "m=p&c=9&s=1&p=0,0;1.5,-2"), Req::Point(Some(Pointer { mode: Mode::Pen, color: 4, start: true, pts: vec![(0.0, 0.0), (1.0, 0.0)] })));
        assert_eq!(parse("POST", "laser", "up=1"), Req::Point(None));
        assert_eq!(parse("POST", "laser", "m=l&p=NaN,1"), Req::NotFound);
        assert_eq!(parse("POST", "laser", "m=x&p=0,0"), Req::NotFound);
        assert_eq!(parse("POST", "laser", "m=s"), Req::NotFound);
        assert_eq!(parse("GET", "laser", "m=l&p=0,0"), Req::NotFound);
        assert_eq!(parse("POST", "ink", "a=undo"), Req::Ink(true));
        assert_eq!(parse("POST", "ink", "a=clear"), Req::Ink(false));
        assert_eq!(parse("POST", "ink", "a=rm"), Req::NotFound);
        assert_eq!(parse("GET", "thumb/3", "k=00ff"), Req::Thumb(3, Some("00ff".into())));
        assert_eq!(parse("GET", "thumb/3", "k=..%5C..%5Cx"), Req::Thumb(3, None));
        assert_eq!(parse("GET", "thumb/0", ""), Req::NotFound);
        assert_eq!(parse("GET", "thumb/x", ""), Req::NotFound);
        assert_eq!(parse("GET", "../secret", ""), Req::NotFound);
        assert!(valid_key(&deck_key("C:\\a.pptx", 12)));
        assert_ne!(deck_key("C:\\a.pptx", 12), deck_key("C:\\a.pptx", 13));
        assert_eq!(deck_key("https://cloud/a.pptx", 12), deck_key("https://cloud/a.pptx", 12));
        assert_eq!(Act::Next.key(), Some(0x27));
        assert_eq!(Act::End.key(), None);
    }

    #[test]
    fn maps_laser_and_clamps() {
        assert_eq!(laser_point(0.5, 0.5, 1920.0, 1080.0, 0.0), (960.0, 540.0));
        assert_eq!(laser_point(-1.0, 2.0, 1920.0, 1080.0, 0.0), (0.0, 1080.0));
        assert_eq!(laser_point(f64::NAN, 1.0, 100.0, 100.0, f64::NAN), (50.0, 100.0));
        // 16:9 slide on a 16:10 screen: bars top and bottom.
        let (x, y) = laser_point(0.0, 0.0, 1920.0, 1200.0, 16.0 / 9.0);
        assert_eq!((x, y), (0.0, 60.0));
        let (x, y) = laser_point(1.0, 1.0, 1920.0, 1200.0, 16.0 / 9.0);
        assert_eq!((x, y), (1920.0, 1140.0));
        // 4:3 slide on 16:9: bars left and right.
        assert_eq!(laser_point(0.0, 0.5, 1920.0, 1080.0, 4.0 / 3.0), (240.0, 540.0));
    }

    #[test]
    fn maps_strokes() {
        assert_eq!(parse_points("0.1,0.2;0.3,0.4"), Some(vec![(0.1, 0.2), (0.3, 0.4)]));
        assert_eq!(parse_points("2,-1"), Some(vec![(1.0, 0.0)]));
        assert_eq!(parse_points(""), None);
        assert_eq!(parse_points("0.1,0.2;oops"), None);
        assert_eq!(parse_points("0.1;0.2"), None);
        assert_eq!(parse_points("inf,0"), None);
        let many = vec!["0.5,0.5"; MAX_BATCH].join(";");
        assert_eq!(parse_points(&many).map(|p| p.len()), Some(MAX_BATCH));
        assert_eq!(parse_points(&format!("{many};0,0")), None);
        // A stroke across a 16:9 slide on a 16:10 screen lands inside the letterboxed slide.
        let pts: Vec<_> = parse_points("0,0;0.5,0.5;1,1").unwrap().into_iter().map(|(x, y)| laser_point(x, y, 1920.0, 1200.0, 16.0 / 9.0)).collect();
        assert_eq!(pts, vec![(0.0, 60.0), (960.0, 600.0), (1920.0, 1140.0)]);
    }

    #[test]
    fn cleans_notes() {
        assert_eq!(clean_notes("Intro\rSay hi\u{b}to class"), "Intro\nSay hi\nto class");
        assert_eq!(clean_notes("  a  \r\n\r\n\r\n\r\nb\u{7}"), "a\n\nb");
        assert_eq!(clean_notes("\r\r"), "");
        assert_eq!(clean_notes("tab\there"), "tab\there");
    }

    #[test]
    fn key_messages() {
        assert_eq!(key_lparam(0x4D, true, false), 1 | (0x4D << 16) | (1 << 24));
        assert_eq!(key_lparam(0x30, false, true), 1 | (0x30 << 16) | 0xC000_0000);
    }

    /// The phone page's talk-timer logic (pure JS between /*pure*/ markers), run in node when
    /// it's installed — skipped otherwise.
    #[test]
    fn talk_timer_logic() {
        let js = &PAGE[PAGE.find("/*pure*/").unwrap()..PAGE.find("/*end*/").unwrap()];
        let checks = r#"
const eq=(a,b)=>{if(JSON.stringify(a)!==JSON.stringify(b))throw new Error(JSON.stringify(a)+' != '+JSON.stringify(b))};
eq(timerState(65000,0),{text:'1:05',sub:'elapsed',cls:''});
eq(timerState(0,300000),{text:'5:00',sub:'left',cls:''});
eq(timerState(180500,300000),{text:'2:00',sub:'left',cls:'warn'});
eq(timerState(300000,300000),{text:'+0:00',sub:'over',cls:'over'});
eq(timerState(312000,300000),{text:'+0:12',sub:'over',cls:'over'});
eq(timerState(3725000,0).text,'1:02:05');
eq(timerAlerts(170000,181000,300000),['2m']);
eq(timerAlerts(239000,241000,300000),['1m']);
eq(timerAlerts(299000,301000,300000),['up']);
eq(timerAlerts(100000,301000,300000),['2m','1m','up']);
eq(timerAlerts(301000,302000,300000),[]);
eq(timerAlerts(0,1000,60000),[]);
eq(timerAlerts(170000,181000,0),[]);
console.log('ok');"#;
        match std::process::Command::new("node").arg("-e").arg(format!("{js}{checks}")).output() {
            Ok(o) => assert!(o.status.success() && String::from_utf8_lossy(&o.stdout).contains("ok"), "{}", String::from_utf8_lossy(&o.stderr)),
            Err(_) => println!("node not found: talk timer check skipped"),
        }
    }

    /// Timed probe: is PowerPoint reachable via COM? (Not running is fine.) Run with
    /// `cargo test --bin LumiBar probe_powerpoint -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn probe_powerpoint() {
        let t = Instant::now();
        let r = on_com(3000, || {
            let app = unsafe {
                let clsid = CLSIDFromProgID(w!("PowerPoint.Application")).map_err(|e| format!("not registered: {e}"))?;
                let mut unk = None;
                GetActiveObject(&clsid, None, &mut unk).map_err(|e| format!("not running: {e}"))?;
                unk.ok_or("no object")?.cast::<IDispatch>().map_err(|e| e.to_string())?
            };
            Ok::<_, String>(format!("version {} \u{00B7} slideshow: {}", text(&app, "Version"), snapshot().map(|v| v.to_string()).unwrap_or_else(|e| format!("none ({e})"))))
        });
        println!("PowerPoint COM probe ({:?}): {r:?}", t.elapsed());
        assert!(t.elapsed() < Duration::from_secs(4));
    }
}
