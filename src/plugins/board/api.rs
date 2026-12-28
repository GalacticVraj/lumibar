//! Board API (owner: backend agent). See docs/board-contract.md.
//!
//! A tiny HTTP server on 127.0.0.1 (ephemeral port, one thread per connection) for the board
//! page: `GET /board`, `GET /api/state`, `POST /api/set`, `POST /api/act`. Every request needs
//! the 128-bit `?t=` token and `Host: 127.0.0.1:<port>` (no DNS rebinding); no CORS.
//!
//! Most LumiBar state lives in UI-thread `thread_local!`s, so the server thread never reads it
//! directly: `on_ui` hands a closure to the UI thread and waits for the answer with a deadline
//! (the UI thread never waits on us). Thread-safe reads (tray status, memory, CPU, disk) and
//! slow ones (junk scan, startup apps: cached, refreshed on worker threads) stay off the UI thread.

use std::io::Read;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::super::phonedrop::{query_param, respond, token, token_eq};
use super::super::{calendar, claude, cleanup, drain, focus, notify, portal, screentime, snippets, tray, tune};
use crate::event::{self, Action};
use crate::theme::{self, Settings};

const PAGE: &str = include_str!("../../../assets/board/index.html");
/// The page is self-contained (no network at runtime): only same-origin fetches.
const CSP: &str = "default-src 'self' 'unsafe-inline' 'unsafe-eval' data: blob:; connect-src 'self'; frame-ancestors 'none'";
const MAX_CONN: usize = 16;
const MAX_BODY: usize = 1 << 20;
/// How long a request waits for the UI thread before answering without it.
const UI_WAIT: Duration = Duration::from_secs(3);
/// The whole request (head and body) must arrive within this: a trickling client can't hold a slot.
const READ_WAIT: Duration = Duration::from_secs(5);
const GB: f64 = (1u64 << 30) as f64;
const DAY: i64 = 86_400;
const GOOGLE_URL: &str = "https://calendar.google.com/calendar/r/settings";

/// Settings.corners values and their board labels.
const CORNERS: [(&str, &str); 7] = [("desktop", "Show desktop"), ("lock", "Lock"), ("search", "Search"), ("task_view", "Task View"), ("focus", "Focus"), ("clipboard", "Clipboard"), ("none", "Off")];

/// Tune-up tweaks as the old Settings window named them: (id, name, description).
const TWEAK_NAMES: [(&str, &str, &str); 22] = [
    ("start_suggestions", "Hide Start menu suggestions", "Recommended apps and promotions in Start."),
    ("lock_tips", "Hide lock screen tips", "Fun facts and ads on the lock screen."),
    ("tips", "Stop tips notifications", "Pop-ups nudging you to try features."),
    ("finish_setup", "Stop \u{201C}Finish setting up\u{201D}", "The setup nag after updates."),
    ("settings_suggestions", "Hide suggestions in Settings", "Offers inside the Settings app."),
    ("silent_installs", "Block automatic app installs", "No quietly installed promoted apps."),
    ("sync_ads", "Hide File Explorer ads", "OneDrive and sync-provider promotions."),
    ("ad_id", "Turn off advertising ID", "Apps can't use it to target ads."),
    ("tailored", "Turn off tailored experiences", "No offers based on your diagnostic data."),
    ("search_highlights", "Hide search highlights", "No trending searches in Start search."),
    ("key_repeat", "Fastest key repeat", "Held keys repeat sooner and faster."),
    ("menu_delay", "Faster menus", "Submenus open after 100 ms, not 400 ms."),
    ("startup_delay", "No startup app delay", "Startup apps launch right away."),
    ("file_ext", "Show file extensions", "See .exe, .pdf and friends in File Explorer."),
    ("hidden_files", "Show hidden files", "Hidden files appear in File Explorer."),
    ("storage_weekly", "Clean up junk every week", "Windows Storage Sense clears temp files and Recycle Bin items over 30 days old."),
    ("background_apps", "Stop background apps", "Store apps can't run in the background. May silence WhatsApp and Phone Link."),
    ("web_search", "Hide web results in search", "Start search shows only your apps, files and settings."),
    ("widgets", "Turn off Widgets", "Removes the Widgets board and its news feed."),
    ("edge", "Quiet Microsoft Edge", "No first-run wizard or promo tabs. Edge will say it's managed."),
    ("telemetry", "Required diagnostic data only", "Microsoft gets only what Windows needs."),
    ("activity", "Turn off activity history", "Windows stops recording what you do."),
];
const SNAPPY: [&str; 6] = ["key_repeat", "menu_delay", "startup_delay", "file_ext", "hidden_files", "background_apps"];

/// Numeric settings and their allowed range (reminder_minutes is a fixed set instead).
const RANGES: [(&str, f64, f64); 14] = [
    ("icon_size", 32.0, 64.0),
    ("magnification", 1.0, 2.0),
    ("spacing", 0.0, 16.0),
    ("radius", 4.0, 30.0),
    ("blur", 0.0, 1.0),
    ("transparency", 0.0, 1.0),
    ("shadows", 0.0, 1.0),
    ("animation_speed", 0.5, 2.0),
    ("eye_interval_min", 10.0, 60.0),
    ("eye_break_secs", 10.0, 60.0),
    ("battery_limit", 60.0, 100.0),
    ("duck_level", 0.0, 60.0),
    ("corners_delay_ms", 100.0, 1000.0),
    ("guard_threshold_gb", 0.5, 8.0),
];
const LOCKED: [&str; 6] = ["calendars", "workspaces", "pinned", "first_run_done", "places", "modules_off"];
const CHOICES: [(&str, &[&str]); 5] = [("board_style", &["sky", "analog", "digital", "swiss", "maximal", "minimal"]), ("board_motion", &["full", "calm"]), ("claude_ask", &["pause", "chime", "silent"]), ("notify_hold", &["busy", "never"]), ("selection_mode", &["all", "min"])];

// ───────────────────────────── lifecycle ─────────────────────────────

struct Server {
    port: u16,
    token: String,
}

static SERVER: OnceLock<Arc<Server>> = OnceLock::new();
static STARTED: OnceLock<Instant> = OnceLock::new();
static CONNS: AtomicUsize = AtomicUsize::new(0);

/// The page URL including its token, once the server is listening.
pub fn url() -> Option<String> {
    SERVER.get().map(|s| format!("http://127.0.0.1:{}/board?t={}", s.port, s.token))
}

/// Start the server (idempotent). Called by the host's `init`.
pub fn start() {
    STARTED.get_or_init(Instant::now);
    if SERVER.get().is_some() {
        return;
    }
    // Loopback only — never the LAN (that is Phone Drop's server).
    let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)) else { return };
    let Ok(addr) = listener.local_addr() else { return };
    let sv = Arc::new(Server { port: addr.port(), token: token() });
    if SERVER.set(sv.clone()).is_err() {
        return;
    }
    if let (Some(u), Some(p)) = (url(), url_file()) {
        // %APPDATA% is the user's own profile folder (user-only ACL).
        let _ = p.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(p, u);
    }
    let _ = std::thread::Builder::new().name("board-api".into()).spawn(move || serve(listener, sv));
}

fn url_file() -> Option<PathBuf> {
    crate::install::data_root("APPDATA").map(|a| PathBuf::from(a).join(crate::DATA_DIR).join("board.url"))
}

fn serve(listener: TcpListener, sv: Arc<Server>) {
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        if CONNS.fetch_add(1, Ordering::SeqCst) >= MAX_CONN {
            CONNS.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let sv = sv.clone();
        let spawned = std::thread::Builder::new().spawn(move || {
            handle(stream, &sv);
            CONNS.fetch_sub(1, Ordering::SeqCst);
        });
        if spawned.is_err() {
            CONNS.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Run `f` on the UI thread and wait (bounded) for its result. None = the UI thread was busy, and
/// then `f` never runs (the caller already said it didn't happen, so a retry can't apply twice).
pub(in crate::plugins) fn on_ui<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    let claimed = Arc::new(AtomicBool::new(false));
    let c = claimed.clone();
    event::run_on_ui(move || {
        if !c.swap(true, Ordering::AcqRel) {
            let _ = tx.send(f());
        }
    });
    match rx.recv_timeout(UI_WAIT) {
        Ok(v) => Some(v),
        // Not started: claim it so it never runs.
        Err(_) if !claimed.swap(true, Ordering::AcqRel) => None,
        // Started just now: it's on the UI thread and will finish.
        Err(_) => rx.recv().ok(),
    }
}

// ───────────────────────────── HTTP ─────────────────────────────

#[derive(Debug, Default, PartialEq)]
pub(in crate::plugins) struct Req {
    pub method: String,
    pub path: String,
    pub query: String,
    pub host: String,
    pub dry: bool,
    pub len: usize,
    /// `Range: bytes=a-b` / `bytes=a-` (suffix ranges are ignored).
    pub range: Option<(u64, Option<u64>)>,
    pub if_none_match: String,
}

/// Request line + headers (without the blank line).
pub(in crate::plugins) fn parse_head(head: &str) -> Option<Req> {
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, target, version) = (first.next()?, first.next()?, first.next()?);
    if !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return None;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut r = Req { method: method.into(), path: path.into(), query: query.into(), ..Default::default() };
    for l in lines {
        let (k, v) = l.split_once(':')?;
        let v = v.trim();
        match k.trim().to_ascii_lowercase().as_str() {
            "host" => r.host = v.to_ascii_lowercase(),
            "x-dry-run" => r.dry = v == "1",
            "content-length" => r.len = v.parse().ok()?,
            "range" => r.range = parse_range(v),
            "if-none-match" => r.if_none_match = v.to_string(),
            _ => {}
        }
    }
    Some(r)
}

fn parse_range(v: &str) -> Option<(u64, Option<u64>)> {
    let (a, b) = v.strip_prefix("bytes=")?.split_once('-')?;
    let a = a.trim().parse().ok()?;
    let b = b.trim();
    Some((a, if b.is_empty() { None } else { Some(b.parse().ok()?) }))
}

#[derive(Debug, PartialEq)]
enum Route {
    Page,
    State,
    Set,
    Act,
}

/// Host and token first (403 for anything else), then the route.
fn route(r: &Req, sv: &Server) -> Result<Route, &'static str> {
    let tok = query_param(&r.query, "t").unwrap_or_default();
    if r.host != format!("127.0.0.1:{}", sv.port) || !token_eq(tok.as_bytes(), sv.token.as_bytes()) {
        return Err("403 Forbidden");
    }
    match (r.method.as_str(), r.path.as_str()) {
        ("GET", "/board") => Ok(Route::Page),
        ("GET", "/api/state") => Ok(Route::State),
        ("POST", "/api/set") => Ok(Route::Set),
        ("POST", "/api/act") => Ok(Route::Act),
        _ => Err("404 Not Found"),
    }
}

pub(in crate::plugins) fn read_request(s: &mut TcpStream) -> Option<(Req, Vec<u8>)> {
    let deadline = Instant::now() + READ_WAIT;
    let mut chunk = [0u8; 4096];
    let mut more = |buf: &mut Vec<u8>| -> Option<()> {
        let left = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
        s.set_read_timeout(Some(left)).ok()?;
        let n = s.read(&mut chunk).ok().filter(|&n| n > 0)?;
        buf.extend_from_slice(&chunk[..n]);
        Some(())
    };
    let mut buf = Vec::with_capacity(2048);
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > 16 * 1024 {
            return None;
        }
        more(&mut buf)?;
    };
    let req = parse_head(std::str::from_utf8(&buf[..end]).ok()?)?;
    if req.len > MAX_BODY {
        return None;
    }
    let mut body = buf.split_off(end + 4);
    while body.len() < req.len {
        more(&mut body)?;
    }
    body.truncate(req.len);
    Some((req, body))
}

fn handle(mut s: TcpStream, sv: &Server) {
    let _ = s.set_write_timeout(Some(Duration::from_secs(10)));
    let Some((req, body)) = read_request(&mut s) else {
        return respond(&mut s, "400 Bad Request", "text/plain", &[], b"Bad request");
    };
    let out = match route(&req, sv) {
        Err(status) => return respond(&mut s, status, "text/plain", &[], status.as_bytes()),
        Ok(Route::Page) => return respond(&mut s, "200 OK", "text/html; charset=utf-8", &[("Content-Security-Policy", CSP)], PAGE.as_bytes()),
        Ok(Route::State) => state(),
        Ok(Route::Set) => post(&body, req.dry, "key", "value", parse_set, run_set),
        Ok(Route::Act) => post(&body, req.dry, "name", "args", parse_act, run_act),
    };
    respond(&mut s, "200 OK", "application/json", &[], out.to_string().as_bytes());
}

/// `/api/set` and `/api/act`: parse `{<name>: string, <arg>: any}`, validate, then dry-run or run.
fn post<Op: Describe>(body: &[u8], dry: bool, name: &str, arg: &str, parse: fn(&str, &Value) -> Result<Op, String>, run: fn(Op) -> Result<Value, String>) -> Value {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let op = match v.get(name).and_then(Value::as_str) {
        Some(n) => parse(n, v.get(arg).unwrap_or(&Value::Null)),
        None => Err(format!("body needs a \"{name}\" string")),
    };
    // A dry run refuses whatever the live run would.
    let op = op.and_then(|o| o.check().map(|_| o));
    match op {
        Ok(op) if dry => json!({ "ok": true, "dry_run": true, "would": op.describe() }),
        Ok(op) => {
            let quit = op.ends_app();
            let r = run(op);
            let mut out = match r {
                Ok(Value::Null) => json!({ "ok": true }),
                Ok(res) => json!({ "ok": true, "result": res }),
                Err(e) => json!({ "ok": false, "error": e }),
            };
            // LumiBar is on its way out: don't wait on a UI thread that is going away.
            out["state"] = if quit { Value::Null } else { state() };
            out
        }
        Err(e) if dry => json!({ "ok": false, "dry_run": true, "error": e }),
        Err(e) => json!({ "ok": false, "error": e, "state": state() }),
    }
}

trait Describe {
    fn describe(&self) -> String;
    /// Cheap checks against the current state (the live run repeats them where it acts).
    fn check(&self) -> Result<(), String> {
        Ok(())
    }
    fn ends_app(&self) -> bool {
        false
    }
}

// ───────────────────────────── set ─────────────────────────────

#[derive(Debug, PartialEq)]
enum SetOp {
    /// A Settings field, already validated and clamped.
    Field(String, Value),
    Preset(String),
    Accent(String),
    /// Settings.corners values (not labels).
    Corners([String; 4]),
    Snippets(Vec<(String, String)>),
    Ignored(Vec<String>),
    Tune(&'static str, bool),
    Startup(String, bool),
}

impl Describe for SetOp {
    fn describe(&self) -> String {
        match self {
            SetOp::Field(k, v) => format!("set {k} to {v}"),
            SetOp::Preset(p) => format!("apply the {p} theme"),
            SetOp::Accent(a) => format!("set the accent to {a}"),
            SetOp::Corners(c) => format!("set the hot corners to {}", c.join(", ")),
            SetOp::Snippets(s) => format!("save {} snippets", s.len()),
            SetOp::Ignored(a) => format!("ignore {} apps", a.len()),
            SetOp::Tune(id, on) => format!("{} tweak {id}", if *on { "apply" } else { "undo" }),
            SetOp::Startup(id, on) => format!("{} startup app {id}", if *on { "enable" } else { "disable" }),
        }
    }
}

fn want_bool(key: &str, v: &Value) -> Result<bool, String> {
    v.as_bool().ok_or_else(|| format!("{key} needs true or false"))
}

fn want_strings(key: &str, v: &Value) -> Result<Vec<String>, String> {
    v.as_array().and_then(|a| a.iter().map(|x| x.as_str().map(|s| s.trim().to_string())).collect()).ok_or_else(|| format!("{key} needs an array of strings"))
}

fn parse_set(key: &str, v: &Value) -> Result<SetOp, String> {
    if let Some(id) = key.strip_prefix("tune:") {
        let t = tune::find(id).ok_or_else(|| format!("unknown tweak {id}"))?;
        return Ok(SetOp::Tune(t.id, want_bool(key, v)?));
    }
    if let Some(id) = key.strip_prefix("startup:") {
        // Known entries only: the cached list is what the board shows.
        if !STARTUP.lock().unwrap().1.as_ref().is_some_and(|l| l.iter().any(|a| a.0 == id)) {
            return Err(format!("unknown startup app {id}"));
        }
        return Ok(SetOp::Startup(id.to_string(), want_bool(key, v)?));
    }
    match key {
        "preset" => {
            let p = v.as_str().filter(|p| theme::PRESETS.contains(p)).ok_or("preset must be one of the presets")?;
            Ok(SetOp::Preset(p.into()))
        }
        "accent" => {
            let a = v.as_str().filter(|a| *a == "system" || (a.len() == 7 && a.starts_with('#') && theme::parse_hex(a).is_some())).ok_or("accent must be \"system\" or #RRGGBB")?;
            Ok(SetOp::Accent(if a == "system" { a.into() } else { a.to_ascii_uppercase() }))
        }
        "corners" => {
            let labels = want_strings(key, v)?;
            let keys: Option<Vec<String>> = labels.iter().map(|l| CORNERS.iter().find(|c| c.1 == l).map(|c| c.0.to_string())).collect();
            let keys = keys.ok_or("each corner must be one of corner_actions")?;
            Ok(SetOp::Corners(keys.try_into().map_err(|_| "corners needs exactly 4 entries")?))
        }
        // `snippets` is also the on/off switch (a bool): that goes through the generic path.
        "snippets" if v.is_array() => {
            let list: Option<Vec<(String, String)>> = v.as_array().unwrap().iter().map(|s| Some((s.get("code")?.as_str()?.trim().to_string(), s.get("text")?.as_str()?.to_string()))).collect();
            let list = list.ok_or("snippets needs [{code, text}]")?;
            if let Some((c, _)) = list.iter().find(|(c, _)| !snippets::valid_trigger(c)) {
                return Err(format!("{c:?} isn't a valid shortcut (starts with ; and has 2+ more characters, no spaces)"));
            }
            // snippets::set_all would silently drop these: refuse instead.
            if let Some((c, _)) = list.iter().find(|(_, t)| t.is_empty()) {
                return Err(format!("{c} needs some text to expand to"));
            }
            if list.iter().enumerate().any(|(i, (c, _))| list[..i].iter().any(|(d, _)| d.eq_ignore_ascii_case(c))) {
                return Err("two snippets share a shortcut".into());
            }
            Ok(SetOp::Snippets(list))
        }
        "ignored_apps" => {
            let mut list = want_strings(key, v)?;
            let mut seen = std::collections::HashSet::new();
            list.retain(|s| !s.is_empty() && seen.insert(s.clone()));
            Ok(SetOp::Ignored(list))
        }
        _ => Ok(SetOp::Field(key.into(), field(key, v)?)),
    }
}

/// Validate a plain Settings field against its type (from the defaults) and range.
fn field(key: &str, v: &Value) -> Result<Value, String> {
    let schema = serde_json::to_value(Settings::default()).unwrap_or_default();
    let cur = schema.get(key).ok_or_else(|| format!("unknown setting {key}"))?;
    if LOCKED.contains(&key) {
        return Err(format!("{key} can't be changed from the board"));
    }
    match cur {
        Value::Bool(_) => Ok(want_bool(key, v)?.into()),
        Value::Number(n) => {
            let x = v.as_f64().filter(|x| x.is_finite()).ok_or_else(|| format!("{key} needs a number"))?;
            if key == "reminder_minutes" {
                let m = x.round() as u32;
                return if [5, 10, 15, 30].contains(&m) { Ok(m.into()) } else { Err("reminder_minutes must be 5, 10, 15 or 30".into()) };
            }
            let (_, lo, hi) = RANGES.iter().find(|r| r.0 == key).ok_or_else(|| format!("{key} can't be changed from the board"))?;
            let x = x.clamp(*lo, *hi);
            Ok(if n.is_f64() { x.into() } else { (x.round() as u64).into() })
        }
        Value::String(_) => {
            let (_, ok) = CHOICES.iter().find(|c| c.0 == key).ok_or_else(|| format!("{key} can't be changed from the board"))?;
            let s = v.as_str().filter(|s| ok.contains(s)).ok_or_else(|| format!("{key} must be one of {}", ok.join(", ")))?;
            Ok(s.into())
        }
        _ => Err(format!("{key} can't be changed from the board")),
    }
}

/// Apply a validated Settings field (UI thread). Keeps claude_pause_media == (claude_ask == "pause").
fn apply_field(s: &mut Settings, key: &str, v: Value) {
    let Ok(mut j) = serde_json::to_value(&*s) else { return };
    match key {
        "claude_ask" => j["claude_pause_media"] = (v == "pause").into(),
        "claude_pause_media" => j["claude_ask"] = if v == true { "pause" } else { "chime" }.into(),
        _ => {}
    }
    j[key] = v;
    if let Ok(n) = serde_json::from_value(j) {
        *s = n;
    }
}

fn run_set(op: SetOp) -> Result<Value, String> {
    if let SetOp::Startup(id, on) = &op {
        let (key, on) = (id.clone(), *on);
        on_ui(move || tune::set_startup(&key, on)).ok_or("LumiBar is busy; try again")?;
        if let Some(a) = STARTUP.lock().unwrap().1.as_mut().and_then(|l| l.iter_mut().find(|a| a.0 == *id)).filter(|a| !a.3) {
            a.2 = on; // all-users entries confirm after the admin prompt (next refresh)
        }
        return Ok(Value::Null);
    }
    match op {
        // Any-thread file writes (the UI thread reloads by itself).
        SetOp::Snippets(l) => snippets::set_all(l),
        SetOp::Ignored(l) => drain::set_ignored(l),
        op => on_ui(move || apply_ui(op)).ok_or("LumiBar is busy; try again")?,
    }
    Ok(Value::Null)
}

fn apply_ui(op: SetOp) {
    match op {
        SetOp::Field(k, v) => theme::update(|s| apply_field(s, &k, v)),
        SetOp::Preset(p) => theme::update(|s| theme::apply_preset(s, &p)),
        SetOp::Accent(a) => theme::update(|s| s.accent = a),
        SetOp::Corners(c) => theme::update(|s| s.corners = c),
        SetOp::Tune(id, on) => tune::toggle(id, on),
        SetOp::Snippets(_) | SetOp::Ignored(_) | SetOp::Startup(..) => {}
    }
}

// ───────────────────────────── act ─────────────────────────────

#[derive(Debug, PartialEq)]
enum Act {
    WifiSignIn,
    WifiForget,
    CleanUp,
    CloseApp(String),
    Ignore(String),
    Unignore(String),
    PasteLink,
    CalendarRemove(usize),
    ConnectGoogle,
    TuneCleanse,
    TuneRestore,
    TuneAdminAll,
    RestartExplorer,
    Restart,
    Quit,
    FocusStart(Option<u32>),
    FocusStop,
    ClaudeOpen(String),
    ClaudeNew(String),
    OldSettings,
    OpenUrl(String),
    Bluetooth(bool),
    ScreenTime,
    Workspaces,
    QuickAdd(String),
    TaskDone(u64),
    OpenFile(String),
}

impl Describe for Act {
    fn describe(&self) -> String {
        match self {
            Act::WifiSignIn => "sign in to this Wi-Fi's portal".into(),
            Act::WifiForget => "forget the saved Wi-Fi sign-in".into(),
            Act::CleanUp => "delete temp files, empty the Recycle Bin and clear closed browsers' caches".into(),
            Act::CloseApp(n) => format!("close {n}"),
            Act::Ignore(n) => format!("ignore {n}"),
            Act::Unignore(n) => format!("stop ignoring {n}"),
            Act::PasteLink => "add the calendar link on the clipboard".into(),
            Act::CalendarRemove(i) => format!("remove calendar {i}"),
            Act::ConnectGoogle => "open Google Calendar's settings".into(),
            Act::TuneCleanse => "run (or undo) the recommended cleanse".into(),
            Act::TuneRestore => "restore every Windows default".into(),
            Act::TuneAdminAll => "apply every admin tweak (one UAC prompt)".into(),
            Act::RestartExplorer => "restart Explorer".into(),
            Act::Restart => "restart LumiBar".into(),
            Act::Quit => "quit LumiBar".into(),
            Act::FocusStart(m) => format!("start a {} min focus session", m.map_or("default".into(), |m| m.to_string())),
            Act::FocusStop => "stop the focus session".into(),
            Act::ClaudeOpen(p) => format!("bring {p}'s Claude terminal forward"),
            Act::ClaudeNew(p) => format!("open a new Claude session in {p}"),
            Act::OldSettings => "open the Settings window".into(),
            Act::OpenUrl(u) => format!("open {u}"),
            Act::Bluetooth(on) => format!("turn Bluetooth {}", if *on { "on" } else { "off" }),
            Act::ScreenTime => "open the Screen time sheet".into(),
            Act::Workspaces => "open Focus & workspaces".into(),
            // Shown under the add box while typing (a dry run).
            Act::QuickAdd(t) => calendar::quick_free(t).map(|(d, when)| format!("{} \u{00B7} {when}", d.title)).unwrap_or_default(),
            Act::TaskDone(id) => format!("tick or untick task {id}"),
            Act::OpenFile(p) => format!("open {p}"),
        }
    }
    fn ends_app(&self) -> bool {
        matches!(self, Act::Restart | Act::Quit)
    }
    fn check(&self) -> Result<(), String> {
        match self {
            Act::WifiForget if portal::saved().is_none() => Err("No saved Wi-Fi sign-in".into()),
            Act::CloseApp(n) if !drain::snapshot().iter().any(|p| p.2 == n.to_lowercase()) => Err(format!("{n} isn't running")),
            Act::ClaudeOpen(k) if !claude::known(k, false) => Err(format!("No Claude session or folder for {k}")),
            Act::QuickAdd(t) if calendar::quick_free(t).is_none() => Err("Say what it is, like \u{201C}lunch tomorrow 1pm\u{201D}".into()),
            // Only what the page was shown: never any path.
            Act::OpenFile(p) if !RECENT.lock().unwrap().1.as_ref().is_some_and(|l| l.iter().any(|f| f.0 == *p)) => Err("That file isn't in the recent list".into()),
            Act::ClaudeNew(k) if !claude::known(k, true) => Err(format!("No folder for {k}")),
            // UI thread busy: let it through, act_ui checks again.
            Act::CalendarRemove(i) => match on_ui(|| theme::settings().calendars.len()) {
                Some(n) if *i >= n => Err(format!("No calendar {i}")),
                _ => Ok(()),
            },
            _ => Ok(()),
        }
    }
}

fn arg_str(args: &Value, k: &str) -> Result<String, String> {
    args.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from).ok_or_else(|| format!("needs args.{k}"))
}

fn parse_act(name: &str, args: &Value) -> Result<Act, String> {
    Ok(match name {
        "wifi_sign_in" => Act::WifiSignIn,
        "wifi_forget" => Act::WifiForget,
        "clean_up" => Act::CleanUp,
        "close_app" => Act::CloseApp(arg_str(args, "name")?),
        "ignore_app" => Act::Ignore(arg_str(args, "name")?),
        "unignore_app" => Act::Unignore(arg_str(args, "name")?),
        "calendar_paste_link" => Act::PasteLink,
        "calendar_remove" => Act::CalendarRemove(args.get("index").and_then(Value::as_u64).ok_or("needs args.index")? as usize),
        "calendar_connect_google" => Act::ConnectGoogle,
        "tune_cleanse" => Act::TuneCleanse,
        "tune_restore" => Act::TuneRestore,
        "tune_admin_all" => Act::TuneAdminAll,
        "restart_explorer" => Act::RestartExplorer,
        "restart_lumibar" => Act::Restart,
        "quit_lumibar" => Act::Quit,
        "focus_start" => Act::FocusStart(match args.get("minutes") {
            None | Some(Value::Null) => None,
            Some(m) => Some(m.as_f64().filter(|m| m.is_finite()).ok_or("args.minutes needs a number")?.round().clamp(1.0, 180.0) as u32),
        }),
        "focus_stop" => Act::FocusStop,
        // `id` (a session's, from State) picks that exact session; `project`, its latest one.
        "claude_open" => Act::ClaudeOpen(arg_str(args, "id").or_else(|_| arg_str(args, "project"))?),
        "claude_new" => Act::ClaudeNew(arg_str(args, "project")?),
        "open_old_settings" => Act::OldSettings,
        "screentime_open" => Act::ScreenTime,
        "workspaces_open" => Act::Workspaces,
        "quick_add" => Act::QuickAdd(arg_str(args, "text")?.chars().take(200).collect()),
        "task_done" => Act::TaskDone(args.get("id").and_then(Value::as_u64).filter(|id| *id > 0).ok_or("needs args.id")?),
        "open_file" => Act::OpenFile(arg_str(args, "path")?),
        "bluetooth_set" => Act::Bluetooth(args.get("on").and_then(Value::as_bool).ok_or("needs args.on (true or false)")?),
        "open_url" => {
            let u = arg_str(args, "url")?;
            let l = u.to_ascii_lowercase();
            if !(l.starts_with("https://") || l.starts_with("ms-settings:")) || u.len() > 2048 || u.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Err("only https: and ms-settings: links open".into());
            }
            Act::OpenUrl(u)
        }
        _ => return Err(format!("unknown action {name}")),
    })
}

fn run_act(a: Act) -> Result<Value, String> {
    match a {
        // Blocking file work: on this connection's thread, one clean at a time.
        Act::CleanUp => {
            static CLEANING: AtomicBool = AtomicBool::new(false);
            if CLEANING.swap(true, Ordering::AcqRel) {
                return Err("Already cleaning".into());
            }
            let freed = cleanup::clean_junk();
            CLEANING.store(false, Ordering::Release);
            JUNK.lock().unwrap().0 = None; // rescan on the next state
            Ok(json!({ "freed_gb": gb(freed as f64) }))
        }
        Act::Restart => {
            event::action(Action::Restart);
            Ok(Value::Null)
        }
        Act::Quit => {
            event::action(Action::Quit);
            Ok(Value::Null)
        }
        // drain's helpers are any-thread (files, process probes, posted actions).
        Act::CloseApp(n) => drain::close(&n).then_some(Value::Null).ok_or_else(|| format!("Couldn't close {n}")),
        Act::Ignore(n) => {
            let mut l = drain::ignored();
            l.push(n);
            drain::set_ignored(l); // dedupes
            Ok(Value::Null)
        }
        Act::Unignore(n) => {
            let mut l = drain::ignored();
            l.retain(|x| !x.eq_ignore_ascii_case(&n));
            drain::set_ignored(l);
            Ok(Value::Null)
        }
        a => on_ui(move || act_ui(a)).unwrap_or_else(|| Err("LumiBar is busy; try again".into())),
    }
}

/// The rest run on the UI thread, with the old Settings window's exact logic.
fn act_ui(a: Act) -> Result<Value, String> {
    match a {
        Act::WifiSignIn => return tray::board_sign_in().map(Value::from).map_err(String::from),
        Act::WifiForget => match portal::saved() {
            Some((ssid, _)) => portal::forget(&ssid),
            None => return Err("No saved Wi-Fi sign-in".into()),
        },
        Act::PasteLink => {
            use calendar::Link;
            let url = snippets::clipboard_text().trim().to_string();
            let note = match calendar::classify(&url) {
                // A share link has no events in it: open that calendar's settings, where its secret address is.
                Link::Share(page) => {
                    crate::apps::launch(&page);
                    "That's a share link \u{2014} copy the Secret address in iCal format from the page that just opened."
                }
                Link::Other => "That isn't a calendar link. Copy the Secret address in iCal format (ends in .ics), then paste.",
                Link::Feed if !calendar::add_feed(url) => "That calendar is already added.",
                Link::Feed => "Added \u{2014} syncing now.",
            };
            return Ok(note.into());
        }
        Act::CalendarRemove(i) => {
            if i >= theme::settings().calendars.len() {
                return Err(format!("No calendar {i}"));
            }
            theme::update(move |s| {
                s.calendars.remove(i);
            });
        }
        Act::ConnectGoogle => {
            crate::apps::launch(GOOGLE_URL);
        }
        Act::TuneCleanse => {
            if tune::cleansed() > 0 {
                tune::undo_cleanse();
            } else {
                tune::cleanse();
            }
        }
        Act::TuneRestore => tune::restore_all(),
        Act::TuneAdminAll => tune::admin_all(),
        Act::RestartExplorer => tune::restart_explorer(),
        Act::FocusStart(m) => focus::command(Some(m.unwrap_or_else(focus::default_minutes))),
        Act::FocusStop => focus::command(None),
        Act::ClaudeOpen(p) if !claude::open(&p) => return Err(format!("No Claude session or folder for {p}")),
        Act::ClaudeNew(p) if !claude::new_session(&p) => return Err(format!("No folder for {p}")),
        Act::ClaudeOpen(_) | Act::ClaudeNew(_) => {}
        Act::OldSettings => super::super::settings_ui::open_old_settings(),
        Act::Bluetooth(on) => super::super::tray::board_bluetooth(on),
        Act::ScreenTime => {
            super::host::hide();
            super::super::screentime::open();
        }
        // No explicit hide: hiding the board first hands focus to the app below, and typing in
        // the workspace name goes there. The board hides itself once LumiBar takes focus.
        Act::Workspaces => focus::open_hub(),
        Act::QuickAdd(t) => match calendar::quick_free(&t) {
            Some((d, _)) => calendar::add_draft(d),
            None => return Err("Couldn't read that".into()),
        },
        Act::TaskDone(id) => calendar::toggle_done(id),
        Act::OpenFile(p) => {
            if !crate::apps::launch(&p) {
                return Err("Windows couldn't open that file".into());
            }
        }
        Act::OpenUrl(u) => {
            crate::apps::launch(&u);
        }
        Act::CleanUp | Act::Restart | Act::Quit | Act::CloseApp(_) | Act::Ignore(_) | Act::Unignore(_) => {}
    }
    Ok(Value::Null)
}

// ───────────────────────────── state ─────────────────────────────

fn gb(bytes: f64) -> f64 {
    (bytes / GB * 10.0).round() / 10.0
}

/// A value computed on a worker thread and refreshed when older than its max age:
/// (computed at, value, refresh running).
type Cached<T> = Mutex<(Option<Instant>, Option<T>, bool)>;
static JUNK: Cached<u64> = Mutex::new((None, None, false));
/// (key, name, on, all-users) of every startup app.
static STARTUP: Cached<Vec<(String, String, bool, bool)>> = Mutex::new((None, None, false));
/// (path, icon as a data URL) of the files opened last.
static RECENT: Cached<Vec<(String, String)>> = Mutex::new((None, None, false));

fn recent_list() -> Vec<(String, String)> {
    let icon = |png: Vec<u8>| format!("data:image/png;base64,{}", calendar::b64_encode(&png));
    super::super::files::shell::recent_with_icons(8).into_iter().map(|(p, png)| (p, png.map(icon).unwrap_or_default())).collect()
}

fn cached<T: Clone + Send + 'static>(c: &'static Cached<T>, max_age: Duration, f: fn() -> T) -> Option<T> {
    let mut g = c.lock().unwrap();
    if !g.2 && g.0.is_none_or(|t| t.elapsed() > max_age) {
        g.2 = true;
        std::thread::spawn(move || {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            }
            let v = f();
            *c.lock().unwrap() = (Some(Instant::now()), Some(v), false);
        });
    }
    g.1.clone()
}

fn startup_list() -> Vec<(String, String, bool, bool)> {
    tune::startup_apps().into_iter().map(|a| (a.key, a.name, a.on, a.machine)).collect()
}

/// System CPU load since the previous call (None on the first).
fn cpu_load() -> Option<f64> {
    use windows::Win32::Foundation::FILETIME;
    static LAST: Mutex<Option<(u64, u64)>> = Mutex::new(None);
    let (mut idle, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
    unsafe { windows::Win32::System::Threading::GetSystemTimes(Some(&mut idle as *mut _), Some(&mut kernel as *mut _), Some(&mut user as *mut _)) }.ok()?;
    let ft = |f: FILETIME| (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64;
    let now = (ft(idle), ft(kernel) + ft(user)); // kernel time includes idle time
    let (i0, t0) = LAST.lock().unwrap().replace(now)?;
    let dt = now.1.checked_sub(t0).filter(|&d| d > 0)?;
    Some((1.0 - now.0.saturating_sub(i0) as f64 / dt as f64).clamp(0.0, 1.0))
}

fn feed_kind(url: &str) -> &'static str {
    let l = url.to_ascii_lowercase();
    if l.contains("google.com") {
        "google"
    } else if l.contains("outlook.") || l.contains("office365.") || l.contains("live.com") {
        "outlook"
    } else {
        "ics"
    }
}

fn tweak_group(t: &tune::Tweak) -> &'static str {
    if tune::needs_admin(t) {
        "admin"
    } else if SNAPPY.contains(&t.id) {
        "snappy"
    } else {
        "ads"
    }
}

/// Everything that lives on the UI thread (thread_locals). Cheap reads only.
fn ui_state() -> Value {
    let st = theme::settings();
    let mut settings = serde_json::to_value(&st).unwrap_or_default();
    // Calendar links are secrets: labels only, never the URL.
    settings["calendars"] = st.calendars.iter().enumerate().map(|(i, u)| json!({ "index": i, "label": calendar::feed_label(u), "kind": feed_kind(u), "status": calendar::feed_status(u) })).collect();

    let now = calendar::now();
    let today0 = calendar::local_to_utc(calendar::utc_to_local(now).div_euclid(DAY) * DAY);
    let events: Vec<Value> = calendar::all()
        .into_iter()
        .filter(|a| a.end.max(a.start + 1) > today0 && a.start < now + 7 * DAY && !(a.task && a.done && a.start >= today0 + DAY))
        .take(50)
        .map(|a| json!({ "title": a.title, "start": a.start, "end": a.end, "all_day": a.all_day, "id": a.id, "task": a.task, "done": a.done, "location": a.location, "link": a.link }))
        .collect();

    let (total, yesterday, top, hours) = screentime::summary();
    let p = theme::palette();

    json!({
        "settings": settings,
        "theme": { "dark": p.dark, "accent": format!("#{:02X}{:02X}{:02X}", p.accent.R, p.accent.G, p.accent.B) },
        "health_pct": super::super::battery::health().map(|h| h.pct),
        "calendar": { "events": events },
        "screentime": { "total_ms": total, "yesterday_ms": yesterday, "top": top.into_iter().take(8).map(|(app, ms)| json!({ "app": app, "ms": ms })).collect::<Vec<_>>(), "hours": (hours.len() == 24).then_some(hours) },
        "focus": { "running": focus::focus_running(), "left_secs": focus::left_secs(), "default_min": focus::default_minutes(), "sessions_today": focus::sessions_today() },
        "corners": st.corners.iter().map(|k| CORNERS.iter().find(|c| c.0 == k).map_or("Off", |c| c.1)).collect::<Vec<_>>(),
        "tune": {
            "tweaks": TWEAK_NAMES.iter().filter_map(|(id, name, desc)| {
                let t = tune::find(id)?;
                let note = match tune::note(id) { "" => desc.to_string(), n => format!("{n} {desc}") };
                Some(json!({ "id": id, "name": name, "note": note, "group": tweak_group(t), "applied": tune::is_on(id) }))
            }).collect::<Vec<_>>(),
            "cleansed": tune::cleansed(),
        },
    })
}

/// The full State JSON (see the contract). Parts the UI thread didn't answer in time are left out.
fn state() -> Value {
    let mut ui = on_ui(ui_state).unwrap_or_else(|| json!({}));
    let mut v = tray::board_json();
    if let (Some(b), Some(h)) = (v["battery"].as_object_mut(), ui.as_object_mut().and_then(|o| o.remove("health_pct"))) {
        b.insert("health_pct".into(), h);
    }
    let (mem_total, load) = drain::memory();
    let (free, total) = cleanup::disk_space();
    let startup = cached(&STARTUP, Duration::from_secs(30), startup_list);
    let o = v.as_object_mut().unwrap();
    o.insert("version".into(), env!("CARGO_PKG_VERSION").into());
    o.insert("now".into(), calendar::now().into());
    o.insert("presets".into(), json!(theme::PRESETS));
    // drain::memory() reports a made-up 8 GB / 0% when Windows doesn't answer: show nothing then.
    o.insert("memory".into(), if load > 0.0 { json!({ "load": load, "used_gb": gb(mem_total as f64 * load), "total_gb": gb(mem_total as f64) }) } else { Value::Null });
    o.insert("cpu".into(), json!({ "load": cpu_load() }));
    o.insert("disk".into(), if total > 0 { json!({ "free_gb": gb(free as f64), "total_gb": gb(total as f64), "junk_gb": cached(&JUNK, Duration::from_secs(600), cleanup::junk_bytes).map(|j| gb(j as f64)) }) } else { Value::Null });
    o.insert("corner_actions".into(), json!(CORNERS.iter().map(|c| c.1).collect::<Vec<_>>()));
    // Any-thread sources (heavy() probes every process and may wait 0.5 s: never on the UI thread).
    let (n_today, held, by_app) = notify::stats();
    let (claude_secs, prompts) = claude::today();
    o.insert("claude".into(), json!({
        "sessions": claude::sessions().into_iter().map(|s| json!({ "id": s.id, "project": s.project, "dir": s.dir, "state": s.state, "since": s.since, "detail": s.detail, "task": s.task })).collect::<Vec<_>>(),
        "today_secs": claude_secs,
        "prompts_today": prompts,
        "recent_projects": claude::recent().into_iter().map(|(name, dir)| json!({ "name": name, "dir": dir })).collect::<Vec<_>>(),
    }));
    let recent = cached(&RECENT, Duration::from_secs(20), recent_list);
    o.insert("recent_files".into(), json!(recent.map(|l| l.into_iter().map(|(path, icon)| json!({ "path": path, "icon": icon })).collect::<Vec<_>>())));
    o.insert("heavy".into(), json!(drain::heavy()));
    o.insert("ignored_apps".into(), json!(drain::ignored()));
    o.insert("notifications".into(), json!({ "today": n_today, "held": held, "by_app": by_app.into_iter().map(|(app, count)| json!({ "app": app, "count": count })).collect::<Vec<_>>() }));
    o.insert("snippets".into(), json!(snippets::list().into_iter().map(|(code, text)| json!({ "code": code, "text": text })).collect::<Vec<_>>()));
    o.insert("lumibar".into(), json!({ "uptime_secs": STARTED.get().map(|t| t.elapsed().as_secs()), "hooks_connected": null }));
    if let Some(u) = ui.as_object_mut() {
        if let Some(t) = u.get_mut("tune").and_then(Value::as_object_mut) {
            t.insert("startup".into(), json!(startup.map(|l| l.into_iter().map(|(id, name, on, _)| json!({ "id": id, "name": name, "enabled": on, "impact": "unknown" })).collect::<Vec<_>>())));
        }
        o.append(u);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_head_reads_range_and_etag() {
        let r = parse_head("GET /x HTTP/1.1\r\nHost: a\r\nRange: bytes=100-\r\nIf-None-Match: \"abc\"").unwrap();
        assert_eq!(r.range, Some((100, None)));
        assert_eq!(r.if_none_match, "\"abc\"");
        assert_eq!(parse_head("GET /x HTTP/1.1\r\nRange: bytes=0-499").unwrap().range, Some((0, Some(499))));
        assert_eq!(parse_head("GET /x HTTP/1.1\r\nRange: bytes=-500").unwrap().range, None);
        assert_eq!(parse_head("GET /x HTTP/1.1\r\nHost: a").unwrap().range, None);
    }
    use std::io::Write;

    fn server(port: u16) -> Server {
        Server { port, token: "00112233445566778899aabbccddeeff".into() }
    }

    fn req(method: &str, target: &str, host: &str) -> Req {
        parse_head(&format!("{method} {target} HTTP/1.1\r\nHost: {host}\r\nX-Dry-Run: 1\r\nContent-Length: 12")).unwrap()
    }

    #[test]
    fn routes_need_token_and_host() {
        let sv = server(5000);
        let t = "?t=00112233445566778899aabbccddeeff";
        let ok = |m: &str, p: &str| route(&req(m, &format!("{p}{t}"), "127.0.0.1:5000"), &sv);
        assert_eq!(ok("GET", "/board"), Ok(Route::Page));
        assert_eq!(ok("GET", "/api/state"), Ok(Route::State));
        assert_eq!(ok("POST", "/api/set"), Ok(Route::Set));
        assert_eq!(ok("POST", "/api/act"), Ok(Route::Act));
        assert_eq!(ok("GET", "/api/set"), Err("404 Not Found"));
        assert_eq!(ok("GET", "/nope"), Err("404 Not Found"));
        // Wrong / missing token, wrong host (DNS rebinding), other port: 403.
        assert_eq!(route(&req("GET", "/board?t=00112233445566778899aabbccddeefe", "127.0.0.1:5000"), &sv), Err("403 Forbidden"));
        assert_eq!(route(&req("GET", "/board", "127.0.0.1:5000"), &sv), Err("403 Forbidden"));
        assert_eq!(route(&req("GET", &format!("/board{t}"), "evil.example:5000"), &sv), Err("403 Forbidden"));
        assert_eq!(route(&req("GET", &format!("/board{t}"), "localhost:5000"), &sv), Err("403 Forbidden"));
        assert_eq!(route(&req("GET", &format!("/nope{t}"), "127.0.0.1:5001"), &sv), Err("403 Forbidden"));
        let r = req("POST", "/api/set?t=x&y=1", "127.0.0.1:5000");
        assert!(r.dry && r.len == 12 && r.path == "/api/set" && r.query == "t=x&y=1");
        assert!(parse_head("GET board HTTP/1.1").is_none());
    }

    #[test]
    fn set_keys_validate_and_clamp() {
        let set = |k: &str, v: Value| parse_set(k, &v);
        assert_eq!(set("icon_size", json!(99)), Ok(SetOp::Field("icon_size".into(), json!(64.0))));
        assert_eq!(set("magnification", json!(0.2)), Ok(SetOp::Field("magnification".into(), json!(1.0))));
        assert_eq!(set("eye_interval_min", json!(5.4)), Ok(SetOp::Field("eye_interval_min".into(), json!(10))));
        assert_eq!(set("battery_limit", json!(85.6)), Ok(SetOp::Field("battery_limit".into(), json!(86))));
        assert_eq!(set("guard_threshold_gb", json!(20)), Ok(SetOp::Field("guard_threshold_gb".into(), json!(8.0))));
        assert_eq!(set("reminder_minutes", json!(30)), Ok(SetOp::Field("reminder_minutes".into(), json!(30))));
        assert!(set("reminder_minutes", json!(7)).is_err());
        assert!(set("icon_size", json!("big")).is_err());
        assert_eq!(set("quiet", json!(true)), Ok(SetOp::Field("quiet".into(), json!(true))));
        assert!(set("quiet", json!(1)).is_err());
        assert_eq!(set("claude_ask", json!("chime")), Ok(SetOp::Field("claude_ask".into(), json!("chime"))));
        assert!(set("claude_ask", json!("loud")).is_err());
        assert!(set("board_style", json!("analog")).is_ok() && set("board_style", json!("brutal")).is_err() && set("board_motion", json!("calm")).is_ok());
        for k in ["calendars", "workspaces", "pinned", "first_run_done", "nope"] {
            assert!(set(k, json!(true)).is_err(), "{k}");
        }
        assert_eq!(set("preset", json!("Pure Dark")), Ok(SetOp::Preset("Pure Dark".into())));
        assert!(set("preset", json!("Neon")).is_err());
        assert_eq!(set("accent", json!("#0a84ff")), Ok(SetOp::Accent("#0A84FF".into())));
        assert_eq!(set("accent", json!("system")), Ok(SetOp::Accent("system".into())));
        assert!(set("accent", json!("blue")).is_err());
        assert_eq!(set("corners", json!(["Show desktop", "Lock", "Search", "Off"])), Ok(SetOp::Corners(["desktop".into(), "lock".into(), "search".into(), "none".into()])));
        assert!(set("corners", json!(["Lock", "Lock", "Lock"])).is_err());
        assert!(set("corners", json!(["Lock", "Lock", "Lock", "Fly"])).is_err());
        assert_eq!(set("snippets", json!([{ "code": ";sig", "text": "Regards" }])), Ok(SetOp::Snippets(vec![(";sig".into(), "Regards".into())])));
        assert!(set("snippets", json!([{ "code": "sig", "text": "x" }])).is_err());
        assert!(set("snippets", json!([{ "code": ";ab", "text": "x" }, { "code": ";AB", "text": "y" }])).is_err());
        assert!(set("snippets", json!([{ "code": ";zzq", "text": "" }])).is_err()); // set_all would drop it
        assert_eq!(set("snippets", json!(false)), Ok(SetOp::Field("snippets".into(), json!(false))));
        assert_eq!(set("ignored_apps", json!(["steam", " ", "steam"])), Ok(SetOp::Ignored(vec!["steam".into()])));
        assert_eq!(set("tune:file_ext", json!(true)), Ok(SetOp::Tune("file_ext", true)));
        assert!(set("tune:nope", json!(true)).is_err());
        assert!(set("startup:run:Spotify", json!(false)).is_err()); // not in the (empty) list
        *STARTUP.lock().unwrap() = (Some(Instant::now()), Some(vec![("run:Spotify".into(), "Spotify".into(), true, false)]), false);
        assert_eq!(set("startup:run:Spotify", json!(false)), Ok(SetOp::Startup("run:Spotify".into(), false)));
        // Every clamp table key is a real numeric Settings field.
        let schema = serde_json::to_value(Settings::default()).unwrap();
        assert!(RANGES.iter().all(|r| schema[r.0].is_number()));
        assert!(TWEAK_NAMES.iter().all(|t| tune::find(t.0).is_some()) && TWEAK_NAMES.len() == tune::TWEAKS.len());
    }

    #[test]
    fn claude_ask_keeps_pause_media_in_step() {
        let mut s = Settings::default();
        apply_field(&mut s, "claude_ask", json!("silent"));
        assert!(!s.claude_pause_media && s.claude_ask == "silent");
        apply_field(&mut s, "claude_pause_media", json!(true));
        assert!(s.claude_pause_media && s.claude_ask == "pause");
        apply_field(&mut s, "icon_size", json!(40.0));
        assert_eq!(s.icon_size, 40.0);
    }

    #[test]
    fn actions_validate() {
        assert_eq!(parse_act("focus_start", &json!({ "minutes": 500 })), Ok(Act::FocusStart(Some(180))));
        assert_eq!(parse_act("focus_start", &Value::Null), Ok(Act::FocusStart(None)));
        assert_eq!(parse_act("close_app", &json!({ "name": "chrome" })), Ok(Act::CloseApp("chrome".into())));
        assert!(parse_act("close_app", &json!({})).is_err());
        assert_eq!(parse_act("calendar_remove", &json!({ "index": 1 })), Ok(Act::CalendarRemove(1)));
        assert!(parse_act("open_url", &json!({ "url": "https://example.com/a" })).is_ok());
        assert!(parse_act("open_url", &json!({ "url": "ms-settings:bluetooth" })).is_ok());
        for bad in ["http://example.com", "file:///C:/x", "javascript:alert(1)", "https://a b"] {
            assert!(parse_act("open_url", &json!({ "url": bad })).is_err(), "{bad}");
        }
        // The dashboard's add box, ticking a task, opening a recent file (only one it was shown).
        let add = parse_act("quick_add", &json!({ "text": "lunch tomorrow 1pm" })).unwrap();
        assert!(add.check().is_ok() && add.describe().starts_with("Lunch \u{00B7} Tomorrow 1:00 PM"), "{}", add.describe());
        assert!(parse_act("quick_add", &json!({ "text": "  " })).is_err());
        assert!(parse_act("task_done", &json!({ "id": 0 })).is_err() && parse_act("task_done", &json!({ "id": 3 })) == Ok(Act::TaskDone(3)));
        assert!(parse_act("open_file", &json!({ "path": r"C:\Windows\System32\cmd.exe" })).unwrap().check().is_err());
        assert!(parse_act("format_c", &Value::Null).is_err());
        assert!(Act::Quit.ends_app() && !Act::FocusStop.ends_app());
        assert_eq!(parse_act("claude_open", &json!({ "id": "s-1", "project": "nexus" })), Ok(Act::ClaudeOpen("s-1".into())));
        assert_eq!(parse_act("claude_open", &json!({ "project": "nexus" })), Ok(Act::ClaudeOpen("nexus".into())));
        // Dry runs check state too: nothing by these names exists.
        assert!(Act::CloseApp("no-such-app-lumibar.exe".into()).check().is_err());
        assert!(Act::ClaudeOpen("no-such-project-lumibar".into()).check().is_err());
        assert!(Act::ClaudeNew("no-such-project-lumibar".into()).check().is_err());
        assert!(Act::FocusStop.check().is_ok());
    }

    #[test]
    fn state_shape() {
        let v = tray::board_json();
        for k in ["battery", "wifi", "bluetooth", "buds"] {
            assert!(v.get(k).is_some(), "{k}");
        }
        assert!(v["wifi"].get("saved_signin").is_some());
        let schema = serde_json::to_value(Settings::default()).unwrap();
        assert!(schema.get("calendars").is_some() && schema.get("eye_interval_min").is_some());
        assert_eq!(feed_kind("https://calendar.google.com/calendar/ical/x/basic.ics"), "google");
        assert_eq!(feed_kind("https://outlook.office365.com/owa/calendar/x/calendar.ics"), "outlook");
        assert_eq!(feed_kind("webcal://example.edu/t.ics"), "ics");
        assert_eq!(gb(1.5 * GB), 1.5);
    }

    /// Over real loopback HTTP: 403s, the page, and dry runs (which never reach the UI thread).
    #[test]
    fn serves_over_loopback() {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        let sv = Arc::new(server(port));
        let tok = sv.token.clone();
        std::thread::spawn(move || serve(l, sv));
        let call = |head: &str, body: &str| -> String {
            let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            write!(c, "{head}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            let mut out = String::new();
            let _ = c.read_to_string(&mut out);
            out
        };
        let host = format!("Host: 127.0.0.1:{port}");
        assert!(call(&format!("GET /board?t=bad HTTP/1.1\r\n{host}"), "").starts_with("HTTP/1.1 403"));
        assert!(call(&format!("GET /board?t={tok} HTTP/1.1\r\nHost: attacker.test:{port}"), "").starts_with("HTTP/1.1 403"));
        let page = call(&format!("GET /board?t={tok} HTTP/1.1\r\n{host}"), "");
        assert!(page.starts_with("HTTP/1.1 200") && page.contains("Content-Security-Policy") && !page.contains("Access-Control"));
        let dry = |path: &str, body: &str| -> Value {
            let r = call(&format!("POST {path}?t={tok} HTTP/1.1\r\n{host}\r\nX-Dry-Run: 1"), body);
            serde_json::from_str(r.split_once("\r\n\r\n").unwrap().1).unwrap()
        };
        let v = dry("/api/set", r#"{"key":"icon_size","value":100}"#);
        assert_eq!((v["ok"].clone(), v["dry_run"].clone(), v["would"].clone()), (json!(true), json!(true), json!("set icon_size to 64.0")));
        let v = dry("/api/act", r#"{"name":"quit_lumibar"}"#);
        assert_eq!((v["ok"].clone(), v["would"].clone()), (json!(true), json!("quit LumiBar")));
        let v = dry("/api/set", r#"{"key":"calendars","value":[]}"#);
        assert_eq!((v["ok"].clone(), v["dry_run"].clone()), (json!(false), json!(true)));
        assert!(v["error"].is_string());
    }
}
