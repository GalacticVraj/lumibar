//! Focus + Workspaces.
//!
//! Focus is shared with Obsidot (a separate desktop focus companion): Obsidot writes its
//! session to `%APPDATA%\Obsidot\focus.state` and picks up `focus.cmd` (`start <min>` / `stop`)
//! once a second. LumiBar shows a running session as a red dotted ring in the island, acts as Do
//! Not Disturb meanwhile, and can start / stop sessions. Without Obsidot installed, a built-in
//! timer gives the same experience.
//!
//! Workspaces remember the open apps and where their windows were; restoring reuses running
//! windows and launches the rest, placing each window as it appears.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use windows::core::w;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Graphics::Direct2D::Common::D2D_POINT_2F;
use windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE;
use windows::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Color;
use windows::UI::Composition::{ContainerVisual, Visual};

use super::Plugin;
use crate::event::{self, Action, Btn, Event, MouseEv, MouseKind};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion::Rect;
use crate::sheet::{self, Anchor};
use crate::shell::{self, AppWindow};
use crate::theme::{self, palette, Workspace, WorkspaceApp};
use crate::ui::{self, Button, Fill, Img, Label, View, ViewRc};
use crate::{apps, win};

const TIMER_POLL: usize = 0xF0C1;
const TIMER_MINUTE: usize = 0xF0C2;
const TIMER_SECOND: usize = 0xF0C3;
const RED: Color = rgba(255, 59, 48, 255);

// ───────────────────────────── focus state ─────────────────────────────

#[derive(Clone, Copy, PartialEq, Debug, Default)]
enum Phase {
    #[default]
    Off,
    Running,
    Done,
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
struct Session {
    phase: Phase,
    /// Unix ms (UTC) when the running session ends.
    end: i64,
    /// Session length in seconds.
    total: i64,
    /// Sessions finished today.
    today: u32,
}

thread_local! {
    static ST: Cell<Session> = const { Cell::new(Session { phase: Phase::Off, end: 0, total: 0, today: 0 }) };
    /// Built-in timer in use (Obsidot not installed); `Some(t)` = when it showed "done".
    static LOCAL: Cell<bool> = const { Cell::new(false) };
    static LOCAL_DONE: Cell<Option<Instant>> = const { Cell::new(None) };
    static SHOWN: Cell<Phase> = const { Cell::new(Phase::Off) };
    static MTIME: Cell<Option<SystemTime>> = const { Cell::new(None) };
    static CHIP: RefCell<Option<Rc<RefCell<Chip>>>> = const { RefCell::new(None) };
    static HUB: RefCell<Weak<RefCell<Hub>>> = RefCell::new(Weak::new());
}

/// The built-in timer across restarts (`focus.json`; Obsidot keeps its own state).
#[derive(serde::Serialize, serde::Deserialize, Default, Debug, PartialEq)]
#[serde(default)]
struct Kept {
    day: String,
    today: u32,
    /// The running session's end (0 = none) and length.
    end: i64,
    total: i64,
}

thread_local! {
    /// The day `Session::today` counts for (built-in timer).
    static DAY: RefCell<String> = const { RefCell::new(String::new()) };
}

fn today_key() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:04}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay)
}

/// Another day than the one counted: start from 0.
fn count_for(counted: &str, today: &str, n: u32) -> u32 {
    if counted == today { n } else { 0 }
}

fn new_day() {
    let day = today_key();
    let before = DAY.with(|d| d.replace(day.clone()));
    let mut s = ST.with(|c| c.get());
    s.today = count_for(&before, &day, s.today);
    ST.with(|c| c.set(s));
}

/// The session a restart picks up again. One that ended meanwhile is just over.
fn resume(k: &Kept, today: &str, now: i64) -> Session {
    let n = count_for(&k.day, today, k.today);
    if k.end > now {
        Session { phase: Phase::Running, end: k.end, total: k.total, today: n }
    } else {
        Session { today: n, ..Default::default() }
    }
}

fn kept_path() -> PathBuf {
    crate::install::data_root("APPDATA").map(PathBuf::from).unwrap_or_default().join(crate::DATA_DIR).join("focus.json")
}

fn keep() {
    if cfg!(test) || !LOCAL.with(|l| l.get()) {
        return;
    }
    let s = ST.with(|c| c.get());
    let end = if s.phase == Phase::Running { s.end } else { 0 };
    let k = Kept { day: DAY.with(|d| d.borrow().clone()), today: s.today, end, total: s.total };
    let _ = theme::write_atomic(&kept_path(), serde_json::to_string(&k).unwrap_or_default().as_bytes());
}

/// At startup: pick the built-in timer up where it was.
fn restore_kept() {
    if obs_exe().exists() {
        return;
    }
    let Some(k) = std::fs::read_to_string(kept_path()).ok().and_then(|t| serde_json::from_str::<Kept>(&t).ok()) else { return };
    let day = today_key();
    let s = resume(&k, &day, now_ms());
    DAY.with(|d| *d.borrow_mut() = day);
    LOCAL.with(|l| l.set(true));
    ST.with(|c| c.set(s));
    if s.phase == Phase::Running {
        event::run_on_ui(apply);
    }
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn obs_dir() -> PathBuf {
    std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default().join("Obsidot")
}

fn obs_exe() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default().join(r"Programs\Obsidot\Obsidot.exe")
}

fn obsidot_running() -> bool {
    unsafe {
        match OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, w!("OBSIDOT.living.puck")) {
            Ok(h) => {
                let _ = CloseHandle(h);
                true
            }
            Err(_) => false,
        }
    }
}

/// `focus.state` → session. Unknown / malformed lines are ignored.
fn parse_state(text: &str) -> Session {
    let mut s = Session::default();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim();
        match k.trim() {
            "state" => s.phase = match v { "running" => Phase::Running, "done" => Phase::Done, _ => Phase::Off },
            "end" => s.end = v.parse().unwrap_or(0),
            "total" => s.total = v.parse().unwrap_or(0),
            "today" => s.today = v.parse().unwrap_or(0),
            _ => {}
        }
    }
    s
}

/// Obsidot's chosen session length (obsidot.ini `focus=`), default 25.
pub(crate) fn default_minutes() -> u32 {
    std::fs::read_to_string(obs_dir().join("obsidot.ini"))
        .ok()
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix("focus=").and_then(|v| v.trim().parse().ok())))
        .unwrap_or(25)
}

fn remaining_ms(s: &Session) -> i64 {
    (s.end - now_ms()).max(0)
}

const STUDY_AFTER_S: u64 = 120;
const STUDY_EVERY_S: u64 = 2 * 3600;

fn is_study(title: &str) -> bool {
    let t = title.to_lowercase();
    crate::custom::get().study_words.iter().any(|w| t.contains(&w.to_lowercase()))
}

thread_local! {
    /// (study title in front since, last offer).
    static STUDY: Cell<(Option<Instant>, Option<Instant>)> = const { Cell::new((None, None)) };
}

/// A study tab in front for 2 min with no session running: offer one (at most every 2 h).
fn study_check() {
    let (mut since, last) = STUDY.with(|c| c.get());
    let studying = theme::settings().study_offer && !focus_running() && shell::find(shell::foreground()).is_some_and(|w| is_study(&w.title));
    if !studying {
        STUDY.with(|c| c.set((None, last)));
        return;
    }
    let t = *since.get_or_insert_with(Instant::now);
    if t.elapsed().as_secs() < STUDY_AFTER_S || last.is_some_and(|l| l.elapsed().as_secs() < STUDY_EVERY_S) {
        STUDY.with(|c| c.set((since, last)));
        return;
    }
    STUDY.with(|c| c.set((since, Some(Instant::now()))));
    let mins = default_minutes();
    let start: Rc<dyn Fn()> = Rc::new(move || command(Some(mins)));
    super::notify::ask("study", 60, 15.0, &format!("Studying? Focus for {mins} min"), vec![("\u{E916}", "Start", true, start), ("\u{E711}", "Not now", false, Rc::new(|| {}))]);
}

/// Is a focus session running right now (Obsidot or built-in)?
pub fn focus_running() -> bool {
    let s = ST.with(|c| c.get());
    s.phase == Phase::Running && remaining_ms(&s) > 0
}

/// Seconds left in the running session (0 when none).
pub(crate) fn left_secs() -> u64 {
    let s = ST.with(|c| c.get());
    if s.phase == Phase::Running { (remaining_ms(&s) / 1000) as u64 } else { 0 }
}

/// Focus sessions finished today.
pub fn sessions_today() -> u32 {
    ST.with(|c| c.get()).today
}

// ───────────────────────────── distraction shield ─────────────────────────────

/// Obsidot's distraction list (obsidot.ini `distract=`), or the list in custom.json.
fn distract_list() -> Vec<String> {
    let Some(line) = std::fs::read_to_string(obs_dir().join("obsidot.ini"))
        .ok()
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix("distract=").map(str::to_string)))
    else {
        return crate::custom::get().distractions.clone();
    };
    line.split(',').map(|w| w.trim().to_string()).filter(|w| !w.is_empty()).collect()
}

/// Does a window title / app name hit the list? Short names ("X") must be whole words, so
/// "Explorer" or "Excel" never count as X.
fn is_distracting(text: &str, list: &[String]) -> bool {
    let lower = text.to_lowercase();
    list.iter().any(|w| {
        let w = w.to_lowercase();
        if w.chars().count() <= 3 {
            lower.split(|c: char| !c.is_alphanumeric()).any(|tok| tok == w)
        } else {
            lower.contains(&w)
        }
    })
}

#[derive(Default)]
struct Shield {
    /// Windows you allowed for a while ("5 min").
    allowed: std::collections::HashMap<isize, Instant>,
    /// When each window was last prompted about.
    prompted: std::collections::HashMap<isize, Instant>,
    /// The last non-distracting app window in front ("Back to work" returns there).
    prev_ok: isize,
}

thread_local! {
    static SHIELD: RefCell<Shield> = RefCell::new(Shield::default());
}

/// The foreground (or its title) changed: prompt if it's a distraction during focus.
fn shield_check(h: isize) {
    if h == 0 || h != shell::foreground() {
        return;
    }
    let Some(w) = shell::find(h) else { return };
    let text = format!("{} {}", w.title, w.app_name());
    if !focus_running() || !is_distracting(&text, &distract_list()) {
        SHIELD.with(|s| s.borrow_mut().prev_ok = h);
        return;
    }
    let fresh = SHIELD.with(|s| {
        let mut s = s.borrow_mut();
        if s.allowed.get(&h).is_some_and(|t| t.elapsed().as_secs() < 300) {
            return false;
        }
        if s.prompted.get(&h).is_some_and(|t| t.elapsed().as_secs() < 120) {
            return false;
        }
        s.prompted.insert(h, Instant::now());
        true
    });
    if fresh {
        let mins = mins_left(&ST.with(|c| c.get()));
        island::show(Activity { key: "shield".into(), priority: 85, view: ui::view(Prompt::new(h, mins)), expanded: None, duration: Some(10.0), on_click: None });
    }
}

/// Dock dimming follows the session (short keywords are left out: the dock matches by substring).
fn shield_dim(on: bool) {
    let words = if on { distract_list().into_iter().filter(|w| w.chars().count() > 3).collect() } else { Vec::new() };
    crate::dock::set_dim_keywords(words);
}

/// "Stay focused? · 12 min left   [Back to work] [5 min]" — calm, no sound.
struct Prompt {
    root: ContainerVisual,
    ring: Surface,
    ring_v: windows::UI::Composition::SpriteVisual,
    label: Label,
    back: Button,
    later: Button,
    hwnd: isize,
    w: f32,
}

impl Prompt {
    fn new(hwnd: isize, mins: u32) -> Prompt {
        let root = container();
        let h = island::content_height();
        let px = h.min(s(24.0));
        let mut ring = Surface::new(px, px).expect("surface");
        draw_ring(&mut ring, px, mins as f32);
        let ring_v = ring.sprite();
        ring_v.pos(0.0, ((h - px) / 2.0).round());
        let label = Label::new(&format!("Stay focused? \u{00B7} {mins} min left"), Font::semibold(13.0), palette().text, 260.0);
        label.pos(px + s(8.0), (h - label.h) / 2.0);
        add(&root, &ring_v);
        add(&root, &label.visual);
        let mut x = (px + s(8.0) + label.w + s(12.0)) as f64;
        let mut mk = |text: &str, accent: bool, root: &ContainerVisual| {
            let mut b = Button::text(text, Font::semibold(12.0));
            b.solid = true;
            b.active = accent;
            b.theme_changed();
            let bw = measure(text, &Font::semibold(12.0), 200.0).0 as f64 + sd(22.0);
            let bh = (h as f64 - sd(4.0)).min(sd(26.0));
            b.set_rect(Rect::new(x, (h as f64 - bh) / 2.0, bw, bh), (bh / 2.0) as f32);
            add(root, &b.root);
            x += bw + sd(6.0);
            b
        };
        let back = mk("Back to work", true, &root);
        let later = mk("5 min", false, &root);
        Prompt { root, ring, ring_v, label, back, later, hwnd, w: x as f32 }
    }
}

impl View for Prompt {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, island::content_height())
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let up = matches!(ev.kind, MouseKind::Up(Btn::Left));
        let back = self.back.mouse(ev) && up;
        let later = self.later.mouse(ev) && up;
        let h = self.hwnd;
        if back {
            event::action(Action::Minimize(h));
            let prev = SHIELD.with(|s| s.borrow().prev_ok);
            if prev != 0 && prev != h {
                event::action(Action::Activate(prev));
            }
            island::hide("shield");
        } else if later {
            SHIELD.with(|s| s.borrow_mut().allowed.insert(h, Instant::now()));
            island::hide("shield");
        }
        let inside = ev.x >= 0.0 && ev.y >= 0.0 && ev.x < self.w && ev.y < island::content_height();
        (inside && ev.x > self.back.rect.x as f32) || back || later
    }
    fn tick(&mut self, dt: f64) -> bool {
        self.back.tick(dt) | self.later.tick(dt)
    }
    fn theme_changed(&mut self) {
        self.label.set_color(palette().text);
        let px = self.ring.w;
        let _ = &self.ring_v;
        draw_ring(&mut self.ring, px, 1.0);
        self.back.theme_changed();
        self.later.theme_changed();
    }
}

/// Start (Some(minutes)) or stop (None) a session — through Obsidot when it's installed.
pub(crate) fn command(start: Option<u32>) {
    let exe = obs_exe();
    if exe.exists() {
        let cmd = match start {
            Some(m) => format!("start {m}"),
            None => "stop".into(),
        };
        let dir = obs_dir();
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("focus.cmd"), cmd);
        if !obsidot_running() {
            apps::launch(&exe.to_string_lossy()); // picks the command up at startup
        }
        LOCAL.with(|l| l.set(false));
    } else {
        LOCAL.with(|l| l.set(true));
        new_day();
    }
    // Answer instantly; Obsidot's state file confirms a moment later.
    let mut s = ST.with(|c| c.get());
    match start {
        Some(m) => {
            s.phase = Phase::Running;
            s.total = m as i64 * 60;
            s.end = now_ms() + s.total * 1000;
        }
        None => s.phase = Phase::Off,
    }
    ST.with(|c| c.set(s));
    keep();
    // Applied on the next turn of the loop (the caller may be a view that is mid-borrow).
    event::run_on_ui(apply);
}

/// Reflect the current session in the island, Do Not Disturb and an open hub.
fn apply() {
    let s = ST.with(|c| c.get());
    let shown = SHOWN.with(|c| c.replace(s.phase));
    match s.phase {
        Phase::Running => {
            let chip = CHIP.with(|c| c.borrow_mut().get_or_insert_with(|| Rc::new(RefCell::new(Chip::new()))).clone());
            chip.borrow_mut().refresh();
            if shown != Phase::Running {
                let view: ViewRc = chip;
                island::show(Activity { key: "focus".into(), priority: 35, view, expanded: Some(Rc::new(|| hub(false))), duration: None, on_click: None });
            }
            island::set_quiet(true);
            shield_dim(true);
            arm_minute(&s);
        }
        Phase::Done => {
            island::hide("focus");
            island::set_quiet(false);
            shield_dim(false);
            win::kill_timer(TIMER_MINUTE);
            if shown != Phase::Done {
                let text = match s.today {
                    0 | 1 => "Focus done \u{00B7} nice work".to_string(),
                    n => format!("Focus done \u{00B7} {n} today"),
                };
                island::show(Activity { key: "focus-done".into(), priority: 80, view: ui::view(Note::new(&text)), expanded: None, duration: Some(5.0), on_click: None });
            }
        }
        Phase::Off => {
            island::hide("focus");
            island::set_quiet(false);
            shield_dim(false);
            win::kill_timer(TIMER_MINUTE);
        }
    }
    if let Some(h) = HUB.with(|c| c.borrow().upgrade()) {
        if let Ok(mut h) = h.try_borrow_mut() {
            h.rebuild();
        }
    }
}

/// Wake exactly when the displayed minute changes (no per-frame work).
fn arm_minute(s: &Session) {
    let rem = remaining_ms(s);
    if rem == 0 {
        // Time's up: the 2 s poll ends the session. Re-arming here would spin every 200 ms
        // for as long as Obsidot doesn't confirm.
        win::kill_timer(TIMER_MINUTE);
        return;
    }
    win::set_timer(TIMER_MINUTE, ((rem % 60_000) + 40).max(200) as u32);
}

/// Obsidot quit or crashed mid-session: a "running" session that ended long ago is over
/// (otherwise Do Not Disturb would stay on forever).
fn stale(s: &Session, now: i64) -> bool {
    s.phase == Phase::Running && now > s.end + 15 * 60_000
}

/// Poll Obsidot's state file (a cheap stat every 2 s) and the built-in timer.
fn poll() {
    if LOCAL.with(|l| l.get()) {
        new_day();
        let mut s = ST.with(|c| c.get());
        if s.phase == Phase::Running && remaining_ms(&s) == 0 {
            s.phase = Phase::Done;
            s.today += 1;
            ST.with(|c| c.set(s));
            keep();
            LOCAL_DONE.with(|d| d.set(Some(Instant::now())));
            apply();
        } else if s.phase == Phase::Done && LOCAL_DONE.with(|d| d.get()).is_some_and(|t| t.elapsed().as_secs() > 6) {
            s.phase = Phase::Off;
            ST.with(|c| c.set(s));
            apply();
        }
        return;
    }
    let cur = ST.with(|c| c.get());
    if stale(&cur, now_ms()) {
        ST.with(|c| c.set(Session { phase: Phase::Off, ..cur }));
        apply();
    }
    let path = obs_dir().join("focus.state");
    let Ok(m) = std::fs::metadata(&path).and_then(|m| m.modified()) else { return };
    if MTIME.with(|c| c.get()) == Some(m) {
        return;
    }
    MTIME.with(|c| c.set(Some(m)));
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    let mut s = parse_state(&text);
    if stale(&s, now_ms()) {
        s.phase = Phase::Off;
    }
    if s != ST.with(|c| c.get()) {
        ST.with(|c| c.set(s));
        apply();
    }
}

/// Dotted ring like Obsidot's display: one dot per minute of a 60-minute dial; the remaining
/// minutes glow red.
fn draw_ring(surf: &mut Surface, px: f32, remaining_min: f32) {
    let track = with_alpha(palette().text, 0.16);
    let n = if px < s(40.0) { 30 } else { 60 };
    let lit = ((remaining_min / 60.0) * n as f32).ceil() as i32;
    let _ = surf.draw(px, px, |dc| unsafe {
        let (c, r) = (px / 2.0, px / 2.0 - px * 0.08);
        let dot = (px * if n == 30 { 0.05 } else { 0.028 }).max(1.0);
        let (red, dim) = (brush(dc, RED), brush(dc, track));
        for i in 0..n {
            let a = (i as f32 / n as f32) * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
            let e = D2D1_ELLIPSE { point: D2D_POINT_2F { x: c + r * a.cos(), y: c + r * a.sin() }, radiusX: dot, radiusY: dot };
            dc.FillEllipse(&e, if (i as i32) < lit { &red } else { &dim });
        }
    });
}

fn mins_left(s: &Session) -> u32 {
    ((remaining_ms(s) as f64) / 60_000.0).ceil() as u32
}

// ───────────────────────────── island chip ─────────────────────────────

struct Chip {
    root: ContainerVisual,
    ring: Surface,
    ring_v: windows::UI::Composition::SpriteVisual,
    label: Label,
}

impl Chip {
    fn new() -> Chip {
        let root = container();
        let px = island::content_height().min(s(24.0));
        let ring = Surface::new(px, px).expect("surface");
        let ring_v = ring.sprite();
        let label = Label::new("", Font::semibold(13.0), palette().text, 220.0);
        add(&root, &ring_v);
        add(&root, &label.visual);
        Chip { root, ring, ring_v, label }
    }

    fn refresh(&mut self) {
        let st = ST.with(|c| c.get());
        let m = mins_left(&st);
        let px = self.ring.w;
        draw_ring(&mut self.ring, px, (remaining_ms(&st) as f32) / 60_000.0);
        self.ring_v.size(px, px);
        self.label.set_text(&format!("Focus \u{00B7} {m} min"));
        let h = island::content_height();
        self.ring_v.pos(0.0, ((h - px) / 2.0).round());
        self.label.pos(px + s(8.0), (h - self.label.h) / 2.0);
        crate::motion::request_frame();
    }
}

impl View for Chip {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.ring.w + s(8.0) + self.label.w, island::content_height())
    }
    fn theme_changed(&mut self) {
        self.label.set_color(palette().text);
        self.refresh();
    }
}

/// A one-line island note.
struct Note {
    root: ContainerVisual,
    label: Label,
}

impl Note {
    fn new(text: &str) -> Note {
        let root = container();
        let label = Label::new(text, Font::semibold(13.0), palette().text, 320.0);
        add(&root, &label.visual);
        label.pos(0.0, (island::content_height() - label.h) / 2.0);
        Note { root, label }
    }
}

impl View for Note {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.label.w, island::content_height())
    }
}

// ───────────────────────────── focus & workspaces hub ─────────────────────────────

#[derive(Clone)]
enum Act {
    Start,
    Stop,
    Minutes(u32),
    Restore(String),
    Delete(String),
    /// Restore a workspace and start a focus session of the chosen length.
    Study(String),
    /// Put a workspace's name in the field; Save then renames it.
    Rename(String),
    Save,
    ScreenTime,
    Dashboard,
}

struct Hub {
    root: ContainerVisual,
    workspaces: bool,
    w: f32,
    h: f32,
    buttons: Vec<(Button, Act)>,
    fills: Vec<Fill>,
    labels: Vec<Label>,
    imgs: Vec<Img>,
    ring: Option<Surface>,
    countdown: Option<Label>,
    minutes: u32,
    name: String,
    name_label: Option<Label>,
    field_y: f64,
    last_min: u32,
    /// The workspace being renamed (the field holds its new name).
    renaming: Option<String>,
}

/// The board's "Workspaces" link: the focus controls and saved workspaces.
pub(crate) fn open_hub() {
    sheet::open("focus-hub", hub(true), Anchor::Island, true);
}

/// Open the hub: the focus controls, plus workspaces when opened from the clock.
fn hub(workspaces: bool) -> ViewRc {
    let h = Rc::new(RefCell::new(Hub::new(workspaces)));
    HUB.with(|c| *c.borrow_mut() = Rc::downgrade(&h));
    win::set_timer(TIMER_SECOND, 1000);
    h
}

impl Hub {
    fn new(workspaces: bool) -> Hub {
        let mut h = Hub {
            root: container(),
            workspaces,
            w: s(400.0),
            h: s(200.0),
            buttons: Vec::new(),
            fills: Vec::new(),
            labels: Vec::new(),
            imgs: Vec::new(),
            ring: None,
            countdown: None,
            minutes: default_minutes(),
            name: String::new(),
            name_label: None,
            field_y: 0.0,
            last_min: u32::MAX,
            renaming: None,
        };
        h.rebuild();
        h
    }

    fn label(&mut self, text: &str, font: Font, color: Color, max_w: f32, x: f64, y: f64) -> (f32, f32) {
        let l = Label::new(text, font, color, max_w);
        l.pos(x as f32, y as f32);
        add(&self.root, &l.visual);
        let size = (l.w, l.h);
        self.labels.push(l);
        size
    }

    fn button(&mut self, b: Button, r: Rect, act: Act) {
        let mut b = b;
        b.solid = true;
        b.set_rect(r, (r.h / 2.0) as f32);
        add(&self.root, &b.root);
        self.buttons.push((b, act));
    }

    fn rebuild(&mut self) {
        if let Ok(c) = self.root.Children() {
            let _ = c.RemoveAll();
        }
        self.buttons.clear();
        self.fills.clear();
        self.labels.clear();
        self.imgs.clear();
        self.ring = None;
        self.countdown = None;
        self.name_label = None;
        let p = palette();
        let st = ST.with(|c| c.get());
        let running = st.phase == Phase::Running;
        let (w, pad) = (sd(400.0), sd(18.0));
        let mut y = pad;

        // ── Focus ──
        self.label("Focus", Font::semibold(15.0), p.text, 200.0, pad, y);
        self.button(Button::text("Screen time", Font::semibold(12.0)), Rect::new(sd(90.0), y - sd(3.0), sd(104.0), sd(26.0)), Act::ScreenTime);
        if super::board::api::url().is_some() {
            self.button(Button::text("Dashboard", Font::semibold(12.0)), Rect::new(sd(200.0), y - sd(3.0), sd(96.0), sd(26.0)), Act::Dashboard);
        }
        let today = if st.today > 0 { format!("{} today", st.today) } else { String::new() };
        let tw = measure(&today, &Font::text(12.5), 200.0).0 as f64;
        self.label(&today, Font::text(12.5), p.subtext, 200.0, w - pad - tw, y + sd(2.0));
        y += sd(32.0);
        let ring_px = s(92.0);
        let mut ring = Surface::new(ring_px, ring_px).expect("surface");
        let rem_min = if running { remaining_ms(&st) as f32 / 60_000.0 } else { self.minutes as f32 };
        draw_ring(&mut ring, ring_px, rem_min);
        let rv = ring.sprite();
        rv.pos(pad as f32, y as f32);
        add(&self.root, &rv);
        self.ring = Some(ring);
        let cd = Label::new(&self.countdown_text(&st), Font::display(34.0, 600), p.text, 300.0);
        cd.pos((pad + sd(112.0)) as f32, (y + sd(10.0)) as f32);
        add(&self.root, &cd.visual);
        self.countdown = Some(cd);
        let sub = if running { "remaining \u{00B7} notifications paused" } else if obs_exe().exists() { "synced with Obsidot" } else { "ready when you are" };
        self.label(sub, Font::text(12.5), p.subtext, 240.0, pad + sd(114.0), y + sd(58.0));
        y += sd(92.0) + sd(16.0);
        if running {
            self.button(Button::text("Stop", Font::semibold(13.0)), Rect::new(pad, y, sd(110.0), sd(34.0)), Act::Stop);
        } else {
            for (i, m) in [25u32, 35, 50].into_iter().enumerate() {
                let mut b = Button::text(&format!("{m}m"), Font::semibold(13.0));
                b.active = m == self.minutes;
                b.theme_changed();
                self.button(b, Rect::new(pad + i as f64 * sd(64.0), y, sd(56.0), sd(34.0)), Act::Minutes(m));
            }
            let mut start = Button::text("Start", Font::semibold(13.0));
            start.active = true;
            start.theme_changed();
            self.button(start, Rect::new(w - pad - sd(104.0), y, sd(104.0), sd(34.0)), Act::Start);
        }
        y += sd(34.0) + sd(18.0);

        // ── Workspaces ──
        if self.workspaces {
            let sep = Fill::new(with_alpha(p.text, 0.12));
            sep.frame(pad as f32, y as f32, (w - pad * 2.0) as f32, s(1.0).max(1.0), 0.5);
            add(&self.root, &sep.visual);
            self.fills.push(sep);
            y += sd(14.0);
            self.label("Workspaces", Font::semibold(15.0), p.text, 200.0, pad, y);
            y += sd(32.0);
            let list = theme::settings().workspaces;
            if list.is_empty() {
                self.label("Save the windows you have open now to bring them all back later.", Font::text(12.5), p.subtext, (w - pad * 2.0) as f32, pad, y);
                y += sd(28.0);
            }
            // Name over its apps' icons (a browser window shows its site's logo); Open,
            // Open + Focus and delete on the right.
            let study = format!("Focus {}m", self.minutes);
            let study_w = measure(&study, &Font::semibold(12.5), 200.0).0 as f64 + sd(24.0);
            for ws in &list {
                let row_h = sd(48.0);
                let bx = w - pad - sd(28.0) - sd(6.0) - sd(28.0) - sd(6.0) - study_w - sd(6.0) - sd(58.0);
                self.label(&ws.name, Font::semibold(13.5), p.text, (bx - pad - sd(8.0)) as f32, pad, y + sd(4.0));
                let fit = ((bx - pad - sd(8.0)) / sd(22.0)) as usize;
                for (k, app) in ws.apps.iter().take(fit).enumerate() {
                    let icon = app.url.as_deref().and_then(super::sitelogo::host_of).and_then(|h| super::sitelogo::logo(&h)).or_else(|| {
                        let src = app.aumid.as_ref().map(|a| format!("shell:AppsFolder\\{a}")).unwrap_or_else(|| app.exe.clone());
                        apps::icon(&src)
                    });
                    let mut img = Img::new();
                    img.set_image(icon.as_ref(), s(36.0), s(36.0));
                    img.frame((pad + k as f64 * sd(22.0)) as f32, (y + sd(26.0)) as f32, s(18.0), s(18.0), s(4.0));
                    add(&self.root, &img.visual);
                    self.imgs.push(img);
                }
                let by = y + (row_h - sd(28.0)) / 2.0;
                self.button(Button::text("Open", Font::semibold(12.5)), Rect::new(bx, by, sd(58.0), sd(28.0)), Act::Restore(ws.name.clone()));
                let mut sb = Button::text(&study, Font::semibold(12.5));
                sb.active = true;
                sb.theme_changed();
                self.button(sb, Rect::new(bx + sd(64.0), by, study_w, sd(28.0)), Act::Study(ws.name.clone()));
                self.button(Button::glyph("\u{E70F}", 10.0), Rect::new(w - pad - sd(62.0), by, sd(28.0), sd(28.0)), Act::Rename(ws.name.clone()));
                self.button(Button::glyph("\u{E711}", 10.0), Rect::new(w - pad - sd(28.0), by, sd(28.0), sd(28.0)), Act::Delete(ws.name.clone()));
                y += row_h + sd(6.0);
            }
            y += sd(4.0);
            let field_w = w - pad * 2.0 - sd(96.0);
            let bg = Fill::new(p.inner);
            bg.frame(pad as f32, y as f32, field_w as f32, s(34.0), s(10.0));
            add(&self.root, &bg.visual);
            self.fills.push(bg);
            let nl = Label::new("", Font::text(13.5), p.text, (field_w - sd(24.0)) as f32);
            nl.pos((pad + sd(12.0)) as f32, 0.0);
            add(&self.root, &nl.visual);
            self.name_label = Some(nl);
            self.button(Button::text(if self.renaming.is_some() { "Rename" } else { "Save" }, Font::semibold(13.0)), Rect::new(w - pad - sd(86.0), y, sd(86.0), sd(34.0)), Act::Save);
            self.field_y = y;
            self.update_field();
            y += sd(34.0);
        }
        self.w = w as f32;
        self.h = (y + pad) as f32;
        self.last_min = mins_left(&st);
    }

    fn update_field(&mut self) {
        let p = palette();
        let (text, color) = match (&self.renaming, self.name.is_empty()) {
            (Some(old), true) => (format!("New name for {old}\u{2026}"), p.subtext),
            (None, true) => ("Type a name, then Save (or Enter)\u{2026}".to_string(), p.subtext),
            _ => (format!("{}\u{258F}", self.name), p.text),
        };
        if let Some(l) = &mut self.name_label {
            l.set_text(&text);
            l.set_color(color);
            l.pos((sd(18.0) + sd(12.0)) as f32, (self.field_y + (sd(34.0) - l.h as f64) / 2.0) as f32);
        }
    }

    fn countdown_text(&self, st: &Session) -> String {
        if st.phase == Phase::Running {
            let secs = (remaining_ms(st) + 999) / 1000;
            format!("{:02}:{:02}", secs / 60, secs % 60)
        } else {
            format!("{}:00", self.minutes)
        }
    }

    /// Once a second while open: the countdown (and the ring when the minute changes).
    fn second(&mut self) {
        let st = ST.with(|c| c.get());
        let text = self.countdown_text(&st);
        if let Some(cd) = &mut self.countdown {
            cd.set_text(&text);
        }
        let m = mins_left(&st);
        if st.phase == Phase::Running && m != self.last_min {
            self.last_min = m;
            if let Some(r) = &mut self.ring {
                let px = r.w;
                draw_ring(r, px, remaining_ms(&st) as f32 / 60_000.0);
            }
        }
    }

    fn act(&mut self, a: Act) {
        match a {
            Act::Start => command(Some(self.minutes)),
            Act::Stop => command(None),
            Act::Minutes(m) => {
                self.minutes = m;
                self.rebuild();
            }
            Act::Restore(name) => {
                event::action(Action::RestoreWorkspace(name));
                sheet::close(None);
            }
            Act::Study(name) => {
                event::action(Action::RestoreWorkspace(name));
                sheet::close(None);
                command(Some(self.minutes));
            }
            Act::Delete(name) => {
                theme::update(|s| s.workspaces.retain(|w| w.name != name));
                self.rebuild();
            }
            Act::Save => self.save(),
            Act::Rename(name) => {
                self.name = name.clone();
                self.renaming = Some(name);
                self.rebuild();
            }
            Act::ScreenTime => super::screentime::open(),
            Act::Dashboard => {
                sheet::close(None);
                super::board::host::open();
            }
        }
    }

    fn save(&mut self) {
        let typed = self.name.trim().to_string();
        if let Some(old) = self.renaming.take() {
            let taken = theme::settings().workspaces.iter().any(|w| w.name == typed && w.name != old);
            if !typed.is_empty() && !taken {
                theme::update(move |s| {
                    if let Some(w) = s.workspaces.iter_mut().find(|w| w.name == old) {
                        w.name = typed;
                    }
                });
            }
            self.name.clear();
            self.rebuild();
            return;
        }
        // No name typed (or typing never reached us): pick the next free "Workspace N".
        let name = if typed.is_empty() {
            let taken: Vec<String> = theme::settings().workspaces.into_iter().map(|w| w.name).collect();
            (1..).map(|n| format!("Workspace {n}")).find(|n| !taken.contains(n)).unwrap()
        } else {
            typed
        };
        let ws = capture(&name);
        // Always say what happened (priority 85 so it shows even during focus).
        let note = if ws.apps.is_empty() {
            "No open windows to save".to_string()
        } else {
            format!("Saved \u{00B7} {} \u{00B7} {} apps", ws.name, ws.apps.len())
        };
        island::show(Activity { key: "workspace".into(), priority: 85, view: ui::view(Note::new(&note)), expanded: None, duration: Some(2.5), on_click: None });
        if ws.apps.is_empty() {
            return;
        }
        theme::update(|s| {
            s.workspaces.retain(|w| w.name != ws.name);
            s.workspaces.push(ws);
        });
        self.name.clear();
        self.rebuild();
        crate::motion::request_frame();
    }
}

impl View for Hub {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let mut fire = None;
        for (b, a) in &mut self.buttons {
            if b.mouse(ev) && matches!(ev.kind, MouseKind::Up(Btn::Left)) {
                fire = Some(a.clone());
            }
        }
        if let Some(a) = fire {
            self.act(a);
        }
        true
    }
    fn key(&mut self, vk: u32, down: bool) -> bool {
        if !down || !self.workspaces {
            return false;
        }
        match vk {
            0x0D => {
                self.save();
                true
            }
            0x08 => {
                self.name.pop();
                self.update_field();
                true
            }
            _ => false,
        }
    }
    fn char(&mut self, ch: char) -> bool {
        if !self.workspaces || ch.is_control() || self.name.chars().count() >= 32 {
            return false;
        }
        self.name.push(ch);
        self.update_field();
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        let mut m = false;
        for (b, _) in &mut self.buttons {
            m |= b.tick(dt);
        }
        m
    }
    fn theme_changed(&mut self) {
        self.rebuild();
    }
    fn closed(&mut self) {
        win::kill_timer(TIMER_SECOND);
    }
}

// ───────────────────────────── workspaces ─────────────────────────────

/// Every visible, non-minimized app window and where it is.
fn capture(name: &str) -> Workspace {
    let wins: Vec<AppWindow> = shell::windows().into_iter().filter(|w| !w.minimized && (!w.exe.is_empty() || w.aumid.is_some())).collect();
    // Browsers: also which page each window shows, so the workspace reopens it.
    let browsers: Vec<isize> = wins.iter().filter(|w| super::screentime::is_browser(&w.app_name())).map(|w| w.hwnd).collect();
    let mut urls: std::collections::HashMap<isize, String> = browsers.iter().copied().zip(page_urls(&browsers)).filter_map(|(h, u)| Some((h, u?))).collect();
    let apps = wins
        .into_iter()
        .map(|w| {
            let h = w.h();
            let fb = win::frame_bounds(h);
            WorkspaceApp {
                target: w.aumid.as_ref().map(|a| format!("shell:AppsFolder\\{a}")).unwrap_or_else(|| w.exe.clone()),
                exe: w.exe.clone(),
                aumid: w.aumid.clone(),
                rect: (fb.x as i32, fb.y as i32, fb.w as i32, fb.h as i32),
                maximized: unsafe { IsZoomed(h).as_bool() },
                url: urls.remove(&w.hwnd),
            }
        })
        .collect();
    Workspace { name: name.to_string(), apps }
}

/// The page in front of each browser window, read from its address bar in parallel (a hung
/// browser costs at most 1.5 s). Only real sites: no new tabs or browser settings.
fn page_urls(hwnds: &[isize]) -> Vec<Option<String>> {
    let rxs: Vec<_> = hwnds
        .iter()
        .map(|&h| {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(super::screentime::read_url(h));
            });
            rx
        })
        .collect();
    let end = Instant::now() + std::time::Duration::from_millis(1500);
    rxs.into_iter().map(|rx| rx.recv_timeout(end.saturating_duration_since(Instant::now())).ok().flatten().and_then(|u| page_url(&u))).collect()
}

/// Address-bar text → a URL to reopen ("chatgpt.com/c/1" → "https://chatgpt.com/c/1"). A PDF
/// open from disk shows its path ("C:/Users/…/notes.pdf"): reopened as a file:/// link.
fn page_url(bar: &str) -> Option<String> {
    let bar = bar.trim();
    if bar.starts_with("file:///") {
        return Some(bar.to_string());
    }
    let b = bar.as_bytes();
    if b.len() > 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\') {
        return Some(format!("file:///{}", bar.replace('\\', "/")));
    }
    super::sitelogo::host_of(bar)?;
    Some(if bar.contains("://") { bar.to_string() } else { format!("https://{bar}") })
}

/// Open a saved page in a new window of the browser it was in.
fn open_page(app: &WorkspaceApp, url: &str) -> bool {
    std::process::Command::new(&app.exe).args(["--new-window", url]).spawn().is_ok() || apps::launch(url)
}

fn matches(app: &WorkspaceApp, w: &AppWindow) -> bool {
    match (&app.aumid, &w.aumid) {
        (Some(a), Some(b)) if a.eq_ignore_ascii_case(b) => true,
        _ => !app.exe.is_empty() && app.exe == w.exe && !app.exe.ends_with("applicationframehost.exe"),
    }
}

/// Put a window where the workspace had it (saved rect is the visible frame; add back the
/// invisible resize borders).
fn place(h: windows::Win32::Foundation::HWND, app: &WorkspaceApp) {
    unsafe {
        win::unminimize(h);
        if app.maximized {
            let _ = ShowWindowAsync(h, SW_SHOWMAXIMIZED);
            return;
        }
        if IsZoomed(h).as_bool() {
            let _ = ShowWindowAsync(h, SW_RESTORE);
        }
        let (wr, fb) = (win::window_rect(h), win::frame_bounds(h));
        let (l, t) = (fb.x - wr.x, fb.y - wr.y);
        let (x, y, w, hh) = (app.rect.0 as f64 - l, app.rect.1 as f64 - t, app.rect.2 as f64 + (wr.w - fb.w), app.rect.3 as f64 + (wr.h - fb.h));
        let _ = SetWindowPos(h, None, x as i32, y as i32, w as i32, hh as i32, SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
    }
}

// ───────────────────────────── plugin ─────────────────────────────

struct Focus {
    /// Apps launched by a restore, waiting for their window (placed when it appears).
    pending: Vec<(WorkspaceApp, Instant)>,
    used: HashSet<isize>,
    /// Windows open when the restore began: a reopened page must land in a new window.
    before: HashSet<isize>,
}

impl Focus {
    fn restore(&mut self, name: &str) {
        let Some(ws) = theme::settings().workspaces.into_iter().find(|w| w.name == name) else { return };
        let windows = shell::windows();
        self.used.clear();
        self.pending.clear();
        self.before = windows.iter().map(|w| w.hwnd).collect();
        let mut first = None;
        for app in ws.apps {
            // A saved page reuses a browser window only if it's already on that site.
            let host = app.url.as_deref().and_then(super::sitelogo::host_of);
            // A saved file (no host) always opens fresh: any other window of that browser isn't it.
            let found = windows.iter().find(|w| !self.used.contains(&w.hwnd) && matches(&app, w) && (app.url.is_none() || (host.is_some() && super::screentime::window_host(w.hwnd) == host)));
            match found {
                Some(w) => {
                    self.used.insert(w.hwnd);
                    place(w.h(), &app);
                    first.get_or_insert(w.hwnd);
                }
                None => {
                    let ok = match &app.url {
                        Some(url) => open_page(&app, url),
                        None => apps::launch(&app.target),
                    };
                    if ok {
                        self.pending.push((app, Instant::now()));
                    }
                }
            }
        }
        if let Some(h) = first {
            win::force_foreground(win::hwnd_of(h));
        }
        island::show(Activity { key: "workspace".into(), priority: 50, view: ui::view(Note::new(&format!("Workspace \u{00B7} {}", ws.name))), expanded: None, duration: Some(2.5), on_click: None });
    }

    /// The window list changed: place windows that launched apps have now opened.
    fn place_pending(&mut self) {
        self.pending.retain(|(_, t)| t.elapsed().as_secs() < 15);
        if self.pending.is_empty() {
            return;
        }
        let windows = shell::windows();
        let mut i = 0;
        while i < self.pending.len() {
            let page = self.pending[i].0.url.is_some();
            let found = windows.iter().find(|w| !self.used.contains(&w.hwnd) && (!page || !self.before.contains(&w.hwnd)) && matches(&self.pending[i].0, w)).map(|w| (w.hwnd, w.h()));
            match found {
                Some((hwnd, h)) => {
                    self.used.insert(hwnd);
                    let (app, _) = self.pending.remove(i);
                    place(h, &app);
                }
                None => i += 1,
            }
        }
    }
}

impl Plugin for Focus {
    fn name(&self) -> &'static str {
        "focus"
    }

    fn init(&mut self) {
        island::set_clock_click(Rc::new(|| sheet::toggle("focus-hub", || hub(true), Anchor::Island, true)));
        restore_kept();
        poll();
        win::set_timer(TIMER_POLL, 2000);
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Timer(TIMER_POLL) => {
                poll();
                study_check();
            }
            Event::Timer(TIMER_MINUTE) => {
                let st = ST.with(|c| c.get());
                if st.phase == Phase::Running {
                    if let Some(chip) = CHIP.with(|c| c.borrow().clone()) {
                        chip.borrow_mut().refresh();
                    }
                    arm_minute(&st);
                } else {
                    win::kill_timer(TIMER_MINUTE);
                }
            }
            Event::Timer(TIMER_SECOND) => match HUB.with(|c| c.borrow().upgrade()) {
                Some(h) => {
                    if let Ok(mut h) = h.try_borrow_mut() {
                        h.second();
                    }
                }
                None => win::kill_timer(TIMER_SECOND),
            },
            Event::Timer(shell::TIMER_REFRESH) => self.place_pending(),
            Event::Action(Action::RestoreWorkspace(name)) => self.restore(name),
            Event::Shell(crate::event::ShellEv::Foreground(h)) | Event::Shell(crate::event::ShellEv::Title(h)) => shield_check(*h),
            Event::ThemeChanged => {
                if let Some(chip) = CHIP.with(|c| c.borrow().clone()) {
                    chip.borrow_mut().theme_changed();
                }
            }
            _ => {}
        }
    }

    fn shutdown(&mut self) {
        island::set_quiet(false);
        shield_dim(false);
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Focus { pending: Vec::new(), used: HashSet::new(), before: HashSet::new() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_pages() {
        assert_eq!(page_url("chatgpt.com/c/6a7c"), Some("https://chatgpt.com/c/6a7c".into()));
        assert_eq!(page_url("https://lms.example.edu/my/"), Some("https://lms.example.edu/my/".into()));
        assert_eq!(page_url("chrome://newtab"), None);
        assert_eq!(page_url(""), None);
        assert_eq!(page_url("job sequencing pyq"), None); // a search being typed
        assert_eq!(page_url("C:/Users/v/Downloads/Final%20IO%20interfacing.pdf"), Some("file:///C:/Users/v/Downloads/Final%20IO%20interfacing.pdf".into()));
        assert_eq!(page_url("file:///D:/notes.pdf"), Some("file:///D:/notes.pdf".into()));
    }

    #[test]
    fn study_titles() {
        assert!(is_study("Study DAA Unit 5 - Google Chrome"));
        assert!(is_study("DAA (3CS501CC24) – Exam Pattern Analysis - Personal - Microsoft Edge"));
        assert!(is_study("PYQ exam pattern and solutions"));
        assert!(!is_study("(14) YouTube - Google Chrome"));
        assert!(!is_study("WhatsApp"));
    }

    #[test]
    fn parses_obsidot_state() {
        let s = parse_state("state=running\r\nend=1700000000000\r\ntotal=2100\r\ntoday=3\r\nupdated=1\r\n");
        assert_eq!(s, Session { phase: Phase::Running, end: 1_700_000_000_000, total: 2100, today: 3 });
        assert_eq!(parse_state("state=done\nbogus\n").phase, Phase::Done);
        assert_eq!(parse_state("").phase, Phase::Off);
        // A session Obsidot never closed ends on its own (no stuck Do Not Disturb).
        let run = Session { phase: Phase::Running, end: 1_000_000, total: 60, today: 0 };
        assert!(!stale(&run, 1_000_000 + 60_000));
        assert!(stale(&run, 1_000_000 + 16 * 60_000));
        assert!(!stale(&Session { phase: Phase::Done, ..run }, i64::MAX));
    }

    #[test]
    fn built_in_timer_counts_per_day_and_survives_a_restart() {
        assert_eq!(count_for("2026-12-23", "2026-12-23", 3), 3);
        assert_eq!(count_for("2026-12-22", "2026-12-23", 3), 0); // midnight
        let k = Kept { day: "2026-12-23".into(), today: 2, end: 5_000, total: 1500 };
        assert_eq!(resume(&k, "2026-12-23", 1_000), Session { phase: Phase::Running, end: 5_000, total: 1500, today: 2 });
        assert_eq!(resume(&k, "2026-12-23", 9_000), Session { today: 2, ..Default::default() }); // over by now
        assert_eq!(resume(&k, "2026-12-24", 9_000).today, 0);
    }

    #[test]
    fn distraction_matcher() {
        let list: Vec<String> = crate::custom::Custom::default().distractions;
        assert!(is_distracting("Funny cats - YouTube - Google Chrome", &list));
        assert!(is_distracting("Home / X", &list));
        assert!(!is_distracting("File Explorer", &list));
        assert!(!is_distracting("Book1 - Excel", &list));
        assert!(is_distracting("reddit: the front page", &list));
        assert!(!is_distracting("Visual Studio Code", &list));
    }

    #[test]
    fn workspace_matching() {
        let app = WorkspaceApp { exe: "c:\\x\\chrome.exe".into(), aumid: Some("Chrome".into()), ..Default::default() };
        let w = |exe: &str, aumid: Option<&str>| AppWindow { hwnd: 1, title: String::new(), exe: exe.into(), aumid: aumid.map(String::from), pid: 0, minimized: false };
        assert!(matches(&app, &w("c:\\other.exe", Some("chrome"))));
        assert!(matches(&app, &w("c:\\x\\chrome.exe", None)));
        assert!(!matches(&app, &w("c:\\x\\edge.exe", None)));
    }
}
