//! "Dot": the Settings home. Pure black, LumiBar's own dot-matrix lettering (drawn dot by dot,
//! no font files), one red signal colour. Top: odd-shaped live tiles (next event with an
//! odometer countdown and a day of dots, a battery column of dots, Claude's dot waveform, a
//! memory ring, earbud bars). Below: every ability as a quiet row with a dot icon and a
//! three-dot switch; a click unfolds its settings in place. The dot field behind everything
//! lights up around the cursor. Loops run on the compositor; the only timer is a 1 s tick
//! while the window shows.

use windows::Foundation::TimeSpan;
use windows::Win32::Graphics::Direct2D::Common::D2D_POINT_2F;
use windows::Win32::Graphics::Direct2D::{ID2D1DeviceContext, D2D1_ELLIPSE};
use windows::UI::Color;
use windows::UI::Composition::{AnimationDelayBehavior, AnimationIterationBehavior, CompositionLinearGradientBrush, CompositionMappingMode, CompositionRadialGradientBrush, ContainerVisual, SpriteVisual};

use super::{page_with, Act, Ctl, P_CALENDAR, P_TUNE};
use crate::event::{Btn, MouseEv, MouseKind};
use crate::gfx::*;
use crate::motion::{self, Rect, Spring, SpringRect};
use crate::theme::{self, settings, Settings};
use crate::ui::{Button, Fill, Label};

pub(super) enum Out {
    None,
    Act(Act),
    Page(usize),
    Search(char),
    Close,
    /// Start a window drag (pressed on the empty top bar).
    Drag,
    /// Opens a panel elsewhere (the dock): Settings steps aside first.
    Call(fn()),
}

// ───────────────────────────── palette ─────────────────────────────

const BLACK: Color = rgba(0, 0, 0, 255);
const WHITE: Color = rgba(255, 255, 255, 255);
const RED: Color = rgba(0xFF, 0x3B, 0x30, 255);
const TILE: Color = rgba(0x0C, 0x0C, 0x0C, 255);
const EDGE: Color = rgba(0x1C, 0x1C, 0x1C, 255);
const OFF: Color = rgba(0x22, 0x22, 0x22, 255);
const AMBER: Color = rgba(0xFF, 0xB0, 0x20, 255);
const LIME: Color = rgba(0xA3, 0xE6, 0x35, 255);
const CLAUDE: Color = rgba(0xE0, 0x7A, 0x55, 255);
const TEAL: Color = rgba(0x2E, 0xE6, 0xD6, 255);
const BLUE: Color = rgba(0x3B, 0x9E, 0xFF, 255);
/// Each ability's own colour (same order as `abilities()`).
const ACCENTS: [Color; 13] = [
    TEAL,                         // Eye breaks
    AMBER,                        // Calendar
    CLAUDE,                       // Claude Code
    rgba(0xA7, 0x8B, 0xFA, 255),  // Notifications
    BLUE,                         // Wi-Fi sign-in
    rgba(0x34, 0xD3, 0x99, 255),  // Clean-up
    rgba(0xFF, 0x5F, 0xA2, 255),  // Meetings
    RED,                          // App guard
    LIME,                         // Battery care
    rgba(0x38, 0xBD, 0xF8, 255),  // Snippets
    rgba(0xFA, 0xCC, 0x15, 255),  // Selection pill
    rgba(0xFB, 0x92, 0x3C, 255),  // Hot corners
    rgba(0xC0, 0x84, 0xFC, 255),  // Tune-up
];
/// Tiles: battery, Claude, memory, buds.
const TILE_ACCENTS: [Color; 4] = [LIME, CLAUDE, TEAL, BLUE];

fn accent(k: usize) -> Color {
    ACCENTS[k % ACCENTS.len()]
}

/// A grid of dots filling a (w, h) surface.
fn paint_dots(surf: &mut Option<Surface>, w: f32, h: f32, pitch: f32, c: Color, r: f32) {
    if surf.is_none() {
        *surf = Surface::new(w, h).ok();
    }
    if let Some(sf) = surf.as_mut() {
        let _ = sf.draw(w, h, |dc| {
            let b = brush(dc, c);
            let mut y = pitch / 2.0;
            while y < h {
                let mut x = pitch / 2.0;
                while x < w {
                    unsafe { dc.FillEllipse(&D2D1_ELLIPSE { point: D2D_POINT_2F { x, y }, radiusX: r, radiusY: r }, &b) };
                    x += pitch;
                }
                y += pitch;
            }
        });
    }
}

/// One-shot keyframes on a scalar property.
fn kf(v: &windows::UI::Composition::Visual, prop: &str, frames: &[(f32, f32)], ms: i64, delay: i64) {
    if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
        for &(t, x) in frames {
            let _ = a.InsertKeyFrame(t, x);
        }
        let _ = a.SetDuration(ts(ms));
        let _ = a.SetDelayTime(ts(delay));
        let _ = a.SetDelayBehavior(AnimationDelayBehavior::SetInitialValueBeforeDelay);
        let _ = v.StartAnimation(&prop.into(), &a);
    }
}

/// One-shot keyframes on Scale (x, y).
fn kf_scale(v: &windows::UI::Composition::Visual, frames: &[(f32, f32, f32)], ms: i64) {
    if let Ok(a) = comp().CreateVector3KeyFrameAnimation() {
        for &(t, x, y) in frames {
            let _ = a.InsertKeyFrame(t, windows::Foundation::Numerics::Vector3 { X: x, Y: y, Z: 1.0 });
        }
        let _ = a.SetDuration(ts(ms));
        let _ = v.StartAnimation(&"Scale".into(), &a);
    }
}
const GREY: Color = rgba(0x6A, 0x6A, 0x6A, 255);
const SOFT: Color = rgba(0x9A, 0x9A, 0x9A, 255);

fn ts(ms: i64) -> TimeSpan {
    TimeSpan { Duration: ms * 10_000 }
}

/// Opacity loop (compositor, zero CPU): `keys` = (progress, opacity).
fn loop_opacity(v: &windows::UI::Composition::Visual, keys: &[(f32, f32)], ms: i64, delay: i64) {
    if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
        for &(t, o) in keys {
            let _ = a.InsertKeyFrame(t, o);
        }
        let _ = a.SetDuration(ts(ms));
        let _ = a.SetDelayTime(ts(delay));
        let _ = a.SetDelayBehavior(AnimationDelayBehavior::SetInitialValueBeforeDelay);
        let _ = a.SetIterationBehavior(AnimationIterationBehavior::Forever);
        let _ = v.StartAnimation(&"Opacity".into(), &a);
    }
}

// ───────────────────────────── the dot-matrix font (5 x 7) ─────────────────────────────

fn glyph(c: char) -> [u8; 7] {
    match c.to_ascii_uppercase() {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        'A' => [0x0E, 0x11, 0x11, 0x11, 0x1F, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x11, 0x19, 0x15, 0x13, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x15, 0x0A],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x11, 0x0A, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '%' => [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '/' => [0x00, 0x01, 0x02, 0x04, 0x08, 0x10, 0x00],
        '\u{00B7}' => [0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00],
        _ => [0; 7],
    }
}

/// Columns a character takes (narrow punctuation keeps lines tight).
fn cols(c: char) -> usize {
    match c {
        ':' | '.' | '\u{00B7}' => 3,
        ' ' => 3,
        _ => 5,
    }
}

/// Width of `text` in cells (one blank column between characters).
fn text_cells(text: &str) -> usize {
    text.chars().map(|c| cols(c) + 1).sum::<usize>().saturating_sub(1)
}

/// Draw `text` with dots: `cell` px per dot pitch; unlit dots in `dim` (LED look) if given.
fn draw_dots(dc: &ID2D1DeviceContext, text: &str, x: f32, y: f32, cell: f32, lit: Color, dim: Option<Color>) {
    let on = brush(dc, lit);
    let off = dim.map(|d| brush(dc, d));
    let r = cell * 0.38;
    let mut cx = x;
    for ch in text.chars() {
        let g = glyph(ch);
        let w = cols(ch);
        // Narrow characters use the middle columns of their 5-wide bitmap.
        let skip = if w == 3 { 1 } else { 0 };
        for (row, bits) in g.iter().enumerate() {
            for col in 0..w {
                let bit = 4 - (col + skip);
                let px = cx + col as f32 * cell + cell / 2.0;
                let py = y + row as f32 * cell + cell / 2.0;
                let e = D2D1_ELLIPSE { point: D2D_POINT_2F { x: px, y: py }, radiusX: r, radiusY: r };
                if bits >> bit & 1 == 1 {
                    unsafe { dc.FillEllipse(&e, &on) };
                } else if let Some(b) = &off {
                    unsafe { dc.FillEllipse(&e, b) };
                }
            }
        }
        cx += (w + 1) as f32 * cell;
    }
}

/// A line of dot-matrix text on its own sprite.
struct DotText {
    sprite: SpriteVisual,
    surf: Option<Surface>,
    text: String,
    cell: f32,
    color: Color,
    dim: Option<Color>,
    pub w: f32,
    pub h: f32,
}

impl DotText {
    fn new(parent: &ContainerVisual, text: &str, cell_dip: f64, color: Color, dim: Option<Color>) -> DotText {
        let sprite = sprite();
        add(parent, &sprite);
        let mut t = DotText { sprite, surf: None, text: String::new(), cell: s(cell_dip), color, dim, w: 0.0, h: 0.0 };
        t.set(text);
        t
    }
    fn set(&mut self, text: &str) {
        if text == self.text && self.surf.is_some() {
            return;
        }
        self.text = text.to_string();
        let (w, h) = ((text_cells(text).max(1) as f32 * self.cell).ceil(), (7.0 * self.cell).ceil());
        self.w = w;
        self.h = h;
        if self.surf.is_none() {
            self.surf = Surface::new(w, h).ok();
            if let Some(sf) = &self.surf {
                let _ = self.sprite.SetBrush(&sf.brush);
            }
        }
        let (cell, color, dim) = (self.cell, self.color, self.dim);
        let t = self.text.clone();
        if let Some(sf) = self.surf.as_mut() {
            let _ = sf.draw(w, h, |dc| draw_dots(dc, &t, 0.0, 0.0, cell, color, dim));
        }
        self.sprite.size(w, h);
    }
    fn pos(&self, x: f32, y: f32) {
        self.sprite.vis().pos(x, y);
    }
}

// ───────────────────────────── odometer ─────────────────────────────

/// A number whose digits roll like a mechanical counter when they change.
struct Odometer {
    root: ContainerVisual,
    cell: f32,
    /// Per character: Some(digit slot) or None for a separator.
    slots: Vec<Option<(ContainerVisual, SpriteVisual, Spring)>>,
    seps: Vec<DotText>,
    strip: Option<Surface>,
    format: String,
    pub w: f32,
    pub h: f32,
}

impl Odometer {
    fn new(parent: &ContainerVisual, cell_dip: f64) -> Odometer {
        let root = container();
        add(parent, &root);
        Odometer { root, cell: s(cell_dip), slots: Vec::new(), seps: Vec::new(), strip: None, format: String::new(), w: 0.0, h: 0.0 }
    }

    fn pitch(&self) -> f32 {
        9.0 * self.cell
    }

    /// The 0–9 strip every digit slot shows a window of.
    fn ensure_strip(&mut self) {
        if self.strip.is_some() {
            return;
        }
        let c = self.cell;
        let (w, h) = ((5.0 * c).ceil(), (10.0 * 9.0 * c).ceil());
        if let Ok(mut sf) = Surface::new(w, h) {
            let _ = sf.draw(w, h, |dc| {
                for d in 0..10u8 {
                    let ch = (b'0' + d) as char;
                    draw_dots(dc, &ch.to_string(), 0.0, d as f32 * 9.0 * c + c, c, WHITE, Some(rgba(0x12, 0x12, 0x12, 255)));
                }
            });
            self.strip = Some(sf);
        }
    }

    fn set(&mut self, text: &str) {
        let shape: String = text.chars().map(|c| if c.is_ascii_digit() { '#' } else { c }).collect();
        if shape != self.format {
            self.rebuild(&shape, text);
        }
        for (ch, slot) in text.chars().zip(self.slots.iter_mut()) {
            if let (Some(d), Some((_, _, sp))) = (ch.to_digit(10), slot) {
                sp.set(d as f64);
            }
        }
        motion::request_frame();
    }

    fn rebuild(&mut self, shape: &str, text: &str) {
        self.format = shape.to_string();
        for s in self.slots.drain(..).flatten() {
            remove(&self.root, &s.0);
        }
        for t in self.seps.drain(..) {
            remove(&self.root, &t.sprite);
        }
        self.ensure_strip();
        let c = self.cell;
        let mut x = 0.0f32;
        for ch in text.chars() {
            if let Some(d) = ch.to_digit(10) {
                let clip = container();
                clip.frame(x, 0.0, 5.0 * c, 9.0 * c);
                RoundClip::attach(&clip).set(0.0, 0.0, 5.0 * c, 9.0 * c, 0.0);
                add(&self.root, &clip);
                let sp = sprite();
                if let Some(st) = &self.strip {
                    let _ = sp.SetBrush(&st.brush);
                    sp.size(st.w, st.h);
                }
                add(&clip, &sp);
                let spring = Spring::new(d as f64, motion::BOUNCY);
                sp.vis().pos(0.0, -(d as f32) * 9.0 * c);
                self.slots.push(Some((clip, sp, spring)));
                x += 6.0 * c;
            } else {
                let t = DotText::new(&self.root, &ch.to_string(), (c / s(1.0)) as f64, rgba(0x55, 0x55, 0x55, 255), None);
                t.pos(x, c);
                x += (cols(ch) + 1) as f32 * c;
                self.seps.push(t);
                self.slots.push(None);
            }
        }
        self.w = x - c;
        self.h = 9.0 * c;
    }

    fn tick(&mut self, dt: f64) -> bool {
        let p = self.pitch();
        let mut m = false;
        for (_, sp, spring) in self.slots.iter_mut().flatten() {
            if spring.step(dt) {
                m = true;
                sp.vis().pos(0.0, -(spring.value as f32) * p);
            }
        }
        m
    }
}

// ───────────────────────────── abilities ─────────────────────────────

enum Go {
    Act(Act),
    Page(usize),
    Call(fn()),
}

enum Opt {
    Flag(&'static str, fn(&Settings) -> bool, fn(&mut Settings, bool)),
    Lead,
    Info(fn() -> String),
    Go(&'static str, Go),
}

struct Ab {
    name: &'static str,
    icon: [&'static str; 5],
    blurb: &'static str,
    state: fn(&Settings) -> bool,
    set: Option<fn(&mut Settings, bool)>,
    status: fn(&Settings, bool) -> String,
    opts: Vec<Opt>,
}

fn on_off(_: &Settings, on: bool) -> String {
    if on { "ON".into() } else { "OFF".into() }
}

fn abilities() -> Vec<Ab> {
    use crate::plugins::{cleanup, drain, portal, tune};
    let mut all = vec![
        Ab { name: "Eye breaks", icon: [".....", ".###.", "##.##", ".###.", "....."], blurb: "After a stretch of screen time, a calm card asks you to look 20 ft away for a few seconds, even over fullscreen video. Timing is in Settings, Wellbeing.", state: |s| s.eye_breaks, set: Some(|s, v| s.eye_breaks = v), status: |s, on| if on { format!("EVERY {} MIN", s.eye_interval_min) } else { "OFF".into() }, opts: vec![Opt::Flag("Gray screen during the break", |s| s.eye_gray, |s, v| s.eye_gray = v), Opt::Info(|| "Resets after 2 min away".into())] },
        Ab { name: "Calendar", icon: ["#####", "#...#", "#####", "#.#.#", "#####"], blurb: "A heads-up in the island before every event, with Join for calls. Add events by typing \u{201C}add \u{2026}\u{201D} in Win+Space.", state: |s| s.meeting_reminders, set: Some(|s, v| s.meeting_reminders = v), status: |_, on| if on { next_event().map(|(t, ..)| t.to_uppercase()).unwrap_or_else(|| "ON".into()) } else { "OFF".into() }, opts: vec![Opt::Lead, Opt::Go("Paste calendar link", Go::Act(Act::PasteFeed)), Opt::Go("Manage linked calendars", Go::Page(P_CALENDAR))] },
        Ab { name: "Claude Code", icon: ["#.#.#", ".###.", "#####", ".###.", "#.#.#"], blurb: "Shows what Claude is doing in the island. When it needs you, it chimes and pauses whatever is playing.", state: |s| s.claude_status, set: Some(|s, v| s.claude_status = v), status: |_, on| if !on { "OFF".into() } else if crate::plugins::claude::session().is_some() { "WORKING".into() } else { "IDLE".into() }, opts: vec![Opt::Flag("Pause media when it needs you", |s| s.claude_pause_media, |s, v| s.claude_pause_media = v)] },
        Ab { name: "Notifications", icon: ["..#..", ".###.", ".###.", "#####", "..#.."], blurb: "Messages from apps and websites appear in the island with their own logo, and wait while you're busy.", state: |s| s.mirror_notifications, set: Some(|s, v| s.mirror_notifications = v), status: |_, on| if on { "ISLAND".into() } else { "OFF".into() }, opts: vec![Opt::Info(|| "Held while you're busy".into())] },
        Ab { name: "Wi-Fi sign-in", icon: ["#####", ".....", ".###.", ".....", "..#.."], blurb: "On a saved campus network, LumiBar fills in the login page for you and keeps the session alive.", state: |_| portal::saved().is_some(), set: None, status: |_, _| portal::saved().map(|(n, _)| n.to_uppercase()).unwrap_or_else(|| "NONE SAVED".into()), opts: vec![Opt::Go("Forget saved sign-in", Go::Act(Act::ForgetWifi))] },
        Ab { name: "Clean-up", icon: ["#####", ".#.#.", ".#.#.", ".#.#.", ".###."], blurb: "Frees temp files, caches and idle memory, and nudges you when space or memory runs low.", state: |s| s.cleanup_alerts, set: Some(|s, v| s.cleanup_alerts = v), status: |_, on| if on { "ALERTS ON".into() } else { "OFF".into() }, opts: vec![Opt::Go("Clean up now", Go::Call(cleanup::open))] },
        Ab { name: "Meetings", icon: [".###.", "#...#", "#...#", "##.##", "##.##"], blurb: "While you talk on a call, music lowers so you're heard. If someone says your name, the island shows what they asked.", state: |s| s.auto_duck, set: Some(|s, v| s.auto_duck = v), status: on_off, opts: vec![Opt::Flag("Alert when someone says my name", |s| s.name_alert, |s, v| s.name_alert = v), Opt::Flag("Talk-time meter", |s| s.talk_meter, |s, v| s.talk_meter = v), Opt::Flag("Screen-share safe mode", |s| s.share_safe, |s, v| s.share_safe = v), Opt::Info(|| "Red glow while the mic is live".into())] },
        Ab { name: "App guard", icon: ["#####", "#...#", "#...#", ".#.#.", "..#.."], blurb: "Spots apps quietly eating CPU or memory in the background and offers to close them.", state: |s| s.drain_guard, set: Some(|s, v| s.drain_guard = v), status: on_off, opts: vec![Opt::Go("Heavy apps", Go::Call(drain::open_heavy)), Opt::Go("Ignored apps", Go::Page(page_with(Ctl::Ignored)))] },
        Ab { name: "Battery care", icon: [".###.", "#...#", "#.#.#", "#.#.#", "#####"], blurb: "Reminds you to unplug at 80% and keeps an eye on battery health so it lasts longer.", state: |s| s.battery_guard, set: Some(|s, v| s.battery_guard = v), status: on_off, opts: vec![] },
        Ab { name: "Snippets", icon: [".....", "..#..", ".....", "..#..", ".#..."], blurb: "Type a short code like ;mail and it becomes your full text. Never in password fields.", state: |s| s.snippets, set: Some(|s, v| s.snippets = v), status: on_off, opts: vec![Opt::Go("Edit snippets", Go::Act(Act::Snippets))] },
        Ab { name: "Selection pill", icon: ["##.##", "..#..", "..#..", "..#..", "##.##"], blurb: "Select text anywhere and a small pill offers Search, Define, Copy and Send to phone.", state: |s| s.selection_actions, set: Some(|s, v| s.selection_actions = v), status: on_off, opts: vec![] },
        Ab { name: "Hot corners", icon: ["##.##", "#...#", ".....", "#...#", "##.##"], blurb: "Push the pointer into a screen corner to show the desktop, lock, search and more.", state: |s| s.hot_corners, set: Some(|s, v| s.hot_corners = v), status: on_off, opts: vec![Opt::Go("Choose what each corner does", Go::Page(page_with(Ctl::Corners)))] },
        Ab { name: "Tune-up", icon: ["#.#.#", "#.#.#", "###.#", "#.###", "#.#.#"], blurb: "Strips ads, suggestions and slow menus from Windows. Every change can be put back exactly.", state: |_| tune::cleansed() > 0, set: None, status: |_, _| match tune::cleansed() { 0 => "NOT CLEANSED".into(), n => format!("{n} TWEAKS") }, opts: vec![Opt::Go("Recommended cleanse / Undo", Go::Act(Act::TuneCleanse)), Opt::Go("Every tweak", Go::Page(P_TUNE))] },
    ];
    if crate::install::store() {
        all.pop(); // Tune-up, the last one
    }
    all
}

/// The next timed event today (or running now): (title, start, local "4:00 PM", end).
fn next_event() -> Option<(String, i64, String, i64)> {
    use crate::plugins::calendar;
    let t = calendar::now();
    let day_end = calendar::local_to_utc((calendar::utc_to_local(t).div_euclid(86_400) + 1) * 86_400);
    let a = calendar::all().into_iter().filter(|a| !a.all_day && !a.task && a.end.max(a.start + 1) > t && a.start < day_end).min_by_key(|a| a.start)?;
    Some((a.title, a.start, clock(a.start), a.end))
}

/// "4:00 PM" (local).
fn clock(utc: i64) -> String {
    let local = crate::plugins::calendar::utc_to_local(utc).rem_euclid(86_400);
    let (h, m) = (local / 3600, local / 60 % 60);
    format!("{}:{:02} {}", if h % 12 == 0 { 12 } else { h % 12 }, m, if h < 12 { "AM" } else { "PM" })
}

// ───────────────────────────── the list rows ─────────────────────────────

/// A clickable option pill inside an unfolded row (row-local px).
struct Pill {
    rect: Rect,
    act: PillAct,
}

#[derive(Clone, Copy)]
enum PillAct {
    Flag(usize),
    Lead(u32),
    Go(usize),
    None,
}

struct Row {
    root: ContainerVisual,
    hover_bg: Fill,
    _divider: Fill,
    num: DotText,
    icon: Vec<Fill>,
    name: Label,
    status: DotText,
    dots: [Fill; 3],
    pops: [Spring; 3],
    body: ContainerVisual,
    body_h: f32,
    pills: Vec<Pill>,
    _body_keep: (Vec<Fill>, Vec<Label>),
    hover: Spring,
    open: Spring,
    y: f32,
    /// Hover nudges the name right.
    slide: Spring,
    w: f32,
    /// A soft highlight that glides between the option pills under the pointer.
    pill_hl: Option<Fill>,
    pill_r: SpringRect,
    pill_o: Spring,
    hover_pill: Option<usize>,
    /// Unfolding rocks the row like a hinge (degrees).
    wobble: Spring,
    /// Switching off shakes the dots "no" (px).
    shake: Spring,
    flashes: Vec<Fill>,
    accent: Color,
    /// Icon centre and top (row px): pivots for the icon effects.
    icon_c: (f32, f32),
    icon_top: f32,
}

const ROW_H: f64 = 60.0;

impl Row {
    fn new(parent: &ContainerVisual, ab: &Ab, k: usize, w: f32) -> Row {
        let root = container();
        add(parent, &root);
        let hover_bg = Fill::new(Color { A: 30, ..accent(k) });
        hover_bg.visual.opacity(0.0);
        add(&root, &hover_bg.visual);
        let divider = Fill::new(rgba(0x14, 0x14, 0x14, 255));
        add(&root, &divider.visual);
        let num = DotText::new(&root, &format!("{:02}", k + 1), 1.4, rgba(0x44, 0x44, 0x44, 255), None);
        let icon = (0..25).map(|_| { let f = Fill::new(OFF); add(&root, &f.visual); f }).collect();
        let name = Label::new(ab.name, Font::semibold(15.0), WHITE, s(240.0));
        add(&root, &name.visual);
        let status = DotText::new(&root, "", 1.5, GREY, None);
        let dots = [Fill::new(OFF), Fill::new(OFF), Fill::new(OFF)];
        for d in &dots {
            add(&root, &d.visual);
        }
        let body = container();
        add(&root, &body);
        let mut r = Row { root, hover_bg, _divider: divider, num, icon, name, status, dots, pops: [Spring::new(1.0, motion::BOUNCY), Spring::new(1.0, motion::BOUNCY), Spring::new(1.0, motion::BOUNCY)], body, body_h: 0.0, pills: Vec::new(), _body_keep: (Vec::new(), Vec::new()), hover: Spring::new(0.0, motion::SNAPPY), open: Spring::new(0.0, motion::SMOOTH), y: 0.0, slide: Spring::new(0.0, motion::SNAPPY), w, pill_hl: None, pill_r: SpringRect::new(Rect::default(), motion::SNAPPY), pill_o: Spring::new(0.0, motion::SNAPPY), hover_pill: None, wobble: Spring::new(0.0, WOBBLE), shake: Spring::new(0.0, SHAKE), flashes: Vec::new(), accent: accent(k), icon_c: (0.0, 0.0), icon_top: 0.0 };
        r.layout_head(w);
        r
    }

    fn layout_head(&mut self, w: f32) {
        let h = s(ROW_H);
        self.hover_bg.frame(0.0, 0.0, w, h, 0.0);
        self._divider.frame(0.0, h - 1.0, w, 1.0f32.max(s(1.0)), 0.0);
        let mut x = s(20.0);
        self.num.pos(x, (h - self.num.h) / 2.0);
        x += s(26.0);
        let (px, gap) = (s(3.2), s(1.4));
        let iy = (h - (5.0 * px + 4.0 * gap)) / 2.0;
        for (i, f) in self.icon.iter().enumerate() {
            let (c, r) = ((i % 5) as f32, (i / 5) as f32);
            f.frame(x + c * (px + gap), iy + r * (px + gap), px, px, px / 2.0);
        }
        let span = 5.0 * px + 4.0 * gap;
        self.icon_c = (x + span / 2.0, iy + span / 2.0);
        self.icon_top = iy;
        x += s(34.0);
        self.w = w;
        self.name.pos(x + s(5.0) * self.slide.value as f32, (h - self.name.h) / 2.0);
        let d = s(9.0);
        let sx = w - s(20.0) - 3.0 * d - 2.0 * s(5.0) + self.shake.value as f32;
        for (i, f) in self.dots.iter().enumerate() {
            let cx = sx + i as f32 * (d + s(5.0));
            f.frame(cx, (h - d) / 2.0, d, d, d / 2.0);
        }
        self.status.pos(sx - s(14.0) - self.status.w, (h - self.status.h) / 2.0);
    }

    /// Each ability's icon acts out what it does (hover, unfold, switching on).
    fn icon_fx(&self, k: usize) {
        let (cx, cy) = self.icon_c;
        let z = V3_ { X: 0.0, Y: 0.0, Z: 1.0 };
        // Every dot pivots about the same point, so the whole icon turns / scales as one.
        let about = |f: &Fill, px: f32, py: f32| {
            let v = f.visual.vis();
            if let Ok(o) = v.Offset() {
                let _ = v.SetCenterPoint(V3_ { X: px - o.X, Y: py - o.Y, Z: 0.0 });
            }
            v
        };
        let spin = |f: &Fill, px: f32, py: f32, axis: V3_, frames: &[(f32, f32)], ms: i64| {
            let v = about(f, px, py);
            let _ = v.SetRotationAxis(axis);
            kf(&v, "RotationAngleInDegrees", frames, ms, 0);
        };
        for (i, f) in self.icon.iter().enumerate() {
            let (c, r) = ((i % 5) as i64, (i / 5) as i64);
            let op = f.visual.vis();
            match k {
                // Eye breaks: a blink.
                0 => kf_scale(&about(f, cx, cy), &[(0.0, 1.0, 1.0), (0.35, 1.0, 0.08), (0.55, 1.0, 0.08), (1.0, 1.0, 1.0)], 460),
                // Calendar: a page flips over.
                1 => spin(f, cx, cy, VEC_X, &[(0.0, 0.0), (1.0, 360.0)], 700),
                // Claude: the spark spins.
                2 => spin(f, cx, cy, z, &[(0.0, 0.0), (1.0, 360.0)], 900),
                // Notifications: the bell rings, swinging from its top.
                3 => spin(f, cx, self.icon_top, z, &[(0.0, 0.0), (0.15, 24.0), (0.3, -20.0), (0.45, 14.0), (0.6, -9.0), (0.8, 4.0), (1.0, 0.0)], 760),
                // Wi-Fi: signal climbs from the dot to the widest arc.
                4 => kf(&op, "Opacity", &[(0.0, 0.08), (0.5, 1.0), (1.0, 1.0)], 420, (4 - r) * 80),
                // Clean-up: a broom sweeps across.
                5 => kf(&op, "Opacity", &[(0.0, 1.0), (0.4, 0.0), (1.0, 1.0)], 520, c * 70),
                // Meetings: a heartbeat.
                6 => kf_scale(&about(f, cx, cy), &[(0.0, 1.0, 1.0), (0.15, 1.35, 1.35), (0.3, 1.0, 1.0), (0.45, 1.22, 1.22), (0.7, 1.0, 1.0), (1.0, 1.0, 1.0)], 800),
                // App guard: an alarm shake.
                7 => spin(f, cx, cy, z, &[(0.0, 0.0), (0.15, -16.0), (0.3, 16.0), (0.45, -11.0), (0.6, 11.0), (0.8, -5.0), (1.0, 0.0)], 480),
                // Battery care: charges up from the bottom.
                8 => kf(&op, "Opacity", &[(0.0, 0.0), (1.0, 1.0)], 300, (4 - r) * 70),
                // Snippets: typed out, dot by dot.
                9 => kf(&op, "Opacity", &[(0.0, 0.0), (1.0, 1.0)], 160, (r * 5 + c) * 22),
                // Selection pill: a selection drags across.
                10 => kf(&op, "Opacity", &[(0.0, 0.1), (1.0, 1.0)], 300, c * 55),
                // Hot corners: the corners pop.
                11 => {
                    if (c == 0 || c == 4) && (r == 0 || r == 4) {
                        if let Ok(sz) = op.Size() {
                            let _ = op.SetCenterPoint(V3_ { X: sz.X / 2.0, Y: sz.Y / 2.0, Z: 0.0 });
                        }
                        kf_scale(&op, &[(0.0, 1.0, 1.0), (0.4, 2.3, 2.3), (1.0, 1.0, 1.0)], 560);
                    } else {
                        kf(&op, "Opacity", &[(0.0, 1.0), (0.4, 0.2), (1.0, 1.0)], 560, 0);
                    }
                }
                // Tune-up: the gear turns.
                _ => spin(f, cx, cy, z, &[(0.0, 0.0), (1.0, 360.0)], 1000),
            }
        }
    }

    fn switch_rect(&self, w: f32) -> Rect {
        let d = s(9.0);
        let sx = w - s(20.0) - 3.0 * d - 2.0 * s(5.0);
        Rect::new((sx - s(10.0)) as f64, 0.0, (3.0 * d + 2.0 * s(5.0) + s(24.0)) as f64, sd(ROW_H))
    }

    /// Paint state: icon, name, status, switch dots.
    fn paint(&mut self, ab: &Ab, st: &Settings, w: f32, open: bool) {
        let on = (ab.state)(st);
        for (i, f) in self.icon.iter_mut().enumerate() {
            let lit = ab.icon[i / 5].as_bytes()[i % 5] == b'#';
            f.set_color(if !lit { rgba(0x14, 0x14, 0x14, 255) } else if open { WHITE } else if on { self.accent } else { rgba(0x3A, 0x3A, 0x3A, 255) });
        }
        self.name.set_color(if on { WHITE } else { rgba(0x5A, 0x5A, 0x5A, 255) });
        self.status.set(&(ab.status)(st, on));
        for (i, f) in self.dots.iter_mut().enumerate() {
            f.set_color(if !on { rgba(0x24, 0x24, 0x24, 255) } else if i == 2 { self.accent } else { mix(rgba(0x24, 0x24, 0x24, 255), self.accent, 0.45) });
        }
        self.layout_head(w);
    }

    /// The unfolded part: the blurb and option pills (built when opened).
    fn build_body(&mut self, ab: &Ab, st: &Settings, w: f32) {
        let old = std::mem::replace(&mut self.body, container());
        remove(&self.root, &old);
        add(&self.root, &self.body);
        self.pills.clear();
        let hl = Fill::new(rgba(255, 255, 255, 34));
        hl.visual.opacity(0.0);
        add(&self.body, &hl.visual);
        self.pill_hl = Some(hl);
        self.pill_o.snap(0.0);
        self.hover_pill = None;
        let (mut fills, mut labels) = (Vec::new(), Vec::new());
        let x0 = s(80.0);
        let maxw = w - x0 - s(24.0);
        let blurb = Label::new(ab.blurb, Font::text(13.5).wrapped(), SOFT, maxw.min(s(600.0)));
        blurb.pos(x0, 0.0);
        add(&self.body, &blurb.visual);
        let mut y = blurb.h + s(14.0);
        labels.push(blurb);
        // Pills flow left to right, wrapping.
        let ph = s(34.0);
        let mut x = x0;
        let mut add_pill = |text: &str, filled: bool, act: PillAct, fills: &mut Vec<Fill>, labels: &mut Vec<Label>, x: &mut f32, y: &mut f32| {
            let l = Label::new(text, Font::semibold(12.5), if filled { BLACK } else { rgba(0xD0, 0xD0, 0xD0, 255) }, s(320.0));
            let pw = l.w + s(32.0);
            if *x + pw > x0 + maxw && *x > x0 {
                *x = x0;
                *y += ph + s(8.0);
            }
            let edge = Fill::new(if filled { WHITE } else { rgba(0x26, 0x26, 0x26, 255) });
            edge.frame(*x, *y, pw, ph, ph / 2.0);
            add(&self.body, &edge.visual);
            if !filled {
                let inner = Fill::new(rgba(0x08, 0x08, 0x08, 255));
                inner.frame(*x + 1.0, *y + 1.0, pw - 2.0, ph - 2.0, ph / 2.0 - 1.0);
                add(&self.body, &inner.visual);
                fills.push(inner);
            }
            l.pos(*x + s(16.0), *y + (ph - l.h) / 2.0);
            add(&self.body, &l.visual);
            self.pills.push(Pill { rect: Rect::new(*x as f64, *y as f64, pw as f64, ph as f64), act });
            fills.push(edge);
            labels.push(l);
            *x += pw + s(8.0);
        };
        for (i, o) in ab.opts.iter().enumerate() {
            match o {
                Opt::Flag(t, get, _) => {
                    let v = get(st);
                    add_pill(&format!("{t} \u{00B7} {}", if v { "on" } else { "off" }), v, PillAct::Flag(i), &mut fills, &mut labels, &mut x, &mut y);
                }
                Opt::Lead => {
                    for m in [5u32, 10, 15] {
                        add_pill(&format!("Remind {m} min before"), st.reminder_minutes == m, PillAct::Lead(m), &mut fills, &mut labels, &mut x, &mut y);
                    }
                }
                Opt::Info(f) => add_pill(&f(), false, PillAct::None, &mut fills, &mut labels, &mut x, &mut y),
                Opt::Go(t, _) => add_pill(&format!("{t}  \u{2192}"), false, PillAct::Go(i), &mut fills, &mut labels, &mut x, &mut y),
            }
        }
        if ab.opts.is_empty() {
            let l = Label::new("Nothing else to set \u{2014} it just works.", Font::text(12.5), GREY, maxw);
            l.pos(x0, y);
            add(&self.body, &l.visual);
            y += l.h - ph;
            labels.push(l);
        }
        self.body_h = y + ph + s(20.0);
        self._body_keep = (fills, labels);
        // Cascade in: the blurb, then the pills.
        loop_once_fade(&self.body.vis());
    }

    fn height(&self) -> f32 {
        s(ROW_H) + self.body_h * self.open.value.clamp(0.0, 1.2) as f32
    }
}

/// A soft mechanical tick (12 ms, synthesized once; silent when the PC is muted).
fn tick_sound() {
    use std::sync::OnceLock;
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    static WAV: OnceLock<Vec<u8>> = OnceLock::new();
    let wav = WAV.get_or_init(|| {
        let rate = 44_100u32;
        let n = (rate as f32 * 0.012) as usize;
        let samples: Vec<i16> = (0..n)
            .map(|i| {
                let t = i as f32 / rate as f32;
                let env = (-t * 520.0).exp();
                ((2.0 * std::f32::consts::PI * 1850.0 * t).sin() * env * 0.6 * i16::MAX as f32) as i16
            })
            .collect();
        let data = (samples.len() * 2) as u32;
        let mut b = Vec::with_capacity(44 + data as usize);
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36 + data).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&rate.to_le_bytes());
        b.extend_from_slice(&(rate * 2).to_le_bytes());
        b.extend_from_slice(&2u16.to_le_bytes());
        b.extend_from_slice(&16u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&data.to_le_bytes());
        for s in samples {
            b.extend_from_slice(&s.to_le_bytes());
        }
        b
    });
    unsafe {
        let _ = PlaySoundW(windows::core::PCWSTR(wav.as_ptr() as *const u16), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT);
    }
}

/// Few-damped springs: a hinge that rocks, dots that shake "no".
const WOBBLE: motion::SpringSpec = motion::SpringSpec { response: 0.5, damping: 0.22 };
const SHAKE: motion::SpringSpec = motion::SpringSpec { response: 0.26, damping: 0.18 };

type V3_ = windows::Foundation::Numerics::Vector3;
const VEC_X: V3_ = V3_ { X: 1.0, Y: 0.0, Z: 0.0 };

/// Perspective about (cx, cy) for children rotating around the X axis (the drum).
fn drum_perspective(cx: f32, cy: f32, d: f32) -> windows::Foundation::Numerics::Matrix4x4 {
    windows::Foundation::Numerics::Matrix4x4 { M11: 1.0, M12: 0.0, M13: 0.0, M14: 0.0, M21: 0.0, M22: 1.0, M23: 0.0, M24: 0.0, M31: -cx / d, M32: -cy / d, M33: 1.0, M34: -1.0 / d, M41: 0.0, M42: 0.0, M43: 0.0, M44: 1.0 }
}

/// One-shot fade-in (compositor).
fn loop_once_fade(v: &windows::UI::Composition::Visual) {
    if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
        let _ = a.InsertKeyFrame(0.0, 0.0);
        let _ = a.InsertKeyFrame(1.0, 1.0);
        let _ = a.SetDuration(ts(380));
        let _ = a.SetDelayTime(ts(90));
        let _ = a.SetDelayBehavior(AnimationDelayBehavior::SetInitialValueBeforeDelay);
        let _ = v.StartAnimation(&"Opacity".into(), &a);
    }
}

fn loop_once(v: &windows::UI::Composition::Visual, prop: &str, from: f32, to: f32, ms: i64, delay: i64) {
    if let (Ok(a), Ok(ease)) = (comp().CreateScalarKeyFrameAnimation(), comp().CreateCubicBezierEasingFunction(v2(0.2, 0.9), v2(0.2, 1.0))) {
        let _ = a.InsertKeyFrame(0.0, from);
        let _ = a.InsertKeyFrameWithEasingFunction(1.0, to, &ease);
        let _ = a.SetDuration(ts(ms));
        let _ = a.SetDelayTime(ts(delay));
        let _ = a.SetDelayBehavior(AnimationDelayBehavior::SetInitialValueBeforeDelay);
        let _ = v.StartAnimation(&prop.into(), &a);
    }
}

// ───────────────────────────── the home ─────────────────────────────

struct Tile {
    wrap: ContainerVisual,
    edge: Fill,
    face: Fill,
    rect: Rect,
    hover: Spring,
    /// Cursor position over the tile (-1..1): the tile tilts toward it in 3D.
    tilt_x: Spring,
    tilt_y: Spring,
    /// Pressed into the screen.
    press: Spring,
    /// Opening: the tile flips up from below (1 → 0), after `delay` seconds.
    intro: Spring,
    delay: f64,
    sheen_clip: ContainerVisual,
    sheen: SpriteVisual,
    accent: Color,
}

impl Tile {
    fn new(parent: &ContainerVisual) -> Tile {
        let wrap = container();
        add(parent, &wrap);
        let edge = Fill::new(EDGE);
        let face = Fill::new(TILE);
        add(&wrap, &edge.visual);
        add(&wrap, &face.visual);
        // A slanted band of light that sweeps across on click (clipped to the tile).
        let sheen_clip = container();
        add(&wrap, &sheen_clip);
        let sheen = sprite();
        if let Ok(b) = comp().CreateLinearGradientBrush() {
            let _ = b.SetStartPoint(v2(0.0, 0.0));
            let _ = b.SetEndPoint(v2(1.0, 0.0));
            if let Ok(cs) = b.ColorStops() {
                for (o, c) in [(0.0, rgba(255, 255, 255, 0)), (0.5, rgba(255, 255, 255, 120)), (1.0, rgba(255, 255, 255, 0))] {
                    if let Ok(st) = comp().CreateColorGradientStopWithOffsetAndColor(o, c) {
                        let _ = cs.Append(&st);
                    }
                }
            }
            let _ = sheen.SetBrush(&b);
        }
        sheen.vis().opacity(0.0);
        let _ = sheen.vis().SetRotationAngleInDegrees(16.0);
        add(&sheen_clip, &sheen);
        Tile {
            wrap,
            edge,
            face,
            rect: Rect::default(),
            hover: Spring::new(0.0, motion::SNAPPY),
            tilt_x: Spring::new(0.0, motion::SMOOTH),
            tilt_y: Spring::new(0.0, motion::SMOOTH),
            press: Spring::new(0.0, motion::BOUNCY),
            intro: Spring::new(0.0, motion::BOUNCY),
            delay: 0.0,
            sheen_clip,
            sheen,
            accent: WHITE,
        }
    }

    /// Click: a band of light sweeps across.
    fn sweep(&self) {
        let (w, h) = (self.rect.w as f32, self.rect.h as f32);
        self.sheen.size(s(170.0), h * 1.8);
        let v = self.sheen.vis();
        loop_once(&v, "Offset.X", -s(220.0), w + s(60.0), 620, 0);
        let _ = v.SetOffset(v3(-s(140.0), -h * 0.4));
        if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
            let _ = a.InsertKeyFrame(0.0, 0.0);
            let _ = a.InsertKeyFrame(0.2, 1.0);
            let _ = a.InsertKeyFrame(0.8, 1.0);
            let _ = a.InsertKeyFrame(1.0, 0.0);
            let _ = a.SetDuration(ts(620));
            let _ = v.StartAnimation(&"Opacity".into(), &a);
        }
    }
    fn place(&mut self, r: Rect) {
        self.rect = r;
        let (w, h) = (r.w as f32, r.h as f32);
        self.wrap.vis().size(w, h);
        self.edge.frame(0.0, 0.0, w, h, s(26.0));
        self.face.frame(1.0, 1.0, w - 2.0, h - 2.0, s(25.0));
        self.sheen_clip.frame(0.0, 0.0, w, h);
        RoundClip::attach(&self.sheen_clip).set(0.0, 0.0, w, h, s(26.0));
    }
    /// Scroll-linked depth: the tile drifts slower than the page and, as it slides under the
    /// top bar, fades and shrinks a little. Hover lifts it and brightens its edge.
    fn apply(&self, scroll: f64) {
        let r = self.rect;
        let drift = scroll * 0.15;
        let gone = ((scroll * 0.85 - r.y) / r.h).clamp(0.0, 1.0) as f32;
        let hv = self.hover.value as f32;
        let v = self.wrap.vis();
        v.pos(r.x as f32, (r.y + drift) as f32 - s(3.0) * hv);
        v.opacity(1.0 - 0.85 * gone);
        let pr = self.press.value as f32;
        self.wrap.scale_about((1.0 - 0.06 * gone) * (1.0 + 0.012 * hv) * (1.0 - 0.07 * pr), r.w as f32 / 2.0, r.h as f32 / 2.0);
        // 3D: flipping up on open, otherwise leaning toward the cursor (deeper while pressed).
        let intro = self.intro.value as f32;
        if intro.abs() > 0.002 {
            let _ = v.SetRotationAxis(VEC_X);
            let _ = v.SetRotationAngleInDegrees(-72.0 * intro);
        } else {
            let (tx, ty) = (self.tilt_x.value as f32, self.tilt_y.value as f32);
            let mag = (tx * tx + ty * ty).sqrt();
            if mag > 0.001 {
                let _ = v.SetRotationAxis(V3_ { X: ty / mag, Y: -tx / mag, Z: 0.0 });
                let _ = v.SetRotationAngleInDegrees(mag.min(1.4) * (13.0 + 6.0 * pr));
            } else {
                let _ = v.SetRotationAngleInDegrees(0.0);
            }
        }
    }
    fn paint_hover(&mut self) {
        self.edge.set_color(mix(EDGE, self.accent, 0.75 * self.hover.value.clamp(0.0, 1.0)));
    }
    /// The tile's own layer: children positioned in tile-local px.
    fn layer(&self) -> &ContainerVisual {
        &self.wrap
    }
}

pub(super) struct Home {
    pub root: ContainerVisual,
    bg: Fill,
    field: SpriteVisual,
    spot: SpriteVisual,
    spot_mask: Option<CompositionRadialGradientBrush>,
    field_surfs: (Option<Surface>, Option<Surface>, Option<Surface>),
    // top bar
    live: Fill,
    brand: DotText,
    ticker_clip: ContainerVisual,
    ticker: DotText,
    date: DotText,
    close: Button,
    look: Label,
    look_rect: Rect,
    // scrolling content
    content: ContainerVisual,
    clip: ContainerVisual,
    scroll: Spring,
    content_h: f32,
    tiles: Vec<Tile>,
    bat_label: DotText,
    bat_cells: Vec<(Fill, Fill)>,
    bat_num: DotText,
    bat_sub: Label,
    // claude
    cl_label: DotText,
    cl_num: Odometer,
    cl_sub: Label,
    wave: Vec<Fill>,
    // memory
    ring: Vec<Fill>,
    orbit: ContainerVisual,
    mem_num: DotText,
    mem_label: DotText,
    // buds
    buds_label: DotText,
    bars: Vec<Fill>,
    buds_num: DotText,
    buds_sub: Label,
    // list
    list_head: DotText,
    list_bg: (Fill, Fill),
    rows: Vec<Row>,
    abs: Vec<Ab>,
    open_row: Option<usize>,
    hover_row: Option<usize>,
    hover_tile: Option<usize>,
    cursor_y: f32,
    /// Bright dots revealed by an expanding ring (a switch flipped) and by a sweeping band
    /// (the window opening).
    ripple: SpriteVisual,
    ripple_mask: Option<CompositionRadialGradientBrush>,
    ripple_color: Color,
    scan: SpriteVisual,
    scan_mask: Option<CompositionLinearGradientBrush>,
    /// Keyboard focus in the abilities list, and its red marker.
    focus: Option<usize>,
    focus_bar: Fill,
    look_slide: Spring,
    demo: usize,
    close_hover: bool,
    brand_hover: bool,
    /// Last wheel time: once the wheel rests, an overstretched page springs back.
    settle_at: Option<std::time::Instant>,
    /// A column of dots on the right edge: where you are in the page.
    rail: Vec<Fill>,
    /// Hairline under the top bar once the page has scrolled.
    divider: Fill,
    /// Rows already revealed (each fades in the first time it scrolls into view).
    seen: Vec<bool>,
    pressed: Option<(f32, f32)>,
    shown: Spring,
    w: f32,
    h: f32,
    last_second: i64,
    charging: Option<bool>,
}

const TOP: f64 = 62.0;
const PAD: f64 = 30.0;

impl Home {
    pub fn new(parent: &ContainerVisual) -> Home {
        let root = container();
        add(parent, &root);
        let bg = Fill::new(BLACK);
        add(&root, &bg.visual);
        let field = sprite();
        add(&root, &field);
        let spot = sprite();
        add(&root, &spot);
        let ripple = sprite();
        add(&root, &ripple);
        let scan = sprite();
        add(&root, &scan);
        let clip = container();
        add(&root, &clip);
        // The ripple is a shockwave: it washes over the tiles and rows too.
        let _ = root.Children().and_then(|c| c.Remove(&ripple));
        add(&root, &ripple);
        let content = container();
        add(&clip, &content);
        // Tiles.
        let tiles_layer = container();
        add(&content, &tiles_layer);
        let tiles: Vec<Tile> = (0..4).map(|k| { let mut t = Tile::new(&tiles_layer); t.accent = TILE_ACCENTS[k]; t }).collect();
        let (bl, cl, ml, ul) = (tiles[0].layer().clone(), tiles[1].layer().clone(), tiles[2].layer().clone(), tiles[3].layer().clone());
        let bat_label = DotText::new(&bl, "BATTERY", 1.6, GREY, None);
        let bat_cells = (0..40)
            .map(|_| {
                let base = Fill::new(OFF);
                let glow = Fill::new(WHITE);
                glow.visual.opacity(0.0);
                add(&bl, &base.visual);
                add(&bl, &glow.visual);
                (base, glow)
            })
            .collect();
        let bat_num = DotText::new(&bl, "--", 4.4, WHITE, None);
        let bat_sub = Label::new("", Font::text(11.5), rgba(0x8A, 0x8A, 0x8A, 255), s(140.0));
        add(&bl, &bat_sub.visual);
        let cl_label = DotText::new(&cl, "CLAUDE", 1.6, GREY, None);
        let cl_num = Odometer::new(&cl, 4.6);
        let cl_sub = Label::new("", Font::text(11.5), rgba(0x8A, 0x8A, 0x8A, 255), s(160.0));
        add(&cl, &cl_sub.visual);
        let wave: Vec<Fill> = (0..54)
            .map(|k| {
                let row = k / 9;
                let f = Fill::new(if row >= 3 { CLAUDE } else { rgba(0xFF, 0xDD, 0xCF, 255) });
                add(&cl, &f.visual);
                f
            })
            .collect();
        let ring = (0..24).map(|_| { let f = Fill::new(OFF); add(&ml, &f.visual); f }).collect();
        let orbit = container();
        add(&ml, &orbit);
        let odot = Fill::new(WHITE);
        add(&orbit, &odot.visual);
        let mem_num = DotText::new(&ml, "--", 3.4, WHITE, None);
        let mem_label = DotText::new(&ml, "MEMORY", 1.2, GREY, None);
        let buds_label = DotText::new(&ul, "BUDS", 1.6, GREY, None);
        let bars = (0..5).map(|_| { let f = Fill::new(OFF); add(&ul, &f.visual); f }).collect();
        let buds_num = DotText::new(&ul, "--", 3.4, WHITE, None);
        let buds_sub = Label::new("", Font::text(11.0), rgba(0x8A, 0x8A, 0x8A, 255), s(120.0));
        add(&ul, &buds_sub.visual);
        // List.
        let list_head = DotText::new(&content, "ABILITIES", 1.6, GREY, None);
        let look = Label::new("Look & dock \u{2192}", Font::text(12.5), rgba(0x8A, 0x8A, 0x8A, 255), s(160.0));
        add(&content, &look.visual);
        let lb_edge = Fill::new(rgba(0x18, 0x18, 0x18, 255));
        let lb_face = Fill::new(rgba(0x08, 0x08, 0x08, 255));
        add(&content, &lb_edge.visual);
        add(&content, &lb_face.visual);
        let list_layer = container();
        add(&content, &list_layer);
        let focus_bar = Fill::new(RED);
        focus_bar.visual.opacity(0.0);
        add(&content, &focus_bar.visual);
        let abs = abilities();
        let rows = abs.iter().enumerate().map(|(k, ab)| Row::new(&list_layer, ab, k, s(900.0))).collect();
        // Top bar (over the scrolling content).
        let topbar = Fill::new(BLACK);
        add(&root, &topbar.visual);
        let live = Fill::new(RED);
        add(&root, &live.visual);
        loop_opacity(&live.visual.vis(), &[(0.0, 1.0), (0.5, 0.2), (1.0, 1.0)], 1600, 0);
        let brand = DotText::new(&root, "LUMIBAR", 1.9, WHITE, None);
        let ticker_clip = container();
        add(&root, &ticker_clip);
        let ticker = DotText::new(&ticker_clip, "", 1.8, rgba(0x8A, 0x8A, 0x8A, 255), None);
        let date = DotText::new(&root, "", 1.6, GREY, None);
        let mut close = Button::glyph("\u{E8BB}", 11.0);
        close.solid = true;
        add(&root, &close.root);
        let divider = Fill::new(rgba(0x1E, 0x1E, 0x1E, 255));
        divider.visual.opacity(0.0);
        add(&root, &divider.visual);
        let rail: Vec<Fill> = (0..14).map(|_| { let f = Fill::new(rgba(0x22, 0x22, 0x22, 255)); add(&root, &f.visual); f }).collect();
        let mut h = Home {
            root,
            bg,
            field,
            spot,
            spot_mask: None,
            field_surfs: (None, None, None),
            live,
            brand,
            ticker_clip,
            ticker,
            date,
            close,
            look,
            look_rect: Rect::default(),
            content,
            clip,
            scroll: Spring::new(0.0, motion::SMOOTH),
            content_h: 0.0,
            tiles,
            bat_label,
            bat_cells,
            bat_num,
            bat_sub,
            cl_label,
            cl_num,
            cl_sub,
            wave,
            ring,
            orbit,
            mem_num,
            mem_label,
            buds_label,
            bars,
            buds_num,
            buds_sub,
            list_head,
            list_bg: (lb_edge, lb_face),
            rows,
            abs,
            open_row: None,
            hover_row: None,
            hover_tile: None,
            cursor_y: -1000.0,
            ripple,
            ripple_mask: None,
            ripple_color: WHITE,
            scan,
            scan_mask: None,
            focus: None,
            focus_bar,
            look_slide: Spring::new(0.0, motion::SNAPPY),
            demo: 0,
            close_hover: false,
            brand_hover: false,
            settle_at: None,
            rail,
            divider,
            seen: vec![false; 13],
            pressed: None,
            shown: Spring::new(1.0, motion::SMOOTH),
            w: 0.0,
            h: 0.0,
            last_second: -1,
            charging: None,
        };
        std::mem::forget(topbar);
        std::mem::forget(odot);
        h.close.theme_changed();
        h
    }

    pub fn active(&self) -> bool {
        self.shown.target > 0.5
    }

    pub fn set_shown(&mut self, on: bool) {
        self.shown.set(if on { 1.0 } else { 0.0 });
        if on {
            self.root.vis().visible(true);
            self.refresh();
            self.appear();
            self.start();
        }
        motion::request_frame();
    }

    /// The tiles assemble, one after another.
    fn appear(&mut self) {
        for (i, t) in self.tiles.iter_mut().enumerate() {
            let v = t.wrap.vis();
            loop_once(&v, "Opacity", 0.0, 1.0, 520, i as i64 * 80);
            t.intro.snap(1.0);
            t.delay = i as f64 * 0.08;
        }
        self.seen.iter_mut().for_each(|s| *s = false);
        for r in &self.rows {
            r.root.vis().opacity(0.0);
        }
        self.scroll.snap(0.0);
        self.apply_scroll();
        self.focus = None;
        self.place_focus();
        self.boot_scan();
    }

    /// Re-read settings and live values.
    pub fn refresh(&mut self) {
        let st = settings();
        let w = self.list_w();
        for (i, (r, ab)) in self.rows.iter_mut().zip(&self.abs).enumerate() {
            r.paint(ab, &st, w, self.open_row == Some(i));
        }
        if let Some(i) = self.open_row {
            let ab = &self.abs[i];
            self.rows[i].build_body(ab, &st, w);
        }
        let on = self.abs.iter().filter(|a| (a.state)(&st)).count();
        self.list_head.set(&format!("ABILITIES \u{00B7} {on} ON"));
        self.second(true);
        self.layout_content();
        motion::request_frame();
    }

    fn list_w(&self) -> f32 {
        (self.w - 2.0 * s(PAD)).max(s(400.0))
    }

    /// Live values (called every second while shown).
    pub fn second(&mut self, force: bool) {
        let now = crate::plugins::calendar::now();
        if now == self.last_second && !force {
            return;
        }
        self.last_second = now;
        // Battery.
        let (pct, charging) = battery();
        let lit = ((pct as f32 / 100.0) * 40.0).round() as usize;
        if self.charging != Some(charging) || force {
            self.charging = Some(charging);
            for (k, (base, glow)) in self.bat_cells.iter().enumerate() {
                let from_bottom = 39 - k;
                let row = from_bottom / 4;
                let gv = glow.visual.vis();
                if charging && from_bottom < lit {
                    loop_opacity(&gv, &[(0.0, 0.0), (0.35, 1.0), (0.7, 0.0), (1.0, 0.0)], 2200, row as i64 * 120);
                } else {
                    let _ = gv.StopAnimation(&"Opacity".into());
                    gv.opacity(0.0);
                }
                let _ = base;
            }
        }
        for (k, (base, _)) in self.bat_cells.iter_mut().enumerate() {
            base.set_color(if 39 - k >= lit { OFF } else if pct <= 20 { RED } else { LIME });
        }
        self.bat_num.set(&format!("{pct}"));
        self.bat_sub.set_text(if charging { "charging" } else { "on battery" });
        // Claude.
        match crate::plugins::claude::session() {
            Some((project, since, needs)) => {
                let e = since.elapsed().as_secs();
                self.cl_num.set(&format!("{}:{:02}", e / 60, e % 60));
                self.cl_sub.set_text(&format!("{} \u{00B7} {}", if needs { "needs you" } else { "working" }, project));
                self.wave_on(true);
            }
            None => {
                self.cl_num.set("0:00");
                self.cl_sub.set_text("idle");
                self.wave_on(false);
            }
        }
        // Memory.
        let (_, load) = crate::plugins::drain::memory_line();
        let lit_ring = (load * 24.0).round() as usize;
        for (k, f) in self.ring.iter_mut().enumerate() {
            f.set_color(if k >= lit_ring { OFF } else if load > 0.85 { RED } else { TEAL });
        }
        self.mem_num.set(&format!("{:.0}", load * 100.0));
        // Buds.
        match crate::plugins::tray::buds() {
            Some((name, p)) => {
                self.buds_num.set(&format!("{p}"));
                self.buds_sub.set_text(&name);
                for (k, f) in self.bars.iter_mut().enumerate() {
                    f.set_color(if (k as u8) < p.div_ceil(20) { BLUE } else { OFF });
                }
            }
            None => {
                self.buds_num.set("--");
                self.buds_sub.set_text("not connected");
                for f in &mut self.bars {
                    f.set_color(OFF);
                }
            }
        }
        // Ticker + date.
        let local = crate::plugins::calendar::utc_to_local(now).rem_euclid(86_400);
        let (h12, mm) = (local / 3600, local / 60 % 60);
        self.date.set(&format!("{:02}:{:02}", h12, mm));
        let (top, pad, cb) = (s(TOP), s(PAD), s(34.0));
        self.date.pos(self.w - pad - cb - s(14.0) - self.date.w, (top - self.date.h) / 2.0);
        if force || now % 10 == 0 {
            let mut parts = vec![format!("BATTERY {pct}")];
            if let Some((p, _, needs)) = crate::plugins::claude::session() {
                parts.push(format!("CLAUDE {} {}", if needs { "NEEDS YOU" } else { "WORKING" }, p.to_uppercase()));
            }
            if let Some((title, start, _, end)) = &next_event() {
                let name = title.to_uppercase().chars().take(16).collect::<String>();
                if *start <= now {
                    let left = (end - now).max(0);
                    parts.push(format!("{name} NOW \u{00B7} {}H {:02}M LEFT", left / 3600, left / 60 % 60));
                } else {
                    let left = start - now;
                    parts.push(format!("{name} IN {}H {:02}M", left / 3600, left / 60 % 60));
                }
            }
            if let Some((ssid, _)) = crate::plugins::portal::saved() {
                parts.push(format!("{} SAVED", ssid.to_uppercase()));
            }
            parts.push(format!("MEMORY {:.0}", load * 100.0));
            if let Some((_, p)) = crate::plugins::tray::buds() {
                parts.push(format!("BUDS {p}"));
            }
            let line = parts.join("  \u{00B7}  ");
            let text = format!("{line}  \u{00B7}  {line}  \u{00B7}  ");
            if text != self.ticker.text {
                self.ticker.set(&text);
                self.start_ticker();
            }
        }
        self.place_tiles_inner();
    }

    fn wave_on(&self, on: bool) {
        self.wave_at(on, 1400);
    }

    fn wave_at(&self, on: bool, period: i64) {
        for (k, f) in self.wave.iter().enumerate() {
            let v = f.visual.vis();
            if on {
                let (col, row) = (k % 9, k / 9);
                let step = period / 13;
                loop_opacity(&v, &[(0.0, 0.12), (0.5, 1.0), (1.0, 0.12)], period, (col as i64) * step + (5 - row as i64) * step / 2);
            } else {
                let _ = v.StopAnimation(&"Opacity".into());
                v.opacity(0.12);
            }
        }
    }

    fn start_ticker(&self) {
        let half = self.ticker.w / 2.0;
        let v = self.ticker.sprite.vis();
        if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
            let lin = comp().CreateLinearEasingFunction().ok();
            let _ = a.InsertKeyFrame(0.0, 0.0);
            match &lin {
                Some(e) => {
                    let _ = a.InsertKeyFrameWithEasingFunction(1.0, -half, e);
                }
                None => {
                    let _ = a.InsertKeyFrame(1.0, -half);
                }
            }
            let _ = a.SetDuration(ts(((half / s(1.0)) as i64 * 28).max(4000)));
            let _ = a.SetIterationBehavior(AnimationIterationBehavior::Forever);
            let _ = v.StartAnimation(&"Offset.X".into(), &a);
        }
    }

    pub fn layout(&mut self, w: f64, h: f64) {
        self.w = w as f32;
        self.h = h as f32;
        let (wf, hf) = (w as f32, h as f32);
        self.bg.frame(0.0, 0.0, wf, hf, 0.0);
        self.draw_field(wf, hf);
        let top = s(TOP);
        // Top bar.
        let pad = s(PAD);
        let d = s(9.0);
        self.live.frame(pad, (top - d) / 2.0, d, d, d / 2.0);
        self.brand.pos(pad + d + s(12.0), (top - self.brand.h) / 2.0);
        let cb = s(34.0);
        self.close.set_rect(Rect::new((wf - pad - cb) as f64, ((top - cb) / 2.0) as f64, cb as f64, cb as f64), cb / 2.0);
        self.date.pos(wf - pad - cb - s(14.0) - self.date.w, (top - self.date.h) / 2.0);
        let tx = pad + d + s(12.0) + self.brand.w + s(28.0);
        let tw = (wf - pad - cb - s(14.0) - s(60.0) - s(28.0) - tx).max(s(80.0));
        self.ticker_clip.frame(tx, (top - self.ticker.h) / 2.0, tw, self.ticker.h);
        RoundClip::attach(&self.ticker_clip).set(0.0, 0.0, tw, self.ticker.h, 0.0);
        self.divider.frame(pad, top - 1.0, wf - 2.0 * pad, 1.0f32.max(s(1.0)), 0.0);
        let rd = s(4.0);
        let n = self.rail.len() as f32;
        let span = (hf - top - s(60.0)).max(s(80.0));
        for (k, f) in self.rail.iter().enumerate() {
            f.frame(wf - s(12.0) - rd / 2.0, top + s(30.0) + k as f32 * span / (n - 1.0), rd, rd, rd / 2.0);
        }
        self.clip.frame(0.0, top, wf, hf - top);
        RoundClip::attach(&self.clip).set(0.0, 0.0, wf, hf - top, 0.0);
        // Rows width.
        let lw = self.list_w();
        let st = settings();
        for (i, (r, ab)) in self.rows.iter_mut().zip(&self.abs).enumerate() {
            r.paint(ab, &st, lw, self.open_row == Some(i));
        }
        self.layout_content();
        self.start_ticker();
    }

    /// The faint dot field behind everything, and its bright twin revealed around the cursor.
    fn draw_field(&mut self, w: f32, h: f32) {
        let pitch = s(14.0);
        // One pitch taller so the field can slide and wrap.
        let h = h + pitch;
        let paint = |surf: &mut Option<Surface>, c: Color, r: f32| paint_dots(surf, w, h, pitch, c, r);
        paint(&mut self.field_surfs.0, rgba(0x16, 0x16, 0x16, 255), s(1.2));
        paint(&mut self.field_surfs.1, rgba(0x5A, 0x5A, 0x5A, 255), s(1.4));
        paint(&mut self.field_surfs.2, WHITE, s(2.0));
        self.ripple_color = WHITE;
        if let Some(sf) = &self.field_surfs.0 {
            let _ = self.field.SetBrush(&sf.brush);
            self.field.size(w, h);
        }
        if let (Some(sf), Ok(mask)) = (&self.field_surfs.1, comp().CreateMaskBrush()) {
            if self.spot_mask.is_none() {
                self.spot_mask = comp().CreateRadialGradientBrush().ok().inspect(|g| {
                    let _ = g.SetMappingMode(CompositionMappingMode::Absolute);
                    let _ = g.SetEllipseRadius(v2(s(170.0), s(170.0)));
                    let _ = g.SetEllipseCenter(v2(-1000.0, -1000.0));
                    if let Ok(cs) = g.ColorStops() {
                        for (o, c) in [(0.0, rgba(255, 255, 255, 255)), (1.0, rgba(255, 255, 255, 0))] {
                            if let Ok(st) = comp().CreateColorGradientStopWithOffsetAndColor(o, c) {
                                let _ = cs.Append(&st);
                            }
                        }
                    }
                });
            }
            let _ = mask.SetSource(&sf.brush);
            if let Some(g) = &self.spot_mask {
                let _ = mask.SetMask(g);
            }
            let _ = self.spot.SetBrush(&mask);
            self.spot.size(w, h);
            // Ripple ring.
            if self.ripple_mask.is_none() {
                self.ripple_mask = comp().CreateRadialGradientBrush().ok().inspect(|g| {
                    let _ = g.SetMappingMode(CompositionMappingMode::Absolute);
                    let _ = g.SetEllipseRadius(v2(0.0, 0.0));
                    if let Ok(cs) = g.ColorStops() {
                        for (o, c) in [(0.0, rgba(255, 255, 255, 0)), (0.8, rgba(255, 255, 255, 0)), (0.93, rgba(255, 255, 255, 255)), (1.0, rgba(255, 255, 255, 0))] {
                            if let Ok(st) = comp().CreateColorGradientStopWithOffsetAndColor(o, c) {
                                let _ = cs.Append(&st);
                            }
                        }
                    }
                });
            }
            if let (Ok(m2), Some(g), Some(bright)) = (comp().CreateMaskBrush(), &self.ripple_mask, &self.field_surfs.2) {
                let _ = m2.SetSource(&bright.brush);
                let _ = m2.SetMask(g);
                let _ = self.ripple.SetBrush(&m2);
                self.ripple.size(w, h);
                self.ripple.vis().opacity(0.0);
            }
            // Scan band.
            let band = s(260.0);
            if self.scan_mask.is_none() {
                self.scan_mask = comp().CreateLinearGradientBrush().ok().inspect(|g| {
                    let _ = g.SetMappingMode(CompositionMappingMode::Absolute);
                    let _ = g.SetStartPoint(v2(0.0, 0.0));
                    let _ = g.SetEndPoint(v2(0.0, band));
                    let _ = g.SetOffset(v2(0.0, -band - h));
                    if let Ok(cs) = g.ColorStops() {
                        for (o, c) in [(0.0, rgba(255, 255, 255, 0)), (0.5, rgba(255, 255, 255, 255)), (1.0, rgba(255, 255, 255, 0))] {
                            if let Ok(st) = comp().CreateColorGradientStopWithOffsetAndColor(o, c) {
                                let _ = cs.Append(&st);
                            }
                        }
                    }
                });
            }
            if let (Ok(m3), Some(g)) = (comp().CreateMaskBrush(), &self.scan_mask) {
                let _ = m3.SetSource(&sf.brush);
                let _ = m3.SetMask(g);
                let _ = self.scan.SetBrush(&m3);
                self.scan.size(w, h);
            }
        }
    }

    fn grid_rects(&self) -> [Rect; 4] {
        let pad = sd(PAD);
        let gap = sd(10.0);
        let weights = [1.25, 1.35, 1.0, 1.0];
        let unit = (self.w as f64 - 2.0 * pad - 3.0 * gap) / weights.iter().sum::<f64>();
        let (rh, y0) = (sd(190.0), sd(2.0));
        let mut x = pad;
        weights.map(|wt| {
            let r = Rect::new(x, y0, wt * unit, rh);
            x += wt * unit + gap;
            r
        })
    }

    fn layout_content(&mut self) {
        let rects = self.grid_rects();
        for (t, r) in self.tiles.iter_mut().zip(rects) {
            t.place(r);
        }
        if let Ok(layer) = self.tiles[0].wrap.Parent() {
            let (cx, cy) = (self.w / 2.0, (rects[0].y + rects[0].h / 2.0) as f32);
            let _ = layer.vis().SetTransformMatrix(drum_perspective(cx, cy, s(1100.0)));
        }
        self.place_tiles_inner();
        let pad = s(PAD);
        let mut y = (rects[0].bottom() as f32) + s(30.0);
        self.list_head.pos(pad + s(4.0), y);
        self.look.pos(self.w - pad - s(4.0) - self.look.w, y + (self.list_head.h - self.look.h) / 2.0);
        self.look_rect = Rect::new((self.w - pad - self.look.w - s(12.0)) as f64, (y - s(8.0)) as f64, (self.look.w + s(16.0)) as f64, (self.look.h + s(16.0)) as f64);
        y += self.list_head.h + s(14.0);
        let lw = self.list_w();
        let mut ry = 0.0f32;
        for r in &mut self.rows {
            r.y = ry;
            r.root.vis().pos(0.0, ry);
            r.body.vis().pos(0.0, s(ROW_H) - s(4.0));
            r.body.vis().opacity((r.open.value as f32).clamp(0.0, 1.0));
            RoundClip::attach(&r.root).set(0.0, 0.0, lw, r.height(), 0.0);
            ry += r.height();
        }
        let lh = ry;
        self.list_bg.0.frame(pad, y, lw, lh, s(26.0));
        self.list_bg.1.frame(pad + 1.0, y + 1.0, lw - 2.0, lh - 2.0, s(25.0));
        if let Some(first) = self.rows.first() {
            if let Ok(parent) = first.root.Parent() {
                parent.vis().pos(pad, y);
                RoundClip::attach(&parent).set(0.0, 0.0, lw, lh, s(26.0));
            }
        }
        self.content_h = y + lh + s(30.0);
        self.place_focus();
        let max = self.max_scroll();
        if self.scroll.target > max {
            self.scroll.set(max);
        }
        self.apply_scroll();
    }

    fn max_scroll(&self) -> f64 {
        (self.content_h - (self.h - s(TOP))).max(0.0) as f64
    }

    /// Everything that follows the scroll position.
    fn apply_scroll(&mut self) {
        let sc = self.scroll.value;
        self.content.vis().pos(0.0, -sc as f32);
        // The dot field drifts at a third of the speed and wraps every dot pitch.
        let pitch = s(14.0) as f64;
        let fy = -((sc * 0.33).rem_euclid(pitch)) as f32;
        self.field.vis().pos(0.0, fy);
        self.spot.vis().pos(0.0, fy);
        self.ripple.vis().pos(0.0, fy);
        self.scan.vis().pos(0.0, fy);
        if let Some(g) = &self.spot_mask {
            // Keep the torch where the cursor is while its dots slide underneath.
            if let Ok(c) = g.EllipseCenter() {
                if c.X > -500.0 {
                    let _ = g.SetEllipseCenter(v2(c.X, self.cursor_y - fy));
                }
            }
        }
        // The drum: rows near the top and bottom of the view tilt away in perspective, shrink
        // and fade, like a reel turning; the middle row faces you flat.
        let vh = (self.h - s(TOP)) as f64;
        let list_top = self.list_top();
        let lw = self.list_w();
        if let Some(first) = self.rows.first() {
            if let Ok(layer) = first.root.Parent() {
                let cy = (sc + vh / 2.0 - list_top) as f32;
                let _ = layer.vis().SetTransformMatrix(drum_perspective(lw / 2.0, cy, s(900.0)));
            }
        }
        for r in &self.rows {
            let rh = s(ROW_H) as f64;
            let yc = list_top + r.y as f64 + rh / 2.0 - sc;
            let d = ((yc - vh / 2.0) / (vh / 2.0)).clamp(-1.6, 1.6);
            let edge = (d.abs() - 0.45).max(0.0) / 1.15;
            let v = r.root.vis();
            let _ = v.SetCenterPoint(v3(lw / 2.0, s(ROW_H) / 2.0));
            let _ = v.SetRotationAxis(windows::Foundation::Numerics::Vector3 { X: 1.0, Y: 0.0, Z: 0.0 });
            let _ = v.SetRotationAngleInDegrees((-d.signum() * edge * 52.0) as f32 + r.wobble.value as f32);
            let sc_ = (1.0 - 0.07 * edge) as f32;
            let _ = v.SetScale(windows::Foundation::Numerics::Vector3 { X: sc_, Y: sc_, Z: 1.0 });
            if self.seen.get(self.rows.iter().position(|x| std::ptr::eq(x, r)).unwrap_or(0)).copied().unwrap_or(true) {
                v.opacity((1.0 - 0.85 * edge.min(1.0)) as f32);
            }
        }
        for t in &self.tiles {
            t.apply(sc);
        }
        self.divider.visual.opacity(((sc / sd(40.0)).clamp(0.0, 1.0) * 0.9) as f32);
        let max = self.max_scroll();
        let frac = if max > 0.0 { (sc / max).clamp(0.0, 1.0) } else { 0.0 };
        let lit = (frac * (self.rail.len() - 1) as f64).round() as usize;
        for (k, f) in self.rail.iter_mut().enumerate() {
            let d = (k as i64 - lit as i64).abs();
            f.set_color(match d {
                0 => RED,
                1 => rgba(0x66, 0x66, 0x66, 255),
                _ => rgba(0x22, 0x22, 0x22, 255),
            });
            f.visual.vis().opacity(if max > 0.0 { 1.0 } else { 0.0 });
        }
        // Rows fade in the first time they scroll into view, one after another.
        let view_bottom = sc + (self.h - s(TOP)) as f64;
        let top = self.list_top();
        let mut batch = 0;
        for (i, r) in self.rows.iter().enumerate() {
            if !self.seen[i] && top + (r.y as f64) < view_bottom - sd(10.0) {
                self.seen[i] = true;
                loop_once(&r.root.vis(), "Opacity", 0.0, 1.0, 420, batch * 45);
                batch += 1;
            }
        }
    }

    /// Unfold a row and glide the page to it.
    fn reveal(&mut self, i: usize) {
        if self.open_row != Some(i) {
            self.toggle_open(i);
        }
        self.layout_content();
        let target = (self.list_top() + self.rows[i].y as f64 - sd(24.0)).clamp(0.0, (self.max_scroll() + self.rows[i].body_h as f64).max(0.0));
        self.scroll.set(target);
        motion::request_frame();
    }

    /// Positions inside the tiles (tile-local px).
    fn place_tiles_inner(&mut self) {
        let rs = [self.tiles[0].rect, self.tiles[1].rect, self.tiles[2].rect, self.tiles[3].rect];
        let q = s(18.0);
        // Battery.
        let (w1, h1) = (rs[0].w as f32, rs[0].h as f32);
        self.bat_label.pos(q, q);
        let (bd, bg) = (s(10.0), s(6.0));
        let gw = 10.0 * bd + 9.0 * bg;
        let gx = (w1 - gw) / 2.0;
        let gy = q + self.bat_label.h + s(14.0);
        for (k, (base, glow)) in self.bat_cells.iter().enumerate() {
            // Cells fill from index 39 down: lay them so filling runs left to right.
            let f = 39 - k;
            let (c, r) = ((f / 4) as f32, (3 - f % 4) as f32);
            let (x, y) = (gx + c * (bd + bg), gy + r * (bd + bg));
            base.frame(x, y, bd, bd, bd / 2.0);
            glow.frame(x, y, bd, bd, bd / 2.0);
        }
        self.bat_num.pos(q, h1 - q - self.bat_sub.h - s(6.0) - self.bat_num.h);
        self.bat_sub.pos(q, h1 - q - self.bat_sub.h);
        // Claude.
        let (w2, h2) = (rs[1].w as f32, rs[1].h as f32);
        self.cl_label.pos(q, q);
        self.cl_num.root.vis().pos(q, (h2 - self.cl_num.h) / 2.0 + s(2.0));
        self.cl_sub.pos(q, h2 - q - self.cl_sub.h);
        let (wd, wgap) = (s(7.0), s(5.0));
        let ww = 9.0 * wd + 8.0 * wgap;
        let wx = w2 - q - ww;
        let wy = (h2 - (6.0 * wd + 5.0 * wgap)) / 2.0;
        for (k, f) in self.wave.iter().enumerate() {
            let (c, r) = ((k % 9) as f32, (k / 9) as f32);
            f.frame(wx + c * (wd + wgap), wy + r * (wd + wgap), wd, wd, wd / 2.0);
        }
        // Memory ring.
        let (w3, h3) = (rs[2].w as f32, rs[2].h as f32);
        let (cx, cy) = (w3 / 2.0, h3 / 2.0);
        let rr = (w3.min(h3) / 2.0 - s(18.0)).max(s(30.0));
        let rd = s(7.0);
        for (k, f) in self.ring.iter().enumerate() {
            let a = k as f32 / 24.0 * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
            f.frame(cx + rr * a.cos() - rd / 2.0, cy + rr * a.sin() - rd / 2.0, rd, rd, rd / 2.0);
        }
        let ov = self.orbit.vis();
        ov.pos(cx, cy);
        let _ = ov.SetCenterPoint(v3(0.0, 0.0));
        if let Ok(odot) = self.orbit.Children().and_then(|c| c.First()).and_then(|it| it.Current()) {
            let od = s(8.0);
            odot.pos(-od / 2.0, -rr - s(9.0) - od / 2.0);
            odot.size(od, od);
        }
        self.mem_num.pos(cx - self.mem_num.w / 2.0, cy - self.mem_num.h / 2.0 - s(6.0));
        self.mem_label.pos(cx - self.mem_label.w / 2.0, cy + self.mem_num.h / 2.0 + s(4.0));
        // Buds.
        let h4 = rs[3].h as f32;
        self.buds_label.pos(q, q);
        let bw = s(10.0);
        for (k, f) in self.bars.iter().enumerate() {
            let bh = s(12.0 + k as f64 * 7.0);
            f.frame(q + k as f32 * (bw + s(4.0)), q + self.buds_label.h + s(46.0) - bh, bw, bh, bw / 2.0);
        }
        self.buds_num.pos(q, h4 - q - self.buds_sub.h - s(4.0) - self.buds_num.h);
        self.buds_sub.pos(q, h4 - q - self.buds_sub.h);
    }

    /// Each tile answers the pointer in its own way.
    fn tile_effect(&self, k: usize, on: bool) {
        match k {
            // Battery: the cells refill from the empty end.
            0 if on => {
                for (i, (base, _)) in self.bat_cells.iter().enumerate() {
                    let col = (39 - i as i64) / 4;
                    loop_once(&base.visual.vis(), "Opacity", 0.0, 1.0, 260, col * 45);
                }
            }
            // Claude: the waveform gets excited.
            1 => {
                if crate::plugins::claude::session().is_some() {
                    self.wave_at(true, if on { 650 } else { 1400 });
                } else if on {
                    for (i, f) in self.wave.iter().enumerate() {
                        loop_once(&f.visual.vis(), "Opacity", 0.9, 0.12, 600, (i % 9) as i64 * 40);
                    }
                }
            }
            // Memory: light chases round the ring; the orbit speeds up.
            2 => {
                if on {
                    for (i, f) in self.ring.iter().enumerate() {
                        loop_once(&f.visual.vis(), "Opacity", 0.15, 1.0, 300, i as i64 * 26);
                    }
                }
                self.orbit_at(if on { 1800 } else { 6000 });
            }
            // Buds: the bars bounce like an equaliser.
            3 if on => {
                for (i, f) in self.bars.iter().enumerate() {
                    let v = f.visual.vis();
                    if let Ok(sz) = v.Size() {
                        let _ = v.SetCenterPoint(v3(sz.X / 2.0, sz.Y));
                    }
                    loop_once(&v, "Scale.Y", 0.25, 1.0, 520, i as i64 * 60);
                }
            }
            _ => {}
        }
    }

    /// A ring of light spreading out through the dot field from (x, y) (window px).
    fn ripple_at(&mut self, x: f32, y: f32, color: Color) {
        // The ring's dots take the colour of whatever was switched (repainted only on change).
        if color != self.ripple_color {
            self.ripple_color = color;
            let pitch = s(14.0);
            paint_dots(&mut self.field_surfs.2, self.w, self.h + pitch, pitch, color, s(2.0));
        }
        let Some(g) = &self.ripple_mask else { return };
        let fy = -((self.scroll.value * 0.33).rem_euclid(s(14.0) as f64)) as f32;
        let _ = g.SetEllipseCenter(v2(x, y - fy));
        if let Ok(a) = comp().CreateVector2KeyFrameAnimation() {
            let r = s(620.0);
            let _ = a.InsertKeyFrame(0.0, v2(s(10.0), s(10.0)));
            if let Ok(e) = comp().CreateCubicBezierEasingFunction(v2(0.15, 0.7), v2(0.3, 1.0)) {
                let _ = a.InsertKeyFrameWithEasingFunction(1.0, v2(r, r), &e);
            }
            let _ = a.SetDuration(ts(1100));
            let _ = g.StartAnimation(&"EllipseRadius".into(), &a);
        }
        loop_once(&self.ripple.vis(), "Opacity", 0.9, 0.0, 1000, 0);
    }

    /// The window powering on: a band of light sweeps down the dot field once.
    fn boot_scan(&self) {
        let Some(g) = &self.scan_mask else { return };
        if let Ok(a) = comp().CreateVector2KeyFrameAnimation() {
            let band = s(260.0);
            let _ = a.InsertKeyFrame(0.0, v2(0.0, -band));
            if let Ok(e) = comp().CreateCubicBezierEasingFunction(v2(0.4, 0.0), v2(0.2, 1.0)) {
                let _ = a.InsertKeyFrameWithEasingFunction(1.0, v2(0.0, self.h + band), &e);
            }
            let _ = a.SetDuration(ts(1300));
            let _ = g.StartAnimation(&"Offset".into(), &a);
        }
    }

    /// Window px of a row's switch center (for the ripple).
    fn switch_center(&self, i: usize) -> (f32, f32) {
        let lw = self.list_w();
        let r = self.rows[i].switch_rect(lw);
        let x = s(PAD) + (r.x + r.w / 2.0) as f32;
        let y = s(TOP) + (self.list_top() + self.rows[i].y as f64 + sd(ROW_H) / 2.0 - self.scroll.value) as f32;
        (x, y)
    }

    /// Move keyboard focus and keep the focused row in view.
    fn set_focus(&mut self, i: usize) {
        let i = i.min(self.rows.len() - 1);
        self.focus = Some(i);
        let vh = (self.h - s(TOP)) as f64;
        let ry = self.list_top() + self.rows[i].y as f64;
        let mut target = self.scroll.target;
        if ry - target < sd(40.0) {
            target = ry - sd(40.0);
        } else if ry + sd(ROW_H) - target > vh - sd(40.0) {
            target = ry + sd(ROW_H) - vh + sd(40.0);
        }
        self.scroll.set(target.clamp(0.0, self.max_scroll()));
        self.place_focus();
        tick_sound();
        motion::request_frame();
    }

    fn place_focus(&self) {
        match self.focus {
            Some(i) => {
                let y = self.list_top() as f32 + self.rows[i].y + (s(ROW_H) - s(22.0)) / 2.0;
                self.focus_bar.frame(s(PAD) + s(5.0), y, s(3.0), s(22.0), s(1.5));
                self.focus_bar.visual.opacity(1.0);
            }
            None => self.focus_bar.visual.opacity(0.0),
        }
    }

    fn start_orbit(&self) {
        self.orbit_at(6000);
    }

    fn orbit_at(&self, period: i64) {
        if let (Ok(a), Ok(lin)) = (comp().CreateScalarKeyFrameAnimation(), comp().CreateLinearEasingFunction()) {
            let from = self.orbit.vis().RotationAngleInDegrees().unwrap_or(0.0);
            let _ = a.InsertKeyFrame(0.0, from);
            let _ = a.InsertKeyFrameWithEasingFunction(1.0, from + 360.0, &lin);
            let _ = a.SetDuration(ts(period));
            let _ = a.SetIterationBehavior(AnimationIterationBehavior::Forever);
            let _ = self.orbit.vis().StartAnimation(&"RotationAngleInDegrees".into(), &a);
        }
    }

    // ───────────────────────────── input ─────────────────────────────

    pub fn mouse(&mut self, ev: MouseEv) -> Out {
        let (x, y) = (ev.x as f64, ev.y as f64);
        let up = matches!(ev.kind, MouseKind::Up(Btn::Left));
        if let MouseKind::Down(Btn::Left) = ev.kind {
            self.pressed = Some((ev.x, ev.y));
        }
        let pressed = self.pressed;
        if up {
            self.pressed = None;
        }
        // Spotlight follows the cursor (in field coordinates: the field slides with the scroll).
        if let Some(g) = &self.spot_mask {
            self.cursor_y = ev.y;
            let fy = -((self.scroll.value * 0.33).rem_euclid(s(14.0) as f64)) as f32;
            let c = if ev.kind == MouseKind::Leave { v2(-1000.0, -1000.0) } else { v2(ev.x, ev.y - fy) };
            let _ = g.SetEllipseCenter(c);
        }
        if self.close.mouse(ev) && up {
            return Out::Close;
        }
        let top = sd(TOP);
        if y < top {
            if let MouseKind::Down(Btn::Left) = ev.kind {
                if !self.close.rect.contains(x, y) {
                    return Out::Drag;
                }
            }
            let on_close = self.close.rect.contains(x, y);
            if on_close != self.close_hover {
                self.close_hover = on_close;
                let v = self.close.root.vis();
                let c = self.close.rect;
                let _ = v.SetCenterPoint(v3(c.w as f32 / 2.0, c.h as f32 / 2.0));
                let from = v.RotationAngleInDegrees().unwrap_or(0.0);
                loop_once(&v, "RotationAngleInDegrees", from, if on_close { 90.0 } else { 0.0 }, 380, 0);
            }
            let bx = s(PAD) as f64 + sd(21.0);
            let on_brand = x >= bx && x < bx + self.brand.w as f64 && (y - sd(TOP) / 2.0).abs() < sd(14.0);
            if on_brand && !self.brand_hover {
                // An LED stutter.
                if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
                    for (tt, o) in [(0.0, 1.0), (0.15, 0.25), (0.3, 1.0), (0.45, 0.4), (0.6, 1.0), (0.8, 0.7), (1.0, 1.0)] {
                        let _ = a.InsertKeyFrame(tt, o);
                    }
                    let _ = a.SetDuration(ts(420));
                    let _ = self.brand.sprite.vis().StartAnimation(&"Opacity".into(), &a);
                }
            }
            self.brand_hover = on_brand;
            crate::win::set_hand_cursor(on_close);
            self.set_hover(None);
            return Out::None;
        }
        // Content coordinates.
        let cy = y - top + self.scroll.value;
        if let MouseKind::Wheel(d) = ev.kind {
            let max = self.max_scroll();
            // Past either end the page stretches (resisting), then springs back in `tick`.
            let room = sd(70.0);
            let want = self.scroll.target - d as f64 * sd(90.0);
            let v = if want < 0.0 { -(room * (1.0 - (-(-want / room)).exp())) } else if want > max { max + room * (1.0 - (-((want - max) / room)).exp()) } else { want };
            self.scroll.set(v);
            self.settle_at = Some(std::time::Instant::now());
            motion::request_frame();
            return Out::None;
        }
        let pressed_c = pressed.map(|(px, py)| (px as f64, py as f64 - top + self.scroll.value));
        // "Look & dock".
        let on_look = self.look_rect.contains(x, cy);
        self.look_slide.set(if on_look { 1.0 } else { 0.0 });
        if up && on_look && pressed_c.is_some_and(|(px, py)| self.look_rect.contains(px, py)) {
            return Out::Page(0);
        }
        // Tiles (they drift with the scroll: hit-test where they're drawn).
        let drift = self.scroll.value * 0.15;
        let tile_at = |px: f64, py: f64, tiles: &Vec<Tile>| tiles.iter().position(|t| t.rect.offset(0.0, drift).contains(px, py));
        let over_tile = if ev.kind == MouseKind::Leave { None } else { tile_at(x, cy, &self.tiles) };
        if over_tile != self.hover_tile {
            if let Some(k) = self.hover_tile {
                self.tiles[k].hover.set(0.0);
                self.tile_effect(k, false);
            }
            if let Some(k) = over_tile {
                self.tiles[k].hover.set(1.0);
                self.tile_effect(k, true);
            }
            self.hover_tile = over_tile;
        }
        for (k, tl) in self.tiles.iter_mut().enumerate() {
            if Some(k) == over_tile {
                let r = tl.rect.offset(0.0, drift);
                tl.tilt_x.set(((x - r.x) / r.w * 2.0 - 1.0).clamp(-1.0, 1.0));
                tl.tilt_y.set(((cy - r.y) / r.h * 2.0 - 1.0).clamp(-1.0, 1.0));
            } else {
                tl.tilt_x.set(0.0);
                tl.tilt_y.set(0.0);
                tl.press.set(0.0);
            }
        }
        if let Some(k) = over_tile {
            crate::win::set_hand_cursor(true);
            if let MouseKind::Down(Btn::Left) = ev.kind {
                self.tiles[k].press.set(1.0);
            }
            if up {
                self.tiles[k].press.set(0.0);
            }
            if up && pressed_c.is_some_and(|(px, py)| tile_at(px, py, &self.tiles) == Some(k)) {
                self.tiles[k].sweep();
                self.ripple_at(ev.x, ev.y, TILE_ACCENTS[k]);
                tick_sound();
                match k {
                    0 => self.reveal(8), // battery: Battery care
                    1 => self.reveal(2), // Claude Code
                    2 => self.reveal(7), // memory: App guard (heavy apps)
                    _ => {
                        let _ = crate::apps::launch("ms-settings:bluetooth");
                    }
                }
            }
            self.set_hover(None);
            motion::request_frame();
            return Out::None;
        }
        // Rows.
        let pad = sd(PAD);
        let list_top = self.list_top();
        let lw = self.list_w() as f64;
        let mut over_row = None;
        for (i, r) in self.rows.iter().enumerate() {
            let ry = list_top + r.y as f64;
            if x >= pad && x < pad + lw && cy >= ry && cy < ry + r.height() as f64 {
                over_row = Some((i, x - pad, cy - ry));
            }
        }
        self.set_hover(over_row.map(|o| o.0));
        let mut hand = on_look;
        if let Some((i, lx, ly)) = over_row {
            let in_head = ly < sd(ROW_H);
            let sw = self.rows[i].switch_rect(lw as f32);
            let on_switch = in_head && sw.contains(lx, ly);
            let pill_i = if !in_head { self.rows[i].pills.iter().position(|p| p.rect.contains(lx, ly - sd(ROW_H) + sd(4.0))) } else { None };
            let pill = pill_i.map(|k| self.rows[i].pills[k].act);
            {
                let row = &mut self.rows[i];
                let live = pill_i.filter(|&k| !matches!(row.pills[k].act, PillAct::None));
                if live != row.hover_pill {
                    match live {
                        Some(k) => {
                            let r = row.pills[k].rect;
                            if row.hover_pill.is_none() {
                                row.pill_r.snap(r);
                            } else {
                                row.pill_r.set(r);
                            }
                            row.pill_o.set(1.0);
                        }
                        None => row.pill_o.set(0.0),
                    }
                    row.hover_pill = live;
                }
            }
            hand |= in_head || pill.is_some_and(|p| !matches!(p, PillAct::None));
            let same_press = pressed_c.is_some_and(|(px, py)| {
                let ry = list_top + self.rows[i].y as f64;
                px >= pad && px < pad + lw && py >= ry && py < ry + self.rows[i].height() as f64
            });
            if up && same_press {
                if on_switch {
                    self.flip(i);
                } else if in_head {
                    self.toggle_open(i);
                } else if let Some(p) = pill {
                    return self.pill(i, p);
                }
            }
        }
        crate::win::set_hand_cursor(hand);
        motion::request_frame();
        Out::None
    }

    fn list_top(&self) -> f64 {
        let rects = self.grid_rects();
        rects[0].bottom() + sd(30.0) + self.list_head.h as f64 + sd(14.0)
    }

    fn set_hover(&mut self, i: Option<usize>) {
        if i == self.hover_row {
            return;
        }
        if let Some(r) = self.hover_row.and_then(|k| self.rows.get_mut(k)) {
            r.hover.set(0.0);
            r.slide.set(0.0);
            r.pill_o.set(0.0);
            r.hover_pill = None;
        }
        if let Some(r) = i.and_then(|k| self.rows.get_mut(k)) {
            r.hover.set(1.0);
            r.slide.set(1.0);
            r.icon_fx(i.unwrap_or(0));
        }
        self.hover_row = i;
    }

    fn flip(&mut self, i: usize) {
        let ab = &self.abs[i];
        if let Some(set) = ab.set {
            let on = (ab.state)(&settings());
            theme::update(move |s| set(s, !on));
            let (x, y) = self.switch_center(i);
            if on {
                // Switching off: the dots shake "no".
                self.rows[i].shake.snap(sd(24.0));
                self.rows[i].shake.set(0.0);
            } else {
                self.ripple_at(x, y, accent(i));
                loop_once(&self.rows[i].name.visual.vis(), "Opacity", 0.15, 1.0, 420, 0);
                self.rows[i].icon_fx(i);
            }
            tick_sound();
            // The three dots pop in sequence.
            for (k, p) in self.rows[i].pops.iter_mut().enumerate() {
                p.snap(if on { 1.35 } else { 0.4 });
                p.set(1.0);
                let _ = k;
            }
            self.refresh();
        } else if self.open_row != Some(i) {
            self.toggle_open(i);
        }
    }

    fn toggle_open(&mut self, i: usize) {
        let st = settings();
        let w = self.list_w();
        if let Some(prev) = self.open_row.take() {
            self.rows[prev].open.set(0.0);
            if prev == i {
                self.rows[i].paint(&self.abs[i], &st, w, false);
                motion::request_frame();
                return;
            }
            let ab = &self.abs[prev];
            self.rows[prev].paint(ab, &st, w, false);
        }
        self.open_row = Some(i);
        let ab = &self.abs[i];
        self.rows[i].build_body(ab, &st, w);
        self.rows[i].paint(ab, &st, w, true);
        self.rows[i].open.set(1.0);
        self.rows[i].wobble.snap(-30.0);
        self.rows[i].icon_fx(i);
        self.rows[i].wobble.set(0.0);
        self.rows[i].flashes.clear();
        motion::request_frame();
    }

    fn pill(&mut self, i: usize, p: PillAct) -> Out {
        if let Some(k) = self.rows[i].hover_pill {
            let r = self.rows[i].pills[k].rect;
            let f = Fill::new(rgba(255, 255, 255, 150));
            f.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32, (r.h / 2.0) as f32);
            add(&self.rows[i].body, &f.visual);
            let v = f.visual.vis();
            loop_once(&v, "Opacity", 1.0, 0.0, 480, 0);
            let _ = v.SetCenterPoint(v3(r.x as f32 + r.w as f32 / 2.0, r.y as f32 + r.h as f32 / 2.0));
            if let Ok(a) = comp().CreateVector3KeyFrameAnimation() {
                let _ = a.InsertKeyFrame(0.0, V3_ { X: 0.92, Y: 0.92, Z: 1.0 });
                let _ = a.InsertKeyFrame(1.0, V3_ { X: 1.12, Y: 1.25, Z: 1.0 });
                let _ = a.SetDuration(ts(480));
                let _ = v.StartAnimation(&"Scale".into(), &a);
            }
            self.rows[i].flashes.push(f);
            tick_sound();
        }
        match p {
            PillAct::Flag(o) => {
                if let Opt::Flag(_, get, set) = &self.abs[i].opts[o] {
                    let (get, set) = (*get, *set);
                    let v = get(&settings());
                    theme::update(move |s| set(s, !v));
                    self.refresh();
                }
                Out::None
            }
            PillAct::Lead(m) => {
                theme::update(move |s| s.reminder_minutes = m);
                self.refresh();
                Out::None
            }
            PillAct::Go(o) => match &self.abs[i].opts[o] {
                Opt::Go(_, Go::Act(a)) => Out::Act(*a),
                Opt::Go(_, Go::Page(k)) => Out::Page(*k),
                Opt::Go(_, Go::Call(f)) => Out::Call(*f),
                _ => Out::None,
            },
            PillAct::None => Out::None,
        }
    }

    /// Preview pokes (screenshots without clicking): unfold the next row.
    /// Preview pokes cycle through the effects (for checking them without touching the mouse).
    pub fn preview_step(&mut self) {
        self.demo += 1;
        match self.demo % 4 {
            1 => {
                let t = &mut self.tiles[0];
                t.tilt_x.set(1.0);
                t.tilt_y.set(-1.0);
                t.press.set(1.0);
                t.sweep();
            }
            2 => {
                for t in &mut self.tiles {
                    t.tilt_x.set(0.0);
                    t.tilt_y.set(0.0);
                    t.press.set(0.0);
                }
                self.ripple_at(self.w / 2.0, self.h / 2.0, accent(0));
                for (k, r) in self.rows.iter().enumerate() {
                    r.icon_fx(k);
                }
                self.rows[0].shake.snap(sd(24.0));
                self.rows[0].shake.set(0.0);
            }
            3 => self.appear(),
            _ => {
                let next = self.open_row.map_or(7, |i| (i + 1) % self.rows.len());
                self.reveal(next);
            }
        }
        motion::request_frame();
    }

    pub fn key(&mut self, vk: u32) -> Out {
        match vk {
            0x1B if self.open_row.is_some() => {
                let i = self.open_row.unwrap();
                self.toggle_open(i);
                Out::None
            }
            0x1B => Out::Close,
            // Up / Down: move the red focus marker through the abilities.
            0x26 => {
                let i = self.focus.map_or(0, |f| f.saturating_sub(1));
                self.set_focus(i);
                Out::None
            }
            0x28 => {
                let i = self.focus.map_or(0, |f| f + 1);
                self.set_focus(i);
                Out::None
            }
            // Enter unfolds the focused row; Space flips its switch.
            0x0D => {
                if let Some(i) = self.focus {
                    self.toggle_open(i);
                    tick_sound();
                }
                Out::None
            }
            0x20 => {
                if let Some(i) = self.focus {
                    self.flip(i);
                }
                Out::None
            }
            _ => Out::None,
        }
    }

    pub fn char(&mut self, ch: char) -> Out {
        if ch.is_control() || ch == ' ' {
            return Out::None;
        }
        Out::Search(ch)
    }

    pub fn tick(&mut self, dt: f64) -> bool {
        let mut m = false;
        if self.shown.step(dt) {
            m = true;
        }
        self.root.vis().opacity(self.shown.value.clamp(0.0, 1.0) as f32);
        // Leaving for the classic pages zooms the home back; returning zooms it forward.
        self.root.scale_about(0.95 + 0.05 * self.shown.value.clamp(0.0, 1.0) as f32, self.w / 2.0, self.h / 2.0);
        if self.shown.value < 0.01 && self.shown.target == 0.0 {
            self.root.vis().visible(false);
        }
        m |= self.cl_num.tick(dt) | self.close.tick(dt);
        if self.look_slide.step(dt) {
            let k = self.look_slide.value as f32;
            let r = self.look_rect;
            self.look.pos(r.x as f32 + s(8.0) + s(4.0) * k, r.y as f32 + s(8.0));
            self.look.set_color(mix(rgba(0x8A, 0x8A, 0x8A, 255), WHITE, k.clamp(0.0, 1.0) as f64));
            m = true;
        }
        let mut relayout = false;
        for r in &mut self.rows {
            if r.hover.step(dt) {
                r.hover_bg.visual.opacity(r.hover.value as f32);
                m = true;
            }
            if r.slide.step(dt) {
                let w = r.w;
                r.name.pos(s(20.0) + s(26.0) + s(34.0) + s(5.0) * r.slide.value as f32, (s(ROW_H) - r.name.h) / 2.0);
                let _ = w;
                m = true;
            }
            let a = r.pill_r.step(dt);
            let b = r.pill_o.step(dt);
            if a || b {
                if let Some(hl) = &r.pill_hl {
                    let q = r.pill_r.get();
                    hl.frame(q.x as f32, q.y as f32, q.w as f32, q.h as f32, (q.h / 2.0) as f32);
                    hl.visual.opacity(r.pill_o.value.clamp(0.0, 1.0) as f32);
                }
                m = true;
            }
            if r.open.step(dt) {
                relayout = true;
            }
            for (k, (p, d)) in r.pops.iter_mut().zip(r.dots.iter()).enumerate() {
                if p.step(dt) {
                    m = true;
                    let v = d.visual.vis();
                    let sz = s(9.0);
                    let _ = v.SetCenterPoint(v3(sz / 2.0, sz / 2.0));
                    let sc = p.value as f32;
                    let _ = v.SetScale(windows::Foundation::Numerics::Vector3 { X: sc, Y: sc, Z: 1.0 });
                    let _ = k;
                }
            }
        }
        if relayout {
            self.layout_content();
            m = true;
        }
        let mut tiles_moved = false;
        for tl in &mut self.tiles {
            if tl.hover.step(dt) {
                tl.paint_hover();
                tiles_moved = true;
            }
            if tl.delay > 0.0 {
                tl.delay -= dt;
                tiles_moved = true;
            } else if tl.intro.target != 0.0 {
                tl.intro.set(0.0);
            }
            tiles_moved |= tl.tilt_x.step(dt) | tl.tilt_y.step(dt) | tl.press.step(dt) | tl.intro.step(dt);
        }
        for r in &mut self.rows {
            if r.wobble.step(dt) {
                tiles_moved = true;
            }
            if r.shake.step(dt) {
                let w = r.w;
                r.layout_head(w);
                m = true;
            }
        }
        if self.settle_at.is_some_and(|t| t.elapsed().as_millis() > 140) {
            self.settle_at = None;
            let max = self.max_scroll();
            if self.scroll.target < 0.0 || self.scroll.target > max {
                self.scroll.set(self.scroll.target.clamp(0.0, max));
            }
        }
        if self.settle_at.is_some() {
            m = true;
        }
        if self.scroll.step(dt) || tiles_moved {
            self.apply_scroll();
            m = true;
        }
        m
    }

    /// First paint after the window opens: start the loops.
    pub fn start(&mut self) {
        self.start_orbit();
        self.start_ticker();
    }
}

/// Battery percent and charging (100 / true on a desktop).
fn battery() -> (u32, bool) {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut s = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut s) }.is_ok() && s.BatteryLifePercent <= 100 {
        (s.BatteryLifePercent as u32, s.ACLineStatus == 1)
    } else {
        (100, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot_font_widths() {
        assert_eq!(text_cells("A"), 5);
        assert_eq!(text_cells("AB"), 11);
        assert_eq!(text_cells("1:2"), 5 + 1 + 3 + 1 + 5);
        // Every character we print has a glyph (or is a space).
        for ch in "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789:.%-/\u{00B7}".chars() {
            assert!(glyph(ch).iter().any(|r| *r != 0), "{ch} has dots");
        }
    }

    #[test]
    fn every_switchable_ability_round_trips() {
        let mut s = Settings::default();
        for ab in abilities() {
            assert_eq!(ab.icon.iter().map(|r| r.len()).sum::<usize>(), 25, "{} icon is 5x5", ab.name);
            if let Some(set) = ab.set {
                let v = (ab.state)(&s);
                set(&mut s, !v);
                assert_eq!((ab.state)(&s), !v, "{} toggles", ab.name);
                set(&mut s, v);
            }
        }
    }
}
