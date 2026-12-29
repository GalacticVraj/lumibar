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
        let message = f("message");
        let name = ev.clone();
        let payload = encode(&Msg { ev, session: f("session_id"), project: project_of(&f("cwd")), hwnd: terminal_hwnd(), message, dir: f("cwd") });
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
    /// The session's working directory (cwd).
    dir: String,
}

fn clean(s: &str, max: usize) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).take(max).collect()
}

/// `event \t session \t project \t hwnd \t message \t dir` (UTF-8, control chars
/// flattened; an older bridge's 5-field line still decodes).
fn encode(m: &Msg) -> String {
    format!("{}\t{}\t{}\t{}\t{}\t{}", clean(&m.ev, 40), clean(&m.session, 100), clean(&m.project, 100), m.hwnd, clean(&m.message, 300), clean(&m.dir, 400))
}

fn decode(s: &str) -> Option<Msg> {
    let mut p = s.splitn(7, '\t');
    let ev = p.next()?.to_string();
    let mut session = p.next()?.to_string();
    let project = p.next()?.to_string();
    let hwnd = p.next()?.parse().ok()?;
    let message = p.next().unwrap_or("").to_string();
    let dir = p.next().unwrap_or("").to_string();
    // No session_id in the payload: one session per working directory (or project).
    if session.is_empty() {
        session = if dir.is_empty() { project.clone() } else { dir.to_lowercase() };
    }
    Some(Msg { ev, session, project, hwnd, message, dir })
}

thread_local! {
    /// The live session for Settings: (turn start, needs you).
    static NOW: Cell<Option<(Instant, bool)>> = const { Cell::new(None) };
    static PROJECT: RefCell<String> = const { RefCell::new(String::new()) };
}

/// The most recent live Claude session: (project, turn start, needs you).
pub(crate) fn session() -> Option<(String, Instant, bool)> {
    NOW.with(|n| n.get()).map(|(t, needs)| (PROJECT.with(|p| p.borrow().clone()), t, needs))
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
/// changed (its chips in Settings); otherwise the old toggle wins (old Settings window, or an older file).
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
    let s = sessions.entry(m.session.clone()).or_insert_with(|| Session { project: m.project.clone(), dir: String::new(), hwnd: 0, state: State::Done(Duration::ZERO), since: now, changed: now, last: now });
    s.last = now;
    if s.dir.is_empty() {
        if !m.dir.is_empty() {
            s.dir = m.dir.clone();
            s.project = project_of(&m.dir);
        } else if !m.project.is_empty() {
            s.project = m.project.clone();
        }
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
    /// `claude_ask` as last reconciled (to tell which of it / `claude_pause_media` moved).
    ask: Option<String>,
}

impl Claude {
    fn on_msg(&mut self, m: Msg) {
        if !settings().claude_status {
            return;
        }
        let preview = m.session == "preview";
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
        // What Settings shows: the most recent live session.
        let top = self.sessions.values().filter(|s| !matches!(s.state, State::Done(_))).max_by_key(|s| s.last);
        NOW.with(|n| n.set(top.map(|s| (s.since, matches!(s.state, State::NeedsYou(_))))));
        PROJECT.with(|p| *p.borrow_mut() = top.map(|s| s.project.clone()).unwrap_or_default());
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
        self.on_msg(Msg { ev: ev.into(), session: "preview".into(), project: "lumibar".into(), hwnd: 0, message, dir: String::new() });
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

    fn msg(ev: &str, session: &str) -> Msg {
        Msg { ev: ev.into(), session: session.into(), project: "nexus".into(), hwnd: 0, message: String::new(), dir: String::new() }
    }

    #[test]
    fn payload_round_trips_and_flattens_controls() {
        let m = Msg { ev: "Notification".into(), session: "abc-123".into(), project: "my proj".into(), hwnd: 0x1F2E4, message: "Claude needs\tyour\npermission".into(), dir: "E:\\p\\my proj".into() };
        let d = decode(&encode(&m)).unwrap();
        assert_eq!(d.message, "Claude needs your permission");
        assert_eq!((d.ev.as_str(), d.session.as_str(), d.project.as_str(), d.hwnd), ("Notification", "abc-123", "my proj", 0x1F2E4));
        assert!(decode("Stop\tx").is_none());
        assert!(decode("Stop\tx\tp\tnot-a-number\t").is_none());
        assert_eq!(decode("Stop\tx\tp\t0").unwrap().message, "");
        assert_eq!(d.dir, "E:\\p\\my proj");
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
    fn ask_modes_stay_consistent() {
        assert_eq!(ask_mode("pause"), (true, true));
        assert_eq!(ask_mode("chime"), (true, false));
        assert_eq!(ask_mode("silent"), (false, false));
        assert_eq!(ask_mode("??"), (true, true));
        // claude_ask itself moved: the toggle follows.
        assert_eq!(reconcile("chime", true, true), ("chime".to_string(), false));
        assert_eq!(reconcile("pause", false, true), ("pause".to_string(), true));
        // The old toggle moved (or an older settings file): claude_ask follows.
        assert_eq!(reconcile("pause", false, false), ("chime".to_string(), false));
        assert_eq!(reconcile("silent", true, false), ("pause".to_string(), true));
        assert_eq!(reconcile("silent", false, false), ("silent".to_string(), false));
        assert_eq!(reconcile("bogus", true, false), ("pause".to_string(), true));
    }
}
