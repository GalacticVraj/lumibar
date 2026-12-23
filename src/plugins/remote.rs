//! Phone remote: see this PC's screen live on a phone and control it (same Wi-Fi, no app).
//! Lives on Phone Drop's LAN server under `/<token>/r/<remote token>/…`: the second token is
//! minted per "Phone remote" QR and dies on Stop, on lock, after 30 min idle or on restart.
//!
//! Screen: DXGI desktop duplication of the monitor under the cursor (GDI StretchBlt if that's
//! unavailable), downscaled on the GPU (mip chain), JPEG-encoded by WIC on one capture thread
//! and served as MJPEG. Capture runs only while a phone is streaming and only encodes when the
//! screen or cursor changed; each stream sends the latest frame (slow phones skip frames).
//! Control: SendInput, tagged NEXUS_TAG. While a phone is connected a topmost pill says so,
//! with a Stop button.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use windows::core::{w, Interface, GUID, PWSTR, VARIANT};
use windows::Win32::Foundation::{HGLOBAL, HMODULE, POINT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, PROPBAG2};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, STREAM_SEEK_CUR, STREAM_SEEK_SET};
use windows::Win32::System::StationsAndDesktops::{CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, UOI_NAME};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN};
use windows::UI::Composition::{ContainerVisual, Visual};

use super::phonedrop::{query_param, respond, token, token_eq, url_decode, Line};
use super::presenter::QrView;
use super::Plugin;
use crate::event::{self, Btn, Event, MouseEv, MouseKind};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion::{self, Rect};
use crate::toast::Toast;
use crate::ui::{self, Button, View};
use crate::win;

const TIMER_CHECK: usize = 0xB7F1;
const IDLE: Duration = Duration::from_secs(30 * 60);
const MAX_FPS: u64 = 15;
const CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src 'self'";

// ───────────────────────────── session ─────────────────────────────

struct Sess {
    tok: String,
    last: Instant,
    phone: bool,
}

static SESS: Mutex<Option<Sess>> = Mutex::new(None);

/// Token matches the live session: count it as activity; the first hit announces the phone.
fn admit(rt: &str) -> bool {
    let mut g = SESS.lock().unwrap();
    let Some(s) = g.as_mut().filter(|s| token_eq(rt.as_bytes(), s.tok.as_bytes())) else { return false };
    s.last = Instant::now();
    if !std::mem::replace(&mut s.phone, true) {
        event::run_on_ui(phone_connected);
    }
    true
}

fn alive(rt: &str) -> bool {
    SESS.lock().unwrap().as_ref().is_some_and(|s| s.tok == rt)
}

// ───────────────────────────── requests (pure) ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
enum MBtn {
    Left,
    Right,
    Middle,
}

#[derive(Debug, PartialEq)]
enum In {
    /// Absolute, normalized to the streamed monitor.
    Move(f64, f64),
    /// Relative, screen px (the phone applies acceleration).
    Rel(f64, f64),
    Down(MBtn, Option<(f64, f64)>),
    Up(MBtn, Option<(f64, f64)>),
    Click(MBtn, u8, Option<(f64, f64)>),
    /// Wheel units (120 = one notch): vertical (+ = away from user), horizontal (+ = right).
    Scroll(i32, i32),
    Text(String),
    Key(&'static str),
}

#[derive(Debug, PartialEq)]
enum Req {
    /// `r/` with no remote token: hop to the live session if there is one.
    Entry,
    Page,
    Stream(u8),
    Ping,
    Snap,
    Input(In),
    Stop,
    NotFound,
}

/// name → keys pressed in order (released in reverse). "lock" and "taskview" are special.
const KEYS: &[(&str, &[u16])] = &[
    ("enter", &[0x0D]),
    ("backspace", &[0x08]),
    ("esc", &[0x1B]),
    ("tab", &[0x09]),
    ("space", &[0x20]),
    ("delete", &[0x2E]),
    ("left", &[0x25]),
    ("up", &[0x26]),
    ("right", &[0x27]),
    ("down", &[0x28]),
    ("home", &[0x24]),
    ("end", &[0x23]),
    ("pgup", &[0x21]),
    ("pgdn", &[0x22]),
    ("win", &[0x5B]),
    ("alttab", &[0x12, 0x09]),
    ("copy", &[0x11, 0x43]),
    ("paste", &[0x11, 0x56]),
    ("cut", &[0x11, 0x58]),
    ("undo", &[0x11, 0x5A]),
    ("selectall", &[0x11, 0x41]),
    ("altf4", &[0x12, 0x73]),
    ("desktop", &[0x5B, 0x44]),
    ("snip", &[0x5B, 0x10, 0x53]),
    ("playpause", &[0xB3]),
    ("nexttrack", &[0xB0]),
    ("prevtrack", &[0xB1]),
    ("volup", &[0xAF]),
    ("voldown", &[0xAE]),
    ("mute", &[0xAD]),
    ("lock", &[]),
    ("taskview", &[]),
];

fn key_name(k: &str) -> Option<&'static str> {
    KEYS.iter().find(|(n, _)| *n == k).map(|(n, _)| *n)
}
fn key_combo(k: &str) -> &'static [u16] {
    KEYS.iter().find(|(n, _)| *n == k).map_or(&[], |(_, v)| *v)
}
/// Keys that need KEYEVENTF_EXTENDEDKEY (navigation cluster, Win, media).
fn extended(vk: u16) -> bool {
    matches!(vk, 0x21..=0x28 | 0x2D | 0x2E | 0x5B | 0x5C | 0xAD..=0xB3)
}

fn parse_input(q: &str) -> Option<In> {
    let num = |k: &str| query_param(q, k).and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite());
    let pt = || Some((num("x")?.clamp(0.0, 1.0), num("y")?.clamp(0.0, 1.0)));
    let btn = || match query_param(q, "b").as_deref() {
        Some("r") => MBtn::Right,
        Some("m") => MBtn::Middle,
        _ => MBtn::Left,
    };
    let wheel = |k: &str| num(k).map_or(0, |v| v.clamp(-2400.0, 2400.0) as i32);
    Some(match query_param(q, "t")?.as_str() {
        "move" => {
            let (x, y) = pt()?;
            In::Move(x, y)
        }
        "rel" => In::Rel(num("dx")?.clamp(-4000.0, 4000.0), num("dy")?.clamp(-4000.0, 4000.0)),
        "down" => In::Down(btn(), pt()),
        "up" => In::Up(btn(), pt()),
        "click" => In::Click(btn(), if query_param(q, "n").as_deref() == Some("2") { 2 } else { 1 }, pt()),
        "scroll" => In::Scroll(wheel("dy"), wheel("dx")),
        "text" => {
            let s: String = url_decode(&query_param(q, "s")?).chars().take(500).collect();
            (!s.is_empty()).then_some(In::Text(s))?
        }
        "key" => In::Key(key_name(&query_param(q, "k")?)?),
        _ => return None,
    })
}

/// `sub` is what follows `r/`. The remote token is checked against `tok` (constant time).
fn parse(method: &str, sub: &str, q: &str, tok: Option<&str>) -> Req {
    let (get, post) = (method == "GET", method == "POST");
    if sub.is_empty() {
        return if get { Req::Entry } else { Req::NotFound };
    }
    let Some((rt, rest)) = sub.split_once('/') else { return Req::NotFound };
    if rt.is_empty() || !tok.is_some_and(|t| token_eq(rt.as_bytes(), t.as_bytes())) {
        return Req::NotFound;
    }
    match rest {
        "" if get => Req::Page,
        "stream" if get => Req::Stream(query_param(q, "q").and_then(|v| v.parse().ok()).unwrap_or(1).min(2)),
        "ping" if get => Req::Ping,
        "snap" if get => Req::Snap,
        "in" if post => parse_input(q).map_or(Req::NotFound, Req::Input),
        "stop" if post => Req::Stop,
        _ => Req::NotFound,
    }
}

// ───────────────────────────── coordinates (pure) ─────────────────────────────

/// Screen px → SendInput absolute coordinates (0..=65535 across the virtual desktop).
fn to_absolute(px: f64, py: f64, vs: Rect) -> (i32, i32) {
    let f = |p: f64, o: f64, len: f64| (((p - o) * 65535.0 / (len - 1.0).max(1.0)).round() as i32).clamp(0, 65535);
    (f(px, vs.x, vs.w), f(py, vs.y, vs.h))
}

/// Normalized point on monitor `m` → screen px.
fn on_monitor(nx: f64, ny: f64, m: Rect) -> (f64, f64) {
    (m.x + nx.clamp(0.0, 1.0) * (m.w - 1.0).max(0.0), m.y + ny.clamp(0.0, 1.0) * (m.h - 1.0).max(0.0))
}

/// Cursor (screen px) → pixel in a `w`×`h` frame of monitor `m`; None when it's elsewhere.
fn cursor_in_frame(c: (i32, i32), m: Rect, w: u32, h: u32) -> Option<(i32, i32)> {
    let (x, y) = (c.0 as f64 - m.x, c.1 as f64 - m.y);
    (x >= 0.0 && y >= 0.0 && x < m.w && y < m.h).then(|| ((x * w as f64 / m.w) as i32, (y * h as f64 / m.h) as i32))
}

/// Mip level whose size fits `max` on the long side (level 0 = full size).
fn mip_level(w: u32, h: u32, max: u32, levels: u32) -> u32 {
    let mut l = 0;
    while l + 1 < levels && (w >> l).max(h >> l) > max {
        l += 1;
    }
    l
}

/// Scale (w, h) down to fit `max` on the long side.
fn fit(w: u32, h: u32, max: u32) -> (u32, u32) {
    let k = (max as f64 / w.max(h).max(1) as f64).min(1.0);
    (((w as f64 * k).round() as u32).max(1), ((h as f64 * k).round() as u32).max(1))
}

/// (long side px, JPEG quality) for low / medium / high.
fn quality(q: u8) -> (u32, f32) {
    match q {
        0 => (960, 0.45),
        2 => (1920, 0.78),
        _ => (1280, 0.6),
    }
}

// ───────────────────────────── HTTP (server threads) ─────────────────────────────

pub(super) fn handle(s: &mut TcpStream, method: &str, sub: &str, query: &str) {
    let tok = SESS.lock().unwrap().as_ref().map(|s| s.tok.clone());
    let req = parse(method, sub, query, tok.as_deref());
    let rt = tok.unwrap_or_default();
    if !matches!(req, Req::Entry | Req::NotFound) && !admit(&rt) {
        return respond(s, "404 Not Found", "text/plain", &[], b"Not found");
    }
    match req {
        Req::Entry => {
            if rt.is_empty() {
                respond(s, "200 OK", "text/html; charset=utf-8", &[("Content-Security-Policy", CSP)], NO_SESSION.as_bytes());
            } else {
                let loc = format!("{rt}/");
                respond(s, "302 Found", "text/plain", &[("Location", &loc)], b"");
            }
        }
        Req::Page => respond(s, "200 OK", "text/html; charset=utf-8", &[("Content-Security-Policy", CSP)], PAGE.as_bytes()),
        Req::Stream(q) => stream(s, q, &rt),
        Req::Ping => {
            let f = LATEST.lock().unwrap().1.clone();
            let body = json!({ "fps": FPS.load(Ordering::Relaxed) as f64 / 10.0, "w": f.as_ref().map_or(0, |f| f.w), "h": f.as_ref().map_or(0, |f| f.h), "src": SRC_NAMES[SRC.load(Ordering::Relaxed).min(2) as usize], "live": STREAMS.load(Ordering::Relaxed) });
            respond(s, "200 OK", "application/json", &[], body.to_string().as_bytes());
        }
        Req::Snap => match LATEST.lock().unwrap().1.clone() {
            Some(f) => respond(s, "200 OK", "image/jpeg", &[("Content-Disposition", "attachment; filename=\"PC screen.jpg\"")], &f.jpeg),
            None => respond(s, "404 Not Found", "text/plain", &[], b"No frame yet"),
        },
        Req::Input(i) => {
            inject(i);
            respond(s, "204 No Content", "text/plain", &[], b"");
        }
        Req::Stop => {
            event::run_on_ui(|| end("Phone remote stopped from the phone"));
            respond(s, "204 No Content", "text/plain", &[], b"");
        }
        Req::NotFound => respond(s, "404 Not Found", "text/plain", &[], b"Not found"),
    }
}

/// MJPEG: one part per new frame until the phone goes away or the session ends.
fn stream(s: &mut TcpStream, q: u8, rt: &str) {
    struct Live;
    impl Drop for Live {
        fn drop(&mut self) {
            STREAMS.fetch_sub(1, Ordering::SeqCst);
        }
    }
    QUALITY.store(q as u32, Ordering::Relaxed);
    STREAMS.fetch_add(1, Ordering::SeqCst);
    let _live = Live;
    ensure_capture();
    // Each part is followed at once by the next boundary: browsers (Safari, Firefox, Chrome)
    // only show a part once its closing boundary arrives, so a still screen would otherwise
    // keep showing the frame before last.
    let head = "HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=nxframe\r\nCache-Control: no-store\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\n\r\n--nxframe\r\n";
    if s.write_all(head.as_bytes()).is_err() {
        return;
    }
    let mut seen = 0u64;
    while alive(rt) {
        let Some(f) = wait_frame(seen, Duration::from_secs(2)) else {
            // A still screen sends nothing, so a phone that went away (tab closed, quality
            // switched, screen locked) would never fail a write: notice its FIN instead, or
            // this thread and its connection slot would linger until the screen changes.
            if peer_closed(s) {
                break;
            }
            continue;
        };
        seen = f.seq;
        let part = format!("Content-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", f.jpeg.len());
        if s.write_all(part.as_bytes()).and_then(|_| s.write_all(&f.jpeg)).and_then(|_| s.write_all(b"\r\n--nxframe\r\n")).is_err() {
            break;
        }
        admit(rt);
    }
}

/// The client closed its end (EOF or error on a non-blocking peek). It never sends a body on
/// a stream, so readable data means nothing; only EOF / reset count.
fn peer_closed(s: &TcpStream) -> bool {
    if s.set_nonblocking(true).is_err() {
        return false;
    }
    let mut b = [0u8; 1];
    let gone = match s.peek(&mut b) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
    };
    let _ = s.set_nonblocking(false);
    gone
}

// ───────────────────────────── capture (one worker thread) ─────────────────────────────

struct Frame {
    jpeg: Vec<u8>,
    seq: u64,
    /// Monitor the frame shows (screen px) — what phone coordinates map onto.
    mon: Rect,
    w: u32,
    h: u32,
}

static LATEST: Mutex<(u64, Option<Arc<Frame>>)> = Mutex::new((0, None));
static NEW_FRAME: Condvar = Condvar::new();
static STREAMS: AtomicUsize = AtomicUsize::new(0);
static CAPTURING: AtomicBool = AtomicBool::new(false);
static QUALITY: AtomicU32 = AtomicU32::new(1);
/// Frames per second × 10, over the last second.
static FPS: AtomicU32 = AtomicU32::new(0);
/// 1 = DXGI duplication, 2 = GDI fallback (for the phone's status line).
static SRC: AtomicU32 = AtomicU32::new(0);
const SRC_NAMES: [&str; 3] = ["", "dxgi", "gdi"];

fn wait_frame(after: u64, timeout: Duration) -> Option<Arc<Frame>> {
    let g = LATEST.lock().unwrap();
    let (g, _) = NEW_FRAME.wait_timeout_while(g, timeout, |l| l.0 <= after).unwrap();
    g.1.clone().filter(|f| f.seq > after)
}

fn ensure_capture() {
    if !CAPTURING.swap(true, Ordering::SeqCst) {
        if std::thread::Builder::new().name("remote-capture".into()).spawn(capture_loop).is_err() {
            CAPTURING.store(false, Ordering::SeqCst);
        }
    }
}

/// BGR, 3 bytes per pixel, rows packed.
struct Img {
    w: u32,
    h: u32,
    px: Vec<u8>,
}

enum Source {
    Dxgi(Dxgi),
    Gdi(Gdi),
}

impl Source {
    fn mon(&self) -> Rect {
        match self {
            Source::Dxgi(d) => d.mon,
            Source::Gdi(g) => g.mon,
        }
    }
    fn grab(&mut self, max: u32) -> windows::core::Result<Option<Img>> {
        match self {
            Source::Dxgi(d) => d.grab(max),
            Source::Gdi(g) => g.grab(max),
        }
    }
}

fn capture_loop() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let wic: Option<IWICImagingFactory> = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok() };
    let mut src: Option<Source> = None;
    let mut idle = Instant::now();
    let mut times: Vec<Instant> = Vec::new();
    loop {
        if STREAMS.load(Ordering::SeqCst) == 0 {
            if idle.elapsed() > Duration::from_secs(3) {
                CAPTURING.store(false, Ordering::SeqCst);
                // A stream may have arrived between the check and the store.
                if STREAMS.load(Ordering::SeqCst) == 0 || CAPTURING.swap(true, Ordering::SeqCst) {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        idle = Instant::now();
        let started = Instant::now();
        let mon = win::monitor_under_cursor().rect;
        if src.as_ref().is_some_and(|s| s.mon() != mon) {
            src = None;
        }
        if src.is_none() {
            src = Some(match Dxgi::new(mon) {
                Ok(d) => Source::Dxgi(d),
                Err(_) => Source::Gdi(Gdi { mon, last: 0 }),
            });
            SRC.store(if matches!(src, Some(Source::Dxgi(_))) { 1 } else { 2 }, Ordering::Relaxed);
        }
        let (max, q) = quality(QUALITY.load(Ordering::Relaxed) as u8);
        let gdi = matches!(src, Some(Source::Gdi(_)));
        match src.as_mut().map(|s| s.grab(max)) {
            Some(Ok(Some(mut img))) => {
                let mut c = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut c);
                }
                if let Some(p) = cursor_in_frame((c.x, c.y), mon, img.w, img.h) {
                    draw_cursor(&mut img, p);
                }
                if let Some(jpeg) = wic.as_ref().and_then(|f| encode(f, &img, q).ok()) {
                    let mut g = LATEST.lock().unwrap();
                    g.0 += 1;
                    g.1 = Some(Arc::new(Frame { jpeg, seq: g.0, mon, w: img.w, h: img.h }));
                    drop(g);
                    NEW_FRAME.notify_all();
                    times.push(Instant::now());
                }
            }
            Some(Ok(None)) => {}
            _ => {
                src = None; // access lost (mode change, secure desktop): rebuild
                std::thread::sleep(Duration::from_millis(250));
            }
        }
        times.retain(|t| t.elapsed() < Duration::from_secs(1));
        FPS.store(times.len() as u32 * 10, Ordering::Relaxed);
        // Cap the rate (GDI has no change signal, so it gets a lower one).
        let min = Duration::from_millis(1000 / if gdi { 6 } else { MAX_FPS });
        if let Some(rest) = min.checked_sub(started.elapsed()) {
            std::thread::sleep(rest);
        }
    }
    FPS.store(0, Ordering::Relaxed);
}

/// A ring the phone can see (the real cursor isn't in duplicated frames).
fn draw_cursor(img: &mut Img, (cx, cy): (i32, i32)) {
    let r = (img.w.max(img.h) as f32 / 140.0).max(5.0);
    let ri = r.ceil() as i32 + 2;
    for dy in -ri..=ri {
        for dx in -ri..=ri {
            let (x, y) = (cx + dx, cy + dy);
            if x < 0 || y < 0 || x >= img.w as i32 || y >= img.h as i32 {
                continue;
            }
            let d = ((dx * dx + dy * dy) as f32).sqrt();
            let c = if (d - r).abs() <= 0.9 { Some(255) } else if (d - r).abs() <= 2.0 || d <= 1.5 { Some(20) } else { None };
            if let Some(v) = c {
                let i = (y as usize * img.w as usize + x as usize) * 3;
                img.px[i..i + 3].copy_from_slice(&[v, v, v]);
            }
        }
    }
}

fn encode(wic: &IWICImagingFactory, img: &Img, quality: f32) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true)?;
        let enc = wic.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())?;
        enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let (mut frame, mut props) = (None, None);
        enc.CreateNewFrame(&mut frame, &mut props)?;
        let frame: IWICBitmapFrameEncode = frame.ok_or(windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        if let Some(props) = &props {
            let name: Vec<u16> = "ImageQuality".encode_utf16().chain(Some(0)).collect();
            let bag = PROPBAG2 { pstrName: PWSTR(name.as_ptr() as *mut u16), ..Default::default() };
            let _ = props.Write(1, &bag, &VARIANT::from(quality));
        }
        frame.Initialize(props.as_ref())?;
        frame.SetSize(img.w, img.h)?;
        let mut fmt: GUID = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut fmt)?;
        frame.WritePixels(img.h, img.w * 3, &img.px)?;
        frame.Commit()?;
        enc.Commit()?;
        let mut len = 0u64;
        stream.Seek(0, STREAM_SEEK_CUR, Some(&mut len))?;
        stream.Seek(0, STREAM_SEEK_SET, None)?;
        let mut out = vec![0u8; len as usize];
        let mut read = 0u32;
        stream.Read(out.as_mut_ptr() as *mut _, len as u32, Some(&mut read)).ok()?;
        out.truncate(read as usize);
        Ok(out)
    }
}

/// Desktop duplication of one output, downscaled through a GPU mip chain.
struct Dxgi {
    mon: Rect,
    ctx: ID3D11DeviceContext,
    dev: ID3D11Device,
    dup: IDXGIOutputDuplication,
    /// Full-size copy with a mip chain (holds the last desktop image).
    mip: Option<(ID3D11Texture2D, ID3D11ShaderResourceView, u32, u32, u32)>,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    have: bool,
}

impl Dxgi {
    fn new(mon: Rect) -> windows::core::Result<Dxgi> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let mut i = 0;
            while let Ok(adapter) = factory.EnumAdapters1(i) {
                i += 1;
                let mut j = 0;
                while let Ok(output) = adapter.EnumOutputs(j) {
                    j += 1;
                    let d = output.GetDesc()?;
                    if win::rect_of(d.DesktopCoordinates) != mon {
                        continue;
                    }
                    // A turned monitor's frames come unturned: GDI reads it the right way up.
                    if ![DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_MODE_ROTATION_IDENTITY].contains(&d.Rotation) {
                        return Err(DXGI_ERROR_NOT_FOUND.into());
                    }
                    let mut dev = None;
                    let mut ctx = None;
                    D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx))?;
                    let (dev, ctx) = (dev.ok_or(windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?, ctx.ok_or(windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?);
                    let dup = output.cast::<IDXGIOutput1>()?.DuplicateOutput(&dev)?;
                    return Ok(Dxgi { mon, ctx, dev, dup, mip: None, staging: None, have: false });
                }
            }
            Err(DXGI_ERROR_NOT_FOUND.into())
        }
    }

    fn grab(&mut self, max: u32) -> windows::core::Result<Option<Img>> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res = None;
            match self.dup.AcquireNextFrame(100, &mut info, &mut res) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT && self.have => return Ok(None),
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
                Err(e) => return Err(e),
            }
            let screen_changed = info.LastPresentTime != 0 || !self.have;
            let mouse_moved = info.LastMouseUpdateTime != 0;
            let r = (|| -> windows::core::Result<()> {
                if screen_changed {
                    let tex: ID3D11Texture2D = res.as_ref().ok_or(windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?.cast()?;
                    let mut d = D3D11_TEXTURE2D_DESC::default();
                    tex.GetDesc(&mut d);
                    if self.mip.as_ref().map(|m| (m.2, m.3)) != Some((d.Width, d.Height)) {
                        let desc = D3D11_TEXTURE2D_DESC {
                            Width: d.Width,
                            Height: d.Height,
                            MipLevels: 0,
                            ArraySize: 1,
                            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                            Usage: D3D11_USAGE_DEFAULT,
                            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                            CPUAccessFlags: 0,
                            MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
                        };
                        let mut t = None;
                        self.dev.CreateTexture2D(&desc, None, Some(&mut t))?;
                        let t = t.ok_or(windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
                        let mut srv = None;
                        self.dev.CreateShaderResourceView(&t, None, Some(&mut srv))?;
                        let mut real = D3D11_TEXTURE2D_DESC::default();
                        t.GetDesc(&mut real);
                        self.mip = Some((t, srv.ok_or(windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?, d.Width, d.Height, real.MipLevels));
                    }
                    if let Some((t, srv, ..)) = &self.mip {
                        self.ctx.CopySubresourceRegion(t, 0, 0, 0, 0, &tex, 0, None);
                        self.ctx.GenerateMips(srv);
                        self.have = true;
                    }
                }
                Ok(())
            })();
            let _ = self.dup.ReleaseFrame();
            r?;
            if !(screen_changed || mouse_moved) {
                return Ok(None);
            }
            let Some((mip, _, w, h, levels)) = &self.mip else { return Ok(None) };
            let l = mip_level(*w, *h, max, *levels);
            let (sw, sh) = ((*w >> l).max(1), (*h >> l).max(1));
            if self.staging.as_ref().map(|s| (s.1, s.2)) != Some((sw, sh)) {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: sw,
                    Height: sh,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut t = None;
                self.dev.CreateTexture2D(&desc, None, Some(&mut t))?;
                self.staging = Some((t.ok_or(windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?, sw, sh));
            }
            let Some((st, ..)) = &self.staging else { return Ok(None) };
            self.ctx.CopySubresourceRegion(st, 0, 0, 0, 0, mip, l, None);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(st, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let src = std::slice::from_raw_parts(m.pData as *const u8, m.RowPitch as usize * sh as usize);
            let px = bgra_to_bgr(src, sw, sh, m.RowPitch as usize);
            self.ctx.Unmap(st, 0);
            Ok(Some(Img { w: sw, h: sh, px }))
        }
    }
}

fn bgra_to_bgr(src: &[u8], w: u32, h: u32, pitch: usize) -> Vec<u8> {
    let mut px = Vec::with_capacity(w as usize * h as usize * 3);
    for row in 0..h as usize {
        for p in src[row * pitch..row * pitch + w as usize * 4].chunks_exact(4) {
            px.extend_from_slice(&p[..3]);
        }
    }
    px
}

/// Fallback: StretchBlt the monitor into a DIB. No change signal, so a cheap hash skips
/// identical frames.
struct Gdi {
    mon: Rect,
    last: u64,
}

impl Gdi {
    fn grab(&mut self, max: u32) -> windows::core::Result<Option<Img>> {
        let (w, h) = fit(self.mon.w as u32, self.mon.h as u32, max);
        unsafe {
            let screen = GetDC(None);
            let mem = CreateCompatibleDC(screen);
            let bmi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w as i32, biHeight: -(h as i32), biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
            let mut bits = std::ptr::null_mut();
            let out = CreateDIBSection(screen, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).map(|dib| {
                let old = SelectObject(mem, dib);
                SetStretchBltMode(mem, HALFTONE);
                let _ = SetBrushOrgEx(mem, 0, 0, None);
                let ok = StretchBlt(mem, 0, 0, w as i32, h as i32, screen, self.mon.x as i32, self.mon.y as i32, self.mon.w as i32, self.mon.h as i32, SRCCOPY).as_bool();
                let px = ok.then(|| bgra_to_bgr(std::slice::from_raw_parts(bits as *const u8, w as usize * h as usize * 4), w, h, w as usize * 4));
                SelectObject(mem, old);
                let _ = DeleteObject(dib);
                px
            });
            let _ = DeleteDC(mem);
            ReleaseDC(None, screen);
            let Some(px) = out? else { return Err(windows::Win32::Foundation::E_FAIL.into()) };
            use std::hash::{Hash, Hasher};
            let mut hs = std::collections::hash_map::DefaultHasher::new();
            px.hash(&mut hs);
            let hv = hs.finish();
            // Same picture as last time: only worth a frame if the cursor may have moved.
            if std::mem::replace(&mut self.last, hv) == hv {
                return Ok(None);
            }
            Ok(Some(Img { w, h, px }))
        }
    }
}

// ───────────────────────────── input ─────────────────────────────

fn virtual_screen() -> Rect {
    unsafe { Rect::new(GetSystemMetrics(SM_XVIRTUALSCREEN) as f64, GetSystemMetrics(SM_YVIRTUALSCREEN) as f64, GetSystemMetrics(SM_CXVIRTUALSCREEN) as f64, GetSystemMetrics(SM_CYVIRTUALSCREEN) as f64) }
}

/// The monitor the phone is looking at.
fn streamed_monitor() -> Rect {
    LATEST.lock().unwrap().1.as_ref().map(|f| f.mon).unwrap_or_else(|| win::monitor_under_cursor().rect)
}

fn mouse(flags: MOUSE_EVENT_FLAGS, at: Option<(f64, f64)>, data: i32) -> INPUT {
    let (dx, dy) = at.map(|(x, y)| to_absolute(x, y, virtual_screen())).unwrap_or((0, 0));
    let flags = if at.is_some() { flags | MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK } else { flags };
    INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: data as _, dwFlags: flags, time: 0, dwExtraInfo: crate::input::NEXUS_TAG } } }
}

fn key(vk: u16, up: bool) -> INPUT {
    let mut f = if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) };
    if extended(vk) {
        f |= KEYEVENTF_EXTENDEDKEY;
    }
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
    INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: f, time: 0, dwExtraInfo: crate::input::NEXUS_TAG } } }
}

fn btn_flags(b: MBtn) -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS) {
    match b {
        MBtn::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        MBtn::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        MBtn::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    }
}

fn send(v: &[INPUT]) {
    if !v.is_empty() {
        unsafe {
            SendInput(v, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

/// Buttons the phone is holding down (a drag): let go if it disappears before its "up".
static HELD: Mutex<Vec<MBtn>> = Mutex::new(Vec::new());

fn release_held() {
    let held = std::mem::take(&mut *HELD.lock().unwrap());
    send(&held.into_iter().map(|b| mouse(btn_flags(b).1, None, 0)).collect::<Vec<_>>());
}

/// Phone input → SendInput (user-initiated from their phone).
fn inject(i: In) {
    let mon = streamed_monitor();
    let at = |p: Option<(f64, f64)>| p.map(|(x, y)| on_monitor(x, y, mon));
    match i {
        In::Move(x, y) => send(&[mouse(MOUSE_EVENT_FLAGS(0), Some(on_monitor(x, y, mon)), 0)]),
        In::Rel(dx, dy) => {
            let mut c = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut c);
            }
            let vs = virtual_screen();
            let x = (c.x as f64 + dx).clamp(vs.x, vs.x + vs.w - 1.0);
            let y = (c.y as f64 + dy).clamp(vs.y, vs.y + vs.h - 1.0);
            send(&[mouse(MOUSE_EVENT_FLAGS(0), Some((x, y)), 0)]);
        }
        In::Down(b, p) => {
            HELD.lock().unwrap().push(b);
            send(&[mouse(btn_flags(b).0, at(p), 0)]);
        }
        In::Up(b, p) => {
            HELD.lock().unwrap().retain(|h| *h != b);
            send(&[mouse(btn_flags(b).1, at(p), 0)]);
        }
        In::Click(b, n, p) => {
            let (d, u) = btn_flags(b);
            let mut v = vec![mouse(d, at(p), 0), mouse(u, None, 0)];
            if n == 2 {
                v.extend([mouse(d, None, 0), mouse(u, None, 0)]);
            }
            send(&v);
        }
        In::Scroll(dy, dx) => {
            let mut v = Vec::new();
            if dy != 0 {
                v.push(mouse(MOUSEEVENTF_WHEEL, None, dy));
            }
            if dx != 0 {
                v.push(mouse(MOUSEEVENTF_HWHEEL, None, dx));
            }
            send(&v);
        }
        In::Text(t) => send(&super::snippets::keystrokes(0, &t)),
        In::Key("lock") => lock_pc(),
        In::Key("taskview") => event::post(Event::Hotkey(crate::event::Hotkey::WinTab)),
        In::Key(k) => {
            let combo = key_combo(k);
            let mut v: Vec<INPUT> = combo.iter().map(|&vk| key(vk, false)).collect();
            v.extend(combo.iter().rev().map(|&vk| key(vk, true)));
            send(&v);
        }
    }
}

fn lock_pc() {
    use windows::core::s;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    unsafe {
        if let Ok(m) = LoadLibraryW(w!("user32.dll")) {
            if let Some(f) = GetProcAddress(m, s!("LockWorkStation")) {
                let f: unsafe extern "system" fn() -> i32 = std::mem::transmute(f);
                f();
            }
        }
    }
}

/// The lock screen / secure desktop is up (the input desktop isn't "Default").
fn pc_locked() -> bool {
    unsafe {
        let Ok(d) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(0x0001)) else { return true };
        let mut buf = [0u16; 64];
        let mut need = 0u32;
        let ok = GetUserObjectInformationW(windows::Win32::Foundation::HANDLE(d.0), UOI_NAME, Some(buf.as_mut_ptr() as *mut _), (buf.len() * 2) as u32, Some(&mut need)).is_ok();
        let _ = CloseDesktop(d);
        let name = String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)]);
        ok && !name.eq_ignore_ascii_case("Default")
    }
}

// ───────────────────────────── laptop UI ─────────────────────────────

thread_local! {
    static TOAST: RefCell<Option<Toast>> = const { RefCell::new(None) };
    static UI_CMD: Cell<bool> = const { Cell::new(false) };
}

/// Palette "Phone remote": a fresh remote token and its QR.
pub fn open() {
    let Some(base) = super::phonedrop::ensure_session() else { return };
    let rt = token();
    *SESS.lock().unwrap() = Some(Sess { tok: rt.clone(), last: Instant::now(), phone: false });
    win::set_timer(TIMER_CHECK, 2000);
    let qr = QrView::new("Phone remote", "Same Wi\u{2011}Fi \u{00B7} see and control this PC", &format!("{base}r/{rt}/"), || UI_CMD.with(|c| c.set(true)));
    show(Box::new(qr), Some(s(24.0)));
}

fn show(v: Box<dyn View>, radius: Option<f32>) {
    TOAST.with(|t| {
        let mut t = t.borrow_mut();
        if t.is_none() {
            *t = Toast::new().ok();
        }
        if let Some(t) = t.as_mut() {
            t.show_with_radius(v, radius);
        }
    });
    motion::request_frame();
}

fn phone_connected() {
    island::show(Activity { key: "remote-connected".into(), priority: 60, view: ui::view(Line::new(Some("Phone connected"))), expanded: None, duration: Some(3.0), on_click: None });
    show(Box::new(Pill::new()), None);
}

/// End the session: the remote token stops working at once and the stream closes.
fn end(why: &str) {
    if SESS.lock().unwrap().take().is_none() {
        return;
    }
    release_held();
    win::kill_timer(TIMER_CHECK);
    TOAST.with(|t| t.borrow_mut().as_mut().map(|t| t.hide()));
    NEW_FRAME.notify_all();
    island::show(Activity { key: "remote-connected".into(), priority: 60, view: ui::view(Line::new(Some(why))), expanded: None, duration: Some(3.0), on_click: None });
}

fn check() {
    let state = SESS.lock().unwrap().as_ref().map(|s| (s.phone, s.last.elapsed()));
    match state {
        None => win::kill_timer(TIMER_CHECK),
        Some((_, idle)) if idle > IDLE => end("Phone remote ended after 30 min idle"),
        Some((true, _)) if pc_locked() => end("Phone remote ended: PC locked"),
        // Its page pings every 2 s even while a finger holds still.
        Some((_, idle)) if idle > Duration::from_secs(6) => release_held(),
        _ => {}
    }
}

/// "📱 Phone connected · Stop" — always on top while a phone can control the PC.
struct Pill {
    root: ContainerVisual,
    line: Line,
    stop: Button,
    w: f32,
    h: f32,
}

impl Pill {
    fn new() -> Pill {
        let root = container();
        let line = Line::new(Some("Phone connected"));
        add(&root, &line.root());
        let (lw, lh) = line.size();
        let mut stop = Button::text("Stop", Font::semibold(12.5));
        let (bw, bh) = (s(58.0), s(26.0));
        let h = lh.max(bh);
        stop.set_rect(Rect::new((lw + s(12.0)) as f64, ((h - bh) / 2.0) as f64, bw as f64, bh as f64), bh / 2.0);
        add(&root, &stop.root);
        Pill { root, line, stop, w: lw + s(12.0) + bw, h }
    }
}

impl View for Pill {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        if self.stop.mouse(ev) && ev.kind == MouseKind::Up(Btn::Left) {
            UI_CMD.with(|c| c.set(true));
        }
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        self.line.tick(dt) | self.stop.tick(dt)
    }
    fn theme_changed(&mut self) {
        self.stop.theme_changed();
    }
}

struct Remote;

impl Plugin for Remote {
    fn name(&self) -> &'static str {
        "remote"
    }
    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Timer(TIMER_CHECK) => check(),
            Event::Mouse { win: id, ev } if TOAST.with(|t| t.borrow().as_ref().map(|t| t.id())) == Some(*id) => {
                TOAST.with(|t| t.borrow_mut().as_mut().map(|t| t.mouse(*ev)));
                motion::request_frame();
                // × on the QR or Stop on the pill: the session (and its token) ends.
                if UI_CMD.with(|c| c.replace(false)) {
                    if SESS.lock().unwrap().is_some() {
                        end("Phone remote stopped");
                    } else {
                        TOAST.with(|t| t.borrow_mut().as_mut().map(|t| t.hide()));
                    }
                }
            }
            _ => {}
        }
    }
    fn tick(&mut self, dt: f64) -> bool {
        TOAST.with(|t| t.borrow_mut().as_mut().is_some_and(|t| t.tick(dt)))
    }
    fn shutdown(&mut self) {
        *SESS.lock().unwrap() = None;
        release_held();
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Remote)
}

const NO_SESSION: &str = r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Phone remote · LumiBar</title><style>body{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;background:#000;color:#f5f7fa;font:16px/1.45 -apple-system,system-ui,Roboto,sans-serif;text-align:center;padding:24px}b{display:block;font-size:20px;margin-bottom:8px}p{color:#8b92a3;margin:0 0 20px}a{color:#aebdff}</style></head><body><div><b>Start the remote on your PC</b><p>For safety, full control starts from the PC: search for <em>Phone remote</em> and scan its QR code.</p><a href="../p/">Back to the presenter remote</a></div></body></html>"#;

const PAGE: &str = include_str!("remote.html");

/// A live remote session for the server probe (phonedrop's `phone_pages_probe`).
#[cfg(test)]
pub(super) fn test_session() -> String {
    let rt = token();
    *SESS.lock().unwrap() = Some(Sess { tok: rt.clone(), last: Instant::now(), phone: true });
    rt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_check_the_remote_token() {
        let t = Some("abcd");
        assert_eq!(parse("GET", "", "", t), Req::Entry);
        assert_eq!(parse("GET", "", "", None), Req::Entry);
        assert_eq!(parse("POST", "", "", t), Req::NotFound);
        assert_eq!(parse("GET", "abcd/", "", t), Req::Page);
        assert_eq!(parse("GET", "abce/", "", t), Req::NotFound);
        assert_eq!(parse("GET", "abcd/", "", None), Req::NotFound);
        assert_eq!(parse("GET", "abcd", "", t), Req::NotFound);
        assert_eq!(parse("GET", "/", "", Some("")), Req::NotFound);
        assert_eq!(parse("GET", "abcd/stream", "q=2", t), Req::Stream(2));
        assert_eq!(parse("GET", "abcd/stream", "q=9", t), Req::Stream(2));
        assert_eq!(parse("GET", "abcd/stream", "", t), Req::Stream(1));
        assert_eq!(parse("GET", "abcd/ping", "", t), Req::Ping);
        assert_eq!(parse("GET", "abcd/snap", "", t), Req::Snap);
        assert_eq!(parse("POST", "abcd/stop", "", t), Req::Stop);
        assert_eq!(parse("GET", "abcd/stop", "", t), Req::NotFound);
        assert_eq!(parse("POST", "abcd/in", "t=click&b=r&x=0.5&y=0.25", t), Req::Input(In::Click(MBtn::Right, 1, Some((0.5, 0.25)))));
        assert_eq!(parse("POST", "abcd/in", "t=click", t), Req::Input(In::Click(MBtn::Left, 1, None)));
        assert_eq!(parse("POST", "abcd/in", "t=click&n=2&x=2&y=-1", t), Req::Input(In::Click(MBtn::Left, 2, Some((1.0, 0.0)))));
        assert_eq!(parse("POST", "abcd/in", "t=move&x=0.1&y=0.2", t), Req::Input(In::Move(0.1, 0.2)));
        assert_eq!(parse("POST", "abcd/in", "t=move&x=NaN&y=0.2", t), Req::NotFound);
        assert_eq!(parse("POST", "abcd/in", "t=rel&dx=-3.5&dy=99999", t), Req::Input(In::Rel(-3.5, 4000.0)));
        assert_eq!(parse("POST", "abcd/in", "t=down&b=l&x=0&y=0", t), Req::Input(In::Down(MBtn::Left, Some((0.0, 0.0)))));
        assert_eq!(parse("POST", "abcd/in", "t=scroll&dy=-240", t), Req::Input(In::Scroll(-240, 0)));
        assert_eq!(parse("POST", "abcd/in", "t=text&s=h%C3%A9llo%20", t), Req::Input(In::Text("h\u{e9}llo ".into())));
        assert_eq!(parse("POST", "abcd/in", "t=text&s=", t), Req::NotFound);
        assert_eq!(parse("POST", "abcd/in", "t=key&k=copy", t), Req::Input(In::Key("copy")));
        assert_eq!(parse("POST", "abcd/in", "t=key&k=format_c", t), Req::NotFound);
        assert_eq!(parse("POST", "abcd/in", "t=nope", t), Req::NotFound);
    }

    #[test]
    fn keys_map_to_combos() {
        assert_eq!(key_combo("copy"), &[0x11, 0x43]);
        assert_eq!(key_combo("alttab"), &[0x12, 0x09]);
        assert_eq!(key_combo("desktop"), &[0x5B, 0x44]);
        assert_eq!(key_combo("lock"), &[] as &[u16]);
        assert!(extended(0x25) && extended(0x5B) && extended(0xAF) && !extended(0x43) && !extended(0x0D));
        // Every key the page can send exists.
        for k in ["enter", "backspace", "esc", "tab", "win", "alttab", "copy", "paste", "undo", "altf4", "left", "right", "up", "down", "playpause", "nexttrack", "prevtrack", "volup", "voldown", "mute", "lock", "desktop", "taskview"] {
            assert!(key_name(k).is_some(), "{k}");
            assert!(PAGE.contains(&format!("'{k}'")), "page doesn't send {k}");
        }
    }

    #[test]
    fn maps_coordinates_across_monitors() {
        // Two monitors: a 1920×1080 primary and a 2560×1440 one to its left (negative x).
        let vs = Rect::new(-2560.0, 0.0, 4480.0, 1440.0);
        let left = Rect::new(-2560.0, 0.0, 2560.0, 1440.0);
        let primary = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        assert_eq!(to_absolute(-2560.0, 0.0, vs), (0, 0));
        assert_eq!(to_absolute(1919.0, 1439.0, vs), (65535, 65535));
        let (x, y) = on_monitor(0.0, 0.0, primary);
        assert_eq!(to_absolute(x, y, vs), (((2560.0 * 65535.0 / 4479.0) as f64).round() as i32, 0));
        assert_eq!(on_monitor(1.0, 1.0, left), (-1.0, 1439.0));
        assert_eq!(on_monitor(0.5, 2.0, primary), (959.5, 1079.0));
        assert_eq!(to_absolute(-99999.0, 99999.0, vs), (0, 65535));
        // Cursor into a downscaled frame.
        assert_eq!(cursor_in_frame((960, 540), primary, 960, 540), Some((480, 270)));
        assert_eq!(cursor_in_frame((-5, 10), primary, 960, 540), None);
        assert_eq!(cursor_in_frame((-2560, 0), left, 1280, 720), Some((0, 0)));
        // Downscale choices.
        assert_eq!(mip_level(1920, 1080, 1280, 11), 1);
        assert_eq!(mip_level(1920, 1080, 1920, 11), 0);
        assert_eq!(mip_level(3840, 2160, 1280, 12), 2);
        assert_eq!(mip_level(3840, 2160, 10, 2), 1);
        assert_eq!(fit(2560, 1440, 1280), (1280, 720));
        assert_eq!(fit(800, 600, 1280), (800, 600));
    }

    #[test]
    fn draws_cursor_inside_bounds() {
        let mut img = Img { w: 40, h: 30, px: vec![128; 40 * 30 * 3] };
        draw_cursor(&mut img, (0, 0));
        draw_cursor(&mut img, (39, 29));
        assert!(img.px.iter().any(|&v| v == 255));
    }

    /// Real capture + MJPEG endpoint on this PC (no input is sent). Serves one stream on
    /// 127.0.0.1, pulls it with curl for 6 s, counts frames and measures this process's CPU.
    /// `cargo test --bin LumiBar mjpeg_probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn mjpeg_probe() {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let cpu = || unsafe {
            let (mut a, mut b, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
            let _ = GetProcessTimes(GetCurrentProcess(), &mut a, &mut b, &mut k, &mut u);
            let f = |t: FILETIME| ((t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64) as f64 / 1e7;
            f(k) + f(u)
        };
        let rt = token();
        *SESS.lock().unwrap() = Some(Sess { tok: rt.clone(), last: Instant::now(), phone: true });
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = std::io::Read::read(&mut s, &mut buf);
            stream(&mut s, 1, &rt);
        });
        let out = std::env::temp_dir().join("lumibar-mjpeg-probe.bin");
        let (c0, t0) = (cpu(), Instant::now());
        let st = std::process::Command::new("curl").args(["-s", "--max-time", "6", "-o"]).arg(&out).arg(format!("http://127.0.0.1:{port}/")).status();
        let (c1, wall) = (cpu(), t0.elapsed().as_secs_f64());
        *SESS.lock().unwrap() = None;
        NEW_FRAME.notify_all();
        let _ = srv.join();
        let data = std::fs::read(&out).unwrap_or_default();
        let _ = std::fs::remove_file(&out);
        let frames = data.windows(9).filter(|w| *w == b"--nxframe").count();
        println!("curl: {st:?} \u{00B7} {} bytes \u{00B7} {frames} frames in {wall:.1} s \u{00B7} last fps {:.1} \u{00B7} source {} \u{00B7} CPU {:.1}% of one core", data.len(), FPS.load(Ordering::Relaxed) as f64 / 10.0, SRC.load(Ordering::Relaxed), (c1 - c0) / wall * 100.0);
        assert!(frames >= 1, "no frames");
        let first = &data[data.windows(4).position(|w| w == [0xFF, 0xD8, 0xFF, 0xE0] || w == [0xFF, 0xD8, 0xFF, 0xDB] || w[..2] == [0xFF, 0xD8]).unwrap_or(0)..];
        assert_eq!(&first[..2], &[0xFF, 0xD8], "not a JPEG");
    }
}
