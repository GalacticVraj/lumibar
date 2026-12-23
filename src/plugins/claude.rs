//! Claude Code × LumiBar. Claude Code hooks run `LumiBar.exe --claude <Event>` with the hook JSON on
//! stdin; that tiny bridge process (no GUI, no single-instance logic) finds the terminal hosting
//! the session and hands one tab-separated line to the running instance via WM_COPYDATA.
//!
//! In the island: a low-key "⟳ project · 4:12" pill while Claude works (1 s timer only then),
//! "Claude needs you" (priority 85: peeks the dock, shows the fullscreen card, soft chime,
//! optional media pause) until the terminal is focused, and "✓ Done · took 12 min" for 8 s.
//! Clicking any of them brings the terminal forward.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Foundation::TimeSpan;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
use windows::Win32::Media::Audio::{PlaySoundW, SND_ALIAS, SND_ASYNC, SND_NODEFAULT};
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::{AnimationIterationBehavior, ContainerVisual, Visual};

use super::notify::{toast, Icon, ORANGE};
use super::Plugin;
use crate::event::{self, Action, Event, ShellEv};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion;
use crate::theme::{palette, settings};
use crate::ui::{Fill, Img, Label, View};
use crate::win;

/// The Claude spark (assets/claude-spark.png) marks every Claude Code notice in the island.
fn spark() -> Icon {
    thread_local! {
        static SPARK: Option<windows::Win32::Graphics::Imaging::IWICBitmapSource> = decode_image(include_bytes!("../../assets/claude-spark.png"));
    }
    SPARK.with(|s| s.clone()).map(Icon::Image).unwrap_or(Icon::Glyph("\u{E99A}", ORANGE))
}

/// `dwData` of the WM_COPYDATA the bridge sends ("NXCC").
pub const COPYDATA_ID: usize = 0x4E58_4343;
/// Preview (posted via win::WM_POKE_NEXUS): Working → NeedsYou → Done, 4 s apart.
pub const TIMER_PREVIEW: usize = 0xC1A0;
const TIMER_TICK: usize = 0xC1A1;
const TIMER_PREVIEW_STEP: usize = 0xC1A2;
const STALE: Duration = Duration::from_secs(30 * 60);
const WT_CLASS: &str = "CASCADIA_HOSTING_WINDOW_CLASS";

// ───────────────────────────── bridge (hook process) ─────────────────────────────

/// `LumiBar.exe --claude <Event>`: forward one hook to the running instance. Never prints, never
/// fails, returns within ~150 ms even if LumiBar isn't running or stdin never closes.
pub fn bridge(arg: Option<&str>) {
    let _ = std::panic::catch_unwind(|| {
        let json = read_stdin(64 * 1024, 50);
        let target = win::instance();
        // LUMIBAR_DEBUG=1: resolve and log even with no instance running (hook diagnostics).
        if target.is_none() && std::env::var_os("LUMIBAR_DEBUG").is_none() {
            return;
        }
        let f = |k| field(&json, k);
        let ev = arg.map(str::to_string).unwrap_or_else(|| f("hook_event_name"));
        let detail = if ev == "PreToolUse" { tool_detail(&json) } else { String::new() };
        // A new prompt rides in `message`: it becomes the session's task on the dashboard.
        let message = if ev == "UserPromptSubmit" { task_of(&f("prompt")) } else { f("message") };
        let name = ev.clone();
        let payload = encode(&Msg { ev, session: f("session_id"), project: project_of(&f("cwd")), hwnd: terminal_hwnd(), message, dir: f("cwd"), detail });
        let sent = target.is_some_and(|t| win::copy_data(t, COPYDATA_ID, payload.as_bytes(), 60));
        crate::dlog(&format!("claude bridge: sent={sent} {name}")); // (never the prompt itself)
    });
}

/// Up to `cap` bytes of stdin, waiting at most `ms` (a TTY or a writer that never closes
/// doesn't hold us: the reader thread dies with the process).
fn read_stdin(cap: usize, ms: u64) -> Vec<u8> {
    use std::io::Read;
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let mut input = std::io::stdin().lock();
        while let Ok(n @ 1..) = input.read(&mut buf) {
            if tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_millis(ms);
    let mut out = Vec::new();
    while out.len() < cap {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(c) => out.extend(c),
            Err(_) => break, // EOF or deadline
        }
    }
    out.truncate(cap);
    out
}

/// A top-level string field of the hook JSON. Falls back to a key scan when the JSON was cut at
/// the 64 KB cap (a huge pasted prompt): session_id / cwd come first in Claude's output.
fn field(json: &[u8], key: &str) -> String {
    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(json) {
        return v.get(key).and_then(|x| x.as_str()).unwrap_or("").to_string();
    }
    let text = String::from_utf8_lossy(json);
    let pat = format!("\"{key}\"");
    let mut from = 0;
    while let Some(i) = text[from..].find(&pat) {
        let rest = text[from + i + pat.len()..].trim_start();
        if let Some(v) = rest.strip_prefix(':') {
            // A quoted key followed by ':' can only be a key (quotes inside strings are escaped).
            return serde_json::Deserializer::from_str(v.trim_start()).into_iter::<String>().next().and_then(Result::ok).unwrap_or_default();
        }
        from += i + pat.len();
    }
    String::new()
}

/// What a PreToolUse is doing, for the board: "Editing dot.rs", "Running a command". Only the file
/// name is kept (never a command line or its arguments).
fn tool_detail(json: &[u8]) -> String {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(json) else { return String::new() };
    let input = &v["tool_input"];
    let file = ["file_path", "notebook_path", "path"].iter().find_map(|k| input[*k].as_str()).map(|p| project_of(p)).unwrap_or_default();
    let on = |verb: &str| if file.is_empty() { verb.to_string() } else { format!("{verb} {file}") };
    match v["tool_name"].as_str().unwrap_or("") {
        "" => String::new(),
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => on("Editing"),
        "Read" => on("Reading"),
        "Bash" | "PowerShell" => "Running a command".into(),
        "Grep" | "Glob" => "Searching".into(),
        "WebFetch" | "WebSearch" => "Browsing the web".into(),
        "Task" | "Agent" => "Running an agent".into(),
        t => clean(t, 40),
    }
}

/// "E:\Project\nexus\" → "nexus".
fn project_of(cwd: &str) -> String {
    cwd.split(['\\', '/']).filter(|s| !s.is_empty()).last().unwrap_or("Claude").to_string()
}

/// The window showing this Claude session (0 = unknown). First the console route (classic
/// console windows; ConPTY's pseudo window is owned by the terminal window), then the first
/// ancestor process owning a visible app window. Claude starts hooks through Git Bash with a
/// windowless console, and MSYS forks break the Windows parent chain, so last: walk up from the
/// running claude.exe processes, if they all lead to one window.
fn terminal_hwnd() -> isize {
    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(pid: u32) -> i32;
        fn FreeConsole() -> i32;
        fn GetConsoleWindow() -> isize;
    }
    unsafe {
        if AttachConsole(u32::MAX) != 0 {
            let c = HWND(GetConsoleWindow() as *mut _);
            FreeConsole();
            if !c.0.is_null() {
                for h in [GetAncestor(c, GA_ROOTOWNER), c] {
                    if !h.0.is_null() && IsWindowVisible(h).as_bool() {
                        return h.0 as isize;
                    }
                }
            }
        }
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return 0 };
        let mut procs: HashMap<u32, (u32, String)> = HashMap::new();
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            procs.insert(e.th32ProcessID, (e.th32ParentProcessID, String::from_utf16_lossy(&e.szExeFile[..n]).to_lowercase()));
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = windows::Win32::Foundation::CloseHandle(snap);
        let up = |mut pid: u32| {
            for _ in 0..12 {
                pid = procs.get(&pid)?.0;
                match procs.get(&pid) {
                    Some((_, name)) if name != "explorer.exe" => {}
                    _ => return None, // gone, or the shell itself (its taskbar is no terminal)
                }
                if let Some(h) = window_of(pid) {
                    return Some(h);
                }
            }
            None
        };
        if let Some(h) = up(GetCurrentProcessId()) {
            return h;
        }
        let mut wins: Vec<isize> = procs.iter().filter(|(_, (_, n))| n == "claude.exe").filter_map(|(&p, _)| up(p)).collect();
        wins.dedup();
        if wins.len() == 1 { wins[0] } else { 0 }
    }
}

/// The topmost visible, titled, unowned app window of a process.
fn window_of(pid: u32) -> Option<isize> {
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
        let st = &mut *(lp.0 as *mut (u32, isize));
        let mut p = 0u32;
        GetWindowThreadProcessId(h, Some(&mut p));
        let tool = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0;
        let owned = GetWindow(h, GW_OWNER).is_ok_and(|o| !o.0.is_null());
        if p == st.0 && IsWindowVisible(h).as_bool() && !tool && !owned && GetWindowTextLengthW(h) > 0 {
            st.1 = h.0 as isize;
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut st = (pid, 0isize);
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut st as *mut _ as isize));
    }
    (st.1 != 0).then_some(st.1)
}

// ───────────────────────────── wire format ─────────────────────────────

#[derive(Clone, Debug, PartialEq)]
struct Msg {
    ev: String,
    session: String,
    project: String,
    hwnd: isize,
    message: String,
    /// The session's working directory (cwd), and what it's doing (PreToolUse only).
    dir: String,
    detail: String,
}

/// The dashboard's one-line summary of a prompt: whitespace collapsed, about 140 characters.
fn task_of(prompt: &str) -> String {
    let one = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > 140 {
        format!("{}\u{2026}", one.chars().take(139).collect::<String>().trim_end())
    } else {
        one
    }
}

fn clean(s: &str, max: usize) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).take(max).collect()
}

/// `event \t session \t project \t hwnd \t message \t dir \t detail` (UTF-8, control chars
/// flattened; an older bridge's 5-field line still decodes).
fn encode(m: &Msg) -> String {
    format!("{}\t{}\t{}\t{}\t{}\t{}\t{}", clean(&m.ev, 40), clean(&m.session, 100), clean(&m.project, 100), m.hwnd, clean(&m.message, 300), clean(&m.dir, 400), clean(&m.detail, 80))
}

fn decode(s: &str) -> Option<Msg> {
    let mut p = s.splitn(7, '\t');
    let ev = p.next()?.to_string();
    let mut session = p.next()?.to_string();
    let project = p.next()?.to_string();
    let hwnd = p.next()?.parse().ok()?;
    let message = p.next().unwrap_or("").to_string();
    let dir = p.next().unwrap_or("").to_string();
    let detail = p.next().unwrap_or("").to_string();
    // No session_id in the payload: one session per working directory (or project).
    if session.is_empty() {
        session = if dir.is_empty() { project.clone() } else { dir.to_lowercase() };
    }
    Some(Msg { ev, session, project, hwnd, message, dir, detail })
}

thread_local! {
    /// The live session for the Settings dashboard: (turn start, needs you).
    static NOW: Cell<Option<(Instant, bool)>> = const { Cell::new(None) };
    static PROJECT: RefCell<String> = const { RefCell::new(String::new()) };
}

/// The most recent live Claude session: (project, turn start, needs you).
pub(crate) fn session() -> Option<(String, Instant, bool)> {
    NOW.with(|n| n.get()).map(|(t, needs)| (PROJECT.with(|p| p.borrow().clone()), t, needs))
}

// ───────────────────────────── board ─────────────────────────────
// The UI thread publishes a snapshot here; the board's server thread reads it.

/// One Claude Code session for the board. `state`: "working" | "waiting" | "idle"; `since`: unix
/// seconds the state (for working: the turn) began; `detail`: last tool action or what it asks.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub(crate) struct ClaudeSession {
    /// The session's key (Claude's session_id, else its dir): what `open` takes to pick this one.
    pub id: String,
    pub project: String,
    pub dir: String,
    pub state: &'static str,
    pub since: i64,
    pub detail: String,
    /// The last prompt, one line ("" if unknown).
    pub task: String,
}

#[derive(Default)]
struct Board {
    /// Live sessions (most recent first) with their terminal window.
    sessions: Vec<(ClaudeSession, isize)>,
    /// (project, dir) seen this run, most recent first.
    recent: Vec<(String, String)>,
    day: (u16, u16, u16),
    /// Seconds with at least one session working, and prompts sent, today.
    secs: f64,
    prompts: u32,
}

impl Board {
    fn roll(&mut self, day: (u16, u16, u16)) {
        if day != self.day {
            self.day = day;
            self.secs = 0.0;
            self.prompts = 0;
        }
    }
}

// ponytail: today's counts live in memory (a LumiBar restart starts them over); persist if that matters.
static BOARD: std::sync::Mutex<Board> = std::sync::Mutex::new(Board { sessions: Vec::new(), recent: Vec::new(), day: (0, 0, 0), secs: 0.0, prompts: 0 });

fn board<R>(f: impl FnOnce(&mut Board) -> R) -> R {
    f(&mut BOARD.lock().unwrap_or_else(|e| e.into_inner()))
}

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn board_session(id: &str, s: &Session, now: Instant, unix: i64) -> ClaudeSession {
    let ago = |t: Instant| unix - now.saturating_duration_since(t).as_secs() as i64;
    let (state, since, detail) = match &s.state {
        State::Working => ("working", ago(s.since), s.detail.clone()),
        State::NeedsYou(why) => ("waiting", ago(s.changed), why.clone()),
        State::Done(_) => ("idle", ago(s.changed), s.detail.clone()),
    };
    ClaudeSession { id: id.to_string(), project: s.project.clone(), dir: s.dir.clone(), state, since, detail, task: s.task.clone() }
}

/// Live Claude Code sessions, most recent first (idle ones drop after 30 min of silence).
pub(crate) fn sessions() -> Vec<ClaudeSession> {
    board(|b| b.sessions.iter().map(|(s, _)| s.clone()).collect())
}

/// (projects seen this run, most recent first): (name, dir).
pub(crate) fn recent() -> Vec<(String, String)> {
    board(|b| b.recent.clone())
}

/// (seconds Claude spent working today, prompts sent today), since LumiBar started.
pub(crate) fn today() -> (u64, u32) {
    board(|b| {
        b.roll(super::notify::local_day());
        (b.secs as u64, b.prompts)
    })
}

/// (terminal window, dir) of the session with this id, else the most recent session of this
/// project, else the dir that project last ran in.
fn find(key: &str) -> Found {
    board(|b| {
        let by_id = b.sessions.iter().any(|(s, _)| s.id == key);
        let s = b.sessions.iter().filter(|(s, _)| if by_id { s.id == key } else { s.project == key });
        let hwnd = s.clone().map(|(_, h)| *h).find(|&h| h != 0).unwrap_or(0);
        let live = s.clone().any(|(s, _)| s.state != "idle");
        let project = s.clone().map(|(s, _)| s.project.clone()).next().unwrap_or_else(|| key.to_string());
        let dir = s.map(|(s, _)| s.dir.clone()).chain(b.recent.iter().filter(|r| r.0 == key).map(|r| r.1.clone())).find(|d| !d.is_empty());
        Found { hwnd, dir, live, project }
    })
}

struct Found {
    hwnd: isize,
    dir: Option<String>,
    /// A matched session is working or waiting (its terminal is open somewhere).
    live: bool,
    project: String,
}

/// Can `open` (or, with `new`, `new_session`) act on this session id or project?
pub(crate) fn known(key: &str, new: bool) -> bool {
    let f = find(key);
    f.dir.is_some() || (!new && (f.hwnd != 0 || f.live))
}

/// Open / Answer / Resume on the board:
/// - a live session (working or waiting): bring its terminal forward: the window its hooks
///   reported, else the terminal window showing Claude. Never a new window: a live session
///   already has one, and a fresh empty terminal is what made "Open" look broken.
/// - a finished session: a terminal in the folder it started in, running `claude --continue`
///   (picks that conversation back up).
/// False if there was nothing to do (the board says so).
pub(crate) fn open(key: &str) -> bool {
    let f = find(key);
    let activate = |h: isize| {
        event::action(Action::Activate(h));
        true
    };
    if f.hwnd != 0 && unsafe { IsWindow(win::hwnd_of(f.hwnd)).as_bool() } {
        return activate(f.hwnd);
    }
    if f.live {
        let h = terminal_window_for(&f.project);
        return h != 0 && activate(h);
    }
    f.dir.is_some_and(|d| terminal(&d, &["claude", "--continue"]))
}

/// A new terminal in that project's folder, running a fresh `claude`. False without a folder.
pub(crate) fn new_session(project: &str) -> bool {
    find(project).dir.is_some_and(|d| terminal(&d, &["claude"]))
}

fn terminal(dir: &str, run: &[&str]) -> bool {
    use std::os::windows::process::CommandExt;
    if !std::path::Path::new(dir).is_dir() {
        return false;
    }
    let mut wt = std::process::Command::new("wt.exe");
    wt.args(["-d", dir, "cmd", "/k"]).args(run);
    wt.spawn().is_ok() || {
        // No Windows Terminal: a classic console (CREATE_NEW_CONSOLE).
        let mut cmd = std::process::Command::new("cmd.exe");
        cmd.arg("/k").args(run);
        cmd.current_dir(dir).creation_flags(0x10).spawn().is_ok()
    }
}

/// Terminal apps a Claude session can run in.
const TERMINALS: [&str; 10] = ["windowsterminal.exe", "openconsole.exe", "conhost.exe", "cmd.exe", "powershell.exe", "pwsh.exe", "code.exe", "wezterm-gui.exe", "alacritty.exe", "mintty.exe"];

/// The visible terminal window most likely showing this Claude session: one whose title shows
/// Claude (it titles its tab "✳ …" while working) or the project, else the topmost terminal.
/// 0 when no terminal window is open.
fn terminal_window_for(project: &str) -> isize {
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
        let v = &mut *(lp.0 as *mut Vec<(HWND, u32)>);
        let owner = GetWindow(h, GW_OWNER).map_or(true, |o| o.0.is_null());
        if IsWindowVisible(h).as_bool() && owner {
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, Some(&mut pid));
            v.push((h, pid));
        }
        BOOL(1)
    }
    let names = process_names();
    let mut wins: Vec<(HWND, u32)> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut wins as *mut _ as isize));
    }
    // EnumWindows walks top to bottom, so the first match is the most recently used.
    let terms: Vec<(isize, String)> = wins
        .into_iter()
        .filter(|(_, pid)| names.get(pid).is_some_and(|n| TERMINALS.contains(&n.as_str())))
        .map(|(h, _)| (h.0 as isize, crate::shell::window_title(h)))
        .filter(|(_, title)| !title.is_empty())
        .collect();
    pick_terminal(&terms, project)
}

/// Pure choice for `terminal_window_for` (tested): Claude-titled, then project-titled, then topmost.
fn pick_terminal(terms: &[(isize, String)], project: &str) -> isize {
    let p = project.to_lowercase();
    let has = |t: &str, f: &dyn Fn(&str) -> bool| terms.iter().find(|(_, title)| f(&title.to_lowercase())).map(|w| w.0).filter(|_| !t.is_empty());
    has("claude", &|t| t.contains('\u{2733}') || t.contains("claude"))
        .or_else(|| has(&p, &|t| !p.is_empty() && t.contains(&p)))
        .or_else(|| terms.first().map(|w| w.0))
        .unwrap_or(0)
}

/// pid → lower-case exe name of every running process.
fn process_names() -> HashMap<u32, String> {
    let mut out = HashMap::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            out.insert(e.th32ProcessID, String::from_utf16_lossy(&e.szExeFile[..n]).to_lowercase());
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = windows::Win32::Foundation::CloseHandle(snap);
    }
    out
}

/// `claude_ask` → (chime, pause media). Unknown values act like the default "pause".
fn ask_mode(ask: &str) -> (bool, bool) {
    match ask {
        "chime" => (true, false),
        "silent" => (false, false),
        _ => (true, true),
    }
}

/// Keep `claude_pause_media == (claude_ask == "pause")`. `ask_moved`: claude_ask is the one that
/// changed (the board); otherwise the old toggle wins (old Settings window, or an older file).
fn reconcile(ask: &str, pause: bool, ask_moved: bool) -> (String, bool) {
    let ask = if matches!(ask, "pause" | "chime" | "silent") { ask } else { "pause" };
    if (ask == "pause") == pause {
        (ask.into(), pause)
    } else if ask_moved {
        (ask.into(), ask == "pause")
    } else {
        ((if pause { "pause" } else { "chime" }).into(), pause)
    }
}

// ───────────────────────────── model ─────────────────────────────

#[derive(Clone, Debug, PartialEq)]
enum State {
    Working,
    NeedsYou(String),
    Done(Duration),
}

struct Session {
    project: String,
    dir: String,
    hwnd: isize,
    state: State,
    /// Start of the current turn.
    since: Instant,
    /// When the state last changed (waiting / idle since).
    changed: Instant,
    last: Instant,
    /// Last tool action ("Editing dot.rs").
    detail: String,
    /// What it was asked to do (the last prompt, one line).
    task: String,
}

/// What the UI should do about a message.
#[derive(Debug, PartialEq)]
enum Change {
    Nothing,
    Working,
    NeedsYou,
    Done(Duration),
    Agent,
    Ended,
}

fn apply(sessions: &mut HashMap<String, Session>, m: &Msg, now: Instant) -> Change {
    sessions.retain(|_, s| now.duration_since(s.last) < STALE);
    if m.ev == "SessionEnd" {
        return if sessions.remove(&m.session).is_some() { Change::Ended } else { Change::Nothing };
    }
    let known = sessions.contains_key(&m.session);
    let s = sessions.entry(m.session.clone()).or_insert_with(|| Session { project: m.project.clone(), dir: String::new(), hwnd: 0, state: State::Done(Duration::ZERO), since: now, changed: now, last: now, detail: String::new(), task: String::new() });
    s.last = now;
    if s.dir.is_empty() {
        if !m.dir.is_empty() {
            s.dir = m.dir.clone();
            s.project = project_of(&m.dir);
        } else if !m.project.is_empty() {
            s.project = m.project.clone();
        }
    }
    if !m.detail.is_empty() {
        s.detail = m.detail.clone();
    }
    if m.hwnd != 0 {
        s.hwnd = m.hwnd;
    }
    let before = std::mem::discriminant(&s.state);
    let change = transition(s, m, known, now);
    if std::mem::discriminant(&s.state) != before {
        s.changed = now;
    }
    change
}

fn transition(s: &mut Session, m: &Msg, known: bool, now: Instant) -> Change {
    match m.ev.as_str() {
        "UserPromptSubmit" => {
            s.state = State::Working;
            s.since = now;
            if !m.message.is_empty() {
                s.task = m.message.clone();
                s.detail.clear(); // a new turn: the old step no longer applies
            }
            Change::Working
        }
        "PreToolUse" => match s.state {
            State::Working if known => Change::Nothing, // activity only: no UI churn
            State::NeedsYou(_) => {
                s.state = State::Working; // same turn: keep its start
                Change::Working
            }
            _ => {
                s.state = State::Working;
                s.since = now;
                Change::Working
            }
        },
        "Notification" => {
            s.state = State::NeedsYou(reason(&m.message));
            Change::NeedsYou
        }
        "Stop" => {
            let took = if known && !matches!(s.state, State::Done(_)) { now.duration_since(s.since) } else { Duration::ZERO };
            s.state = State::Done(took);
            Change::Done(took)
        }
        "SubagentStop" => Change::Agent,
        _ => Change::Nothing,
    }
}

/// Short island wording for a Notification message.
fn reason(msg: &str) -> String {
    let m = msg.to_lowercase();
    if m.contains("permission") || m.contains("approv") {
        "approve a tool".into()
    } else if m.is_empty() || m.contains("waiting for") || m.contains("idle") {
        "waiting for you".into()
    } else {
        let t: String = msg.chars().take(40).collect();
        if t.len() < msg.len() { format!("{}\u{2026}", t.trim_end()) } else { t }
    }
}

/// Live elapsed: "0:42", "4:12", "1:05:09".
fn clock(d: Duration) -> String {
    let t = d.as_secs();
    if t >= 3600 { format!("{}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60) } else { format!("{}:{:02}", t / 60, t % 60) }
}

/// "took 42 s", "took 12 min", "took 1 h 5 min" ("" when unknown).
fn took(d: Duration) -> String {
    match d.as_secs() {
        0 => String::new(),
        t @ 1..=59 => format!("took {t} s"),
        t @ 60..=3599 => format!("took {} min", t / 60),
        t => format!("took {} h {} min", t / 3600, t / 60 % 60),
    }
}

// ───────────────────────────── working pill ─────────────────────────────

/// "✳ project · 4:12": the Claude spark slowly turns while Claude works (a compositor loop,
/// no frames from us).
struct Pill {
    root: ContainerVisual,
    label: Label,
    _spark: Option<Img>,
}

impl Pill {
    fn new(text: &str) -> Pill {
        let p = palette();
        let root = container();
        let h = island::content_height();
        let a = s(15.0);
        let spin = container();
        spin.frame(s(2.0), ((h - a) / 2.0).round(), a, a);
        let mut spark_img = None;
        if let Icon::Image(src) = spark() {
            let mut img = Img::new();
            img.set_image(Some(&src), a, a);
            img.frame(0.0, 0.0, a, a, 0.0);
            add(&spin, &img.visual);
            spark_img = Some(img);
        } else {
            let r = s(2.0);
            for (i, alpha) in [1.0, 0.6, 0.3].into_iter().enumerate() {
                let ang = i as f32 * std::f32::consts::TAU / 3.0;
                let (cx, cy) = (a / 2.0 + (a / 2.0 - r) * ang.sin(), a / 2.0 - (a / 2.0 - r) * ang.cos());
                let dot = Fill::new(with_alpha(p.accent, alpha));
                dot.frame(cx - r, cy - r, r * 2.0, r * 2.0, r);
                add(&spin, &dot.visual);
            }
        }
        let _ = spin.SetCenterPoint(v3(a / 2.0, a / 2.0));
        if let (Ok(anim), Ok(lin)) = (comp().CreateScalarKeyFrameAnimation(), comp().CreateLinearEasingFunction()) {
            let _ = anim.InsertKeyFrame(0.0, 0.0);
            let _ = anim.InsertKeyFrameWithEasingFunction(1.0, 360.0, &lin);
            let _ = anim.SetDuration(TimeSpan { Duration: 12_000_000 });
            let _ = anim.SetIterationBehavior(AnimationIterationBehavior::Forever);
            let _ = spin.StartAnimation(&"RotationAngleInDegrees".into(), &anim);
        }
        let label = Label::new(text, Font::text(12.5), p.subtext, s(220.0));
        add(&root, &spin);
        add(&root, &label.visual);
        let pill = Pill { root, label, _spark: spark_img };
        pill.layout();
        pill
    }
    fn layout(&self) {
        let h = island::content_height();
        self.label.pos(s(2.0) + s(15.0) + s(8.0), ((h - self.label.h) / 2.0).round());
    }
    fn set(&mut self, text: &str) {
        self.label.set_text(text);
        self.layout();
    }
}

impl View for Pill {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (s(2.0) + s(15.0) + s(8.0) + self.label.w + s(2.0), island::content_height())
    }
    fn theme_changed(&mut self) {
        self.label.set_color(palette().subtext);
    }
}

// ───────────────────────────── plugin ─────────────────────────────

fn chime() {
    if !crate::dock::mic_live() {
        unsafe {
            let _ = PlaySoundW(w!("Notification.Default"), None, SND_ALIAS | SND_ASYNC | SND_NODEFAULT);
        }
    }
}

/// Is `fg` the terminal of a session whose window is `hwnd` (any Windows Terminal if unknown)?
fn is_terminal(hwnd: isize, fg: isize) -> bool {
    fg != 0 && if hwnd != 0 { fg == hwnd } else { crate::shell::class_name(win::hwnd_of(fg)) == WT_CLASS }
}

fn foreground() -> isize {
    unsafe { GetForegroundWindow().0 as isize }
}

/// Who gets the "needs you" slot next: the latest session still waiting whose terminal isn't
/// already in front (`fg`).
fn next_alert(sessions: &HashMap<String, Session>, fg: isize) -> Option<String> {
    sessions.iter().filter(|(_, s)| matches!(s.state, State::NeedsYou(_)) && !is_terminal(s.hwnd, fg)).max_by_key(|(_, s)| s.changed).map(|(k, _)| k.clone())
}

/// Bring the session's terminal forward (else the most recent Windows Terminal window).
fn activate(hwnd: isize) {
    let h = if hwnd != 0 && unsafe { IsWindow(win::hwnd_of(hwnd)).as_bool() } {
        hwnd
    } else {
        match crate::shell::mru().into_iter().find(|w| w.exe.ends_with("windowsterminal.exe")) {
            Some(w) => w.hwnd,
            None => return,
        }
    };
    event::action(Action::Activate(h));
}

#[derive(Default)]
struct Claude {
    sessions: HashMap<String, Session>,
    pill: Option<Rc<RefCell<Pill>>>,
    /// Window the pill's click brings forward (the most recent working session's).
    target: Rc<Cell<isize>>,
    /// Session whose "needs you" alert is up.
    alert: Option<String>,
    preview: u8,
    /// Last refresh while someone worked (today's working time adds up between refreshes).
    tick: Option<Instant>,
    /// `claude_ask` as last reconciled (to tell which of it / `claude_pause_media` moved).
    ask: Option<String>,
}

impl Claude {
    fn on_msg(&mut self, m: Msg) {
        if !settings().claude_status {
            return;
        }
        let preview = m.session == "preview";
        if m.ev == "UserPromptSubmit" && !preview {
            board(|b| {
                b.roll(super::notify::local_day());
                b.prompts += 1;
            });
        }
        let (chimes, pauses) = ask_mode(&settings().claude_ask);
        let change = apply(&mut self.sessions, &m, Instant::now());
        let Some(s) = self.sessions.get(&m.session) else {
            if change == Change::Ended && self.alert.as_deref() == Some(m.session.as_str()) {
                self.hide_alert();
            }
            return self.refresh();
        };
        let (hwnd, project) = (s.hwnd, s.project.clone());
        // The user is looking at Claude already: keep state, skip sound / island / pause.
        let looking = !preview && is_terminal(hwnd, foreground());
        let click: Rc<dyn Fn()> = Rc::new(move || activate(hwnd));
        match change {
            Change::Working if self.alert.as_deref() == Some(m.session.as_str()) => self.hide_alert(),
            Change::NeedsYou => {
                if !looking {
                    self.show_alert(&m.session);
                    if chimes {
                        chime();
                    }
                    if pauses && !preview {
                        super::media::pause_playing();
                    }
                }
            }
            Change::Done(d) => {
                if self.alert.as_deref() == Some(m.session.as_str()) {
                    self.hide_alert();
                }
                if !looking {
                    let sub = [project.as_str(), &took(d)].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" \u{00B7} ");
                    // 80: a short transient that still gets through while a fullscreen video
                    // quiets the island (that is exactly when the user wants to know).
                    super::notify::transient("claude-done", 80, 8.0, toast(spark(), "Done", &sub), Some(click));
                    if chimes {
                        chime();
                    }
                }
            }
            Change::Agent if !looking => {
                // Below 40: never peeks the dock (subagents finish often during a run).
                super::notify::transient("claude-agent", 35, 3.0, toast(spark(), "Agent finished", &project), Some(click));
            }
            _ => {}
        }
        self.refresh();
    }

    /// "Claude needs you" for this waiting session (one island slot: it replaces any other).
    fn show_alert(&mut self, key: &str) {
        let Some(s) = self.sessions.get(key) else { return };
        let State::NeedsYou(why) = &s.state else { return };
        let hwnd = s.hwnd;
        island::show(Activity {
            key: "claude-alert".into(),
            priority: 85,
            view: toast(spark(), "Claude needs you", &format!("{} \u{00B7} {why}", s.project)),
            expanded: None,
            duration: None,
            on_click: Some(Rc::new(move || activate(hwnd))),
        });
        self.alert = Some(key.to_string());
    }

    /// Drop the alert; another session still waiting gets the slot back (quietly: it already chimed).
    fn hide_alert(&mut self) {
        self.alert = None;
        island::hide("claude-alert");
        if let Some(k) = next_alert(&self.sessions, foreground()) {
            self.show_alert(&k);
        }
    }

    /// Show / update / drop the working pill; a 1 s timer while someone works, else a 1 min one
    /// while any session is left (so silent ones still age out).
    fn refresh(&mut self) {
        let now = Instant::now();
        // Gone quiet for 30 min, or its terminal window was closed (no SessionEnd then).
        self.sessions.retain(|_, s| now.duration_since(s.last) < STALE && (s.hwnd == 0 || unsafe { IsWindow(win::hwnd_of(s.hwnd)).as_bool() }));
        if self.alert.as_ref().is_some_and(|k| !self.sessions.contains_key(k)) {
            self.hide_alert();
        }
        // What the Settings dashboard shows: the most recent live session.
        let top = self.sessions.values().filter(|s| !matches!(s.state, State::Done(_))).max_by_key(|s| s.last);
        NOW.with(|n| n.set(top.map(|s| (s.since, matches!(s.state, State::NeedsYou(_))))));
        PROJECT.with(|p| *p.borrow_mut() = top.map(|s| s.project.clone()).unwrap_or_default());
        let any = self.sessions.values().any(|s| s.state == State::Working);
        self.publish(now, any);
        let mut working: Vec<&Session> = self.sessions.values().filter(|s| s.state == State::Working).collect();
        working.sort_by_key(|s| std::cmp::Reverse(s.last));
        let Some(top) = working.first() else {
            if self.pill.take().is_some() {
                island::hide("claude");
            }
            if self.sessions.is_empty() {
                win::kill_timer(TIMER_TICK);
            } else {
                win::set_timer(TIMER_TICK, 60_000);
            }
            return;
        };
        let who = if working.len() > 1 { format!("{} sessions", working.len()) } else { top.project.clone() };
        let text = format!("{who} \u{00B7} {}", clock(now.duration_since(top.since)));
        self.target.set(top.hwnd);
        match &self.pill {
            Some(p) => p.borrow_mut().set(&text),
            None => {
                let p = Rc::new(RefCell::new(Pill::new(&text)));
                let t = self.target.clone();
                island::show(Activity { key: "claude".into(), priority: 25, view: p.clone(), expanded: None, duration: None, on_click: Some(Rc::new(move || activate(t.get()))) });
                self.pill = Some(p);
                win::set_timer(TIMER_TICK, 1000);
            }
        }
        motion::request_frame();
    }

    /// Hand the board this run's sessions and today's working time.
    fn publish(&mut self, now: Instant, working: bool) {
        let mut live: Vec<(&String, &Session)> = self.sessions.iter().filter(|(k, _)| *k != "preview").collect();
        live.sort_by_key(|(_, s)| std::cmp::Reverse(s.last));
        let unix = unix_now();
        let list: Vec<(ClaudeSession, isize)> = live.iter().map(|(k, s)| (board_session(k, s, now, unix), s.hwnd)).collect();
        // Between 1 s ticks; a longer gap (the PC slept) isn't counted.
        let add = self.tick.map_or(0.0, |t| now.duration_since(t).as_secs_f64()).min(5.0);
        self.tick = working.then_some(now);
        board(|b| {
            b.roll(super::notify::local_day());
            b.secs += add;
            for (s, _) in list.iter().rev() {
                if !s.dir.is_empty() {
                    b.recent.retain(|r| r.0 != s.project);
                    b.recent.insert(0, (s.project.clone(), s.dir.clone()));
                }
            }
            b.recent.truncate(10);
            b.sessions = list;
        });
    }

    /// Keep `claude_ask` and the old `claude_pause_media` toggle in step.
    fn sync_ask(&mut self) {
        let st = settings();
        let moved = self.ask.as_ref().is_some_and(|a| *a != st.claude_ask);
        let (ask, pause) = reconcile(&st.claude_ask, st.claude_pause_media, moved);
        self.ask = Some(ask.clone());
        if ask != st.claude_ask || pause != st.claude_pause_media {
            crate::theme::update(|s| {
                s.claude_ask = ask;
                s.claude_pause_media = pause;
            });
        }
    }

    fn preview_step(&mut self) {
        let ev = match self.preview {
            0 => "UserPromptSubmit",
            1 => "Notification",
            2 => "Stop",
            _ => "SessionEnd",
        };
        self.preview += 1;
        if self.preview <= 3 {
            win::set_timer(TIMER_PREVIEW_STEP, if self.preview == 3 { 9000 } else { 4000 });
        } else {
            win::kill_timer(TIMER_PREVIEW_STEP);
        }
        let message = "Claude needs your permission to use Bash".into();
        self.on_msg(Msg { ev: ev.into(), session: "preview".into(), project: "lumibar".into(), hwnd: 0, message, dir: String::new(), detail: String::new() });
    }
}

impl Plugin for Claude {
    fn name(&self) -> &'static str {
        "claude"
    }

    fn init(&mut self) {
        self.sync_ask();
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Claude(raw) => {
                if let Some(m) = decode(raw) {
                    self.on_msg(m);
                }
            }
            Event::Timer(TIMER_TICK) => self.refresh(),
            Event::Timer(TIMER_PREVIEW) => {
                self.preview = 0;
                self.preview_step();
            }
            Event::Timer(TIMER_PREVIEW_STEP) => self.preview_step(),
            Event::Shell(ShellEv::Foreground(h)) => {
                let hwnd = self.alert.as_ref().and_then(|k| self.sessions.get(k)).map(|s| s.hwnd);
                if hwnd.is_some_and(|w| is_terminal(w, *h)) {
                    self.hide_alert();
                }
            }
            Event::ThemeChanged => {
                self.sync_ask();
                if !settings().claude_status && !self.sessions.is_empty() {
                    self.sessions.clear();
                    self.hide_alert();
                    self.refresh();
                }
            }
            _ => {}
        }
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Claude::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_is_one_short_line() {
        assert_eq!(task_of("  fix the\n\n dock   please "), "fix the dock please");
        let long = "word ".repeat(60);
        let t = task_of(&long);
        assert!(t.chars().count() <= 140 && t.ends_with('\u{2026}'));
        assert_eq!(task_of(""), "");
    }

    #[test]
    fn picks_the_terminal_showing_claude() {
        let t = |v: &[(isize, &str)]| v.iter().map(|(h, s)| (*h, s.to_string())).collect::<Vec<_>>();
        assert_eq!(pick_terminal(&t(&[(1, "PowerShell"), (2, "\u{2733} Fix the dock"), (3, "nexus")]), "nexus"), 2);
        assert_eq!(pick_terminal(&t(&[(1, "PowerShell"), (3, "C:\\Projects\\nexus")]), "nexus"), 3);
        assert_eq!(pick_terminal(&t(&[(1, "PowerShell"), (3, "cmd")]), "nexus"), 1);
        assert_eq!(pick_terminal(&[], "nexus"), 0);
    }

    fn msg(ev: &str, session: &str) -> Msg {
        Msg { ev: ev.into(), session: session.into(), project: "nexus".into(), hwnd: 0, message: String::new(), dir: String::new(), detail: String::new() }
    }

    #[test]
    fn payload_round_trips_and_flattens_controls() {
        let m = Msg { ev: "Notification".into(), session: "abc-123".into(), project: "my proj".into(), hwnd: 0x1F2E4, message: "Claude needs\tyour\npermission".into(), dir: "E:\\p\\my proj".into(), detail: "Editing a.rs".into() };
        let d = decode(&encode(&m)).unwrap();
        assert_eq!(d.message, "Claude needs your permission");
        assert_eq!((d.ev.as_str(), d.session.as_str(), d.project.as_str(), d.hwnd), ("Notification", "abc-123", "my proj", 0x1F2E4));
        assert!(decode("Stop\tx").is_none());
        assert!(decode("Stop\tx\tp\tnot-a-number\t").is_none());
        assert_eq!(decode("Stop\tx\tp\t0").unwrap().message, "");
        assert_eq!((d.dir.as_str(), d.detail.as_str()), ("E:\\p\\my proj", "Editing a.rs"));
        // An older bridge's 5-field line, and no session_id: keyed by the dir, else the project.
        let old = decode("Stop\t\tnexus\t0\tmsg").unwrap();
        assert_eq!((old.session.as_str(), old.dir.as_str()), ("nexus", ""));
        assert_eq!(decode("Stop\t\tnexus\t0\t\tE:\\Nexus\t").unwrap().session, "e:\\nexus");
    }

    #[test]
    fn reads_hook_json_fields() {
        let j = br#"{"session_id":"s1","transcript_path":"C:\\t.jsonl","cwd":"C:\\Projects\\nexus","hook_event_name":"Notification","message":"Claude needs your permission to use Bash"}"#;
        assert_eq!(field(j, "session_id"), "s1");
        assert_eq!(field(j, "cwd"), "C:\\Projects\\nexus");
        assert_eq!(field(j, "message"), "Claude needs your permission to use Bash");
        assert_eq!(field(j, "missing"), "");
        assert_eq!(field(b"", "cwd"), "");
        // Cut at the 64 KB cap mid-prompt: early fields still come through; a key-like value doesn't fool it.
        let cut = br#"{"session_id":"s2","message":"cwd","cwd":"C:\\a\"b","prompt":"long text with \"cwd\": inside"#;
        assert_eq!(field(cut, "session_id"), "s2");
        assert_eq!(field(cut, "cwd"), "C:\\a\"b");
        // Nested keys don't win over top-level ones when the JSON is whole.
        let nested = br#"{"tool_input":{"cwd":"X"},"cwd":"Y"}"#;
        assert_eq!(field(nested, "cwd"), "Y");
    }

    #[test]
    fn copydata_reaches_the_event_queue() {
        // Bridge → message window → UI queue, in-process (SendMessage to our own window runs the
        // wndproc directly). The window is destroyed right after so a live bridge never finds it.
        let h = win::create_message_window().unwrap();
        let line = encode(&msg("Stop", "e2e-test"));
        assert!(win::copy_data(h, COPYDATA_ID, line.as_bytes(), 100));
        win::copy_data(h, 0x1234, b"x", 100); // foreign WM_COPYDATA: ignored
        unsafe {
            let _ = DestroyWindow(h);
        }
        let mut got = Vec::new();
        while let Some(e) = event::pop() {
            if let Event::Claude(s) = e {
                got.push(s);
            }
        }
        assert_eq!(got.len(), 1);
        assert_eq!(decode(&got[0]).unwrap().session, "e2e-test");
    }

    /// Probe (run by hand from a terminal): which window hosts this process?
    #[test]
    #[ignore]
    fn probe_terminal_hwnd() {
        let t = Instant::now();
        let h = terminal_hwnd();
        println!("terminal hwnd {h:#x} class {:?} title {:?} in {:?}", crate::shell::class_name(win::hwnd_of(h)), crate::shell::window_title(win::hwnd_of(h)), t.elapsed());
    }

    #[test]
    fn project_name_from_cwd() {
        assert_eq!(project_of("C:\\Projects\\nexus"), "nexus");
        assert_eq!(project_of("C:\\Projects\\nexus\\"), "nexus");
        assert_eq!(project_of("/home/u/app/"), "app");
        assert_eq!(project_of("C:\\"), "C:");
        assert_eq!(project_of(""), "Claude");
    }

    #[test]
    fn formats_time() {
        assert_eq!(clock(Duration::from_secs(42)), "0:42");
        assert_eq!(clock(Duration::from_secs(252)), "4:12");
        assert_eq!(clock(Duration::from_secs(3909)), "1:05:09");
        assert_eq!(took(Duration::ZERO), "");
        assert_eq!(took(Duration::from_secs(42)), "took 42 s");
        assert_eq!(took(Duration::from_secs(12 * 60 + 5)), "took 12 min");
        assert_eq!(took(Duration::from_secs(3900)), "took 1 h 5 min");
    }

    #[test]
    fn maps_reasons() {
        assert_eq!(reason("Claude needs your permission to use Bash"), "approve a tool");
        assert_eq!(reason("Claude is waiting for your input"), "waiting for you");
        assert_eq!(reason(""), "waiting for you");
        assert_eq!(reason("Short custom note"), "Short custom note");
        assert!(reason(&"x".repeat(80)).ends_with('\u{2026}'));
    }

    #[test]
    fn state_transitions() {
        let mut ss = HashMap::new();
        let t0 = Instant::now();
        assert_eq!(apply(&mut ss, &msg("UserPromptSubmit", "a"), t0), Change::Working);
        assert_eq!(apply(&mut ss, &msg("PreToolUse", "a"), t0 + Duration::from_secs(5)), Change::Nothing);
        assert_eq!(ss["a"].last, t0 + Duration::from_secs(5));
        let mut n = msg("Notification", "a");
        n.message = "Claude needs your permission to use Bash".into();
        assert_eq!(apply(&mut ss, &n, t0 + Duration::from_secs(10)), Change::NeedsYou);
        assert_eq!(ss["a"].state, State::NeedsYou("approve a tool".into()));
        // Approved: same turn goes on, its start is kept.
        assert_eq!(apply(&mut ss, &msg("PreToolUse", "a"), t0 + Duration::from_secs(20)), Change::Working);
        assert_eq!(ss["a"].since, t0);
        assert_eq!(apply(&mut ss, &msg("SubagentStop", "a"), t0 + Duration::from_secs(30)), Change::Agent);
        assert_eq!(ss["a"].state, State::Working);
        assert_eq!(apply(&mut ss, &msg("Stop", "a"), t0 + Duration::from_secs(720)), Change::Done(Duration::from_secs(720)));
        // Stop for a session we never saw working: done, duration unknown.
        assert_eq!(apply(&mut ss, &msg("Stop", "b"), t0 + Duration::from_secs(720)), Change::Done(Duration::ZERO));
        // LumiBar started mid-turn: the first tool use starts tracking.
        assert_eq!(apply(&mut ss, &msg("PreToolUse", "c"), t0 + Duration::from_secs(720)), Change::Working);
        assert_eq!(apply(&mut ss, &msg("SessionEnd", "a"), t0 + Duration::from_secs(721)), Change::Ended);
        assert!(!ss.contains_key("a"));
        assert_eq!(apply(&mut ss, &msg("SessionEnd", "zz"), t0 + Duration::from_secs(721)), Change::Nothing);
        // 30 min of silence drops a session.
        apply(&mut ss, &msg("UserPromptSubmit", "d"), t0 + Duration::from_secs(721) + STALE);
        assert_eq!(ss.keys().collect::<Vec<_>>(), vec!["d"]);
    }

    #[test]
    fn several_sessions_for_the_board() {
        let mut ss = HashMap::new();
        let t0 = Instant::now();
        let mut a = msg("UserPromptSubmit", "a");
        a.dir = r"E:\Project\nexus".into();
        apply(&mut ss, &a, t0);
        let mut t = msg("PreToolUse", "a");
        t.detail = "Editing dot.rs".into();
        apply(&mut ss, &t, t0 + Duration::from_secs(3));
        let mut b = msg("Notification", "b");
        b.project = "shila".into();
        apply(&mut ss, &b, t0 + Duration::from_secs(5));
        apply(&mut ss, &msg("Stop", "c"), t0 + Duration::from_secs(6));
        let now = t0 + Duration::from_secs(10);
        let s = board_session("a", &ss["a"], now, 1000);
        assert_eq!((s.state, s.since, s.detail.as_str(), s.dir.as_str()), ("working", 990, "Editing dot.rs", r"E:\Project\nexus"));
        let s = board_session("b", &ss["b"], now, 1000);
        assert_eq!((s.state, s.since, s.detail.as_str(), s.project.as_str()), ("waiting", 995, "waiting for you", "shila"));
        let s = board_session("c", &ss["c"], now, 1000);
        assert_eq!((s.state, s.since), ("idle", 996));
        // Approving keeps the turn's start; the waiting time resets the state clock.
        apply(&mut ss, &msg("PreToolUse", "b"), t0 + Duration::from_secs(8));
        assert_eq!(board_session("b", &ss["b"], now, 1000).since, 995);
        assert_eq!(ss["b"].changed, t0 + Duration::from_secs(8));
    }

    #[test]
    fn waiting_sessions_queue_for_the_alert() {
        let mut ss = HashMap::new();
        let t0 = Instant::now();
        for (k, hwnd, at) in [("a", 11, 1), ("b", 22, 2), ("c", 33, 3)] {
            let mut n = msg("Notification", k);
            n.hwnd = hwnd;
            apply(&mut ss, &n, t0 + Duration::from_secs(at));
        }
        apply(&mut ss, &msg("PreToolUse", "c"), t0 + Duration::from_secs(4)); // c answered
        // b waited last; its terminal in front skips to a; none left once a's is answered too.
        assert_eq!(next_alert(&ss, 0).as_deref(), Some("b"));
        assert_eq!(next_alert(&ss, 22).as_deref(), Some("a"));
        apply(&mut ss, &msg("Stop", "a"), t0 + Duration::from_secs(5));
        assert_eq!(next_alert(&ss, 22), None);
    }

    #[test]
    fn open_picks_the_session_by_id() {
        let s = |id: &str, dir: &str| ClaudeSession { id: id.into(), project: "app".into(), dir: dir.into(), state: "idle", since: 0, detail: String::new(), task: String::new() };
        board(|b| b.sessions = vec![(s("id-new", r"E:\b\app"), 0x10), (s("id-old", r"E:\a\app"), 0x20)]);
        let f = find("id-old");
        assert_eq!((f.hwnd, f.dir.as_deref(), f.live), (0x20, Some(r"E:\a\app"), false));
        let f = find("app"); // by project: the most recent
        assert_eq!((f.hwnd, f.dir.as_deref(), f.project.as_str()), (0x10, Some(r"E:\b\app"), "app"));
        assert!(known("id-old", true) && !known("nope", false));
        board(|b| b.sessions.clear());
    }

    #[test]
    fn tool_details_keep_only_file_names() {
        assert_eq!(tool_detail(br#"{"tool_name":"Edit","tool_input":{"file_path":"E:\\nexus\\src\\dot.rs"}}"#), "Editing dot.rs");
        assert_eq!(tool_detail(br#"{"tool_name":"Read","tool_input":{}}"#), "Reading");
        assert_eq!(tool_detail(br#"{"tool_name":"Bash","tool_input":{"command":"echo secret"}}"#), "Running a command");
        assert_eq!(tool_detail(br#"{"tool_name":"mcp__x__y"}"#), "mcp__x__y");
        assert_eq!(tool_detail(b"{cut"), "");
    }

    #[test]
    fn ask_modes_stay_consistent() {
        assert_eq!(ask_mode("pause"), (true, true));
        assert_eq!(ask_mode("chime"), (true, false));
        assert_eq!(ask_mode("silent"), (false, false));
        assert_eq!(ask_mode("??"), (true, true));
        // The board moved claude_ask: the toggle follows.
        assert_eq!(reconcile("chime", true, true), ("chime".to_string(), false));
        assert_eq!(reconcile("pause", false, true), ("pause".to_string(), true));
        // The old toggle moved (or an older settings file): claude_ask follows.
        assert_eq!(reconcile("pause", false, false), ("chime".to_string(), false));
        assert_eq!(reconcile("silent", true, false), ("pause".to_string(), true));
        assert_eq!(reconcile("silent", false, false), ("silent".to_string(), false));
        assert_eq!(reconcile("bogus", true, false), ("pause".to_string(), true));
    }
}
