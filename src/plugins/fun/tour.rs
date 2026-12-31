//! The tour: the screen dims, a spotlight glides to the real dock and island, and each step is
//! written by hand beside it. It opens by itself on a new install and once for a new version
//! (app.rs), and from Set up, search ("tour") or `LumiBar --fun tour`.
//!
//! It walks on by itself; the pointer over a button, Space, or a step with something to pick
//! makes it wait. Arrows go back and forth, Esc leaves. Choices (the look) apply for real.

use super::*;
use crate::motion::SpringRect;
use crate::theme;
use windows::UI::Composition::{CompositionColorBrush, CompositionRoundedRectangleGeometry};

pub const TIMER_TOUR: usize = 0xFA0C;
const INK: Color = Color { A: 255, R: 255, G: 255, B: 255 };
const SOFT: Color = Color { A: 255, R: 190, G: 198, B: 216 };

#[derive(Clone, Copy, PartialEq, Debug)]
enum Spot {
    No,
    Dock,
    Island,
}

struct Step {
    title: &'static str,
    text: &'static str,
    keys: &'static [&'static str],
    spot: Spot,
    /// Seconds before it walks on; 0 waits for you.
    secs: f64,
}

const fn step(title: &'static str, text: &'static str, keys: &'static [&'static str], spot: Spot, secs: f64) -> Step {
    Step { title, text, keys, spot, secs }
}

const HELLO: usize = 0;
const ISLAND: usize = 2;
const SEARCH: usize = 3;
const FILES: usize = 4;
const ORBIT: usize = 5;
const TOOLS: usize = 6;
const CALLS: usize = 7;
const PHONE: usize = 8;
const CORNERS: usize = 9;
const LOOK: usize = 10;
const END: usize = 11;

const STEPS: [Step; 12] = [
    step("", "Here are the best parts. It takes a minute and a half.", &[], Spot::No, 4.5),
    step("This is your dock", "Your apps live here. Icons grow under the pointer, and dots mark what's open.", &["Win", "1 to 9"], Spot::Dock, 6.5),
    step("This is the island", "Music, messages, downloads, and meetings with a Join button. Click it to open them.", &[], Spot::Island, 7.0),
    step("Find anything", "Apps, files, sums, money and reminders. Just type.", &["Win", "Space"], Spot::No, 9.5),
    step("Look inside files", "In Lumi Files, press Space on a PDF, Word, Excel or ZIP to see it at once.", &["Space"], Spot::No, 8.0),
    step("Orbit around a file", "Select files, press the keys, and pick what to do with them.", &["Alt", "Q"], Spot::No, 7.0),
    step("Use these every day", "They work in every app.", &[], Spot::No, 7.5),
    step("Better on calls", "While you share your screen, your messages wait and your desktop icons hide.", &[], Spot::No, 8.0),
    step("Your phone joins in", "No app, no cable. Type these in search and scan the code.", &[], Spot::No, 7.5),
    step("Corners do things", "Rest the pointer in a corner. Choose what each one does in settings.", &[], Spot::No, 6.0),
    step("Make it yours", "Pick a look and watch the dock change.", &[], Spot::Dock, 0.0),
    step("That's it", "Two minutes in Set up connects your calendar and the rest.", &[], Spot::No, 0.0),
];

type Row = (&'static [&'static str], &'static str);
const DAILY: [Row; 3] = [(&["Win", "Shift", "V"], "Everything you copied"), (&["Win", "Shift", "T"], "Copy text from a picture or video"), (&["Alt", "Tab"], "Every window, live")];
const ON_CALLS: [Row; 3] = [(&["Shift", "Shift"], "Mute yourself from any app"), (&["Right Alt", "Right Alt"], "Notes that only you can see"), (&["Ctrl", "Shift", "Space"], "A spotlight that follows your pointer")];
const ON_PHONE: [Row; 3] = [(&["send to phone"], "Move files over Wi-Fi"), (&["phone remote"], "Your phone is the trackpad"), (&["presenter remote"], "Change slides from your phone")];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Do {
    Back,
    Next,
    Skip,
    Look(usize),
    SetUp,
}

struct Hot {
    r: Rect,
    act: Do,
    fill: CompositionColorBrush,
    rest: Color,
}

/// What the plugin does after an event the tour took.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum After {
    Stay,
    Party,
    Done { set_up: bool },
}

pub(super) struct Tour {
    layer: Layer,
    /// The primary monitor, in window px.
    mon: Rect,
    /// The dim: four plain sheets around the spotlight, and its rounded frame in between. (One
    /// shape with a hole had the whole screen drawn again on every frame of a glide.)
    dim: [SpriteVisual; 4],
    screen: (f64, f64),
    corner: CompositionRoundedRectangleGeometry,
    ring: CompositionRoundedRectangleGeometry,
    frame_v: windows::UI::Composition::ShapeVisual,
    ring_v: windows::UI::Composition::ShapeVisual,
    spot: SpringRect,
    stage: ContainerVisual,
    keep: Vec<Surface>,
    /// The step before, fading out.
    gone: Option<(ContainerVisual, Vec<Surface>, Instant)>,
    bars: Vec<SpriteVisual>,
    /// The current bar is filling (the compositor does it).
    running: bool,
    hot: Vec<Hot>,
    over: Option<usize>,
    at: usize,
    spent: f64,
    beat: Instant,
    paused: bool,
    accent: Color,
    spots: (Rect, Rect),
}

fn accent() -> Color {
    let a = palette().accent;
    // The near-black and near-white accents don't show here.
    let l = 0.2126 * a.R as f64 + 0.7152 * a.G as f64 + 0.0722 * a.B as f64;
    if (70.0..225.0).contains(&l) {
        a
    } else {
        rgba(138, 180, 255, 255)
    }
}

/// A rounded box. Returns its brush, so a button can light up.
fn plate(root: &ContainerVisual, r: Rect, radius: f64, c: Color) -> CompositionColorBrush {
    let b = color_brush(c);
    let v = sprite();
    let _ = v.SetBrush(&b);
    v.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32);
    RoundClip::attach(&v).set(0.0, 0.0, r.w as f32, r.h as f32, radius as f32);
    add(root, &v);
    b
}

fn put(root: &ContainerVisual, keep: &mut Vec<Surface>, text: &str, font: Font, c: Color, at: (f64, f64)) -> Option<Visual> {
    let (w, h) = measure(text, &font, 10_000.0);
    let (w, h) = (w + s(4.0), h + s(4.0));
    let mut surf = Surface::new(w, h).ok()?;
    let _ = surf.draw(w, h, |dc| draw_text(dc, text, &font, 0.0, 0.0, w, h, c));
    let v = surf.sprite();
    v.pos(at.0 as f32, at.1 as f32);
    add(root, &v);
    keep.push(surf);
    Some(v.vis())
}

fn width(text: &str, font: Font) -> f64 {
    measure(text, &font, 10_000.0).0 as f64
}

/// How wide each key is.
fn caps(keys: &[&str]) -> Vec<f64> {
    keys.iter().map(|k| (width(k, Font::semibold(17.0)) + sd(34.0)).max(sd(50.0))).collect()
}

/// A box that pops in at `delay`; draw into it from its own top-left.
fn pop(root: &ContainerVisual, r: Rect, delay: f64) -> ContainerVisual {
    let c = container();
    c.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32);
    let v = c.vis();
    let _ = v.SetCenterPoint(v3((r.w / 2.0) as f32, (r.h / 2.0) as f32));
    keys3(&v, "Scale", &[(0.0, v3z(0.6, 0.6, 1.0), Ease::Lin), (1.0, v3z(1.0, 1.0, 1.0), Ease::Back)], 0.5, delay);
    anim1(&v, "Opacity", &[(0.0, 0.0), (1.0, 1.0)], 0.25, delay);
    add(root, &c);
    c
}

/// Half the stroke (px) that fills the corners around the spotlight: more than any corner needs.
const FRAME: f64 = 60.0;

impl Tour {
    pub(super) fn new(screen: Rect, mon: Rect, spots: (Rect, Rect)) -> Option<Tour> {
        let mut layer = Layer::new(false).ok()?;
        layer.origin = (screen.x, screen.y);
        win::place(layer.hwnd, screen.x as i32, screen.y as i32, screen.w as i32, screen.h as i32);
        let (mon, spots) = (layer.local(mon), (layer.local(spots.0), layer.local(spots.1)));
        let c = comp();
        let veil = container();
        anim1(&veil.vis(), "Opacity", &[(0.0, 0.0), (1.0, 1.0)], 0.6, 0.0);
        add(&layer.root, &veil);
        let shade = rgba(9, 11, 20, 222);
        let dim: [SpriteVisual; 4] = std::array::from_fn(|_| {
            let v = sprite();
            let _ = v.SetBrush(&color_brush(shade));
            add(&veil, &v);
            v
        });
        let shape = |to: &ContainerVisual, g: &CompositionRoundedRectangleGeometry, col: Color, w: f64| -> Option<windows::UI::Composition::ShapeVisual> {
            let sh = c.CreateSpriteShapeWithGeometry(g).ok()?;
            let _ = sh.SetStrokeBrush(&color_brush(col));
            let _ = sh.SetStrokeThickness(w as f32);
            let v = c.CreateShapeVisual().ok()?;
            v.Shapes().ok()?.Append(&sh).ok()?;
            add(to, &v);
            Some(v)
        };
        let (corner, ring) = (c.CreateRoundedRectangleGeometry().ok()?, c.CreateRoundedRectangleGeometry().ok()?);
        let frame_v = shape(&veil, &corner, shade, FRAME * 2.0)?;
        let ring_v = shape(&layer.root, &ring, accent(), sd(2.0))?;
        let stage = container();
        add(&layer.root, &stage);
        // How far along, like stories: one bar a step.
        let bars_c = container();
        let (gap, total) = (sd(6.0), sd(520.0).min(mon.w * 0.5));
        let bar_w = (total - gap * (STEPS.len() - 1) as f64) / STEPS.len() as f64;
        let mut bars = Vec::new();
        for i in 0..STEPS.len() {
            let r = Rect::new(mon.cx() - total / 2.0 + i as f64 * (bar_w + gap), mon.y + sd(34.0), bar_w, sd(4.0));
            plate(&bars_c, r, sd(2.0), rgba(255, 255, 255, 56));
            let f = sprite();
            let _ = f.SetBrush(&color_brush(INK));
            f.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32);
            let _ = f.vis().SetScale(v3z(0.0, 1.0, 1.0));
            add(&bars_c, &f);
            bars.push(f);
        }
        add(&layer.root, &bars_c);
        let mid = Rect::new(mon.cx(), mon.cy(), 0.0, 0.0);
        let mut t = Tour { layer, mon, dim, screen: (screen.w, screen.h), corner, ring, frame_v, ring_v, spot: SpringRect::new(mid, motion::SMOOTH), stage, keep: Vec::new(), gone: None, bars, running: false, hot: Vec::new(), over: None, at: 0, spent: 0.0, beat: Instant::now(), paused: false, accent: accent(), spots };
        t.go(0);
        Some(t)
    }

    pub(super) fn id(&self) -> u32 {
        self.layer.id
    }

    pub(super) fn show(&self) {
        win::set_noactivate(self.layer.hwnd, false);
        win::show(self.layer.hwnd, true);
        win::raise_topmost(self.layer.hwnd);
        win::force_foreground(self.layer.hwnd);
    }

    pub(super) fn close(&self) {
        self.layer.end();
    }

    fn go(&mut self, at: usize) -> After {
        self.at = at;
        self.spent = 0.0;
        self.beat = Instant::now();
        self.over = None;
        self.accent = accent();
        if let Some((c, ..)) = self.gone.take() {
            remove(&self.layer.root, &c);
        }
        let old = std::mem::replace(&mut self.stage, container());
        anim1(&old.vis(), "Opacity", &[(0.0, 1.0), (1.0, 0.0)], 0.22, 0.0);
        self.gone = Some((old, std::mem::take(&mut self.keep), Instant::now()));
        self.hot.clear();
        add(&self.layer.root, &self.stage);
        // The spotlight glides over.
        let target = match STEPS[at].spot {
            Spot::No => Rect::new(self.mon.cx(), self.mon.cy(), 0.0, 0.0),
            Spot::Dock => self.spots.0.inflate(sd(10.0), sd(10.0)),
            Spot::Island => self.spots.1.inflate(sd(8.0), sd(8.0)),
        };
        // From nothing, it opens where it's going instead of flying in from the middle.
        if self.spot.get().w < 2.0 && target.w > 0.0 {
            self.spot.snap(Rect::centered(target.cx(), target.cy(), 1.0, 1.0));
        }
        if target.w > 0.0 {
            self.spot.set(target);
        } else {
            let g = self.spot.get();
            self.spot.set(Rect::new(g.cx(), g.cy(), 0.0, 0.0));
        }
        self.build();
        self.progress();
        motion::request_frame();
        if at == END {
            After::Party
        } else {
            After::Stay
        }
    }

    fn build(&mut self) {
        let (stage, m) = (self.stage.clone(), self.mon);
        let st = &STEPS[self.at];
        let mut keep = std::mem::take(&mut self.keep);
        let name = theme::settings().your_name.trim().to_string();
        let title = match self.at {
            HELLO if name.is_empty() => "Hello".to_string(),
            HELLO => format!("Hello, {name}"),
            _ => st.title.to_string(),
        };
        // The title, written by hand.
        let big = self.at == HELLO || self.at == END;
        let mut y = m.y + m.h * if big { 0.3 } else if st.spot == Spot::No { 0.16 } else { 0.24 };
        match outline::text(&title, "Segoe Script", s(if big { 96.0 } else { 58.0 }), 400) {
            Some((path, b)) => {
                let (w, h) = ((b.right - b.left) as f64, (b.bottom - b.top) as f64);
                let k = (m.w * 0.8 / w.max(1.0)).min(1.0);
                write_name(&stage, &path, &b, k, (m.cx() - w * k / 2.0, y), INK, 0.25, if big { 1.6 } else { 1.1 });
                y += h * k + sd(26.0);
            }
            None => {
                let f = Font::display(52.0, 600);
                y += fade_text(&stage, &mut keep, &title, f, INK, m.w as f32, (m.cx() - width(&title, f) / 2.0, y), 0.2) + sd(18.0);
            }
        }
        let f = Font::display(21.0, 400);
        y += rise_words(&stage, &mut keep, st.text, f, SOFT, (m.cx() - width(st.text, f) / 2.0, y), 0.75) + sd(22.0);
        if !st.keys.is_empty() {
            y += self.keycaps(&stage, &mut keep, st.keys, (m.cx(), y), 1.1) + sd(30.0);
        }
        match self.at {
            ISLAND => island::show(Activity { key: "tour".into(), priority: 90, view: ui::view(Note::new("Hello from the island")), expanded: None, duration: Some(5.5), on_click: None }),
            SEARCH => self.search(&stage, &mut keep, y),
            FILES => self.files(&stage, &mut keep, y),
            ORBIT => self.orbit(&stage, &mut keep, y),
            TOOLS => self.rows(&stage, &mut keep, y, &DAILY),
            CALLS => self.rows(&stage, &mut keep, y, &ON_CALLS),
            PHONE => self.rows(&stage, &mut keep, y, &ON_PHONE),
            CORNERS => self.corners(&stage, &mut keep),
            LOOK => self.looks(&stage, &mut keep, y),
            _ => {}
        }
        // Back, Next, Skip.
        let mut by = m.y + m.h * if big { 0.66 } else { 0.76 };
        // An arrow, drawn by hand, from there to what the words are about.
        if st.spot != Spot::No && self.at != LOOK {
            by = y + sd(8.0);
            let to = if st.spot == Spot::Dock { self.spots.0 } else { self.spots.1 };
            self.arrow(&stage, (m.cx(), by + sd(60.0)), (to.cx(), to.y - sd(24.0)));
        }
        let next = match self.at {
            HELLO => "Show me",
            END => "Finish",
            _ => "Next",
        };
        let f = Font::semibold(15.0);
        let mut row: Vec<(&str, Do, bool)> = Vec::new();
        if self.at > 0 {
            row.push(("Back", Do::Back, false));
        }
        if self.at == END {
            row.push(("Open Set up", Do::SetUp, true));
            row.push((next, Do::Next, false));
        } else {
            row.push((next, Do::Next, true));
        }
        let (gap, h) = (sd(12.0), sd(42.0));
        let ws: Vec<f64> = row.iter().map(|(t, ..)| (width(t, f) + sd(44.0)).max(sd(104.0))).collect();
        let mut x = m.cx() - (ws.iter().sum::<f64>() + gap * (row.len() - 1) as f64) / 2.0;
        let skip = ("Skip  \u{00B7}  Esc", Font::text(13.0));
        let sw = width(skip.0, skip.1) + sd(28.0);
        let mut all: Vec<(&str, Do, bool, Rect, Font)> = Vec::new();
        for ((t, d, main), w) in row.into_iter().zip(ws) {
            all.push((t, d, main, Rect::new(x, by, w, h), f));
            x += w + gap;
        }
        all.push((skip.0, Do::Skip, false, Rect::new(m.right() - sw - sd(24.0), m.y + sd(20.0), sw, sd(32.0)), skip.1));
        for (t, d, main, r, f) in all {
            let rest = if main { self.accent } else { rgba(255, 255, 255, 30) };
            let fill = plate(&stage, r, r.h / 2.0, rest);
            let ink = if main { rgba(12, 16, 28, 255) } else { INK };
            let (tw, th) = measure(t, &f, 1000.0);
            put(&stage, &mut keep, t, f, ink, (r.cx() - tw as f64 / 2.0, r.cy() - th as f64 / 2.0));
            self.hot.push(Hot { r, act: d, fill, rest });
        }
        self.keep = keep;
    }

    /// Keys that press themselves, centred at `at.0`. Returns their height.
    fn keycaps(&self, root: &ContainerVisual, keep: &mut Vec<Surface>, keys: &[&str], at: (f64, f64), delay: f64) -> f64 {
        let (f, h, gap) = (Font::semibold(17.0), sd(50.0), sd(12.0));
        let ws = caps(keys);
        let mut x = at.0 - (ws.iter().sum::<f64>() + gap * (keys.len() - 1) as f64) / 2.0;
        for (i, (k, w)) in keys.iter().zip(&ws).enumerate() {
            let c = pop(root, Rect::new(x, at.1, *w, h), delay + i as f64 * 0.12);
            plate(&c, Rect::new(0.0, sd(4.0), *w, h), sd(11.0), rgba(120, 128, 150, 255)); // its side
            let top = container();
            plate(&top, Rect::new(0.0, 0.0, *w, h), sd(11.0), rgba(242, 244, 250, 255));
            let (tw, th) = measure(k, &f, 1000.0);
            put(&top, keep, k, f, rgba(24, 28, 40, 255), ((w - tw as f64) / 2.0, (h - th as f64) / 2.0));
            add(&c, &top);
            keys3(&top.vis(), "Offset", &[(0.0, v3z(0.0, 0.0, 0.0), Ease::Lin), (0.35, v3z(0.0, sd(4.0), 0.0), Ease::Out), (0.65, v3z(0.0, sd(4.0), 0.0), Ease::Lin), (1.0, v3z(0.0, 0.0, 0.0), Ease::Out)], 0.55, delay + 0.8 + i as f64 * 0.08);
            x += w + gap;
        }
        h + sd(4.0)
    }

    fn arrow(&self, root: &ContainerVisual, from: (f64, f64), to: (f64, f64)) {
        if to.1 - from.1 < sd(40.0) {
            return;
        }
        let bend = (from.0 + sd(90.0), (from.1 + to.1) / 2.0);
        let head = sd(16.0);
        // It arrives along the line from the bend.
        let (dx, dy) = (to.0 - bend.0, to.1 - bend.1);
        let n = (dx * dx + dy * dy).sqrt().max(1.0);
        let (ux, uy) = (dx / n, dy / n);
        let wing = |sg: f64| (to.0 - head * (ux * 0.8 - sg * uy * 0.6), to.1 - head * (uy * 0.8 + sg * ux * 0.6));
        let pad = sd(30.0);
        let (ax, ay) = (from.0.min(to.0).min(bend.0) - pad, from.1.min(to.1) - pad);
        let (aw, ah) = (from.0.max(to.0).max(bend.0) + pad - ax, from.1.max(to.1) + pad - ay);
        for (path, secs, delay) in [(outline::curve(from, bend, to), 0.7, 1.7), (outline::line(&[wing(1.0), to, wing(-1.0)]), 0.25, 2.35)] {
            let Some(path) = path else { continue };
            let c = comp();
            let go = || -> windows::core::Result<()> {
                let g = c.CreatePathGeometryWithPath(&path)?;
                g.SetTrimEnd(0.0)?;
                let sh = c.CreateSpriteShapeWithGeometry(&g)?;
                sh.SetStrokeBrush(&color_brush(self.accent))?;
                sh.SetStrokeThickness(s(3.5))?;
                sh.SetStrokeStartCap(windows::UI::Composition::CompositionStrokeCap::Round)?;
                sh.SetStrokeEndCap(windows::UI::Composition::CompositionStrokeCap::Round)?;
                sh.SetStrokeLineJoin(windows::UI::Composition::CompositionStrokeLineJoin::Round)?;
                let v = c.CreateShapeVisual()?;
                sh.SetOffset(v2(-ax as f32, -ay as f32))?;
                v.frame(ax as f32, ay as f32, aw as f32, ah as f32);
                v.Shapes()?.Append(&sh)?;
                // A round cap shows as a dot before the pen gets there.
                v.opacity(0.0);
                anim1(&v.vis(), "Opacity", &[(0.0, 0.0), (1.0, 1.0)], 0.01, delay);
                add(root, &v);
                anim_obj(&g.cast()?, "TrimEnd", &[(0.0, 0.0), (1.0, 1.0)], secs, delay);
                Ok(())
            };
            let _ = go();
        }
    }

    /// The search bar, typing by itself.
    fn search(&self, root: &ContainerVisual, keep: &mut Vec<Surface>, y: f64) {
        let (w, h) = (sd(620.0).min(self.mon.w * 0.8), sd(62.0));
        let bar = pop(root, Rect::new(self.mon.cx() - w / 2.0, y, w, h), 1.6);
        plate(&bar, Rect::new(0.0, 0.0, w, h), sd(18.0), rgba(44, 50, 68, 255));
        put(&bar, keep, "\u{E721}", Font::icon(20.0), SOFT, (sd(20.0), h / 2.0 - sd(12.0)));
        let (f, out) = (Font::display(21.0, 400), Font::semibold(17.0));
        for (k, (ask, answer)) in [("45 * 12", "540"), ("100 usd in inr", "Live rate"), ("remind me to stretch in 30 min", "Reminder set")].into_iter().enumerate() {
            let (t0, len) = (2.1 + k as f64 * 2.5, if k == 2 { 60.0 } else { 2.4 });
            let line = container();
            line.size(w as f32, h as f32);
            add(&bar, &line);
            anim1(&line.vis(), "Opacity", &[(0.0, 1.0), ((1.0 - 0.15 / len) as f32, 1.0), (1.0, 0.0)], len, t0);
            let mut x = sd(56.0);
            for (i, ch) in ask.chars().enumerate() {
                let cs = ch.to_string();
                let adv = if ch == ' ' { sd(6.5) } else { width(&cs, f) };
                if let Some(v) = put(&line, keep, &cs, f, INK, (x, h / 2.0 - sd(15.0))) {
                    anim1(&v, "Opacity", &[(0.0, 0.0), (1.0, 1.0)], 0.03, t0 + i as f64 * 0.034);
                }
                x += adv;
            }
            let aw = width(answer, out) + sd(28.0);
            let chip = pop(&line, Rect::new(w - aw - sd(13.0), sd(13.0), aw, h - sd(26.0)), t0 + 0.034 * ask.len() as f64 + 0.15);
            plate(&chip, Rect::new(0.0, 0.0, aw, h - sd(26.0)), sd(11.0), self.accent);
            put(&chip, keep, answer, out, rgba(12, 16, 28, 255), (sd(14.0), sd(5.0)));
        }
    }

    /// A sheet of paper with a coloured header.
    fn paper(&self, root: &ContainerVisual, r: Rect, c: Color, lines: usize) {
        plate(root, r, sd(8.0), rgba(248, 249, 252, 255));
        let p = r.w * 0.12;
        plate(root, Rect::new(r.x + p, r.y + p, r.w * 0.46, r.h * 0.09), sd(3.0), c);
        for i in 0..lines {
            let w = (r.w - 2.0 * p) * [1.0, 0.92, 0.97, 0.7][i % 4];
            plate(root, Rect::new(r.x + p, r.y + p + r.h * 0.17 + i as f64 * r.h * 0.095, w, r.h * 0.035), sd(2.0), rgba(196, 202, 216, 255));
        }
    }

    /// Files in a row; Space opens one up.
    fn files(&self, root: &ContainerVisual, keep: &mut Vec<Surface>, y: f64) {
        let kinds = [("PDF", rgba(229, 72, 77, 255)), ("Word", rgba(43, 124, 211, 255)), ("Excel", rgba(33, 163, 102, 255)), ("ZIP", rgba(217, 150, 30, 255))];
        let (w, h, gap) = (sd(86.0), sd(108.0), sd(34.0));
        let x0 = self.mon.cx() - (4.0 * w + 3.0 * gap) / 2.0;
        let yy = y + sd(66.0);
        for (i, (n, c)) in kinds.into_iter().enumerate() {
            let b = pop(root, Rect::new(x0 + i as f64 * (w + gap), yy, w, h + sd(30.0)), 1.5 + i as f64 * 0.09);
            self.paper(&b, Rect::new(0.0, 0.0, w, h), c, 6);
            let f = Font::semibold(14.0);
            put(&b, keep, n, f, INK, ((w - width(n, f)) / 2.0, h + sd(7.0)));
        }
        // The keys above press at about 1.9 s: one opens up, then the next.
        let (pw, ph) = (sd(196.0), sd(252.0));
        for (k, i) in [0usize, 2].into_iter().enumerate() {
            let t0 = 2.7 + k as f64 * 2.6;
            let from = (x0 + i as f64 * (w + gap) + w / 2.0, yy + h / 2.0);
            let c = container();
            c.size(pw as f32, ph as f32);
            let _ = c.vis().SetCenterPoint(v3((pw / 2.0) as f32, (ph / 2.0) as f32));
            if let Ok(sh) = Shadow::new(s(10.0), s(34.0), s(14.0), 0.6) {
                let (m, sv) = (sh.margin(), sprite());
                let _ = sv.SetBrush(&sh.brush);
                sv.frame(-m, -m, pw as f32 + 2.0 * m, ph as f32 + 2.0 * m);
                add(&c, &sv);
            }
            self.paper(&c, Rect::new(0.0, 0.0, pw, ph), kinds[i].1, 7);
            add(root, &c);
            let v = c.vis();
            let small = (w / pw) as f32;
            let len = 2.4;
            let at = |f: f64| (f / len) as f32;
            let (a, b) = (v3z(from.0 - pw / 2.0, from.1 - ph / 2.0, 0.0), v3z(self.mon.cx() - pw / 2.0, yy + h / 2.0 - ph / 2.0, 0.0));
            keys3(&v, "Offset", &[(0.0, a, Ease::Lin), (at(0.45), b, Ease::Expo), (at(2.0), b, Ease::Lin), (1.0, a, Ease::In)], len, t0);
            keys3(&v, "Scale", &[(0.0, v3z(small as f64, small as f64, 1.0), Ease::Lin), (at(0.45), v3z(1.0, 1.0, 1.0), Ease::Back), (at(2.0), v3z(1.0, 1.0, 1.0), Ease::Lin), (1.0, v3z(small as f64, small as f64, 1.0), Ease::In)], len, t0);
            anim1(&v, "Opacity", &[(0.0, 0.0), (at(0.08), 1.0), (at(2.25), 1.0), (1.0, 0.0)], len, t0);
        }
    }

    /// The ring of actions, flying out of a file.
    fn orbit(&self, root: &ContainerVisual, keep: &mut Vec<Surface>, y: f64) {
        let mid = (self.mon.cx(), y + sd(122.0));
        let (w, h) = (sd(66.0), sd(84.0));
        let b = pop(root, Rect::new(mid.0 - w / 2.0, mid.1 - h / 2.0, w, h), 1.5);
        self.paper(&b, Rect::new(0.0, 0.0, w, h), self.accent, 6);
        let f = Font::semibold(15.0);
        for (i, n) in ["Convert", "Resize", "Merge", "Rename", "Share", "Compress"].into_iter().enumerate() {
            let a = (i as f64 / 6.0) * std::f64::consts::TAU - std::f64::consts::FRAC_PI_3;
            let (cw, ch) = (width(n, f) + sd(34.0), sd(38.0));
            let to = v3z(mid.0 + a.cos() * sd(200.0) - cw / 2.0, mid.1 + a.sin() * sd(112.0) - ch / 2.0, 0.0);
            let c = container();
            c.size(cw as f32, ch as f32);
            plate(&c, Rect::new(0.0, 0.0, cw, ch), ch / 2.0, rgba(58, 66, 90, 255));
            put(&c, keep, n, f, INK, (sd(17.0), sd(8.0)));
            add(root, &c);
            let (v, d) = (c.vis(), 2.4 + i as f64 * 0.07);
            keys3(&v, "Offset", &[(0.0, v3z(mid.0 - cw / 2.0, mid.1 - ch / 2.0, 0.0), Ease::Lin), (1.0, to, Ease::Back)], 0.7, d);
            anim1(&v, "Opacity", &[(0.0, 0.0), (1.0, 1.0)], 0.2, d);
        }
    }

    /// Keys on the left, what they do on the right.
    fn rows(&self, root: &ContainerVisual, keep: &mut Vec<Surface>, y: f64, rows: &[Row]) {
        let mid = self.mon.cx() - sd(20.0);
        for (i, (keys, what)) in rows.iter().enumerate() {
            let (yy, d) = (y + i as f64 * sd(76.0), 1.0 + i as f64 * 0.7);
            let w = caps(keys).iter().sum::<f64>() + sd(12.0) * (keys.len() - 1) as f64;
            self.keycaps(root, keep, keys, (mid - sd(18.0) - w / 2.0, yy), d);
            fade_text(root, keep, what, Font::display(19.0, 400), INK, 10_000.0, (mid + sd(18.0), yy + sd(12.0)), d + 0.3);
        }
    }

    /// The screen's real corners glow, one after another.
    fn corners(&self, root: &ContainerVisual, keep: &mut Vec<Surface>) {
        let m = self.mon;
        let set = theme::settings().corners;
        let r = sd(230.0);
        for (i, (x, y)) in [(m.x, m.y), (m.right(), m.y), (m.x, m.bottom()), (m.right(), m.bottom())].into_iter().enumerate() {
            let what = match set[i].as_str() {
                "task_view" => "All windows",
                "desktop" => "Desktop",
                "focus" => "Focus",
                "none" | "" => "You choose",
                _ => "Your pick",
            };
            let d = 1.0 + i as f64 * 0.45;
            for k in 0..3 {
                let rr = r * (1.0 - k as f64 * 0.27);
                let v = container();
                v.frame((x - rr) as f32, (y - rr) as f32, (2.0 * rr) as f32, (2.0 * rr) as f32);
                plate(&v, Rect::new(0.0, 0.0, 2.0 * rr, 2.0 * rr), rr, with_alpha(self.accent, 0.2));
                let _ = v.vis().SetCenterPoint(v3(rr as f32, rr as f32));
                keys3(&v.vis(), "Scale", &[(0.0, v3z(0.0, 0.0, 1.0), Ease::Lin), (1.0, v3z(1.0, 1.0, 1.0), Ease::Back)], 0.8, d + k as f64 * 0.08);
                add(root, &v);
            }
            let f = Font::semibold(17.0);
            let (tw, off) = (width(what, f), sd(30.0));
            let tx = if x > m.cx() { x - tw - off } else { x + off };
            let ty = if y > m.cy() { y - off - sd(28.0) } else { y + sd(66.0) };
            fade_text(root, keep, what, f, INK, 1000.0, (tx, ty), d + 0.35);
        }
    }

    /// The looks, for real: a click changes the dock in the spotlight.
    fn looks(&mut self, root: &ContainerVisual, keep: &mut Vec<Surface>, y: f64) {
        let (w, h, gap) = (sd(148.0), sd(104.0), sd(16.0));
        let now = theme::settings().preset;
        let x0 = self.mon.cx() - (5.0 * w + 4.0 * gap) / 2.0;
        for (i, (name, dock, icon)) in super::super::settings_ui::PREVIEW.into_iter().enumerate() {
            let r = Rect::new(x0 + (i % 5) as f64 * (w + gap), y + (i / 5) as f64 * (h + gap), w, h);
            let on = name == now;
            let rest = self.look_fill(on);
            let c = pop(root, r, 1.0 + i as f64 * 0.08);
            let fill = plate(&c, Rect::new(0.0, 0.0, w, h), sd(16.0), rest);
            plate(&c, Rect::new(sd(16.0), sd(20.0), w - sd(32.0), sd(34.0)), sd(11.0), dock);
            for k in 0..4 {
                plate(&c, Rect::new(sd(26.0) + k as f64 * sd(26.0), sd(28.0), sd(18.0), sd(18.0)), sd(5.0), with_alpha(icon, 1.0 - k as f64 * 0.2));
            }
            let f = Font::semibold(14.0);
            put(&c, keep, name, f, INK, ((w - width(name, f)) / 2.0, sd(68.0)));
            self.hot.push(Hot { r, act: Do::Look(i), fill, rest });
        }
    }

    fn look_fill(&self, on: bool) -> Color {
        if on {
            with_alpha(self.accent, 0.5)
        } else {
            rgba(255, 255, 255, 26)
        }
    }

    /// The bars: full, empty, and this step's filling from where it is (or held).
    fn progress(&mut self) {
        let secs = STEPS[self.at].secs;
        self.running = secs > 0.0 && !self.held();
        for (i, b) in self.bars.iter().enumerate() {
            let v = b.vis();
            let _ = v.StopAnimation(&windows::core::HSTRING::from("Scale"));
            let k = if i < self.at || (i == self.at && secs == 0.0) { 1.0 } else if i == self.at { (self.spent / secs).min(1.0) } else { 0.0 };
            let _ = v.SetScale(v3z(k, 1.0, 1.0));
            if i == self.at && self.running {
                keys3(&v, "Scale", &[(0.0, v3z(k, 1.0, 1.0), Ease::Lin), (1.0, v3z(1.0, 1.0, 1.0), Ease::Lin)], secs - self.spent, 0.0);
            }
        }
    }

    /// Waiting: paused, or the pointer is on a button.
    fn held(&self) -> bool {
        self.paused || self.over.is_some()
    }

    fn act(&mut self, d: Do) -> After {
        match d {
            Do::Back => self.go(self.at.saturating_sub(1)),
            Do::Next if self.at == END => After::Done { set_up: false },
            Do::Next => self.go(self.at + 1),
            Do::Skip => After::Done { set_up: false },
            Do::SetUp => After::Done { set_up: true },
            Do::Look(i) => {
                theme::update(move |s| theme::apply_preset(s, theme::PRESETS[i]));
                self.accent = accent();
                for k in 0..self.hot.len() {
                    if let Do::Look(j) = self.hot[k].act {
                        self.hot[k].rest = self.look_fill(j == i);
                        let _ = self.hot[k].fill.SetColor(self.hot[k].rest);
                    }
                }
                After::Stay
            }
        }
    }

    pub(super) fn key(&mut self, vk: u32) -> After {
        match vk {
            0x1B => self.act(Do::Skip),
            0x25 | 0x21 => self.act(Do::Back),
            0x0D | 0x27 | 0x22 => self.act(Do::Next),
            0x20 => {
                self.paused = !self.paused;
                After::Stay
            }
            _ => After::Stay,
        }
    }

    pub(super) fn mouse(&mut self, ev: crate::event::MouseEv) -> After {
        let (x, y) = (ev.x as f64, ev.y as f64);
        let over = self.hot.iter().position(|h| h.r.contains(x, y));
        if over != self.over {
            for (i, h) in self.hot.iter().enumerate() {
                let _ = h.fill.SetColor(if Some(i) == over { mix(with_alpha(h.rest, (h.rest.A as f64 / 255.0 + 0.12).min(1.0)), INK, 0.18) } else { h.rest });
            }
            self.over = over;
            motion::request_frame();
        }
        match (ev.kind, over) {
            (MouseKind::Up(Btn::Left), Some(i)) => self.act(self.hot[i].act),
            _ => After::Stay,
        }
    }

    /// TIMER_TOUR: walk on by itself.
    pub(super) fn beat(&mut self) -> After {
        if self.gone.as_ref().is_some_and(|g| g.2.elapsed().as_secs_f64() > 0.35) {
            if let Some((c, ..)) = self.gone.take() {
                remove(&self.layer.root, &c);
            }
        }
        let secs = STEPS[self.at].secs;
        if secs == 0.0 {
            return After::Stay;
        }
        if self.held() == self.running {
            self.progress();
        }
        if self.held() {
            self.beat = Instant::now();
            return After::Stay;
        }
        self.spent += self.beat.elapsed().as_secs_f64().min(0.2);
        self.beat = Instant::now();
        if self.spent >= secs {
            return self.go(self.at + 1);
        }
        After::Stay
    }

    /// The spotlight's glide.
    pub(super) fn tick(&mut self, dt: f64) -> bool {
        let moving = self.spot.step(dt);
        let r = self.spot.get();
        // Whole pixels, so the sheets and the frame meet without a seam.
        let (x0, y0) = (r.x.floor(), r.y.floor());
        let r = Rect::new(x0, y0, r.right().ceil() - x0, r.bottom().ceil() - y0);
        let (sw, sh) = self.screen;
        for (v, (x, y, w, h)) in self.dim.iter().zip([(0.0, 0.0, sw, r.y), (0.0, r.bottom(), sw, sh - r.bottom()), (0.0, r.y, r.x, r.h), (r.right(), r.y, sw - r.right(), r.h)]) {
            v.frame(x as f32, y as f32, w.max(0.0) as f32, h.max(0.0) as f32);
        }
        let rad = (r.h / 2.0).min(sd(30.0)).min(r.w / 2.0);
        for (v, g, pad, grow) in [(&self.frame_v, &self.corner, 0.0, FRAME), (&self.ring_v, &self.ring, sd(3.0), sd(1.0))] {
            v.frame((r.x - pad) as f32, (r.y - pad) as f32, (r.w + 2.0 * pad) as f32, (r.h + 2.0 * pad) as f32);
            let _ = g.SetOffset(v2((pad - grow) as f32, (pad - grow) as f32));
            let _ = g.SetSize(v2((r.w + 2.0 * grow) as f32, (r.h + 2.0 * grow) as f32));
            let _ = g.SetCornerRadius(v2((rad + grow) as f32, (rad + grow) as f32));
        }
        self.ring_v.opacity(((r.w / sd(60.0)).min(1.0)) as f32);
        moving
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_through_every_step() {
        assert_eq!((STEPS[LOOK].title, STEPS[END].title), ("Make it yours", "That's it"));
        assert_eq!((STEPS[SEARCH].title, STEPS[ORBIT].title, STEPS[CORNERS].title), ("Find anything", "Orbit around a file", "Corners do things"));
        let secs: f64 = STEPS.iter().map(|s| s.secs).sum();
        assert!((60.0..95.0).contains(&secs), "about a minute and a half: {secs}");
    }

    /// Pictures of every step, off screen: `PREVIEW=<folder> APPDATA=<empty folder> cargo test
    /// --bin LumiBar preview_tour -- --ignored`.
    #[test]
    #[ignore = "draws windows"]
    fn preview_tour() {
        let out = std::path::PathBuf::from(std::env::var("PREVIEW").expect("PREVIEW=<folder>"));
        let _dq = crate::win::test_stage();
        let screen = Rect::new(-20000.0, -20000.0, 1536.0, 864.0);
        let dock = Rect::new(-20000.0 + 400.0, -20000.0 + 778.0, 736.0, 72.0);
        let mut t = Tour::new(screen, screen, (dock, Rect::new(dock.x + 480.0, dock.y + 14.0, 150.0, 44.0))).unwrap();
        win::show(t.layer.hwnd, true);
        for i in 0..STEPS.len() {
            let from = Instant::now();
            t.go(i);
            println!("step {i}: built in {:.1} ms", from.elapsed().as_secs_f64() * 1000.0);
            for (k, secs) in [(0, 1.0), (1, 3.4)] {
                crate::win::test_run(secs, |dt| {
                    t.tick(dt);
                });
                crate::win::test_shot(t.layer.hwnd, 1536, 864, &out.join(format!("tour-{i}-{k}.bmp")));
            }
        }
    }
}
