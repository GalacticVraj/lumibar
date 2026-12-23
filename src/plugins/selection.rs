//! Selection actions: select text anywhere (drag or double-click) and a small glass pill
//! springs up above it — Search, Define, Calculate, Copy, Send to phone. The text
//! is read with UI Automation on a worker thread; the clipboard is never touched to get it.

use std::os::windows::process::CommandExt;
use std::sync::Mutex;
use std::time::Instant;

use windows::core::Interface;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::Accessibility::{CUIAutomation8, IUIAutomation, IUIAutomationElement, IUIAutomationTextPattern, UIA_TextPatternId};
use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, WindowFromPoint, GA_ROOT};
use windows::UI::Composition::{ContainerVisual, Desktop::DesktopWindowTarget};

use super::Plugin;
use crate::event::{self, Btn, Event, MouseEv, MouseKind, ShellEv};
use crate::gfx::*;
use crate::motion::{self, Rect, Spring, SpringRect, SpringSpec};
use crate::theme::{palette, settings};
use crate::ui::{Fill, Glass, Label};
use crate::win;

const TIMER_READ: usize = 0x5E1A;
const TIMER_IDLE: usize = 0x5E1B;
const TIMER_GOT: usize = 0x5E1C;
const TIMER_DEF: usize = 0x5E1D;
const MAX_CHARS: usize = 2000;
/// A hung app must never make the pill appear late: results older than this are dropped.
const BUDGET_MS: u128 = 400;
const IDLE_MS: u32 = 6000;

/// Worker → UI hand-offs (request id, payload); the worker then posts a timer event.
static GOT: Mutex<Option<(u64, Option<String>)>> = Mutex::new(None);
static DEF: Mutex<Option<(u64, String)>> = Mutex::new(None);

// ───────────────────────────── gesture & text rules ─────────────────────────────

/// Is a press → release a text-selection gesture? `prev` = the press before this one
/// (position, ms between the two presses); `moved` = the window under the press moved or
/// resized meanwhile (a caption drag or a resize, not a selection).
fn is_gesture(down: (i32, i32), up: (i32, i32), held_ms: u64, prev: Option<((i32, i32), u64)>, moved: bool) -> bool {
    if moved {
        return false;
    }
    let d = |a: (i32, i32), b: (i32, i32)| (((a.0 - b.0) as f64).powi(2) + ((a.1 - b.1) as f64).powi(2)).sqrt();
    let drag = d(down, up) >= 10.0 && (100..=4000).contains(&held_ms);
    let double = d(down, up) < 6.0 && prev.is_some_and(|(p, gap)| gap < 400 && d(p, down) < 6.0);
    drag || double
}

/// One or two plain words (worth a dictionary lookup).
fn is_word(t: &str) -> bool {
    let words: Vec<&str> = t.split_whitespace().collect();
    (1..=2).contains(&words.len()) && t.len() <= 40 && words.iter().all(|w| w.chars().all(|c| c.is_alphabetic() || c == '\'' || c == '-') && w.chars().any(char::is_alphabetic))
}

#[derive(Clone, Debug, PartialEq)]
enum Act {
    Calc(String),
    Search,
    Define,
    Copy,
    Phone,
}

impl Act {
    fn face(&self) -> (&'static str, String) {
        match self {
            Act::Calc(r) => ("\u{E8EF}", format!("= {r}")),
            Act::Search => ("\u{E721}", "Search".into()),
            Act::Define => ("\u{E82D}", "Define".into()),
            Act::Copy => ("\u{E8C8}", "Copy".into()),
            Act::Phone => ("\u{E8EA}", "To phone".into()),
        }
    }
}

/// `mode` = `selection_mode`: "min" shows only Search and Copy; anything else, the full set.
fn actions(text: &str, mode: &str) -> Vec<Act> {
    if mode == "min" {
        return vec![Act::Search, Act::Copy];
    }
    let t = text.trim();
    let mut v = Vec::new();
    if let Some(r) = crate::plugins::search::calculate(t.trim_end_matches('=').trim()) {
        v.push(Act::Calc(r));
    }
    v.push(Act::Search);
    if is_word(t) {
        v.push(Act::Define);
    }
    v.extend([Act::Copy, Act::Phone]);
    v
}

/// Where a pill of `w`×`h` goes for a selection ending at `p`: centred, `gap` above it (or
/// below when there's no room), kept inside `work`. Returns (x, y, above).
fn place(p: (f64, f64), w: f64, h: f64, work: Rect, gap: f64) -> (f64, f64, bool) {
    let x = (p.0 - w / 2.0).min(work.right() - w - 4.0).max(work.x + 4.0);
    let up = p.1 - gap - h;
    if up >= work.y + 4.0 {
        (x, up, true)
    } else {
        (x, (p.1 + gap * 2.0).min(work.bottom() - h - 4.0).max(work.y + 4.0), false)
    }
}

/// First sense from a dictionaryapi.dev response: "noun · a definition".
fn parse_definition(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let m = v.get(0)?.get("meanings")?.get(0)?;
    let pos = m.get("partOfSpeech").and_then(|p| p.as_str()).unwrap_or("");
    let d = m.get("definitions")?.get(0)?.get("definition")?.as_str()?;
    Some(if pos.is_empty() { d.to_string() } else { format!("{pos} \u{00B7} {d}") })
}

// ───────────────────────────── system reads ─────────────────────────────

fn ours(h: HWND) -> bool {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid == std::process::id()
}

fn root_under(x: i32, y: i32) -> HWND {
    unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) }
}

fn rect_of(h: HWND) -> (i32, i32, i32, i32) {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(h, &mut r);
    }
    (r.left, r.top, r.right, r.bottom)
}

enum Read {
    Text(String),
    Secret,
    Nothing,
}

unsafe fn selected(el: &IUIAutomationElement) -> Read {
    if el.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(false) {
        return Read::Secret;
    }
    let Ok(tp) = el.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) else { return Read::Nothing };
    let Ok(arr) = tp.GetSelection() else { return Read::Nothing };
    let mut s = String::new();
    for i in 0..arr.Length().unwrap_or(0) {
        if let Ok(b) = arr.GetElement(i).and_then(|r| r.GetText((MAX_CHARS + 1) as i32)) {
            s.push_str(&b.to_string());
        }
    }
    if s.trim().is_empty() {
        Read::Nothing
    } else {
        Read::Text(s)
    }
}

/// The selected text via UI Automation (worker thread): the focused element first, then the
/// element under the release point and up to three of its parents. None for password fields.
fn read_at(x: i32, y: i32) -> Option<String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let ua: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
        if let Ok(f) = ua.GetFocusedElement() {
            match selected(&f) {
                Read::Text(t) => return Some(t),
                Read::Secret => return None,
                Read::Nothing => {}
            }
        }
        let mut el = ua.ElementFromPoint(POINT { x, y }).ok()?;
        let walker = ua.ControlViewWalker().ok()?;
        for _ in 0..4 {
            match selected(&el) {
                Read::Text(t) => return Some(t),
                Read::Secret => return None,
                Read::Nothing => {}
            }
            el = walker.GetParentElement(&el).ok()?;
        }
        None
    }
}

fn lookup(word: &str) -> Option<String> {
    let url = format!("https://api.dictionaryapi.dev/api/v2/entries/en/{}", crate::plugins::search::url_encode(word).replace('+', "%20"));
    // curl ships with Windows; only the selected word is sent, and only when Define is clicked.
    let out = std::process::Command::new("curl.exe").args(["-s", "--max-time", "6", &url]).creation_flags(0x0800_0000).output().ok()?;
    parse_definition(&String::from_utf8_lossy(&out.stdout))
}

// ───────────────────────────── the pill ─────────────────────────────

struct Button {
    act: Act,
    bg: Fill,
    icon: Label,
    label: Label,
    hover: Spring,
    /// Window px, from the last layout.
    rect: Rect,
}

impl Button {
    fn width(&self) -> f64 {
        sd(10.0) * 2.0 + self.icon.w as f64 + sd(6.0) + self.label.w as f64
    }
}

struct Pill {
    id: u32,
    hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    glass: Glass,
    content: ContainerVisual,
    btns: Vec<Button>,
    def: Label,
    def_on: bool,
    def_req: u64,
    text: String,
    anchor: (f64, f64),
    above: bool,
    work: Rect,
    /// Glass rect in screen px (springs when the pill grows for a definition).
    rect: SpringRect,
    /// Window top-left, screen px.
    origin: (f64, f64),
    open: Spring,
    pressed: Option<usize>,
    closing: bool,
    region: (i32, i32, i32, i32),
}

const OPEN: SpringSpec = SpringSpec { response: 0.3, damping: 0.72 };

impl Pill {
    fn new() -> windows::core::Result<Pill> {
        let id = win::new_id();
        let hwnd = win::create(win::WinCfg { id, ..Default::default() }, "LumiBar Selection")?;
        let interop: ICompositorDesktopInterop = comp().cast()?;
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root = container();
        target.SetRoot(&root)?;
        let glass = Glass::new(true, s(16.0));
        add(&root, &glass.root);
        let content = container();
        add(&root, &content);
        let def = Label::new("", Font::text(12.5), palette().text, s(300.0));
        add(&root, &def.visual);
        Ok(Pill {
            id,
            hwnd,
            _target: target,
            root,
            glass,
            content,
            btns: Vec::new(),
            def,
            def_on: false,
            def_req: 0,
            text: String::new(),
            anchor: (0.0, 0.0),
            above: true,
            work: Rect::default(),
            rect: SpringRect::new(Rect::default(), motion::SMOOTH),
            origin: (0.0, 0.0),
            open: Spring::new(0.0, OPEN),
            pressed: None,
            closing: false,
            region: (0, 0, 0, 0),
        })
    }

    fn visible(&self) -> bool {
        !self.closing && self.open.target > 0.0
    }

    fn present(&mut self, text: String, at: (i32, i32)) {
        let p = palette();
        if let Ok(c) = self.content.Children() {
            let _ = c.RemoveAll();
        }
        self.btns.clear();
        for act in actions(&text, &settings().selection_mode) {
            let (glyph, face) = act.face();
            let color = if matches!(act, Act::Calc(_)) { p.accent } else { p.text };
            let bg = Fill::new(with_alpha(p.inner_hover, 0.0));
            let icon = Label::new(glyph, Font::icon(12.0), color, s(40.0));
            let label = Label::new(&face, Font::semibold(12.5), color, s(220.0));
            for v in [&bg.visual, &icon.visual, &label.visual] {
                add(&self.content, v);
            }
            self.btns.push(Button { act, bg, icon, label, hover: Spring::new(0.0, motion::SNAPPY), rect: Rect::default() });
        }
        self.text = text;
        self.def_on = false;
        self.def.set_color(p.text);
        self.def.visual.opacity(0.0);
        self.anchor = (at.0 as f64, at.1 as f64);
        self.work = win::monitor_at(at.0, at.1).work;
        self.pressed = None;
        self.closing = false;
        let target = self.target();
        self.rect.snap(target);
        self.fit_window(target);
        win::show(self.hwnd, true);
        self.open.snap(0.0);
        self.open.set(1.0);
        motion::request_frame();
    }

    fn row_w(&self) -> f64 {
        let n = self.btns.len() as f64;
        sd(5.0) * 2.0 + self.btns.iter().map(Button::width).sum::<f64>() + sd(2.0) * (n - 1.0).max(0.0)
    }

    /// Where the glass should be (screen px) for the current content.
    fn target(&mut self) -> Rect {
        let row_w = self.row_w();
        let row_h = sd(30.0) + sd(5.0) * 2.0;
        let (mut w, mut h) = (row_w, row_h);
        if self.def_on {
            self.def.set_max_w((row_w - sd(24.0)).max(sd(260.0)) as f32);
            w = w.max(self.def.w as f64 + sd(24.0));
            h += self.def.h as f64 + sd(10.0);
        }
        let (x, y, above) = place(self.anchor, w, h, self.work, sd(12.0));
        self.above = above;
        Rect::new(x, y, w, h)
    }

    /// Size the window to hold both where the glass is and where it's going (+ shadow room).
    fn fit_window(&mut self, target: Rect) {
        let a = self.rect.get();
        let (x0, y0) = (a.x.min(target.x), a.y.min(target.y));
        let (x1, y1) = (a.right().max(target.right()), a.bottom().max(target.bottom()));
        let m = sd(24.0);
        self.origin = (x0 - m, y0 - m);
        win::place(self.hwnd, self.origin.0 as i32, self.origin.1 as i32, (x1 - x0 + 2.0 * m) as i32, (y1 - y0 + 2.0 * m) as i32);
        self.region = (0, 0, 0, 0);
    }

    /// Content changed size (definition arrived, "Copied"): glide to the new shape.
    fn relayout(&mut self) {
        let target = self.target();
        self.fit_window(target);
        self.rect.set(target);
        motion::request_frame();
    }

    fn close(&mut self) {
        if !self.closing {
            self.closing = true;
            self.open.set(0.0);
            win::kill_timer(TIMER_IDLE);
            motion::request_frame();
        }
    }

    fn tick(&mut self, dt: f64) -> bool {
        let mut m = self.open.step(dt) | self.rect.step(dt);
        let r = self.rect.get().offset(-self.origin.0, -self.origin.1);
        let (pad, bh, gap) = (sd(5.0), sd(30.0), sd(2.0));
        let rad = if self.def_on { sd(14.0) } else { r.h / 2.0 }.min(r.h / 2.0);
        self.glass.set(r, rad);
        let row_y = if self.above { r.bottom() - pad - bh } else { r.y + pad };
        let mut x = r.x + (r.w - self.row_w()) / 2.0 + pad;
        let p = palette();
        for b in &mut self.btns {
            m |= b.hover.step(dt);
            let w = b.width();
            b.rect = Rect::new(x, row_y, w, bh);
            b.bg.frame(x as f32, row_y as f32, w as f32, bh as f32, (bh / 2.0) as f32);
            b.bg.set_color(with_alpha(p.inner_hover, b.hover.value.clamp(0.0, 1.0) * p.inner_hover.A as f64 / 255.0 * 1.3));
            let ix = x + sd(10.0);
            b.icon.pos(ix as f32, (row_y + (bh - b.icon.h as f64) / 2.0) as f32);
            b.label.pos((ix + b.icon.w as f64 + sd(6.0)) as f32, (row_y + (bh - b.label.h as f64) / 2.0) as f32);
            x += w + gap;
        }
        if self.def_on {
            let dy = if self.above { r.y + sd(9.0) } else { row_y + bh + sd(5.0) };
            self.def.pos((r.x + sd(12.0)) as f32, dy as f32);
            // Text fades in as the glass finishes growing around it.
            let t = self.rect.target();
            let grown = ((r.h - (bh + pad * 2.0)) / (t.h - (bh + pad * 2.0)).max(1.0)).clamp(0.0, 1.0);
            self.def.visual.opacity(((grown - 0.7) / 0.3).clamp(0.0, 1.0) as f32);
        }
        let o = self.open.value.clamp(0.0, 1.0);
        self.root.opacity(o as f32);
        let cy = if self.above { r.bottom() } else { r.y };
        self.root.scale_about((0.9 + 0.1 * self.open.value) as f32, r.cx() as f32, cy as f32);
        let g = r.inflate(sd(10.0), sd(10.0));
        let key = (g.x as i32, g.y as i32, g.w as i32, g.h as i32);
        if key != self.region {
            self.region = key;
            win::set_region(self.hwnd, Some(&[(g, rad + sd(10.0))]));
        }
        if self.closing && !m && self.open.value <= 0.01 {
            win::show(self.hwnd, false);
            return false;
        }
        m
    }

    /// Mouse on the pill (window px). Returns the action clicked, if any.
    fn mouse(&mut self, ev: MouseEv) -> Option<Act> {
        let (x, y) = (ev.x as f64, ev.y as f64);
        let hit = if ev.kind == MouseKind::Leave { None } else { self.btns.iter().position(|b| b.rect.contains(x, y)) };
        for (i, b) in self.btns.iter_mut().enumerate() {
            b.hover.set(if hit == Some(i) { 1.0 } else { 0.0 });
        }
        win::set_hand_cursor(hit.is_some());
        match ev.kind {
            MouseKind::Leave => {
                win::set_timer(TIMER_IDLE, IDLE_MS);
            }
            MouseKind::Move => win::kill_timer(TIMER_IDLE),
            MouseKind::Down(Btn::Left) => self.pressed = hit,
            MouseKind::Up(Btn::Left) => {
                if let (Some(i), Some(j)) = (self.pressed.take(), hit) {
                    if i == j {
                        motion::request_frame();
                        return Some(self.btns[i].act.clone());
                    }
                }
            }
            _ => {}
        }
        motion::request_frame();
        None
    }

    /// A button briefly says "Copied", then the pill bows out.
    fn copied(&mut self, act: &Act) {
        if let Some(b) = self.btns.iter_mut().find(|b| &b.act == act) {
            b.icon.set_text("\u{E73E}");
            b.label.set_text("Copied");
        }
        self.relayout();
        win::set_timer(TIMER_IDLE, 700);
    }

    fn define(&mut self) {
        self.def_req += 1;
        let id = self.def_req;
        let word = self.text.trim().to_lowercase();
        self.def.set_text("Looking up\u{2026}");
        self.def_on = true;
        self.relayout();
        win::kill_timer(TIMER_IDLE);
        std::thread::spawn(move || {
            let d = lookup(&word).unwrap_or_else(|| "No definition".into());
            *DEF.lock().unwrap() = Some((id, d));
            event::post(Event::Timer(TIMER_DEF));
        });
    }
}

// ───────────────────────────── plugin ─────────────────────────────

struct Press {
    at: (i32, i32),
    when: Instant,
    win: HWND,
    rect: (i32, i32, i32, i32),
}

#[derive(Default)]
struct Selection {
    down: Option<Press>,
    /// The previous press (for double-clicks).
    last: Option<((i32, i32), Instant)>,
    prev: Option<((i32, i32), u64)>,
    /// Release point waiting for the read delay.
    pending: Option<(i32, i32)>,
    req: u64,
    asked: Option<(Instant, (i32, i32))>,
    pill: Option<Pill>,
}

impl Selection {
    fn close(&mut self) {
        if let Some(p) = &mut self.pill {
            p.close();
        }
    }

    fn run(&mut self, act: Act) {
        let Some(p) = &mut self.pill else { return };
        let text = p.text.trim().to_string();
        match &act {
            Act::Calc(r) => {
                crate::plugins::search::copy_text(r);
                p.copied(&act);
            }
            Act::Copy => {
                crate::plugins::search::copy_text(&text);
                p.copied(&act);
            }
            Act::Define => p.define(),
            Act::Search => {
                crate::apps::launch(&format!("https://www.google.com/search?q={}", crate::plugins::search::url_encode(&text)));
                p.close();
            }
            Act::Phone => {
                let dir = std::env::temp_dir().join("LumiBar");
                let path = dir.join("selection.txt");
                if std::fs::create_dir_all(&dir).is_ok() && std::fs::write(&path, &text).is_ok() {
                    crate::plugins::phonedrop::share(vec![path.to_string_lossy().into_owned()]);
                }
                p.close();
            }
        }
    }
}

fn nexus_foreground() -> bool {
    ours(unsafe { GetForegroundWindow() })
}

impl Plugin for Selection {
    fn name(&self) -> &'static str {
        "selection"
    }

    fn event(&mut self, ev: &Event) {
        let my = self.pill.as_ref().map(|p| p.id);
        match ev {
            Event::GlobalClick { x, y, right } => {
                if let Some(p) = &mut self.pill {
                    if p.visible() && !p.rect.get().inflate(sd(4.0), sd(4.0)).contains(*x as f64, *y as f64) {
                        p.close();
                    }
                }
                let now = Instant::now();
                self.prev = self.last.map(|(p, t)| (p, now.duration_since(t).as_millis() as u64));
                self.last = Some(((*x, *y), now));
                let h = root_under(*x, *y);
                self.down = (!*right && !ours(h)).then(|| Press { at: (*x, *y), when: now, win: h, rect: rect_of(h) });
            }
            Event::GlobalUp { x, y } => {
                let Some(d) = self.down.take() else { return };
                if !settings().selection_actions || nexus_foreground() || crate::shell::foreground_fullscreen() {
                    return;
                }
                let moved = rect_of(d.win) != d.rect;
                if is_gesture(d.at, (*x, *y), d.when.elapsed().as_millis() as u64, self.prev, moved) {
                    self.pending = Some((*x, *y));
                    win::set_timer(TIMER_READ, 120);
                }
            }
            Event::Timer(TIMER_READ) => {
                win::kill_timer(TIMER_READ);
                let Some((x, y)) = self.pending.take() else { return };
                self.req += 1;
                let id = self.req;
                self.asked = Some((Instant::now(), (x, y)));
                // ponytail: one short-lived thread per selection; a hung app parks its thread
                // until it answers (the result is then dropped by the 400 ms budget).
                std::thread::spawn(move || {
                    let t = read_at(x, y);
                    *GOT.lock().unwrap() = Some((id, t));
                    event::post(Event::Timer(TIMER_GOT));
                });
            }
            Event::Timer(TIMER_GOT) => {
                let Some((id, text)) = GOT.lock().unwrap().take() else { return };
                let Some((asked, at)) = self.asked else { return };
                if id != self.req || asked.elapsed().as_millis() > BUDGET_MS {
                    return;
                }
                let Some(text) = text.map(|t| t.trim().to_string()).filter(|t| !t.is_empty() && t.chars().count() <= MAX_CHARS) else { return };
                if self.pill.is_none() {
                    self.pill = Pill::new().ok();
                }
                if let Some(p) = &mut self.pill {
                    p.present(text, at);
                    win::set_timer(TIMER_IDLE, IDLE_MS);
                }
            }
            Event::Timer(TIMER_DEF) => {
                let Some((id, d)) = DEF.lock().unwrap().take() else { return };
                if let Some(p) = &mut self.pill {
                    if id == p.def_req && p.visible() {
                        p.def.set_text(&d);
                        p.relayout();
                        win::set_timer(TIMER_IDLE, IDLE_MS);
                    }
                }
            }
            Event::Timer(TIMER_IDLE) => {
                win::kill_timer(TIMER_IDLE);
                self.close();
            }
            Event::Mouse { win, ev } if Some(*win) == my => {
                let act = self.pill.as_mut().and_then(|p| p.mouse(*ev));
                if let Some(a) = act {
                    self.run(a);
                }
            }
            Event::Shell(ShellEv::Foreground(_)) | Event::Hotkey(_) => self.close(),
            Event::ThemeChanged => {
                if let Some(p) = &mut self.pill {
                    p.glass.apply_theme();
                    p.close();
                }
            }
            _ => {}
        }
    }

    fn tick(&mut self, dt: f64) -> bool {
        self.pill.as_mut().is_some_and(|p| p.tick(dt))
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Selection::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gestures() {
        // A real drag selects; a tiny wobble, a flick or a 5 s hold doesn't.
        assert!(is_gesture((0, 0), (40, 2), 300, None, false));
        assert!(!is_gesture((0, 0), (6, 0), 300, None, false));
        assert!(!is_gesture((0, 0), (40, 0), 50, None, false));
        assert!(!is_gesture((0, 0), (40, 0), 5000, None, false));
        // Double-click: second press close in time and place.
        assert!(is_gesture((100, 100), (101, 100), 80, Some(((100, 101), 250)), false));
        assert!(!is_gesture((100, 100), (101, 100), 80, Some(((100, 101), 600)), false));
        assert!(!is_gesture((100, 100), (101, 100), 80, Some(((140, 100), 200)), false));
        // The window moved/resized under the drag: a caption drag, not a selection.
        assert!(!is_gesture((0, 0), (200, 50), 400, None, true));
    }

    #[test]
    fn classification() {
        assert_eq!(actions("12*4", "all")[0], Act::Calc("48".into()));
        assert_eq!(actions("2 + 3 =", "all")[0], Act::Calc("5".into()));
        assert!(!actions("hello", "all").iter().any(|a| matches!(a, Act::Calc(_))));
        assert!(actions("serendipity", "all").contains(&Act::Define));
        assert!(actions("ice cream", "all").contains(&Act::Define));
        assert!(!actions("the quick brown fox", "all").contains(&Act::Define));
        assert!(!actions("v2.0", "all").contains(&Act::Define));
        assert!(actions("anything", "all").ends_with(&[Act::Copy, Act::Phone]));
        assert_eq!(actions("serendipity", "min"), vec![Act::Search, Act::Copy]);
        assert_eq!(actions("12*4", "min"), vec![Act::Search, Act::Copy]);
    }

    #[test]
    fn placement_clamps() {
        let work = Rect::new(0.0, 0.0, 1000.0, 800.0);
        // Centred above the point.
        assert_eq!(place((500.0, 400.0), 200.0, 40.0, work, 12.0), (400.0, 348.0, true));
        // Near the left/right edges: stays on screen.
        assert_eq!(place((10.0, 400.0), 200.0, 40.0, work, 12.0).0, 4.0);
        assert_eq!(place((995.0, 400.0), 200.0, 40.0, work, 12.0).0, 796.0);
        // No room above: drops below the selection.
        let (_, y, above) = place((500.0, 20.0), 200.0, 40.0, work, 12.0);
        assert!(!above && y == 44.0);
    }

    #[test]
    fn definitions() {
        let j = r#"[{"word":"x","meanings":[{"partOfSpeech":"noun","definitions":[{"definition":"A letter."}]}]}]"#;
        assert_eq!(parse_definition(j).as_deref(), Some("noun \u{00B7} A letter."));
        assert_eq!(parse_definition(r#"{"title":"No Definitions Found"}"#), None);
        assert_eq!(parse_definition("not json"), None);
    }
}
