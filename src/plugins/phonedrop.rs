//! Phone Drop — AirDrop-style sharing with any phone, no app needed. Drop files on the island
//! (or run "Send to phone…" from search) and a QR code grows out of it; scanning it opens a
//! page served straight from this PC over Wi-Fi, where the phone can download the shared files
//! and send photos/files back (saved to Downloads\Phone Drop).
//!
//! The server is a tiny std-only HTTP/1.1 server on worker threads. Every route requires a
//! 128-bit random token in the path (constant-time compared; anything else is a plain 404). It
//! only listens while a session is active: it ends after 15 min idle, on ×, or on shutdown.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::h;
use windows::Foundation::TimeSpan;
use windows::Win32::Graphics::Direct2D::{D2D1_ANTIALIAS_MODE_ALIASED, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ROUNDED_RECT};
use windows::UI::Composition::{AnimationIterationBehavior, ContainerVisual, SpriteVisual, Visual};

use super::Plugin;
use crate::event::{self, Btn, Event, MouseEv, MouseKind};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion::{self, Rect, Spring, SpringSpec};
use crate::sheet::{self, Anchor};
use crate::theme::palette;
use crate::ui::{self, Button, Label, View};
use crate::win;

const KEY: &str = "phonedrop";
const TIMER_IDLE: usize = 0xD20F;
const IDLE: Duration = Duration::from_secs(15 * 60);
const MAX_UPLOAD: u64 = 8 << 30;
const MAX_CONN: usize = 24;
const PHONE_GLYPH: &str = "\u{E8EA}";

// ───────────────────────────── shared state ─────────────────────────────

struct SharedFile {
    path: PathBuf,
    name: String,
    size: u64,
}

#[derive(Default)]
struct Stats {
    connected: bool,
    next_id: u64,
    /// (transfer id, file index, bytes sent, bytes total)
    sending: Vec<(u64, usize, u64, u64)>,
    /// Files fully delivered at least once.
    done: BTreeSet<usize>,
    /// (transfer id, saved name, bytes received, bytes total)
    receiving: Vec<(u64, String, u64, u64)>,
    last_rx: Option<String>,
}

impl Stats {
    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
}

/// Owned by the UI-thread session and every server thread.
struct Shared {
    token: String,
    files: Mutex<Vec<SharedFile>>,
    stats: Mutex<Stats>,
    stop: AtomicBool,
    last: Mutex<Instant>,
    pinged: Mutex<Instant>,
    conns: AtomicUsize,
}

impl Shared {
    fn touch(&self) {
        *self.last.lock().unwrap() = Instant::now();
    }
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
    /// Tell the UI the status changed: throttled while bytes stream, immediate on `force`.
    fn ping(&self, force: bool) {
        let mut p = self.pinged.lock().unwrap();
        if force || p.elapsed() >= Duration::from_millis(150) {
            *p = Instant::now();
            event::run_on_ui(refresh);
        }
    }
}

struct Session {
    sh: Arc<Shared>,
    /// Where the listener is bound (the LAN address).
    addr: SocketAddr,
    url: String,
}

thread_local! {
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
    static STATUS: RefCell<String> = const { RefCell::new(String::new()) };
}

// ───────────────────────────── session (UI thread) ─────────────────────────────

/// Files dropped on the island (or picked): share them to a phone. Empty = receive only.
pub fn share(paths: Vec<String>) {
    if !super::on("phonedrop") {
        return super::say("Phone tools are off", "Turn them on in LumiBar settings \u{203A} Customize");
    }
    let add: Vec<SharedFile> = paths
        .iter()
        .filter_map(|p| {
            let m = std::fs::metadata(p).ok()?;
            if !m.is_file() {
                return None; // ponytail: folders are skipped; zip them on the fly if people ask
            }
            let path = PathBuf::from(p);
            let name = path.file_name()?.to_string_lossy().into_owned();
            Some(SharedFile { path, name, size: m.len() })
        })
        .collect();
    if !listening() {
        return;
    }
    SESSION.with(|s| {
        if let Some(s) = s.borrow().as_ref() {
            let mut resent = Vec::new();
            {
                let mut files = s.sh.files.lock().unwrap();
                for a in add {
                    match files.iter().position(|f| f.path == a.path) {
                        // Same path shared again (e.g. "To phone" rewrites selection.txt): new size, not sent yet.
                        Some(i) => {
                            files[i].size = a.size;
                            resent.push(i);
                        }
                        None => files.push(a),
                    }
                }
            }
            let mut st = s.sh.stats.lock().unwrap();
            for i in resent {
                st.done.remove(&i);
            }
            drop(st);
            s.sh.touch();
        }
    });
    refresh();
    show_live();
    open_sheet();
}

/// "Send to phone…" from search: pick files (modal dialog off the UI thread), then share.
pub fn pick_and_share() {
    std::thread::spawn(|| {
        let paths = unsafe { pick_files() };
        if !paths.is_empty() {
            event::run_on_ui(move || share(paths));
        }
    });
}

unsafe fn pick_files() -> Vec<String> {
    use windows::core::w;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, FOS_ALLOWMULTISELECT, FOS_FORCEFILESYSTEM, SIGDN_FILESYSPATH};
    let mut out = Vec::new();
    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    if let Ok(d) = CoCreateInstance::<_, IFileOpenDialog>(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) {
        let opts = d.GetOptions().unwrap_or_default();
        let _ = d.SetOptions(opts | FOS_ALLOWMULTISELECT | FOS_FORCEFILESYSTEM);
        let _ = d.SetTitle(w!("Send to phone"));
        if d.Show(None).is_ok() {
            if let Ok(items) = d.GetResults() {
                for i in 0..items.GetCount().unwrap_or(0) {
                    if let Ok(p) = items.GetItemAt(i).and_then(|it| it.GetDisplayName(SIGDN_FILESYSPATH)) {
                        if let Ok(s) = p.to_string() {
                            out.push(s);
                        }
                        CoTaskMemFree(Some(p.0 as _));
                    }
                }
            }
        }
    }
    CoUninitialize();
    out
}

/// Make sure the server is listening (no island / sheet UI) and return its base URL
/// ("http://ip:port/token/"). Used by the presenter remote, which lives under `p/`.
pub(super) fn ensure_session() -> Option<String> {
    if !listening() {
        return None;
    }
    SESSION.with(|s| s.borrow().as_ref().map(|s| {
        s.sh.touch();
        s.url.clone()
    }))
}

/// A session is running at an address this PC still has (another Wi-Fi since: start afresh).
fn listening() -> bool {
    let now = lan_ips();
    if SESSION.with(|s| s.borrow().as_ref().is_some_and(|s| !now.is_empty() && !now.iter().any(|ip| s.addr.ip() == *ip))) {
        end();
    }
    SESSION.with(|s| s.borrow().is_some()) || start()
}

fn start() -> bool {
    let Some(ip) = lan_ips().first().copied() else {
        note("Phone Drop needs Wi-Fi \u{00B7} connect to a network");
        return false;
    };
    // Only on the Wi-Fi/LAN address the QR code points at (not VPN or other interfaces).
    let Some(listener) = (47800..=47810).chain(Some(0)).find_map(|p| TcpListener::bind((ip, p)).ok()) else {
        note("Phone Drop couldn't open a network port");
        return false;
    };
    let Ok(addr) = listener.local_addr() else { return false };
    let port = addr.port();
    let token = token();
    let url = format!("http://{ip}:{port}/{token}/");
    let now = Instant::now();
    let sh = Arc::new(Shared { token, files: Mutex::new(Vec::new()), stats: Mutex::new(Stats::default()), stop: AtomicBool::new(false), last: Mutex::new(now), pinged: Mutex::new(now), conns: AtomicUsize::new(0) });
    let worker = sh.clone();
    if std::thread::Builder::new().name("phonedrop".into()).spawn(move || serve(listener, worker)).is_err() {
        return false;
    }
    SESSION.with(|s| *s.borrow_mut() = Some(Session { sh, addr, url }));
    win::set_timer(TIMER_IDLE, 30_000);
    true
}

/// Close the port and tear down the UI.
fn end() {
    let Some(s) = SESSION.with(|c| c.borrow_mut().take()) else { return };
    s.sh.stop.store(true, Ordering::SeqCst);
    // Wake the blocking accept() so the listener is dropped right away.
    let addr = s.addr;
    std::thread::spawn(move || {
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(500));
    });
    win::kill_timer(TIMER_IDLE);
    island::hide(KEY);
    sheet::close(Some(KEY));
}

fn idle_check() {
    let idle = SESSION.with(|s| {
        s.borrow().as_ref().map(|s| {
            let st = s.sh.stats.lock().unwrap();
            st.sending.is_empty() && st.receiving.is_empty() && s.sh.last.lock().unwrap().elapsed() >= IDLE
        })
    });
    if idle == Some(true) {
        end();
    }
}

/// Recompute the status line from the server state (UI thread).
fn refresh() {
    let text = SESSION.with(|s| s.borrow().as_ref().map(|s| status_text(&s.sh.stats.lock().unwrap(), s.sh.files.lock().unwrap().len())));
    if let Some(t) = text {
        STATUS.with(|c| *c.borrow_mut() = t);
        motion::request_frame();
    }
}

fn status_text(st: &Stats, n: usize) -> String {
    if !st.receiving.is_empty() {
        let (got, total) = st.receiving.iter().fold((0, 0), |a, r| (a.0 + r.2, a.1 + r.3));
        let what = if st.receiving.len() == 1 { st.receiving[0].1.clone() } else { format!("{} files", st.receiving.len()) };
        return format!("Receiving {what} \u{00B7} {}%", percent(got, total));
    }
    if !st.sending.is_empty() {
        let (sent, total) = st.sending.iter().fold((0, 0), |a, r| (a.0 + r.2, a.1 + r.3));
        let i = (st.done.len() + 1).min(n.max(1));
        return format!("Connected \u{00B7} sending {i} of {} \u{00B7} {}%", n.max(1), percent(sent, total));
    }
    if n > 0 && (0..n).all(|i| st.done.contains(&i)) {
        return "Sent \u{2713}".into();
    }
    if let Some(name) = &st.last_rx {
        return format!("Received {name} \u{2713}");
    }
    if st.connected {
        return if n == 0 { "Connected \u{00B7} ready to receive" } else { "Connected" }.into();
    }
    "Waiting for phone\u{2026}".into()
}

fn percent(a: u64, b: u64) -> u64 {
    if b == 0 {
        0
    } else {
        (a.saturating_mul(100) / b).min(100)
    }
}

fn open_sheet() {
    if SESSION.with(|s| s.borrow().is_some()) {
        sheet::open(KEY, ui::view(DropView::new()), Anchor::Island, false);
    }
}

fn show_live() {
    island::show(Activity { key: KEY.into(), priority: 30, view: ui::view(Line::new(None)), expanded: None, duration: None, on_click: Some(Rc::new(open_sheet)) });
}

fn note(text: &str) {
    island::show(Activity { key: "phonedrop-note".into(), priority: 85, view: ui::view(Line::new(Some(text))), expanded: None, duration: Some(4.0), on_click: None });
}

fn received(path: PathBuf) {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let p = path.to_string_lossy().into_owned();
    island::show(Activity {
        key: "phonedrop-rx".into(),
        priority: 85,
        view: ui::view(Line::new(Some(&format!("Received {name} from phone")))),
        expanded: None,
        duration: Some(4.0),
        on_click: Some(Rc::new(move || crate::apps::reveal_in_explorer(&p))),
    });
    refresh();
}

/// This PC's addresses a phone nearby can reach, best first.
fn lan_ips() -> Vec<Ipv4Addr> {
    // connect() on UDP only picks the outgoing interface; nothing is sent.
    let out = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).and_then(|s| s.connect(("8.8.8.8", 80)).and_then(|_| s.local_addr())).ok();
    let out = match out.map(|a| a.ip()) {
        Some(IpAddr::V4(v)) if !v.is_loopback() && !v.is_unspecified() => Some(v),
        _ => None,
    };
    let mut v = router_ips();
    if v.is_empty() {
        return out.into_iter().collect();
    }
    v.sort_by_key(|ip| Some(*ip) != out); // the outgoing one first, unless it's a VPN's
    v
}

/// Addresses of Wi-Fi / Ethernet adapters that are up and have a router: leaves out VPNs and
/// the inner networks of virtual machines, which a phone can't reach.
fn router_ips() -> Vec<Ipv4Addr> {
    use windows::Win32::NetworkManagement::IpHelper::{GetAdaptersAddresses, GAA_FLAG_INCLUDE_GATEWAYS, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, IP_ADAPTER_ADDRESSES_LH};
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
    let mut found = Vec::new();
    let mut len = 32 * 1024u32;
    let mut buf: Vec<u64> = Vec::new(); // (u64: aligned for the structs)
    unsafe {
        let mut r = 111; // ERROR_BUFFER_OVERFLOW: `len` says how much it needs
        for _ in 0..3 {
            if r == 111 {
                buf = vec![0; (len as usize).div_ceil(8)];
                r = GetAdaptersAddresses(AF_INET.0 as u32, GAA_FLAG_INCLUDE_GATEWAYS, None, Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH), &mut len);
            }
        }
        if r != 0 {
            return found;
        }
        let mut a = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !a.is_null() {
            let ad = &*a;
            a = ad.Next;
            if ad.OperStatus != IfOperStatusUp || ![IF_TYPE_IEEE80211, IF_TYPE_ETHERNET_CSMACD].contains(&ad.IfType) || ad.FirstGatewayAddress.is_null() {
                continue;
            }
            let mut u = ad.FirstUnicastAddress;
            while !u.is_null() {
                let sa = (*u).Address.lpSockaddr as *const SOCKADDR_IN;
                if !sa.is_null() && (*sa).sin_family == AF_INET {
                    found.push(Ipv4Addr::from((*sa).sin_addr.S_un.S_addr.to_ne_bytes()));
                }
                u = (*u).Next;
            }
        }
    }
    found
}

pub(super) fn token() -> String {
    let mut b = [0u8; 16];
    if !os_random(&mut b) {
        // Fallback: SipHash keyed by std's OS-seeded per-process keys.
        use std::hash::{BuildHasher, Hasher};
        for (i, chunk) in b.chunks_mut(8).enumerate() {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_usize(i);
            h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
            chunk.copy_from_slice(&h.finish().to_le_bytes());
        }
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn os_random(buf: &mut [u8]) -> bool {
    use windows::core::{s, w};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    unsafe {
        let Ok(m) = LoadLibraryW(w!("bcryptprimitives.dll")) else { return false };
        let Some(f) = GetProcAddress(m, s!("ProcessPrng")) else { return false };
        let f: unsafe extern "system" fn(*mut u8, usize) -> i32 = std::mem::transmute(f);
        f(buf.as_mut_ptr(), buf.len()) != 0
    }
}

fn seen_marker() -> PathBuf {
    crate::install::data_root("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")).join(crate::DATA_DIR).join("phonedrop.seen")
}

fn rx_dir() -> PathBuf {
    let downloads = super::notify::known_folder(&windows::Win32::UI::Shell::FOLDERID_Downloads);
    downloads.unwrap_or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")).join("Downloads")).join("Phone Drop")
}

// ───────────────────────────── HTTP server (worker threads) ─────────────────────────────

fn serve(listener: TcpListener, sh: Arc<Shared>) {
    for conn in listener.incoming() {
        if sh.stopped() {
            break;
        }
        let Ok(stream) = conn else { continue };
        if sh.conns.fetch_add(1, Ordering::SeqCst) >= MAX_CONN {
            sh.conns.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let w = sh.clone();
        let spawned = std::thread::Builder::new().spawn(move || {
            handle(stream, &w);
            w.conns.fetch_sub(1, Ordering::SeqCst);
        });
        if spawned.is_err() {
            sh.conns.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

struct Request {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, k: &str) -> Option<&str> {
        self.headers.iter().find(|h| h.0 == k).map(|h| h.1.as_str())
    }
}

fn parse_request(head: &str) -> Option<Request> {
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_string();
    let target = first.next()?.to_string();
    let version = first.next()?;
    if method.is_empty() || !target.starts_with('/') || !version.starts_with("HTTP/1.") || first.next().is_some() {
        return None;
    }
    let mut headers = Vec::new();
    for l in lines {
        let (k, v) = l.split_once(':')?;
        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
    }
    Some(Request { method, target, headers })
}

#[derive(Debug, PartialEq)]
enum Route {
    Page,
    Redirect,
    File(usize),
    Upload,
    /// `/token/p/<rest>`: the presenter remote.
    Presenter(String),
    /// `/token/r/<rest>`: the phone remote (its own second token inside).
    Remote(String),
    NotFound,
}

pub(super) fn token_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn route(path: &str, token: &str) -> Route {
    let Some(p) = path.strip_prefix('/') else { return Route::NotFound };
    let (t, rest) = match p.split_once('/') {
        Some((t, r)) => (t, Some(r)),
        None => (p, None),
    };
    if !token_eq(t.as_bytes(), token.as_bytes()) {
        return Route::NotFound;
    }
    match rest {
        None => Route::Redirect,
        Some("") => Route::Page,
        Some("up") => Route::Upload,
        Some(r) if r.starts_with("p/") => Route::Presenter(r[2..].to_string()),
        Some(r) if r.starts_with("r/") => Route::Remote(r[2..].to_string()),
        Some(r) => r.strip_prefix("f/").and_then(|n| n.parse().ok()).map_or(Route::NotFound, Route::File),
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn handle(mut s: TcpStream, sh: &Shared) {
    let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(30)));
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = find(&buf, b"\r\n\r\n") {
            break i;
        }
        if buf.len() > 16 * 1024 {
            return;
        }
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    if sh.stopped() {
        return;
    }
    let Some(req) = std::str::from_utf8(&buf[..head_end]).ok().and_then(parse_request) else {
        respond(&mut s, "400 Bad Request", "text/plain; charset=utf-8", &[], b"Bad request");
        return;
    };
    let rest = buf[head_end + 4..].to_vec();
    let (path, query) = req.target.split_once('?').unwrap_or((req.target.as_str(), ""));
    let get = req.method == "GET";
    match route(path, &sh.token) {
        Route::Page if get => {
            sh.touch();
            mark_connected(sh);
            page(&mut s, sh);
        }
        Route::Redirect if get => {
            let loc = format!("/{}/", sh.token);
            let _ = write_head(&mut s, "302 Found", &[("Location", &loc)], 0);
        }
        Route::File(i) if get || req.method == "HEAD" => {
            sh.touch();
            send_file(&mut s, sh, i, req.header("range"), !get);
        }
        Route::Upload if req.method == "POST" => {
            sh.touch();
            upload(&mut s, sh, query, &req, &rest);
        }
        Route::Remote(sub) => {
            sh.touch();
            super::remote::handle(&mut s, &req.method, &sub, query);
        }
        Route::Presenter(sub) => {
            sh.touch();
            super::presenter::handle(&mut s, &req.method, &sub, query);
        }
        _ => respond(&mut s, "404 Not Found", "text/plain; charset=utf-8", &[], b"Not found"),
    }
}

/// The caller's own `Cache-Control`, if it passes one, replaces the default `no-store`.
pub(super) fn write_head(s: &mut TcpStream, status: &str, extra: &[(&str, &str)], len: u64) -> std::io::Result<()> {
    let cache = if extra.iter().any(|(k, _)| k.eq_ignore_ascii_case("cache-control")) { "" } else { "Cache-Control: no-store\r\n" };
    let mut h = format!("HTTP/1.1 {status}\r\nContent-Length: {len}\r\nConnection: close\r\n{cache}X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n");
    for (k, v) in extra {
        h.push_str(&format!("{k}: {v}\r\n"));
    }
    h.push_str("\r\n");
    s.write_all(h.as_bytes())
}

pub(super) fn respond(s: &mut TcpStream, status: &str, ctype: &str, extra: &[(&str, &str)], body: &[u8]) {
    let mut headers = vec![("Content-Type", ctype)];
    headers.extend_from_slice(extra);
    let _ = write_head(s, status, &headers, body.len() as u64).and_then(|_| s.write_all(body));
}

fn mark_connected(sh: &Shared) {
    let first = !std::mem::replace(&mut sh.stats.lock().unwrap().connected, true);
    if first {
        let _ = std::fs::write(seen_marker(), b"1");
        sh.ping(true);
    }
}

fn page(s: &mut TcpStream, sh: &Shared) {
    let files: Vec<serde_json::Value> = sh.files.lock().unwrap().iter().map(|f| serde_json::json!({ "name": f.name, "size": f.size })).collect();
    // `<` escaped so no file name can close the script element.
    let json = serde_json::to_string(&files).unwrap_or_else(|_| "[]".into()).replace('<', "\\u003c");
    let html = PAGE.replace("__FILES__", &json);
    let csp = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'";
    respond(s, "200 OK", "text/html; charset=utf-8", &[("Content-Security-Policy", csp)], html.as_bytes());
}

#[derive(Debug, PartialEq)]
enum RangeReq {
    /// No usable range: send the whole file.
    Ignore,
    /// Unsatisfiable (416).
    Bad,
    /// Inclusive byte range.
    Part(u64, u64),
}

fn parse_range(h: &str, len: u64) -> RangeReq {
    let Some(spec) = h.trim().strip_prefix("bytes=") else { return RangeReq::Ignore };
    if spec.contains(',') {
        return RangeReq::Ignore; // multi-range: just send everything
    }
    let Some((a, b)) = spec.trim().split_once('-') else { return RangeReq::Ignore };
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() {
        let Ok(n) = b.parse::<u64>() else { return RangeReq::Ignore };
        if n == 0 || len == 0 {
            return RangeReq::Bad;
        }
        return RangeReq::Part(len - n.min(len), len - 1);
    }
    let Ok(start) = a.parse::<u64>() else { return RangeReq::Ignore };
    let end = if b.is_empty() {
        len.saturating_sub(1)
    } else {
        match b.parse::<u64>() {
            Ok(e) if e >= start => e.min(len.saturating_sub(1)),
            _ => return RangeReq::Ignore,
        }
    };
    if start >= len {
        return RangeReq::Bad;
    }
    RangeReq::Part(start, end)
}

fn disposition(name: &str) -> String {
    let ascii: String = name.chars().map(|c| if c.is_ascii() && !c.is_ascii_control() && c != '"' && c != '\\' { c } else { '_' }).collect();
    let enc: String = name.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{enc}")
}

fn content_type(name: &str) -> &'static str {
    match name.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn send_file(s: &mut TcpStream, sh: &Shared, i: usize, range: Option<&str>, head_only: bool) {
    let Some((path, name)) = sh.files.lock().unwrap().get(i).map(|f| (f.path.clone(), f.name.clone())) else {
        respond(s, "404 Not Found", "text/plain; charset=utf-8", &[], b"Not found");
        return;
    };
    let Ok(mut file) = File::open(&path) else {
        respond(s, "404 Not Found", "text/plain; charset=utf-8", &[], b"Not found");
        return;
    };
    mark_connected(sh);
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let (partial, start, end) = match range.map(|r| parse_range(r, len)) {
        None | Some(RangeReq::Ignore) => (false, 0, len),
        Some(RangeReq::Part(a, b)) => (true, a, b + 1),
        Some(RangeReq::Bad) => {
            let cr = format!("bytes */{len}");
            let _ = write_head(s, "416 Range Not Satisfiable", &[("Content-Range", &cr)], 0);
            return;
        }
    };
    let (disp, cr) = (disposition(&name), format!("bytes {}-{}/{len}", start, end.saturating_sub(1)));
    let mut extra = vec![("Content-Type", content_type(&name)), ("Content-Disposition", disp.as_str()), ("Accept-Ranges", "bytes")];
    if partial {
        extra.push(("Content-Range", &cr));
    }
    let status = if partial { "206 Partial Content" } else { "200 OK" };
    if write_head(s, status, &extra, end - start).is_err() || head_only || file.seek(SeekFrom::Start(start)).is_err() {
        return;
    }
    let id = {
        let mut st = sh.stats.lock().unwrap();
        let id = st.id();
        st.sending.push((id, i, 0, end - start));
        id
    };
    sh.ping(true);
    let (mut left, mut sent, mut ok) = (end - start, 0u64, true);
    let mut buf = vec![0u8; 64 * 1024];
    while left > 0 {
        if sh.stopped() {
            ok = false;
            break;
        }
        let want = left.min(buf.len() as u64) as usize;
        let n = match file.read(&mut buf[..want]) {
            Ok(0) | Err(_) => {
                ok = false;
                break;
            }
            Ok(n) => n,
        };
        if s.write_all(&buf[..n]).is_err() {
            ok = false;
            break;
        }
        left -= n as u64;
        sent += n as u64;
        sh.touch();
        if let Some(e) = sh.stats.lock().unwrap().sending.iter_mut().find(|e| e.0 == id) {
            e.2 = sent;
        }
        sh.ping(false);
    }
    {
        let mut st = sh.stats.lock().unwrap();
        st.sending.retain(|e| e.0 != id);
        if ok && end == len {
            st.done.insert(i);
        }
    }
    sh.ping(true);
}

fn upload(s: &mut TcpStream, sh: &Shared, query: &str, req: &Request, rest: &[u8]) {
    let text = "text/plain; charset=utf-8";
    let Some(len) = req.header("content-length").and_then(|v| v.parse::<u64>().ok()) else {
        respond(s, "411 Length Required", text, &[], b"Length required");
        return;
    };
    if len > MAX_UPLOAD {
        respond(s, "413 Payload Too Large", text, &[], b"Too large");
        return;
    }
    let name = sanitize(&url_decode(&query_param(query, "name").unwrap_or_default()));
    let dir = rx_dir();
    let created = std::fs::create_dir_all(&dir).ok().and_then(|_| create_unique(&dir, &name));
    let Some((path, mut file)) = created else {
        respond(s, "500 Internal Server Error", text, &[], b"Can't save");
        return;
    };
    mark_connected(sh);
    let shown = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let id = {
        let mut st = sh.stats.lock().unwrap();
        let id = st.id();
        st.receiving.push((id, shown.clone(), 0, len));
        id
    };
    sh.ping(true);
    let first = &rest[..rest.len().min(len.min(usize::MAX as u64) as usize)];
    let mut ok = file.write_all(first).is_ok();
    let mut got = first.len() as u64;
    let mut buf = vec![0u8; 64 * 1024];
    while ok && got < len {
        if sh.stopped() {
            ok = false;
            break;
        }
        let want = (len - got).min(buf.len() as u64) as usize;
        match s.read(&mut buf[..want]) {
            Ok(0) | Err(_) => ok = false,
            Ok(n) => {
                ok = file.write_all(&buf[..n]).is_ok();
                got += n as u64;
                sh.touch();
                if let Some(e) = sh.stats.lock().unwrap().receiving.iter_mut().find(|e| e.0 == id) {
                    e.2 = got;
                }
                sh.ping(false);
            }
        }
    }
    ok = ok && file.flush().is_ok();
    drop(file);
    {
        let mut st = sh.stats.lock().unwrap();
        st.receiving.retain(|e| e.0 != id);
        if ok {
            st.last_rx = Some(shown);
        }
    }
    if ok {
        respond(s, "200 OK", "application/json", &[], b"{\"ok\":true}");
        event::run_on_ui(move || received(path));
    } else {
        // Short body / cancelled: never leave a truncated file behind.
        let _ = std::fs::remove_file(&path);
        respond(s, "400 Bad Request", text, &[], b"Upload incomplete");
    }
    sh.ping(true);
}

pub(super) fn query_param(q: &str, key: &str) -> Option<String> {
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (url_decode(k) == key).then(|| v.to_string())
    })
}

pub(super) fn url_decode(s: &str) -> String {
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < b.len() => match (hex(b[i + 1]), hex(b[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push(h * 16 + l);
                    i += 3;
                }
                _ => {
                    out.push(b'%');
                    i += 1;
                }
            },
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// A file name the phone sent, made safe to create inside the drop folder.
fn sanitize(raw: &str) -> String {
    let base = raw.rsplit(|c| c == '/' || c == '\\').next().unwrap_or("");
    let mut s: String = base.chars().filter(|c| !c.is_control() && !"<>:\"|?*".contains(*c)).collect();
    s = s.trim().trim_end_matches(['.', ' ']).to_string();
    if s.chars().count() > 180 {
        let (stem, ext) = split_ext(&s);
        let ext = if ext.chars().count() <= 16 { ext } else { "" };
        s = stem.chars().take(180 - ext.chars().count()).collect::<String>() + ext;
    }
    if s.is_empty() {
        return "file".into();
    }
    let stem = s.split('.').next().unwrap_or("").trim().to_ascii_uppercase();
    let b = stem.as_bytes();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str()) || ((stem.starts_with("COM") || stem.starts_with("LPT")) && b.len() == 4 && (b'1'..=b'9').contains(&b[3]));
    if reserved {
        s.insert(0, '_');
    }
    s
}

/// "name.ext", "name (2).ext", "name (3).ext", …
fn numbered(name: &str, k: u32) -> String {
    if k <= 1 {
        return name.to_string();
    }
    let (stem, ext) = split_ext(name);
    format!("{stem} ({k}){ext}")
}

fn create_unique(dir: &Path, name: &str) -> Option<(PathBuf, File)> {
    for k in 1..1000 {
        let p = dir.join(numbered(name, k));
        match OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(f) => return Some((p, f)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

const PAGE: &str = r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover"><title>Phone Drop · LumiBar</title>
<style>
:root{color-scheme:dark}*{box-sizing:border-box}
body{margin:0;min-height:100vh;font:16px/1.4 -apple-system,system-ui,"Segoe UI",Roboto,sans-serif;color:#f4f6fb;background:radial-gradient(120% 80% at 15% 0%,#2b3c80 0%,transparent 60%),radial-gradient(100% 70% at 100% 100%,#5a2a7a 0%,transparent 55%),#0b0d14;background-attachment:fixed;padding:22px 16px 40px}
h1{font-size:24px;margin:6px 4px 2px;font-weight:650;letter-spacing:-.01em}
.sub{color:#aab0c4;margin:0 4px 18px;font-size:14px}
.card{background:rgba(255,255,255,.07);border:1px solid rgba(255,255,255,.13);border-radius:22px;padding:14px;margin-bottom:16px;backdrop-filter:blur(24px);-webkit-backdrop-filter:blur(24px);box-shadow:0 10px 40px rgba(0,0,0,.35)}
h2{font-size:12px;letter-spacing:.08em;text-transform:uppercase;color:#aab0c4;margin:2px 6px 8px;font-weight:600}
.row{display:flex;align-items:center;gap:12px;padding:10px 6px;border-top:1px solid rgba(255,255,255,.07)}
.row:first-of-type{border-top:0}
.name{flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.size{color:#aab0c4;font-size:13px;white-space:nowrap}
.btn{border:0;border-radius:999px;padding:10px 16px;font-size:15px;font-weight:600;color:#fff;background:linear-gradient(135deg,#4f7cff,#8b5cf6);text-decoration:none;white-space:nowrap;cursor:pointer}
.big{display:block;text-align:center;padding:14px;margin-top:8px}
.bar{height:4px;border-radius:2px;background:rgba(255,255,255,.12);overflow:hidden;margin-top:6px}
.bar i{display:block;height:100%;width:0;background:linear-gradient(90deg,#4f7cff,#a78bfa);transition:width .15s}
.ok{color:#5ee69a;font-weight:700}.bad{color:#ff8a8a}
.empty{color:#aab0c4;padding:4px 6px 8px;font-size:14px}
</style></head><body>
<h1>Phone Drop</h1><p class="sub">Connected to your PC over Wi&#8209;Fi</p>
<div class="card" id="dl"><h2>From your PC</h2></div>
<div class="card"><h2>Send to your PC</h2><div id="ul"></div>
<label class="btn big">Choose photos &amp; files<input id="pick" type="file" multiple hidden></label></div>
<script>
const files=__FILES__;
const fmt=n=>n<1024?n+' B':n<1048576?Math.round(n/1024)+' KB':n<1073741824?(n/1048576).toFixed(1)+' MB':(n/1073741824).toFixed(2)+' GB';
function el(t,c,txt){const e=document.createElement(t);if(c)e.className=c;if(txt!=null)e.textContent=txt;return e}
const dl=document.getElementById('dl');
if(!files.length)dl.appendChild(el('div','empty','Nothing shared yet. Drop files on the island on your PC.'));
files.forEach((f,i)=>{const r=el('div','row');const a=el('a','btn','Download');a.href='f/'+i;a.setAttribute('download',f.name);r.append(el('div','name',f.name),el('span','size',fmt(f.size)),a);dl.appendChild(r)});
const ul=document.getElementById('ul'),pick=document.getElementById('pick');let queue=[],busy=false;
pick.onchange=()=>{for(const f of pick.files){const r=el('div','row'),box=el('div','name'),bar=el('div','bar'),fill=el('i'),st=el('span','size',fmt(f.size));bar.append(fill);box.append(el('div',null,f.name),bar);r.append(box,st);ul.appendChild(r);queue.push({f,fill,st})}pick.value='';next()};
function next(){if(busy||!queue.length)return;busy=true;const j=queue.shift(),x=new XMLHttpRequest();
x.open('POST','up?name='+encodeURIComponent(j.f.name));
x.upload.onprogress=e=>{if(e.lengthComputable){const p=e.loaded/e.total*100;j.fill.style.width=p+'%';j.st.textContent=Math.round(p)+'%'}};
const done=ok=>{j.st.textContent=ok?'\u2713':'Failed';j.st.className='size '+(ok?'ok':'bad');if(ok)j.fill.style.width='100%';busy=false;next()};
x.onload=()=>done(x.status==200);x.onerror=()=>done(false);x.send(j.f)}
</script></body></html>"#;

// ───────────────────────────── views ─────────────────────────────

/// Island line: a phone glyph + text. `None` = live status (follows the session status).
pub(super) struct Line {
    root: ContainerVisual,
    glyph: Label,
    label: Label,
    live: bool,
}

impl Line {
    pub(super) fn new(text: Option<&str>) -> Line {
        let p = palette();
        let root = container();
        let ch = island::content_height();
        let glyph = Label::new(PHONE_GLYPH, Font::icon(13.0), p.accent, 40.0);
        let initial = text.map(String::from).unwrap_or_else(|| STATUS.with(|c| c.borrow().clone()));
        let label = Label::new(&initial, Font::semibold(13.0), p.text, s(300.0));
        add(&root, &glyph.visual);
        add(&root, &label.visual);
        glyph.pos(0.0, (ch - glyph.h) / 2.0);
        label.pos(glyph.w + s(8.0), (ch - label.h) / 2.0);
        Line { root, glyph, label, live: text.is_none() }
    }
}

impl View for Line {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.glyph.w + s(8.0) + self.label.w, island::content_height())
    }
    fn tick(&mut self, _dt: f64) -> bool {
        if self.live {
            let cur = STATUS.with(|c| c.borrow().clone());
            if cur != self.label.text() {
                self.label.set_text(&cur);
                self.label.pos(self.glyph.w + s(8.0), (island::content_height() - self.label.h) / 2.0);
            }
        }
        false
    }
}

/// The sheet: QR card, instructions, and a status line that morphs as the transfer goes.
struct DropView {
    root: ContainerVisual,
    _labels: Vec<Label>,
    status: Label,
    status_y: f32,
    pop: Spring,
    close: Button,
    card: SpriteVisual,
    _card_surf: Option<Surface>,
    glow: SpriteVisual,
    _glow_src: Option<Shadow>,
    card_size: f32,
    grow: Spring,
    w: f32,
    h: f32,
}

impl DropView {
    fn new() -> DropView {
        let p = palette();
        let root = container();
        let (url, names) = SESSION.with(|s| s.borrow().as_ref().map(|s| (s.url.clone(), s.sh.files.lock().unwrap().iter().map(|f| f.name.clone()).collect::<Vec<_>>()))).unwrap_or_default();
        let (w, pad) = (s(340.0), s(18.0));
        let mut labels = Vec::new();
        let mut y = pad;

        let title = Label::new("Phone Drop", Font::semibold(15.0), p.text, 200.0);
        title.pos(pad, y);
        add(&root, &title.visual);
        labels.push(title);
        let mut close = Button::glyph("\u{E711}", 11.0);
        close.set_rect(Rect::new((w - pad) as f64 - sd(24.0), (y as f64) - sd(4.0), sd(28.0), sd(28.0)), s(14.0));
        add(&root, &close.root);
        y += s(38.0);

        let (card, surf, size) = qr_card(&url, s(196.0));
        let (cx, cy) = (((w - size) / 2.0).round(), y.round());
        let glow_src = Shadow::tinted(s(16.0), s(30.0), 0.0, 0.6, p.accent).ok();
        let glow = sprite();
        if let Some(g) = &glow_src {
            let _ = glow.SetBrush(&g.brush);
            let m = g.margin();
            glow.frame(cx - m, cy - m, size + 2.0 * m, size + 2.0 * m);
        }
        add(&root, &glow);
        breathe(&glow);
        card.pos(cx, cy);
        add(&root, &card);
        y += size + s(16.0);

        let mut centered = |text: &str, font: Font, color, y: f32| {
            let l = Label::new(text, font, color, w - pad * 2.0);
            l.pos(((w - l.w) / 2.0).round(), y);
            add(&root, &l.visual);
            let h = l.h;
            labels.push(l);
            h
        };
        y += centered("Scan with your phone camera", Font::semibold(13.5), p.text, y) + s(4.0);
        let files_line = match names.len() {
            0 => "Receive photos & files from your phone".to_string(),
            1 => names[0].clone(),
            k => format!("{k} files \u{00B7} {}", names.join(", ")),
        };
        y += centered(&files_line, Font::text(12.5), p.subtext, y) + s(2.0);
        y += centered(&url, Font::text(11.0), with_alpha(p.subtext, 0.75), y) + s(12.0);

        let status = Label::new(&STATUS.with(|c| c.borrow().clone()), Font::semibold(13.0), p.text, w - pad * 2.0);
        add(&root, &status.visual);
        let status_y = y;
        y += status.h + s(6.0);
        if !seen_marker().exists() {
            y += centered("If Windows asks, allow on Private networks", Font::text(11.5), p.subtext, y) + s(2.0);
        }
        y += pad - s(4.0);

        let mut grow = Spring::new(0.92, SpringSpec { response: 0.5, damping: 0.62 });
        grow.set(1.0);
        let mut pop = Spring::new(1.0, motion::SNAPPY);
        pop.snap(1.0);
        motion::request_frame();
        let v = DropView { root, _labels: labels, status, status_y, pop, close, card, _card_surf: surf, glow, _glow_src: glow_src, card_size: size, grow, w, h: y };
        v.place_status();
        v
    }

    fn place_status(&self) {
        let o = self.pop.get().clamp(0.0, 1.0) as f32;
        self.status.pos(((self.w - self.status.w) / 2.0).round(), self.status_y + (1.0 - o) * s(6.0));
        self.status.visual.opacity(o);
    }
}

/// The QR code for `url` on a white rounded card about `target` px wide, with a 4-module quiet
/// zone and modules snapped to whole pixels. Returns (card, its surface — keep it alive, size).
pub(super) fn qr_card(url: &str, target: f32) -> (SpriteVisual, Option<Surface>, f32) {
    let qr = qrcode::QrCode::with_error_correction_level(url.as_bytes(), qrcode::EcLevel::M).ok();
    let (n, dark) = qr.map(|q| (q.width(), q.to_colors().into_iter().map(|c| c == qrcode::Color::Dark).collect::<Vec<_>>())).unwrap_or((0, Vec::new()));
    let quiet = 4usize;
    let module = (target / (n + quiet * 2).max(1) as f32).floor().max(2.0);
    let size = module * (n + quiet * 2) as f32;
    let mut surf = Surface::new(size, size).ok();
    if let Some(sf) = surf.as_mut() {
        let _ = sf.draw(size, size, |dc| unsafe {
            let r = s(16.0);
            dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rectf(0.0, 0.0, size, size), radiusX: r, radiusY: r }, &brush(dc, rgba(255, 255, 255, 255)));
            dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_ALIASED);
            let ink = brush(dc, rgba(14, 16, 24, 255));
            for (k, _) in dark.iter().enumerate().filter(|(_, d)| **d) {
                let (mx, my) = ((quiet + k % n) as f32 * module, (quiet + k / n) as f32 * module);
                dc.FillRectangle(&rectf(mx, my, module, module), &ink);
            }
            dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        });
    }
    let card = surf.as_ref().map(|sf| sf.sprite()).unwrap_or_else(sprite);
    (card, surf, size)
}

/// Soft breathing glow (compositor keyframes — no CPU).
fn breathe(v: &SpriteVisual) {
    if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
        let _ = a.InsertKeyFrame(0.0, 0.55);
        let _ = a.InsertKeyFrame(0.5, 1.0);
        let _ = a.InsertKeyFrame(1.0, 0.55);
        let _ = a.SetDuration(TimeSpan { Duration: 32_000_000 });
        let _ = a.SetIterationBehavior(AnimationIterationBehavior::Forever);
        let _ = v.StartAnimation(h!("Opacity"), &a);
    }
}

impl View for DropView {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        if self.close.mouse(ev) && ev.kind == MouseKind::Up(Btn::Left) {
            end();
        }
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        let mut m = self.close.tick(dt);
        let cur = STATUS.with(|c| c.borrow().clone());
        if cur != self.status.text() {
            self.status.set_text(&cur);
            self.pop.snap(0.0);
            self.pop.set(1.0);
        }
        m |= self.pop.step(dt);
        self.place_status();
        m |= self.grow.step(dt);
        let (g, c) = (self.grow.f(), self.card_size / 2.0);
        self.card.scale_about(g, c, c);
        let gm = self._glow_src.as_ref().map(|s| s.margin()).unwrap_or(0.0);
        self.glow.scale_about(g, c + gm, c + gm);
        m
    }
    fn theme_changed(&mut self) {
        self.close.theme_changed();
    }
}

// ───────────────────────────── plugin ─────────────────────────────

struct PhoneDrop;

impl Plugin for PhoneDrop {
    fn name(&self) -> &'static str {
        "phonedrop"
    }
    fn event(&mut self, ev: &Event) {
        if let Event::Timer(id) = ev {
            if *id == TIMER_IDLE {
                idle_check();
            }
        }
    }
    fn shutdown(&mut self) {
        end();
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(PhoneDrop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_head_respects_caller_cache_control() {
        let l = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (mut srv, _) = l.accept().unwrap();
        write_head(&mut srv, "200 OK", &[("Cache-Control", "private, max-age=60")], 0).unwrap();
        drop(srv);
        let mut out = String::new();
        std::io::Read::read_to_string(&mut c, &mut out).unwrap();
        let cc: Vec<&str> = out.lines().filter(|l| l.to_ascii_lowercase().starts_with("cache-control:")).collect();
        assert_eq!(cc, ["Cache-Control: private, max-age=60"]);
    }

    #[test]
    fn token_routes_and_rejects() {
        let t = "0123456789abcdef0123456789abcdef";
        assert!(token_eq(t.as_bytes(), t.as_bytes()));
        assert!(!token_eq(b"0123456789abcdef0123456789abcdee", t.as_bytes()));
        assert!(!token_eq(b"0123", t.as_bytes()));
        assert_eq!(route(&format!("/{t}/"), t), Route::Page);
        assert_eq!(route(&format!("/{t}"), t), Route::Redirect);
        assert_eq!(route(&format!("/{t}/f/2"), t), Route::File(2));
        assert_eq!(route(&format!("/{t}/up"), t), Route::Upload);
        assert_eq!(route(&format!("/{t}/p/"), t), Route::Presenter(String::new()));
        assert_eq!(route(&format!("/{t}/p/thumb/3"), t), Route::Presenter("thumb/3".into()));
        assert_eq!(route("/wrong/p/state", t), Route::NotFound);
        assert_eq!(route(&format!("/{t}/r/abc/stream"), t), Route::Remote("abc/stream".into()));
        assert_eq!(route("/wrong/r/abc/stream", t), Route::NotFound);
        assert_eq!(route(&format!("/{t}/f/x"), t), Route::NotFound);
        assert_eq!(route("/wrong/f/0", t), Route::NotFound);
        assert_eq!(route("/", t), Route::NotFound);
        assert_eq!(route("/favicon.ico", t), Route::NotFound);
    }

    #[test]
    fn filenames_are_made_safe() {
        assert_eq!(sanitize("photo.jpg"), "photo.jpg");
        assert_eq!(sanitize("../../Windows/evil.exe"), "evil.exe");
        assert_eq!(sanitize("C:\\x\\a\u{0}b?.txt"), "ab.txt");
        assert_eq!(sanitize(".."), "file");
        assert_eq!(sanitize("  name.  "), "name");
        assert_eq!(sanitize("CON.txt"), "_CON.txt");
        assert_eq!(sanitize("com1"), "_com1");
        assert_eq!(sanitize("COM0.txt"), "COM0.txt");
        assert_eq!(sanitize(""), "file");
        let long = format!("{}.jpg", "a".repeat(400));
        let s = sanitize(&long);
        assert_eq!(s.chars().count(), 180);
        assert!(s.ends_with(".jpg"));
        assert_eq!(numbered("IMG.jpg", 1), "IMG.jpg");
        assert_eq!(numbered("IMG.jpg", 2), "IMG (2).jpg");
        assert_eq!(numbered("README", 3), "README (3)");
    }

    #[test]
    fn parses_requests() {
        let r = parse_request("GET /abc/f/1?x=1 HTTP/1.1\r\nHost: 1.2.3.4\r\nRange: bytes=0-9").unwrap();
        assert_eq!(r.method, "GET");
        assert_eq!(r.target, "/abc/f/1?x=1");
        assert_eq!(r.header("range"), Some("bytes=0-9"));
        assert_eq!(r.header("host"), Some("1.2.3.4"));
        assert!(parse_request("GET abc HTTP/1.1").is_none());
        assert!(parse_request("GET /a HTTP/2").is_none());
        assert!(parse_request("GET /a HTTP/1.1\r\nbroken header").is_none());
        assert!(parse_request("").is_none());
    }

    #[test]
    fn parses_ranges() {
        assert_eq!(parse_range("bytes=0-9", 100), RangeReq::Part(0, 9));
        assert_eq!(parse_range("bytes=90-", 100), RangeReq::Part(90, 99));
        assert_eq!(parse_range("bytes=-10", 100), RangeReq::Part(90, 99));
        assert_eq!(parse_range("bytes=-500", 100), RangeReq::Part(0, 99));
        assert_eq!(parse_range("bytes=50-500", 100), RangeReq::Part(50, 99));
        assert_eq!(parse_range("bytes=100-", 100), RangeReq::Bad);
        assert_eq!(parse_range("bytes=-0", 100), RangeReq::Bad);
        assert_eq!(parse_range("bytes=9-3", 100), RangeReq::Ignore);
        assert_eq!(parse_range("bytes=0-1,5-6", 100), RangeReq::Ignore);
        assert_eq!(parse_range("items=0-1", 100), RangeReq::Ignore);
    }

    #[test]
    fn decodes_urls() {
        assert_eq!(url_decode("a%20b+c"), "a b c");
        assert_eq!(url_decode("%E2%9C%93.jpg"), "\u{2713}.jpg");
        assert_eq!(url_decode("100%"), "100%");
        assert_eq!(url_decode("%4"), "%4");
        assert_eq!(url_decode("%zz"), "%zz");
        assert_eq!(query_param("x=1&name=IMG%201.jpg", "name").as_deref(), Some("IMG%201.jpg"));
        assert_eq!(query_param("x=1", "name"), None);
    }

    #[test]
    fn status_follows_transfers() {
        let mut st = Stats::default();
        assert_eq!(status_text(&st, 2), "Waiting for phone\u{2026}");
        st.connected = true;
        assert_eq!(status_text(&st, 2), "Connected");
        st.sending.push((1, 0, 45, 100));
        assert_eq!(status_text(&st, 3), "Connected \u{00B7} sending 1 of 3 \u{00B7} 45%");
        st.sending.clear();
        st.done.extend([0, 1]);
        assert_eq!(status_text(&st, 2), "Sent \u{2713}");
        assert!(disposition("a\"b é.txt").contains("filename*=UTF-8''a%22b%20%C3%A9.txt"));
    }

    /// The real server on 127.0.0.1 for poking the phone pages with curl / a headless browser
    /// (nothing is ever sent to the PC's input unless a page is driven). Writes the base and
    /// remote URLs to %TEMP%\lumibar-phone-probe.txt and serves for LUMIBAR_PROBE_SECS (default 60).
    /// `cargo test --bin LumiBar phone_pages_probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn phone_pages_probe() {
        let secs: u64 = std::env::var("LUMIBAR_PROBE_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(60);
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let now = Instant::now();
        let sh = Arc::new(Shared { token: token(), files: Mutex::new(Vec::new()), stats: Mutex::new(Stats::default()), stop: AtomicBool::new(false), last: Mutex::new(now), pinged: Mutex::new(now), conns: AtomicUsize::new(0) });
        let base = format!("http://127.0.0.1:{port}/{}/", sh.token);
        let rt = super::super::remote::test_session();
        let info = format!("{base}\n{base}r/{rt}/\n");
        std::fs::write(std::env::temp_dir().join("lumibar-phone-probe.txt"), &info).unwrap();
        print!("{info}");
        let w = sh.clone();
        std::thread::spawn(move || serve(l, w));
        std::thread::sleep(Duration::from_secs(secs));
        sh.stop.store(true, Ordering::SeqCst);
        println!("open connections at the end: {}", sh.conns.load(Ordering::SeqCst));
    }
}
