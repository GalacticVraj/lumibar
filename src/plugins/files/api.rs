//! Lumi Files' API: the page and everything it reads, on 127.0.0.1 only: a random 128-bit token on every request, the
//! `Host` header checked (no DNS rebinding), no CORS. Paths travel as the `path` query
//! parameter, percent-encoded UTF-8.

use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};

use super::{fsx, insights, ops, shell};
use crate::plugins::http::{on_ui, read_request, Req};
use crate::plugins::phonedrop::{query_param, respond, token, token_eq, url_decode, write_head};

const PAGE: &str = include_str!("../../../assets/files/index.html");
/// Line drawings for empty and error states (MIT, see the file's header).
const HAIRLINE: &str = include_str!("../../../assets/files/hairline.js");
const CSP: &str = "default-src 'self' 'unsafe-inline' 'unsafe-eval' data: blob:; img-src 'self' data: blob:; media-src 'self'; frame-src 'self'; connect-src 'self'; frame-ancestors 'none'";
/// Event streams hold their connection, so allow plenty.
const MAX_CONN: usize = 32;
const SHELL_WAIT: Duration = Duration::from_secs(5);

struct Server {
    port: u16,
    token: String,
}

static SERVER: OnceLock<Arc<Server>> = OnceLock::new();
static CONNS: AtomicUsize = AtomicUsize::new(0);

/// The page URL including its token, once listening.
pub fn url() -> Option<String> {
    SERVER.get().map(|s| format!("http://127.0.0.1:{}/files?t={}", s.port, s.token))
}

/// The first ports to try: below the ones Windows hands out by itself, so they're rarely taken.
const PORTS: std::ops::Range<u16> = 47615..47635;

/// Listen on the port of last time. The page's own storage (tags, views, column widths) belongs
/// to its address, port included: on another port it starts empty.
fn listen_on(saved: Option<u16>) -> Option<TcpListener> {
    saved.into_iter().chain(PORTS).chain([0]).find_map(|p| TcpListener::bind((Ipv4Addr::LOCALHOST, p)).ok())
}

/// Start the server (idempotent).
pub fn start() {
    if SERVER.get().is_some() {
        return;
    }
    // Tests keep off the real files and ports.
    let dir = crate::install::data_root("APPDATA").filter(|_| !cfg!(test)).map(|a| PathBuf::from(a).join(crate::DATA_DIR));
    let saved: Option<u16> = dir.as_ref().and_then(|d| std::fs::read_to_string(d.join("files-port")).ok()).and_then(|s| s.trim().parse().ok()).filter(|&p| p != 0);
    let listener = if cfg!(test) { TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).ok() } else { listen_on(saved) };
    let Some(listener) = listener else { return };
    let Ok(addr) = listener.local_addr() else { return };
    let sv = Arc::new(Server { port: addr.port(), token: token() });
    if SERVER.set(sv.clone()).is_err() {
        return;
    }
    if let (Some(u), Some(d)) = (url(), dir) {
        let _ = std::fs::create_dir_all(&d);
        let _ = std::fs::write(d.join("files.url"), u);
        // Kept when it was only busy this time: what the page stored is still under it.
        if saved.is_none() {
            let _ = crate::theme::write_atomic(&d.join("files-port"), addr.port().to_string().as_bytes());
        }
    }
    let _ = std::thread::Builder::new().name("files-api".into()).spawn(move || serve(listener, sv));
}

fn serve(listener: TcpListener, sv: Arc<Server>) {
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        if CONNS.fetch_add(1, Ordering::SeqCst) >= MAX_CONN {
            CONNS.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let sv = sv.clone();
        let spawned = std::thread::Builder::new().name("files-conn".into()).spawn(move || {
            handle(stream, &sv);
            CONNS.fetch_sub(1, Ordering::SeqCst);
        });
        if spawned.is_err() {
            CONNS.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn param(q: &str, k: &str) -> String {
    query_param(q, k).map(|v| url_decode(&v)).unwrap_or_default()
}

fn send_json(s: &mut TcpStream, v: &Value) {
    respond(s, "200 OK", "application/json", &[], v.to_string().as_bytes());
}

fn handle(mut s: TcpStream, sv: &Server) {
    let _ = s.set_write_timeout(Some(Duration::from_secs(10)));
    let Some((req, body)) = read_request(&mut s) else {
        return respond(&mut s, "400 Bad Request", "text/plain", &[], b"Bad request");
    };
    let tok = query_param(&req.query, "t").unwrap_or_default();
    if req.host != format!("127.0.0.1:{}", sv.port) || !token_eq(tok.as_bytes(), sv.token.as_bytes()) {
        return respond(&mut s, "403 Forbidden", "text/plain", &[], b"403 Forbidden");
    }
    let q = req.query.as_str();
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/files") => respond(&mut s, "200 OK", "text/html; charset=utf-8", &[("Content-Security-Policy", CSP)], PAGE.as_bytes()),
        ("GET", "/hairline.js") => respond(&mut s, "200 OK", "text/javascript; charset=utf-8", &[("Cache-Control", "private, max-age=86400")], HAIRLINE.as_bytes()),
        ("GET", "/api/home") => send_json(&mut s, &home()),
        ("GET", "/api/list") => send_json(&mut s, &listing(&param(q, "path"), &param(q, "sort"), param(q, "desc") == "1")),
        ("GET", "/api/dims") => send_json(&mut s, &dims(&param(q, "path"))),
        ("GET", "/api/tints") => send_json(&mut s, &super::contents::tints(Path::new(&param(q, "path")))),
        ("GET", "/api/peek") => send_json(&mut s, &peek(&param(q, "path"))),
        ("GET", "/api/thumb") => thumb(&mut s, &param(q, "path"), param(q, "s").parse().unwrap_or(256), param(q, "i") == "1"),
        ("GET", "/api/bin") => send_json(&mut s, &json!({"items": ops::bin_list_now()})),
        ("GET", "/api/insights") => respond(&mut s, "200 OK", "application/json", &[], insights::current().as_bytes()),
        ("GET", "/api/file") => file(&mut s, &req, &param(q, "path"), param(q, "max").parse().ok()),
        ("GET", "/api/pdf") => pdf(&mut s, &param(q, "path"), param(q, "n").parse().ok(), param(q, "w").parse().unwrap_or(1000)),
        ("GET", "/api/events") => events(&mut s, &param(q, "path")),
        ("GET", "/api/search") => search(&mut s, &param(q, "path"), &param(q, "q")),
        ("GET", "/api/stats") => send_json(&mut s, &stats()),
        ("POST", "/api/act") => send_json(&mut s, &act(&body)),
        ("POST", "/api/op") => send_json(&mut s, &op(&body)),
        ("GET", "/api/clip") => {
            let (paths, cut) = ops::get_clipboard();
            send_json(&mut s, &json!({"paths": paths, "cut": cut}))
        }
        ("POST", "/api/clip") => {
            let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let paths: Vec<String> = v["paths"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            send_json(&mut s, &json!({"ok": ops::set_clipboard(&paths, v["cut"].as_bool().unwrap_or(false))}))
        }
        _ => respond(&mut s, "404 Not Found", "text/plain", &[], b"Not found"),
    }
}

/// Pinned folders; files opened lately and when (unix ms).
type Lists = (Vec<String>, Vec<(String, u64)>);

/// Quick access pins and recent files. Asking Windows takes 0.2 to 1 s, so the last answer is
/// given at once and renewed for the next time.
fn pins_and_recent() -> Lists {
    fn ask() -> Lists {
        let wait = Duration::from_secs(2);
        let pins = std::thread::spawn(move || shell::on_shell(shell::quick_access_pins, wait).unwrap_or_default());
        let recent = shell::on_shell(|| shell::recent_files(40), wait).unwrap_or_default();
        let r = (pins.join().unwrap_or_default(), recent);
        *LISTS.lock().unwrap() = Some(r.clone());
        r
    }
    static ASKING: AtomicBool = AtomicBool::new(false);
    let last = LISTS.lock().unwrap().clone();
    let Some(last) = last else { return ask() };
    if !ASKING.swap(true, Ordering::SeqCst) {
        std::thread::spawn(|| {
            ask();
            ASKING.store(false, Ordering::SeqCst);
        });
    }
    last
}
static LISTS: std::sync::Mutex<Option<Lists>> = std::sync::Mutex::new(None);

/// A folder was pinned or unpinned: the next Home asks Windows again.
pub(super) fn forget_pins() {
    *LISTS.lock().unwrap() = None;
}

/// The newest finished downloads and when they landed (unix ms). A download keeps the date the
/// site gave it, so when the file was made here counts too.
fn downloads(dir: &Path, max: usize) -> Vec<(fsx::Entry, u64)> {
    const PARTIAL: [&str; 6] = ["crdownload", "part", "partial", "download", "opdownload", "tmp"];
    let mut all: Vec<(fsx::Entry, u64)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            let made = m.created().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64;
            Some((fsx::entry_from(&e.path().to_string_lossy(), &m), made))
        })
        .filter(|(e, _)| !e.dir && !e.hidden && !PARTIAL.contains(&e.ext.as_str()))
        .collect();
    all.sort_by(|a, b| b.1.cmp(&a.1));
    all.truncate(max);
    all
}

/// Files opened or downloaded lately, the latest first: each entry with `opened` and/or `got`
/// (unix ms) and `at`, the later of the two.
fn recents(opened: &[(String, u64)], got: Vec<(fsx::Entry, u64)>) -> Vec<Value> {
    let mut all: Vec<(fsx::Entry, Option<u64>, Option<u64>)> = got.into_iter().map(|(e, t)| (e, None, Some(t))).collect();
    for (p, t) in opened {
        match all.iter_mut().find(|x| x.0.path.eq_ignore_ascii_case(p)) {
            Some(x) => x.1 = Some(*t),
            None => all.extend(fsx::entry_of(p).map(|e| (e, Some(*t), None))),
        }
    }
    all.sort_by_key(|x| std::cmp::Reverse(x.1.max(x.2)));
    all.into_iter()
        .map(|(e, opened, got)| {
            let mut v = json!(e);
            v["at"] = json!(opened.max(got));
            v["opened"] = json!(opened);
            v["got"] = json!(got);
            v
        })
        .collect()
}

fn home() -> Value {
    let (hidden, ext) = fsx::explorer_prefs();
    let (pins, recent) = pins_and_recent();
    let name_of = |p: &str| Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.to_string());
    let places = fsx::places();
    let got = places.iter().find(|p| p.key == "downloads").map(|p| downloads(Path::new(&p.path), 40)).unwrap_or_default();
    json!({
        "places": places,
        "drives": fsx::drives(),
        "pins": pins.iter().map(|p| json!({"name": name_of(p), "path": p})).collect::<Vec<_>>(),
        "recent": recents(&recent, got),
        "prefs": {"hidden": hidden, "ext": ext},
        "accent": accent(),
        "accent_dark_mode": shades().0,
        "accent_light_mode": shades().1,
        "transparency": transparency(),
        "wall": wall(),
        "orbit": crate::plugins::companions::has_orbit(),
    })
}

/// The shades of the accent Windows itself uses: Light2 in dark mode, Dark1 in light mode.
fn shades() -> (String, String) {
    use windows::core::w;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_BINARY};
    let mut buf = [0u8; 32];
    let mut n = 32u32;
    let ok = unsafe { RegGetValueW(HKEY_CURRENT_USER, w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Accent"), w!("AccentPalette"), RRF_RT_REG_BINARY, None, Some(buf.as_mut_ptr() as _), Some(&mut n)).is_ok() };
    (if ok { palette_shades(&buf[..n as usize]) } else { None }).unwrap_or_else(|| ("#99ebff".into(), "#005fb8".into()))
}

/// AccentPalette (8 RGBA colours, Light3 first) → (Light2, Dark1) as #rrggbb.
fn palette_shades(p: &[u8]) -> Option<(String, String)> {
    if p.len() < 32 {
        return None;
    }
    let hex = |i: usize| format!("#{:02x}{:02x}{:02x}", p[i * 4], p[i * 4 + 1], p[i * 4 + 2]);
    Some((hex(1), hex(4)))
}

/// Your wallpaper's main colour (#rrggbb), if LumiBar has worked it out.
fn wall() -> Option<String> {
    let v = super::WALL.load(std::sync::atomic::Ordering::Relaxed);
    (v != 0).then(|| format!("#{:06x}", v & 0xFF_FFFF))
}

/// Windows' "Transparency effects": off means no Mica, so the page paints solid colours.
fn transparency() -> bool {
    use windows::core::w;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let mut v = 1u32;
    let mut n = 4u32;
    unsafe {
        let _ = RegGetValueW(HKEY_CURRENT_USER, w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"), w!("EnableTransparency"), RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as _), Some(&mut n));
    }
    v != 0
}

/// Windows' accent colour (Settings > Personalization > Colors), as #rrggbb.
fn accent() -> String {
    use windows::core::w;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let mut v = 0u32;
    let mut n = 4u32;
    let ok = unsafe { RegGetValueW(HKEY_CURRENT_USER, w!(r"Software\Microsoft\Windows\DWM"), w!("AccentColor"), RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as _), Some(&mut n)).is_ok() };
    if ok { abgr_hex(v) } else { "#0078d4".into() }
}

/// DWM's 0xAABBGGRR → #rrggbb.
fn abgr_hex(v: u32) -> String {
    format!("#{:02x}{:02x}{:02x}", v & 0xff, (v >> 8) & 0xff, (v >> 16) & 0xff)
}

/// The photos in a folder with their sizes ({path: [w, h]}), for Photo wall. Reads each one's
/// header only; stops after 3 s or 5000 photos (the rest fall back to a usual shape).
fn dims(path: &str) -> Value {
    const PHOTO: [&str; 7] = ["jpg", "jpeg", "png", "gif", "bmp", "webp", "jfif"];
    let t0 = std::time::Instant::now();
    let mut out = serde_json::Map::new();
    if let Ok(items) = fsx::list(Path::new(path), true) {
        for e in items.iter().filter(|e| !e.dir && !e.online_only && PHOTO.contains(&e.ext.as_str())).take(5000) {
            if t0.elapsed().as_secs() >= 3 {
                break;
            }
            if let Some((w, h)) = super::imgdim::dims(Path::new(&e.path)) {
                out.insert(e.path.clone(), serde_json::json!([w, h]));
            }
        }
    }
    Value::Object(out)
}

fn listing(path: &str, sort: &str, desc: bool) -> Value {
    let p = Path::new(path);
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.to_string());
    let parent = p.parent().map(|x| x.to_string_lossy().into_owned()).filter(|x| !x.is_empty());
    match fsx::list(p, fsx::explorer_prefs().0) {
        Ok(mut items) => {
            let key = match sort {
                "modified" => fsx::SortKey::Modified,
                "size" => fsx::SortKey::Size,
                "kind" => fsx::SortKey::Kind,
                _ => fsx::SortKey::Name,
            };
            fsx::sort(&mut items, key, desc);
            json!({"path": path, "name": name, "parent": parent, "items": items})
        }
        Err(e) => json!({"path": path, "name": name, "parent": parent, "items": [], "error": e.code()}),
    }
}

fn peek(path: &str) -> Value {
    let mut files: Vec<fsx::Entry> = fsx::list(Path::new(path), false).unwrap_or_default().into_iter().filter(|e| !e.dir).collect();
    files.sort_by(|a, b| b.modified.cmp(&a.modified));
    files.truncate(3);
    json!(files)
}

/// A thumbnail, or with `icon` the app icon Windows shows for the file.
fn thumb(s: &mut TcpStream, path: &str, size: u32, icon: bool) {
    let px = [32u32, 96, 256, 1024].into_iter().find(|&b| size <= b).unwrap_or(1024);
    let online = fsx::entry_of(path).is_some_and(|e| e.online_only);
    let p = path.to_string();
    match shell::on_shell(move || if icon { shell::icon_png(&p, px) } else { shell::thumbnail_png(&p, px.max(96), online) }, SHELL_WAIT) {
        Some(Ok(png)) => respond(s, "200 OK", "image/png", &[("Cache-Control", "private, max-age=31536000, immutable")], &png),
        Some(Err(shell::ThumbErr::None)) => respond(s, "204 No Content", "text/plain", &[], b""),
        Some(Err(shell::ThumbErr::Failed)) => respond(s, "404 Not Found", "text/plain", &[], b""),
        None => respond(s, "503 Service Unavailable", "text/plain", &[], b""),
    }
}

pub(super) fn content_type(ext: &str) -> &'static str {
    match ext {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "ogg" => "audio/ogg",
        // svg as text: never run as a document.
        // A page renders (its preview shows it as a page), but locked down: see `file`.
        "html" | "htm" => "text/html; charset=utf-8",
        "svg" | "txt" | "md" | "json" | "rs" | "js" | "ts" | "py" | "c" | "cpp" | "h" | "cs" | "css" | "toml" | "yaml" | "yml" | "ini" | "log" | "csv" | "xml" | "bat" | "ps1" | "sh" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn file(s: &mut TcpStream, req: &Req, path: &str, max: Option<u64>) {
    let Ok(mut f) = std::fs::File::open(fsx::verbatim(Path::new(path))) else {
        return respond(s, "404 Not Found", "text/plain", &[], b"Not found");
    };
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    let ext = Path::new(path).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let ct = content_type(&ext);
    let (status, start, len, range) = match req.range {
        Some((a, _)) if a >= size && size > 0 => return respond(s, "416 Range Not Satisfiable", "text/plain", &[], b""),
        Some((a, b)) => {
            let end = b.unwrap_or(size.saturating_sub(1)).min(size.saturating_sub(1));
            ("206 Partial Content", a, end + 1 - a, Some(format!("bytes {a}-{end}/{size}")))
        }
        None => ("200 OK", 0, max.map_or(size, |m| m.min(size)), None),
    };
    let mut head: Vec<(&str, &str)> = vec![("Content-Type", ct), ("Accept-Ranges", "bytes")];
    if ct.starts_with("text/html") {
        // A page from disk shows, but runs no scripts and can't reach the app (no same-origin).
        head.push(("Content-Security-Policy", "sandbox"));
    }
    if let Some(r) = range.as_deref() {
        head.push(("Content-Range", r));
    }
    if write_head(s, status, &head, len).is_err() || f.seek(SeekFrom::Start(start)).is_err() {
        return;
    }
    let _ = std::io::copy(&mut (&mut f).take(len), s);
}

/// A PDF's page count, or with `n` that page as a picture.
fn pdf(s: &mut TcpStream, path: &str, n: Option<u32>, w: u32) {
    match n {
        None => send_json(s, &super::pdf::info(path).map_or_else(|e| json!({"error": e.message()}), |(pages, ratio)| json!({"pages": pages, "ratio": ratio}))),
        Some(n) => match super::pdf::page(path, n, w) {
            Ok(png) => respond(s, "200 OK", "image/png", &[("Cache-Control", "private, max-age=600")], &png),
            Err(_) => respond(s, "404 Not Found", "text/plain", &[], b""),
        },
    }
}

fn sse_head(s: &mut TcpStream) -> bool {
    s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: keep-alive\r\nX-Content-Type-Options: nosniff\r\n\r\n").is_ok()
}

fn sse(s: &mut TcpStream, event: &str, data: &str) -> bool {
    s.write_all(format!("event: {event}\ndata: {data}\n\n").as_bytes()).and_then(|_| s.flush()).is_ok()
}

/// Live changes to one folder for as long as the page keeps the stream open.
fn events(s: &mut TcpStream, path: &str) {
    if !sse_head(s) {
        return;
    }
    let p = Path::new(path);
    let (tx, rx) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    // None for a folder we can't watch (locked, drive not ready): it isn't gone, there's just
    // nothing to report until it is.
    let watch = fsx::watch(p, Box::new(move |e| {
        let _ = tx.lock().unwrap().send(e);
    }));
    let mut ticks = 0u32;
    // The page went elsewhere: stop at once, not at the next ping (it walks folders quickly, and
    // each stream left behind takes one of MAX_CONN).
    while !left(s) {
        let ev = if watch.is_some() { rx.recv_timeout(Duration::from_secs(1)) } else {
            std::thread::sleep(Duration::from_secs(1));
            Err(mpsc::RecvTimeoutError::Timeout)
        };
        let ok = match ev {
            Ok(fsx::WatchEv::Changed) => sse(s, "changed", "{}"),
            Ok(fsx::WatchEv::Gone) => {
                sse(s, "gone", "{}");
                return;
            }
            // The watch ended by itself (the share dropped, its USB drive is being ejected). End the
            // stream too: the page's EventSource asks again in a few seconds.
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if !fsx::present(p) {
                    sse(s, "gone", "{}");
                }
                return;
            }
            Err(_) => {
                // Renamed away (the Recycle Bin is a rename) gives the watch nothing: check.
                if !fsx::present(p) {
                    sse(s, "gone", "{}");
                    return;
                }
                ticks += 1;
                ticks % 15 != 0 || s.write_all(b": ping\n\n").is_ok()
            }
        };
        if !ok {
            return; // the page went elsewhere
        }
    }
}

/// The other end closed the connection.
fn left(s: &TcpStream) -> bool {
    let _ = s.set_nonblocking(true);
    let r = s.peek(&mut [0u8]);
    let _ = s.set_nonblocking(false);
    match r {
        Ok(n) => n == 0,
        Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
    }
}

fn search(s: &mut TcpStream, path: &str, q: &str) {
    if !sse_head(s) || q.trim().is_empty() {
        sse(s, "done", "{}");
        return;
    }
    let cancel = AtomicBool::new(false);
    fsx::search(Path::new(path), q.trim(), fsx::explorer_prefs().0, &cancel, |batch| if batch.is_empty() { s.write_all(b": ping\n\n").is_ok() } else { sse(s, "batch", &json!(batch).to_string()) });
    sse(s, "done", "{}");
}

/// `{op: copy|move|rename|newfolder|recycle|delete|restore, paths?, dest?, path?, name?}`, done
/// through Windows' own engine (its dialogs, owned by our window). Waits until it's finished.
fn op(body: &[u8]) -> Value {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let strs = |k: &str| -> Vec<String> { v[k].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default() };
    let st = |k: &str| v[k].as_str().unwrap_or_default().to_string();
    let o = match v["op"].as_str().unwrap_or_default() {
        "copy" => ops::Op::Copy { paths: strs("paths"), dest: st("dest") },
        "move" => ops::Op::Move { paths: strs("paths"), dest: st("dest") },
        "rename" => ops::Op::Rename { path: st("path"), name: st("name") },
        "newfolder" => ops::Op::NewFolder { dest: st("dest") },
        "newfile" => ops::Op::NewFile { dest: st("dest"), name: if st("name").is_empty() { "New Text Document.txt".into() } else { st("name") } },
        "recycle" => ops::Op::Recycle { paths: strs("paths") },
        "delete" => ops::Op::Delete { paths: strs("paths") },
        "restore" => ops::Op::Restore { paths: strs("paths") },
        "purge" => ops::Op::Purge { paths: strs("paths") },
        "emptybin" => return json!({"ok": ops::empty_bin()}),
        _ => return json!({"ok": false, "error": "unknown operation"}),
    };
    let r = ops::run(o, cfg!(test));
    insights::forget();
    json!(r)
}

fn act(body: &[u8]) -> Value {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let path = v["path"].as_str().unwrap_or_default().to_string();
    let ok = match v["name"].as_str().unwrap_or_default() {
        "open" => {
            // Windows opens a ZIP in an Explorer window: let it show at once.
            if path.to_ascii_lowercase().ends_with(".zip") {
                super::takeover::pass();
            }
            shell::open_wait(path, SHELL_WAIT)
        }
        "unzip" => {
            return match super::unzip::open(&path) {
                Ok(dir) => json!({"ok": true, "dir": dir}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "explorer" => shell::open_in_explorer(&path, false),
        "reveal" => shell::open_in_explorer(&path, true),
        "pref" => {
            let id = match v["key"].as_str() {
                Some("hidden") => "hidden_files",
                Some("ext") => "file_ext",
                _ => return json!({"ok": false, "error": "unknown pref"}),
            };
            let on = v["value"].as_bool().unwrap_or(false);
            on_ui(move || crate::plugins::tune::toggle(id, on)).is_some()
        }
        _ => return json!({"ok": false, "error": "unknown action"}),
    };
    let (hidden, ext) = fsx::explorer_prefs();
    json!({"ok": ok, "prefs": {"hidden": hidden, "ext": ext}})
}

/// Private memory, in MB, of LumiBar and of the WebView2 processes it started.
fn stats() -> Value {
    let (me, wv) = memory();
    json!({"lumibar_mb": me, "webview_mb": wv})
}

pub(crate) fn memory() -> (f64, f64) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::*;
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    let mb = |pid: u32| -> f64 {
        unsafe {
            let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return 0.0 };
            let mut c = PROCESS_MEMORY_COUNTERS_EX { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
            let ok = GetProcessMemoryInfo(h, &mut c as *mut _ as *mut PROCESS_MEMORY_COUNTERS, c.cb).is_ok();
            let _ = CloseHandle(h);
            if ok {
                c.PrivateUsage as f64 / 1_048_576.0
            } else {
                0.0
            }
        }
    };
    let me = std::process::id();
    let mut procs: Vec<(u32, u32, String)> = Vec::new();
    unsafe {
        if let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut more = Process32FirstW(snap, &mut e).is_ok();
            while more {
                let n = String::from_utf16_lossy(&e.szExeFile[..e.szExeFile.iter().position(|&c| c == 0).unwrap_or(0)]);
                procs.push((e.th32ProcessID, e.th32ParentProcessID, n.to_lowercase()));
                more = Process32NextW(snap, &mut e).is_ok();
            }
            let _ = CloseHandle(snap);
        }
    }
    // Every msedgewebview2.exe descended from this process.
    let mut ours = vec![me];
    let mut i = 0;
    while i < ours.len() {
        let p = ours[i];
        ours.extend(procs.iter().filter(|(_, parent, n)| *parent == p && n == "msedgewebview2.exe").map(|(id, _, _)| *id));
        i += 1;
    }
    let wv: f64 = ours[1..].iter().map(|&p| mb(p)).sum();
    if std::env::var_os("LUMI_MEM_DETAIL").is_some() {
        let mut each: Vec<String> = ours[1..].iter().map(|&p| format!("{p}:{:.1}", mb(p))).collect();
        each.sort();
        eprintln!("MEMDETAIL {}", each.join(" "));
    }
    ((mb(me) * 10.0).round() / 10.0, (wv * 10.0).round() / 10.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::time::Duration;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lumifiles-api-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A server on its own port; returns (port, token).
    fn spawn() -> (u16, String) {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        let sv = Arc::new(Server { port, token: "00112233445566778899aabbccddeeff".into() });
        let tok = sv.token.clone();
        std::thread::spawn(move || serve(l, sv));
        (port, tok)
    }

    fn enc(s: &str) -> String {
        s.bytes()
            .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
            .collect()
    }

    /// Raw HTTP exchange; returns (head, body bytes).
    fn call(port: u16, head: &str) -> (String, Vec<u8>) {
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(c, "{head}\r\n\r\n").unwrap();
        let mut out = Vec::new();
        let _ = c.read_to_end(&mut out);
        let i = out.windows(4).position(|w| w == b"\r\n\r\n").expect("a response");
        (String::from_utf8_lossy(&out[..i]).into(), out[i + 4..].to_vec())
    }

    fn get(port: u16, tok: &str, path_q: &str) -> (String, Vec<u8>) {
        let sep = if path_q.contains('?') { '&' } else { '?' };
        call(port, &format!("GET {path_q}{sep}t={tok} HTTP/1.1\r\nHost: 127.0.0.1:{port}"))
    }

    fn json(body: &[u8]) -> serde_json::Value {
        serde_json::from_slice(body).expect("json")
    }

    #[test]
    fn listens_on_the_same_port_again() {
        let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
        let first = listen_on(Some(free)).unwrap();
        assert_eq!(first.local_addr().unwrap().port(), free);
        let busy = listen_on(Some(free)).unwrap();
        assert_ne!(busy.local_addr().unwrap().port(), free, "taken: another one");
    }

    #[test]
    fn rejects_without_token_or_host() {
        let (port, tok) = spawn();
        assert!(call(port, &format!("GET /files HTTP/1.1\r\nHost: 127.0.0.1:{port}")).0.starts_with("HTTP/1.1 403"));
        assert!(call(port, &format!("GET /files?t=bad HTTP/1.1\r\nHost: 127.0.0.1:{port}")).0.starts_with("HTTP/1.1 403"));
        assert!(call(port, &format!("GET /files?t={tok} HTTP/1.1\r\nHost: evil.test:{port}")).0.starts_with("HTTP/1.1 403"));
        let (h, _) = get(port, &tok, "/files");
        assert!(h.starts_with("HTTP/1.1 200") && h.contains("Content-Security-Policy") && !h.contains("Access-Control"));
        let (h, b) = get(port, &tok, "/hairline.js");
        assert!(h.starts_with("HTTP/1.1 200") && h.contains("text/javascript") && b.len() > 1000);
    }

    /// Serves the real API for page work: writes the URL to %APPDATA%\LumiBariles.url and
    /// stays up for 15 minutes. `cargo test --bin LumiBar -- --ignored files::api::tests::dev_server`
    #[test]
    #[ignore = "a dev server that runs for 15 minutes"]
    fn dev_server() {
        start();
        eprintln!("{}", url().unwrap());
        std::thread::sleep(Duration::from_secs(15 * 60));
    }

    #[test]
    fn list_route_returns_entries() {
        let (port, tok) = spawn();
        let d = tmp("list");
        std::fs::write(d.join("one.txt"), b"1").unwrap();
        std::fs::create_dir(d.join("sub")).unwrap();
        let (h, b) = get(port, &tok, &format!("/api/list?path={}&sort=name&desc=0", enc(&d.to_string_lossy())));
        assert!(h.starts_with("HTTP/1.1 200"), "{h}");
        let v = json(&b);
        assert!(v.get("error").is_none());
        let names: Vec<&str> = v["items"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["sub", "one.txt"]);
        assert_eq!(v["parent"].as_str().unwrap(), d.parent().unwrap().to_string_lossy());
        let (_, b) = get(port, &tok, &format!("/api/list?path={}", enc(r"C:\does-not-exist-lumi-api")));
        assert_eq!(json(&b)["error"], "missing");
    }

    #[test]
    fn dims_route_gives_each_photo_its_size() {
        let (port, tok) = spawn();
        let d = tmp("dims");
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend(640u32.to_be_bytes());
        png.extend(480u32.to_be_bytes());
        std::fs::write(d.join("a.png"), &png).unwrap();
        std::fs::write(d.join("notes.txt"), b"x").unwrap();
        let (h, b) = get(port, &tok, &format!("/api/dims?path={}", enc(&d.to_string_lossy())));
        assert!(h.starts_with("HTTP/1.1 200"), "{h}");
        let v = json(&b);
        let key = d.join("a.png").to_string_lossy().to_string();
        assert_eq!(v[&key], serde_json::json!([640, 480]), "{v}");
        assert!(v.get(d.join("notes.txt").to_string_lossy().as_ref()).is_none());
    }

    #[test]
    fn odd_names_through_url() {
        let (port, tok) = spawn();
        let d = tmp("odd");
        let p = d.join("a #%&+ é.txt");
        std::fs::write(&p, b"odd body").unwrap();
        let (_, b) = get(port, &tok, &format!("/api/list?path={}", enc(&d.to_string_lossy())));
        assert_eq!(json(&b)["items"][0]["name"], "a #%&+ é.txt");
        let (h, b) = get(port, &tok, &format!("/api/file?path={}", enc(&p.to_string_lossy())));
        assert!(h.starts_with("HTTP/1.1 200"), "{h}");
        assert_eq!(b, b"odd body");
        assert!(h.contains("text/plain"));
    }

    #[test]
    fn file_range() {
        let (port, tok) = spawn();
        let p = tmp("range").join("data.bin");
        std::fs::write(&p, (0..1000u32).map(|i| (i % 256) as u8).collect::<Vec<_>>()).unwrap();
        let (h, b) = call(port, &format!("GET /api/file?path={}&t={tok} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nRange: bytes=100-199", enc(&p.to_string_lossy())));
        assert!(h.starts_with("HTTP/1.1 206"), "{h}");
        assert!(h.contains("Content-Range: bytes 100-199/1000"));
        assert_eq!(b.len(), 100);
        assert_eq!(b[0], 100);
        let (h, b) = get(port, &tok, &format!("/api/file?path={}&max=10", enc(&p.to_string_lossy())));
        assert!(h.starts_with("HTTP/1.1 200"));
        assert_eq!(b.len(), 10);
    }

    #[test]
    fn thumb_none_is_204() {
        let (port, tok) = spawn();
        let p = tmp("thumb").join("t.txt");
        std::fs::write(&p, b"x").unwrap();
        let (h, _) = get(port, &tok, &format!("/api/thumb?path={}&s=96&m=1", enc(&p.to_string_lossy())));
        assert!(h.starts_with("HTTP/1.1 204"), "{h}");
    }

    #[test]
    fn recents_mix_downloads_and_opened_files() {
        let d = tmp("recents");
        for n in ["a.pdf", "b.zip", "c.crdownload"] {
            std::fs::write(d.join(n), b"x").unwrap();
        }
        let got = downloads(&d, 10);
        assert_eq!(got.len(), 2, "an unfinished download doesn't show");
        let (a, far) = (d.join("a.pdf").to_string_lossy().into_owned(), got[0].1 + 60_000);
        let v = recents(&[(a.clone(), far), (d.join("gone.txt").to_string_lossy().into_owned(), far)], got);
        assert_eq!(v.len(), 2, "one row a file, and none for a deleted one");
        assert_eq!((v[0]["path"].as_str(), v[0]["at"].as_u64()), (Some(a.as_str()), Some(far)), "the last used is first");
        assert!(v[0]["got"].is_u64() && v[1]["opened"].is_null());
    }

    #[test]
    fn home_has_places_and_drives() {
        let (port, tok) = spawn();
        let v = json(&get(port, &tok, "/api/home").1);
        assert!(v["places"].as_array().unwrap().iter().any(|p| p["key"] == "downloads"));
        assert!(v["drives"].as_array().unwrap().iter().any(|d| d["root"] == "C:\\"));
        assert!(v["pins"].is_array() && v["recent"].is_array());
        assert!(v["prefs"]["hidden"].is_boolean() && v["prefs"]["ext"].is_boolean());
    }

    #[test]
    fn stats_report_memory() {
        let (port, tok) = spawn();
        let v = json(&get(port, &tok, "/api/stats").1);
        assert!(v["lumibar_mb"].as_f64().unwrap() > 1.0);
        assert!(v["webview_mb"].as_f64().is_some());
    }

    #[test]
    fn events_stream_changed() {
        let (port, tok) = spawn();
        let d = tmp("events");
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(c, "GET /api/events?path={}&t={tok} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n", enc(&d.to_string_lossy())).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut seen = String::new();
        let mut buf = [0u8; 1024];
        // Headers first, then make a change and wait for the event.
        let n = c.read(&mut buf).unwrap();
        seen.push_str(&String::from_utf8_lossy(&buf[..n]));
        assert!(seen.starts_with("HTTP/1.1 200") && seen.contains("text/event-stream"), "{seen}");
        std::thread::sleep(Duration::from_millis(150));
        std::fs::write(d.join("new.txt"), b"1").unwrap();
        let end = std::time::Instant::now() + Duration::from_secs(3);
        while !seen.contains("event: changed") && std::time::Instant::now() < end {
            if let Ok(n) = c.read(&mut buf) {
                seen.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        }
        assert!(seen.contains("event: changed"), "{seen}");
    }

    /// Read an event stream for `ms`; returns everything received.
    fn listen(port: u16, tok: &str, path: &str, ms: u64, during: impl FnOnce()) -> String {
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(c, "GET /api/events?path={}&t={tok} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n", enc(path)).unwrap();
        c.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let mut seen = String::new();
        let mut buf = [0u8; 1024];
        let mut during = Some(during);
        let end = std::time::Instant::now() + Duration::from_millis(ms);
        while std::time::Instant::now() < end {
            if let Ok(n) = c.read(&mut buf) {
                if n == 0 {
                    break;
                }
                seen.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
            if seen.contains("\r\n\r\n") {
                if let Some(f) = during.take() {
                    f();
                }
            }
        }
        seen
    }

    #[test]
    fn events_locked_folder_is_not_gone() {
        let (port, tok) = spawn();
        let seen = listen(port, &tok, r"C:\System Volume Information", 2500, || {});
        assert!(seen.starts_with("HTTP/1.1 200"), "{seen}");
        assert!(!seen.contains("event: gone"), "a folder we can't watch still exists: {seen}");
    }

    #[test]
    fn a_closed_page_is_noticed_at_once() {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        assert!(!left(&s), "still there");
        drop(c);
        std::thread::sleep(Duration::from_millis(50));
        assert!(left(&s));
    }

    #[test]
    fn events_rename_reports_gone() {
        let (port, tok) = spawn();
        let d = tmp("events-rename");
        let x = d.join("x");
        std::fs::create_dir_all(&x).unwrap();
        let (x2, y) = (x.clone(), d.join("y"));
        let seen = listen(port, &tok, &x.to_string_lossy(), 3500, move || {
            std::thread::sleep(Duration::from_millis(200));
            std::fs::rename(&x2, &y).unwrap();
        });
        assert!(seen.contains("event: gone"), "renamed away (like recycling) is gone: {seen}");
    }

    fn post(port: u16, tok: &str, path: &str, body: &str) -> serde_json::Value {
        let (h, b) = call(port, &format!("POST {path}?t={tok} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).trim_end_matches("\r\n\r\n").to_string());
        assert!(h.starts_with("HTTP/1.1 200"), "{h}");
        json(&b)
    }

    #[test]
    fn op_route_copies_and_makes_folders() {
        let (port, tok) = spawn();
        let d = tmp("op");
        std::fs::write(d.join("a.txt"), b"A").unwrap();
        std::fs::create_dir(d.join("dest")).unwrap();
        let body = serde_json::json!({"op": "copy", "paths": [d.join("a.txt").to_string_lossy()], "dest": d.join("dest").to_string_lossy()}).to_string();
        let v = post(port, &tok, "/api/op", &body);
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["created"][0], d.join("dest").join("a.txt").to_string_lossy().as_ref());
        let v = post(port, &tok, "/api/op", &serde_json::json!({"op": "newfolder", "dest": d.to_string_lossy()}).to_string());
        assert_eq!(v["created"][0], d.join("New folder").to_string_lossy().as_ref());
        let v = post(port, &tok, "/api/op", r#"{"op":"explode"}"#);
        assert_eq!(v["ok"], false);
    }

    #[test]
    fn html_files_are_served_locked_down() {
        let (port, tok) = spawn();
        let f = tmp("html").join("page.html");
        std::fs::write(&f, b"<h1>Hi</h1><script>alert(1)</script>").unwrap();
        let (h, _) = get(port, &tok, &format!("/api/file?path={}", enc(&f.to_string_lossy())));
        assert!(h.contains("text/html"), "{h}");
        assert!(h.to_ascii_lowercase().contains("content-security-policy: sandbox"), "no scripts, no same-origin: {h}");
    }

    #[test]
    fn insights_route_answers() {
        let (port, tok) = spawn();
        let (h, b) = get(port, &tok, "/api/insights");
        assert!(h.starts_with("HTTP/1.1 200"), "{h}");
        let v = json(&b);
        for k in ["today", "big", "installers", "screenshots"] {
            assert!(v[k].is_array(), "{k} in {v}");
        }
    }

    #[test]
    fn bin_route_lists_and_purges() {
        let (port, tok) = spawn();
        let d = tmp("binroute");
        let f = d.join(format!("lumi-binroute-{}.txt", std::process::id()));
        std::fs::write(&f, b"A").unwrap();
        let p = f.to_string_lossy().to_string();
        assert_eq!(post(port, &tok, "/api/op", &serde_json::json!({"op": "recycle", "paths": [p]}).to_string())["ok"], true);
        let has = |v: &serde_json::Value| v["items"].as_array().unwrap().iter().any(|b| b["path"] == p.as_str());
        assert!(has(&json(&get(port, &tok, "/api/bin").1)), "listed");
        assert_eq!(post(port, &tok, "/api/op", &serde_json::json!({"op": "purge", "paths": [p]}).to_string())["ok"], true);
        assert!(!has(&json(&get(port, &tok, "/api/bin").1)), "gone for good");
    }

    #[test]
    fn thumb_route_gives_app_icons() {
        let (port, tok) = spawn();
        let f = tmp("iconroute").join("notes.txt");
        std::fs::write(&f, b"hi").unwrap();
        let (h, _) = get(port, &tok, &format!("/api/thumb?path={}&s=32&i=1", enc(&f.to_string_lossy())));
        assert!(h.starts_with("HTTP/1.1 200") && h.contains("image/png"), "{h}");
    }

    #[test]
    fn accent_from_windows_colour() {
        // DWM keeps it as 0xAABBGGRR.
        assert_eq!(abgr_hex(0xFFD7_7800), "#0078d7");
        assert_eq!(abgr_hex(0xFF10_20F0), "#f02010");
    }

    #[test]
    fn accent_shades_from_windows_palette() {
        // AccentPalette: Light3, Light2, Light1, Base, Dark1, Dark2, Dark3, (spare), 4 bytes each (RGBA).
        let mut p = [0u8; 32];
        for (i, rgb) in [[0xff, 0xe0, 0xc0], [0xf0, 0xb0, 0x80], [0xe0, 0x90, 0x60], [0xb0, 0x60, 0x30], [0x90, 0x48, 0x20], [0x70, 0x38, 0x18], [0x50, 0x28, 0x10], [0, 0, 0]].iter().enumerate() {
            p[i * 4..i * 4 + 3].copy_from_slice(rgb);
        }
        assert_eq!(palette_shades(&p), Some(("#f0b080".to_string(), "#904820".to_string())));
        assert_eq!(palette_shades(&p[..10]), None);
    }

    #[test]
    fn home_says_the_accent() {
        let (port, tok) = spawn();
        let v = json(&get(port, &tok, "/api/home").1);
        assert!(v["accent"].as_str().is_some_and(|a| a.len() == 7 && a.starts_with('#')), "{}", v["accent"]);
        for k in ["accent_dark_mode", "accent_light_mode"] {
            assert!(v[k].as_str().is_some_and(|a| a.len() == 7 && a.starts_with('#')), "{k}: {}", v[k]);
        }
        assert!(v["transparency"].is_boolean());
    }

    #[test]
    fn icons_for_places_without_a_path() {
        let (port, tok) = spawn();
        for place in ["::{645FF040-5081-101B-9F08-00AA002F954E}", "::{20D04FE0-3AEA-1069-A2D8-08002B30309D}"] {
            let (h, _) = get(port, &tok, &format!("/api/thumb?path={}&s=32&i=1", enc(place)));
            assert!(h.starts_with("HTTP/1.1 200"), "{place}: {h}");
        }
    }

    #[test]
    fn clip_route_round_trip() {
        let _clip = ops::CLIP.lock().unwrap_or_else(|e| e.into_inner());
        let (port, tok) = spawn();
        let d = tmp("clip");
        std::fs::write(d.join("c.txt"), b"C").unwrap();
        let p = d.join("c.txt").to_string_lossy().to_string();
        let v = post(port, &tok, "/api/clip", &serde_json::json!({"paths": [p], "cut": true}).to_string());
        assert_eq!(v["ok"], true);
        let v = json(&get(port, &tok, "/api/clip").1);
        assert_eq!(v["paths"][0], p.as_str());
        assert_eq!(v["cut"], true);
        // Once a cut is pasted the page empties the clipboard, so it can't be pasted twice.
        assert_eq!(post(port, &tok, "/api/clip", r#"{"paths":[],"cut":false}"#)["ok"], true);
        assert_eq!(json(&get(port, &tok, "/api/clip").1)["paths"], serde_json::json!([]));
    }

    #[test]
    fn search_streams_batches() {
        let (port, tok) = spawn();
        let d = tmp("search");
        std::fs::create_dir_all(d.join("x")).unwrap();
        std::fs::write(d.join("x").join("needle-1.txt"), b"").unwrap();
        std::fs::write(d.join("needle-2.txt"), b"").unwrap();
        let (h, b) = get(port, &tok, &format!("/api/search?path={}&q=needle", enc(&d.to_string_lossy())));
        assert!(h.contains("text/event-stream"));
        let s = String::from_utf8_lossy(&b);
        assert!(s.contains("event: batch") && s.contains("needle-1.txt") && s.contains("needle-2.txt"), "{s}");
        assert!(s.trim_end().ends_with("data: {}") && s.contains("event: done"));
    }
}
