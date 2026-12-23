//! Multitasking: "Flow" (three-finger left/right and Alt+Tab), LumiBar Task View (three-finger
//! up / Win+Tab) — one motion language for moving between windows.
//!
//! Flow: the current window lifts off the desktop into a card and every recent window lines
//! up beside it in a filmstrip. The strip scrolls under the finger 1:1 with momentum and the
//! cards breathe like dock icons as they pass the center (cosine magnification, lift, dim).
//! Release snaps to the nearest card with the finger's velocity; the chosen card expands back
//! into its real window. Task View: windows flow out into a grid, each on its own slightly
//! different spring, so the motion reads as liquid rather than a rigid lerp.
//!
//! Smoothness: touchpad positions (≈125 Hz, jittery) never drive visuals directly — a very
//! short critically damped spring chases the finger and renders at display refresh. Release
//! velocity (least-squares fit in gestures.rs) is handed straight into the settling springs,
//! so there is no velocity discontinuity when the fingers lift.

use std::time::Instant;

use windows::core::Interface;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Imaging::IWICBitmapSource;
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::UI::Composition::{ContainerVisual, Desktop::DesktopWindowTarget, SpriteVisual};

use super::Plugin;
use crate::apps;
use crate::event::{self, Btn, Event, Gesture, Hotkey, MouseEv, MouseKind, ShellEv};
use crate::gfx::*;
use crate::motion::{self, lerp, remap01, rubberband, Rect, Spring, SpringRect, SpringSpec};
use crate::shell::{self, AppWindow};
use crate::theme::palette;
use crate::ui::{Button, Fill, Glass, Img, Label};
use crate::win;

const TIMER_ALTTAB_SHOW: usize = 0xA17A;
/// Alt+Tab released faster than this switches instantly without showing UI.
const QUICK_TAP_MS: u32 = 120;
/// Finger smoothing: very short, critically damped (input jitter in, silk out).
const FINGER: SpringSpec = SpringSpec { response: 0.07, damping: 1.0 };
/// Flow strip card height as a fraction of the monitor height.
const FLOW_H: f64 = 0.58;
/// One full touchpad width scrolls this many cards.
const CARDS_PER_PAD: f64 = 1.6;
/// Momentum: how far (seconds of release velocity) a flick carries before snapping.
const PROJECT_S: f64 = 0.22;
const MAX_CARDS: usize = 14;

// ───────────────────────────── flow math (pure) ─────────────────────────────

/// Strip centers (first card at 0) for card widths laid edge to edge with `gap`.
fn strip_centers(widths: &[f64], gap: f64, out: &mut Vec<f64>) {
    out.clear();
    let mut x = 0.0;
    for (i, w) in widths.iter().enumerate() {
        if i > 0 {
            x += widths[i - 1] / 2.0 + gap + w / 2.0;
        }
        out.push(x);
    }
}

/// Average spacing between card centers (used to extrapolate past the ends).
fn unit(c: &[f64], fallback: f64) -> f64 {
    if c.len() > 1 { ((c[c.len() - 1] - c[0]) / (c.len() - 1) as f64).max(1.0) } else { fallback }
}

/// Strip x of a fractional card index (linear between centers, extrapolated past the ends).
fn x_at(c: &[f64], s: f64, u: f64) -> f64 {
    let n = c.len();
    if n == 0 {
        return 0.0;
    }
    if s <= 0.0 {
        return c[0] + s * u;
    }
    if s >= (n - 1) as f64 {
        return c[n - 1] + (s - (n - 1) as f64) * u;
    }
    let i = s.floor() as usize;
    lerp(c[i], c[i + 1], s - i as f64)
}

/// Dock-style magnification: 1 at the center, cosine falloff to 0 at ±1.5 cards.
fn magnify(d_cards: f64) -> f64 {
    let a = (d_cards.abs() / 1.5).min(1.0);
    (1.0 + (std::f64::consts::PI * a).cos()) / 2.0
}

/// Where a released strip should settle: project by velocity, snap to a card, stay in range.
fn snap_target(pos: f64, vel: f64, lo: f64, hi: f64) -> f64 {
    (pos + vel * PROJECT_S).round().clamp(lo, hi)
}

// ───────────────────────────── live thumbnail ─────────────────────────────

struct Thumb(isize);

impl Thumb {
    fn new(dest: HWND, src: HWND) -> Option<Thumb> {
        unsafe { DwmRegisterThumbnail(dest, src).ok().map(Thumb) }
    }
    fn set(&self, r: RECT, src: Option<Rect>, opacity: u8) {
        let mut p = DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_OPACITY | DWM_TNP_VISIBLE | DWM_TNP_SOURCECLIENTAREAONLY,
            rcDestination: r,
            rcSource: RECT::default(),
            opacity,
            fVisible: BOOL((opacity > 0 && r.right - r.left > 1) as i32),
            fSourceClientAreaOnly: BOOL(0),
        };
        if let Some(s) = src {
            p.dwFlags |= DWM_TNP_RECTSOURCE;
            p.rcSource = RECT { left: s.x.round() as i32, top: s.y.round() as i32, right: s.right().round() as i32, bottom: s.bottom().round() as i32 };
        }
        unsafe {
            let _ = DwmUpdateThumbnailProperties(self.0, &p);
        }
    }
}

impl Drop for Thumb {
    fn drop(&mut self) {
        unsafe {
            let _ = DwmUnregisterThumbnail(self.0);
        }
    }
}

// ───────────────────────────── card ─────────────────────────────

/// Task View chrome above a card (only built for Task View — Flow cards stay featherweight).
struct Header {
    icon: Img,
    title: Label,
    group: Label,
    close: Button,
}

struct Card {
    w: AppWindow,
    thumb: Option<Thumb>,
    /// Visible frame inside the window rect (thumbnail source), None = whole window.
    src: Option<Rect>,
    /// Where the window really is (overlay px); restored rect for minimized windows.
    real: Rect,
    aspect: f64,
    min: bool,
    group_start: bool,
    /// Flow strip size at magnification 1.
    sw: f64,
    sh: f64,
    /// Task View grid target + this card's own progress spring (organic stagger).
    layout: SpringRect,
    prog: Spring,
    organic: SpringSpec,
    alive: Spring,
    lift: Spring,
    focus: Spring,
    rect: Rect,
    shadow_margin: f64,
    root: ContainerVisual,
    shadow: SpriteVisual,
    base: Fill,
    rim: Fill,
    header: Option<Header>,
    icon_src: Option<IWICBitmapSource>,
    icon_loaded: bool,
    /// Last thumbnail state pushed to DWM (skip redundant updates).
    last: (RECT, u8),
}

fn app_label(w: &AppWindow) -> String {
    let n = w.app_name();
    let mut c = n.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => w.title.clone(),
    }
}

fn app_key(w: &AppWindow) -> String {
    w.aumid.clone().unwrap_or_else(|| w.exe.clone())
}

impl Card {
    fn new(w: AppWindow, ov: &Ov, origin: (f64, f64), with_header: bool) -> Card {
        let p = palette();
        let h = w.h();
        let (real, src) = if w.minimized {
            (shell::restored_rect(h), None)
        } else {
            let full = win::window_rect(h);
            let vis = win::frame_bounds(h);
            (vis, Some(Rect::new(vis.x - full.x, vis.y - full.y, vis.w, vis.h)))
        };
        let real = real.offset(-origin.0, -origin.1);
        let root = container();
        let rim = Fill::new(p.accent);
        let shadow = sprite();
        let _ = shadow.SetBrush(&ov.shadow.brush);
        let base = Fill::new(p.fill_strong);
        add(&root, &rim.visual);
        add(&root, &shadow);
        add(&root, &base.visual);
        let header = with_header.then(|| {
            let icon = Img::new();
            let title = Label::new(&w.title, Font::semibold(12.5), p.text, s(300.0));
            let group = Label::new(&app_label(&w), Font::semibold(11.5), p.subtext, s(300.0));
            let mut close = Button::glyph("\u{E711}", 10.0);
            close.solid = true;
            add(&root, &icon.visual);
            add(&root, &title.visual);
            add(&root, &group.visual);
            add(&root, &close.root);
            Header { icon, title, group, close }
        });
        add(&ov.layer, &root);
        let thumb = Thumb::new(ov.hwnd, h);
        Card {
            aspect: (real.w / real.h.max(1.0)).clamp(0.5, 2.6),
            min: w.minimized,
            w,
            thumb,
            src,
            real,
            group_start: false,
            sw: 0.0,
            sh: 0.0,
            layout: SpringRect::new(real, motion::SMOOTH),
            prog: Spring::new(0.0, motion::FLIGHT),
            organic: motion::FLIGHT,
            alive: Spring::new(1.0, motion::SMOOTH),
            lift: Spring::new(0.0, motion::SNAPPY),
            focus: Spring::new(0.0, motion::SNAPPY),
            rect: real,
            shadow_margin: ov.shadow.margin() as f64,
            root,
            shadow,
            base,
            rim,
            header,
            icon_src: None,
            icon_loaded: false,
            last: (RECT::default(), 0),
        }
    }

    fn living(&self) -> bool {
        self.alive.target > 0.5
    }

    /// Deferred (one card per frame) so a gesture never stalls on icon decoding at Start.
    fn load_icon(&mut self) {
        self.icon_loaded = true;
        self.icon_src = apps::window_icon(&self.w);
        if let Some(hd) = &mut self.header {
            hd.icon.set_image(self.icon_src.as_ref(), s(40.0), s(40.0));
        }
    }

    /// Draw at `r` (overlay px). `header` = 0..1 visibility of the Task View chrome.
    fn place(&mut self, r: Rect, op: f64, header: f64) {
        let sc = (1.0 + 0.03 * self.lift.value) * (0.7 + 0.3 * self.alive.value.clamp(0.0, 1.0));
        let r = Rect::centered(r.cx(), r.cy() - self.lift.value * sd(4.0), r.w * sc, r.h * sc);
        let op = (op * self.alive.value).clamp(0.0, 1.0);
        self.rect = r;
        let rad = s(12.0);
        let (x, y, w, h) = (r.x as f32, r.y as f32, r.w as f32, r.h as f32);
        self.base.frame(x, y, w, h, rad);
        self.base.visual.opacity(op as f32);
        let m = self.shadow_margin as f32;
        self.shadow.frame(x - m, y - m, w + 2.0 * m, h + 2.0 * m);
        self.shadow.opacity(op as f32);
        let ri = s(3.0);
        self.rim.frame(x - ri, y - ri, w + 2.0 * ri, h + 2.0 * ri, rad + ri);
        self.rim.visual.opacity((self.focus.value * op) as f32);
        if let Some(hd) = &mut self.header {
            let ho = (header * op) as f32;
            let hy = (r.y - sd(32.0)) as f32;
            let isz = s(20.0);
            hd.icon.frame(x, hy + (s(24.0) - isz) / 2.0, isz, isz, 0.0);
            hd.icon.visual.opacity(ho);
            hd.title.pos(x + isz + s(8.0), hy + (s(24.0) - hd.title.h) / 2.0);
            hd.title.visual.opacity(ho);
            hd.group.pos(x, hy - s(22.0));
            hd.group.visual.opacity(if self.group_start { ho * 0.9 } else { 0.0 });
            hd.close.set_rect(Rect::new(r.right() - sd(24.0), hy as f64, sd(24.0), sd(24.0)), s(12.0));
            hd.close.root.opacity(ho * self.lift.value.clamp(0.0, 1.0) as f32);
        }
        // Push to DWM only when the rounded rect or opacity byte actually changed.
        let rr = RECT { left: r.x.round() as i32, top: r.y.round() as i32, right: r.right().round() as i32, bottom: r.bottom().round() as i32 };
        let ob = (op * 255.0).round() as u8;
        if (rr, ob) != self.last {
            self.last = (rr, ob);
            if let Some(t) = &self.thumb {
                t.set(rr, self.src, ob);
            }
        }
    }

    /// Re-register so this thumbnail renders above the others (DWM stacks by registration).
    fn bring_to_front(&mut self, dest: HWND) {
        self.thumb = None;
        self.thumb = Thumb::new(dest, self.w.h());
        self.last = (RECT::default(), 0);
    }

    fn hit_rect(&self) -> Rect {
        let head = if self.header.is_some() { sd(34.0) } else { 0.0 };
        Rect::new(self.rect.x, self.rect.y - head, self.rect.w, self.rect.h + head)
    }
}

// ───────────────────────────── task view grid ─────────────────────────────

/// Greedy row packing at row height `h` (≤ 4 per row).
fn pack(aspects: &[f64], h: f64, width: f64, gap: f64) -> Vec<Vec<usize>> {
    let mut rows: Vec<Vec<usize>> = Vec::new();
    let mut cur: Vec<usize> = Vec::new();
    let mut cw = 0.0;
    for (i, a) in aspects.iter().enumerate() {
        let w = h * a;
        if !cur.is_empty() && (cw + gap + w > width || cur.len() == 4) {
            rows.push(std::mem::take(&mut cur));
            cw = 0.0;
        }
        if !cur.is_empty() {
            cw += gap;
        }
        cw += w;
        cur.push(i);
    }
    if !cur.is_empty() {
        rows.push(cur);
    }
    rows
}

/// Balanced rows of cards sized by aspect ratio, centered in `area`.
fn grid(aspects: &[f64], area: Rect, gap: f64, row_gap: f64, max_h: f64) -> Vec<Rect> {
    let n = aspects.len();
    let mut out = vec![Rect::default(); n];
    if n == 0 {
        return out;
    }
    let mut h = max_h.min(area.h);
    loop {
        let rows = pack(aspects, h, area.w, gap);
        let row_w = |row: &Vec<usize>| row.iter().map(|&i| h * aspects[i]).sum::<f64>() + gap * (row.len() as f64 - 1.0);
        let total = rows.len() as f64 * h + (rows.len() as f64 - 1.0) * row_gap;
        if (total <= area.h && rows.iter().all(|r| row_w(r) <= area.w)) || h < 24.0 {
            let mut y = area.y + (area.h - total).max(0.0) / 2.0;
            for row in &rows {
                let mut x = area.x + (area.w - row_w(row)) / 2.0;
                for &i in row {
                    let w = h * aspects[i];
                    out[i] = Rect::new(x, y, w, h);
                    x += w + gap;
                }
                y += h + row_gap;
            }
            return out;
        }
        h *= 0.94;
    }
}

// ───────────────────────────── plugin ─────────────────────────────

/// Overlay window + persistent visuals, created once in init (zero-hitch gesture start).
struct Ov {
    id: u32,
    hwnd: HWND,
    _target: DesktopWindowTarget,
    backdrop: SpriteVisual,
    dim: Fill,
    layer: ContainerVisual,
    shadow: Shadow,
    /// Orientation chip under the focused Flow card.
    chip: Glass,
    chip_icon: Img,
    chip_app: Label,
    chip_title: Label,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Idle,
    Flow,
    TaskView,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Axis {
    Undecided,
    Vertical,
    Horizontal,
    Ignored,
}

#[derive(Clone, Copy, Debug)]
struct Swipe {
    axis: Axis,
    from_tv: bool,
    /// Strip index under the finger when the swipe began.
    base: f64,
}

struct Multitask {
    ov: Option<Ov>,
    mode: Mode,
    cards: Vec<Card>,
    mon: win::Monitor,
    /// Flow lift-off (0 = windows at home, 1 = strip).
    flow: Spring,
    /// Flow strip position in card-index units.
    scroll: Spring,
    /// Card the strip is anchored on while open (the current window).
    anchor: usize,
    sel: usize,
    chip_for: Option<(isize, bool)>,
    chip_t: Spring,
    /// Smoothed finger travel.
    fx: Spring,
    fy: Spring,
    /// Alt+Tab: windows captured at start, UI not shown yet.
    pending: Option<(Vec<AppWindow>, Instant)>,
    exiting: bool,
    chosen: Option<isize>,
    activated: bool,
    prev_fg: isize,
    hover: Option<usize>,
    pressed: Option<usize>,
    swipe: Option<Swipe>,
    frames: u32,
    /// Reused per-frame buffers (no allocation while animating).
    widths: Vec<f64>,
    centers: Vec<f64>,
}

impl Multitask {
    fn ov_id(&self) -> u32 {
        self.ov.as_ref().map(|o| o.id).unwrap_or(u32::MAX)
    }

    /// Show the overlay on `mon` with cards for `wins`.
    fn begin(&mut self, mode: Mode, wins: Vec<AppWindow>, mon: win::Monitor) -> bool {
        let Some(ov) = &self.ov else { return false };
        if wins.is_empty() {
            return false;
        }
        self.mon = mon;
        let m = mon.rect;
        win::place(ov.hwnd, m.x as i32, m.y as i32, m.w as i32, m.h as i32);
        ov.backdrop.size(m.w as f32, m.h as f32);
        ov.backdrop.opacity(0.0);
        ov.dim.frame(0.0, 0.0, m.w as f32, m.h as f32, 0.0);
        ov.dim.visual.opacity(0.0);
        ov.chip.set_opacity(0.0);
        let header = mode == Mode::TaskView;
        self.cards = wins.into_iter().take(MAX_CARDS).map(|w| Card::new(w, ov, (m.x, m.y), header)).collect();
        win::show(ov.hwnd, true);
        win::raise_topmost(ov.hwnd);
        // Flow strip sizes (common height, aspect preserved, capped width).
        let (h, max_w) = (m.h * FLOW_H, m.w * 0.62);
        for c in &mut self.cards {
            let w = (h * c.aspect).min(max_w);
            c.sw = w;
            c.sh = w / c.aspect;
        }
        self.mode = mode;
        self.exiting = false;
        self.chosen = None;
        self.activated = false;
        self.hover = None;
        self.pressed = None;
        self.chip_for = None;
        self.frames = 0;
        self.prev_fg = shell::foreground();
        self.flow.snap(0.0);
        motion::request_frame();
        true
    }

    fn teardown(&mut self) {
        // Task View dismissed without a choice: hand focus back *before* hiding the overlay —
        // while we're foreground the switch is direct, and Windows won't pick a random window.
        if self.mode == Mode::TaskView && self.chosen.is_none() && self.prev_fg != 0 {
            win::force_foreground(win::hwnd_of(self.prev_fg));
        }
        if let Some(ov) = &self.ov {
            for c in &self.cards {
                remove(&ov.layer, &c.root);
            }
            ov.chip.set_opacity(0.0);
            win::show(ov.hwnd, false);
            win::set_noactivate(ov.hwnd, true);
        }
        self.cards.clear();
        self.mode = Mode::Idle;
        self.pending = None;
        self.exiting = false;
        self.chosen = None;
        self.swipe = None;
        win::kill_timer(TIMER_ALTTAB_SHOW);
    }

    /// Everyone flows home; `chosen` lands on top and gets focus.
    fn exit(&mut self, chosen: Option<isize>) {
        if self.mode == Mode::Idle || self.exiting {
            return;
        }
        self.exiting = true;
        self.chosen = chosen;
        self.activated = false;
        self.hover = None;
        match self.mode {
            Mode::Flow => self.flow.set_with(0.0, motion::FLIGHT),
            _ => {
                for c in &mut self.cards {
                    c.prog.set_with(0.0, c.organic);
                }
            }
        }
        if let (Some(h), Some(ov)) = (chosen, &self.ov) {
            let dest = ov.hwnd;
            if let Some(c) = self.cards.iter_mut().find(|c| c.w.hwnd == h) {
                c.bring_to_front(dest);
            }
        }
        motion::request_frame();
    }

    fn close_card(&mut self, i: usize) {
        let c = &mut self.cards[i];
        c.alive.set(0.0);
        c.thumb = None;
        shell::close_window(c.w.h());
        self.after_removal(i);
    }

    fn after_removal(&mut self, i: usize) {
        if !self.cards.iter().any(|c| c.living()) {
            self.exit(None);
            return;
        }
        if self.sel == i {
            self.step_sel(1);
        }
        if self.mode == Mode::TaskView {
            self.relayout(false);
        }
        if self.mode == Mode::Flow {
            self.scroll.set_with(self.sel as f64, motion::SNAPPY);
        }
    }

    fn step_sel(&mut self, dir: i32) {
        let n = self.cards.len() as i32;
        if n == 0 {
            return;
        }
        let mut i = self.sel as i32;
        for _ in 0..n {
            i = (i + dir).rem_euclid(n);
            if self.cards[i as usize].living() {
                break;
            }
        }
        self.sel = i as usize;
        if self.mode == Mode::Flow {
            self.scroll.set_with(self.sel as f64, motion::SNAPPY);
        }
    }

    // ───────── Flow (Alt+Tab + three-finger left/right) ─────────

    /// `wins` in strip order; `anchor` = index of the current window; scroll starts there.
    fn open_flow(&mut self, wins: Vec<AppWindow>, anchor: usize) -> bool {
        if !self.begin(Mode::Flow, wins, win::monitor_under_cursor()) {
            return false;
        }
        self.anchor = anchor.min(self.cards.len() - 1);
        self.sel = self.anchor;
        self.scroll.snap(self.anchor as f64);
        self.flow.set_with(1.0, motion::SMOOTH);
        true
    }

    fn alt_show(&mut self) {
        let Some((wins, _)) = self.pending.take() else { return };
        win::kill_timer(TIMER_ALTTAB_SHOW);
        let sel = self.sel;
        if self.open_flow(wins, 0) {
            self.flow.set_with(1.0, motion::FLIGHT);
            self.sel = sel.min(self.cards.len() - 1);
            self.scroll.set_with(self.sel as f64, motion::SMOOTH);
        } else {
            self.mode = Mode::Idle;
        }
    }

    fn hotkey(&mut self, h: Hotkey) {
        crate::dlog(&format!("multitask hotkey {h:?} mode={:?} pending={} exiting={} cards={}", self.mode, self.pending.is_some(), self.exiting, self.cards.len()));
        match h {
            Hotkey::AltTabStart { shift } => {
                if self.mode == Mode::TaskView && !self.exiting {
                    return;
                }
                if self.mode != Mode::Idle {
                    self.teardown();
                }
                let wins = shell::mru();
                if wins.is_empty() {
                    return;
                }
                self.sel = if shift { wins.len() - 1 } else { 1.min(wins.len() - 1) };
                self.pending = Some((wins, Instant::now()));
                self.mode = Mode::Flow;
                win::set_timer(TIMER_ALTTAB_SHOW, QUICK_TAP_MS);
            }
            Hotkey::AltTabStep(n) if self.mode == Mode::Flow && !self.exiting => {
                if let Some((wins, _)) = &self.pending {
                    let len = wins.len() as i32;
                    self.sel = (self.sel as i32 + n).rem_euclid(len) as usize;
                    self.alt_show();
                } else {
                    self.step_sel(n);
                }
            }
            Hotkey::AltTabCommit if self.mode == Mode::Flow => {
                if let Some((wins, _)) = self.pending.take() {
                    // Quick tap: straight to the previous window, no UI.
                    win::kill_timer(TIMER_ALTTAB_SHOW);
                    self.mode = Mode::Idle;
                    if let Some(w) = wins.get(self.sel) {
                        event::action(event::Action::Activate(w.hwnd));
                    }
                } else if !self.exiting && !self.swipe.is_some_and(|s| s.axis == Axis::Horizontal) {
                    // (Fingers resting on the pad, or a swipe Flow ignores, must not keep the
                    // switcher open after Alt is released.)
                    let h = self.cards.get(self.sel).filter(|c| c.living()).map(|c| c.w.hwnd);
                    self.exit(h);
                }
            }
            Hotkey::AltTabCancel if self.mode == Mode::Flow => {
                if self.pending.is_some() {
                    self.teardown();
                } else {
                    self.exit(None);
                }
            }
            Hotkey::AltTabClose if self.mode == Mode::Flow && self.pending.is_none() && !self.exiting => {
                if self.sel < self.cards.len() && self.cards[self.sel].living() {
                    self.close_card(self.sel);
                }
            }
            Hotkey::WinTab => match self.mode {
                Mode::TaskView if !self.exiting => self.exit(None),
                Mode::Idle => self.open_task_view(true),
                _ => {}
            },
            _ => {}
        }
    }

    // ───────── Task View ─────────

    fn open_task_view(&mut self, animate: bool) {
        let mon = win::monitor_under_cursor();
        let mut wins: Vec<AppWindow> = shell::mru().into_iter().filter(|w| win::monitor_of(w.h()).handle == mon.handle).collect();
        let mut order: Vec<String> = Vec::new();
        for w in &wins {
            let k = app_key(w);
            if !order.contains(&k) {
                order.push(k);
            }
        }
        wins.sort_by_key(|w| order.iter().position(|k| *k == app_key(w)).unwrap_or(0));
        let fg = shell::foreground();
        if !self.begin(Mode::TaskView, wins, mon) {
            return;
        }
        // Organic stagger: windows near the pointer move first, far ones a touch later.
        let (cx, cy) = win::cursor_pos();
        let (cx, cy) = (cx as f64 - mon.rect.x, cy as f64 - mon.rect.y);
        let diag = (mon.rect.w.powi(2) + mon.rect.h.powi(2)).sqrt().max(1.0);
        for i in 0..self.cards.len() {
            let gs = i == 0 || app_key(&self.cards[i].w) != app_key(&self.cards[i - 1].w);
            let c = &mut self.cards[i];
            c.group_start = gs;
            let d = ((c.real.cx() - cx).powi(2) + (c.real.cy() - cy).powi(2)).sqrt() / diag;
            c.organic = SpringSpec { response: 0.26 + 0.10 * d.clamp(0.0, 1.0), damping: 0.86 };
            c.prog.spec = c.organic;
        }
        self.sel = self.cards.iter().position(|c| c.w.hwnd == fg).unwrap_or(0);
        self.relayout(true);
        if let Some(ov) = &self.ov {
            win::set_noactivate(ov.hwnd, false);
            win::force_foreground(ov.hwnd);
        }
        if animate {
            for c in &mut self.cards {
                c.prog.set_with(1.0, c.organic);
            }
        }
    }

    fn relayout(&mut self, snap: bool) {
        let m = self.mon.rect;
        let area = Rect::new(sd(64.0), sd(96.0), m.w - sd(128.0), m.h - sd(96.0) - sd(150.0));
        let live: Vec<usize> = (0..self.cards.len()).filter(|&i| self.cards[i].living()).collect();
        let aspects: Vec<f64> = live.iter().map(|&i| self.cards[i].aspect).collect();
        let rects = grid(&aspects, area, sd(32.0), sd(66.0), m.h * 0.46);
        for (k, &i) in live.iter().enumerate() {
            let c = &mut self.cards[i];
            if snap {
                c.layout.snap(rects[k]);
            } else {
                c.layout.set(rects[k]);
            }
            if let Some(hd) = &mut c.header {
                hd.title.set_max_w((rects[k].w - sd(64.0)).max(sd(40.0)) as f32);
            }
        }
    }

    fn move_focus(&mut self, dx: i32, dy: i32) {
        let Some(cur) = self.cards.get(self.sel).map(|c| c.layout.target()) else { return };
        let best = self
            .cards
            .iter()
            .enumerate()
            .filter(|(i, c)| *i != self.sel && c.living())
            .filter_map(|(i, c)| {
                let r = c.layout.target();
                let (ddx, ddy) = (r.cx() - cur.cx(), r.cy() - cur.cy());
                let ok = if dx != 0 { ddx.signum() == dx as f64 && ddx.abs() > 1.0 } else { ddy.signum() == dy as f64 && ddy.abs() > 1.0 };
                let cost = if dx != 0 { ddx.abs() + ddy.abs() * 3.0 } else { ddy.abs() + ddx.abs() * 0.5 };
                ok.then_some((i, cost))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((i, _)) = best {
            self.sel = i;
        }
    }

    fn mouse(&mut self, ev: MouseEv) {
        if self.exiting || self.mode == Mode::Idle || self.swipe.is_some() {
            return;
        }
        let (x, y) = (ev.x as f64, ev.y as f64);
        let hit = if ev.kind == MouseKind::Leave { None } else { self.cards.iter().position(|c| c.living() && c.hit_rect().contains(x, y)) };
        if self.mode == Mode::TaskView {
            if hit != self.hover {
                if let Some(o) = self.hover.and_then(|i| self.cards.get_mut(i)) {
                    o.lift.set(0.0);
                }
                if let Some(c) = hit.and_then(|i| self.cards.get_mut(i)) {
                    c.lift.set(1.0);
                }
                self.hover = hit;
            }
            if let Some(i) = self.hover {
                let consumed = self.cards[i].header.as_mut().map(|h| h.close.mouse(ev)).unwrap_or(false);
                if consumed {
                    if matches!(ev.kind, MouseKind::Up(Btn::Left)) {
                        self.close_card(i);
                    }
                    win::set_hand_cursor(true);
                    return;
                }
            }
        }
        win::set_hand_cursor(hit.is_some());
        match ev.kind {
            MouseKind::Down(Btn::Left) => self.pressed = Some(hit.unwrap_or(usize::MAX)),
            MouseKind::Up(Btn::Left) => {
                let p = self.pressed.take();
                match (p, hit) {
                    (Some(a), Some(b)) if a == b => {
                        self.sel = b;
                        self.exit(Some(self.cards[b].w.hwnd));
                    }
                    (Some(usize::MAX), None) => self.exit(None),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn key(&mut self, vk: u32) {
        if self.mode != Mode::TaskView || self.exiting {
            return;
        }
        match vk {
            0x1B => self.exit(None),
            0x0D => {
                let h = self.cards.get(self.sel).filter(|c| c.living()).map(|c| c.w.hwnd);
                self.exit(h);
            }
            0x25 => self.move_focus(-1, 0),
            0x27 => self.move_focus(1, 0),
            0x26 => self.move_focus(0, -1),
            0x28 => self.move_focus(0, 1),
            _ => {}
        }
        motion::request_frame();
    }

    // ───────── gestures ─────────

    fn gesture(&mut self, g: Gesture) {
        match g {
            Gesture::Start => {
                if self.exiting {
                    self.teardown();
                }
                self.fx.snap(0.0);
                self.fy.snap(0.0);
                self.swipe = Some(Swipe { axis: Axis::Undecided, from_tv: self.mode == Mode::TaskView, base: 0.0 });
            }
            Gesture::Move { dx, dy } => {
                let Some(mut sw) = self.swipe else { return };
                if sw.axis == Axis::Undecided {
                    let travel = dx.abs().max(dy.abs());
                    if travel < 0.015 {
                        return;
                    }
                    let axis = if dx.abs() > 1.2 * dy.abs() {
                        Axis::Horizontal
                    } else if dy.abs() > 1.2 * dx.abs() || travel > 0.06 {
                        Axis::Vertical
                    } else {
                        return; // diagonal: wait for a clearer intent
                    };
                    sw.axis = match (axis, self.mode) {
                        (Axis::Vertical, Mode::Idle) if dy < 0.0 => {
                            self.open_task_view(false);
                            if self.mode == Mode::TaskView { Axis::Vertical } else { Axis::Ignored }
                        }
                        (Axis::Vertical, Mode::TaskView) => Axis::Vertical,
                        (Axis::Horizontal, Mode::Idle) => {
                            // Strip: [least recent, current, recent…] so both directions go somewhere.
                            let mut mru = shell::mru();
                            if mru.len() < 2 {
                                Axis::Ignored
                            } else {
                                let anchor = if mru.len() >= 3 {
                                    let last = mru.pop().unwrap();
                                    mru.insert(0, last);
                                    1
                                } else {
                                    0
                                };
                                if self.open_flow(mru, anchor) {
                                    sw.base = self.anchor as f64;
                                    Axis::Horizontal
                                } else {
                                    Axis::Ignored
                                }
                            }
                        }
                        _ => Axis::Ignored,
                    };
                    // Start smoothing from where intent was recognised (no jump).
                    self.fx.snap(dx);
                    self.fy.snap(dy);
                    self.swipe = Some(sw);
                }
                self.fx.set_with(dx, FINGER);
                self.fy.set_with(dy, FINGER);
            }
            Gesture::End { vx, vy, .. } => {
                let Some(sw) = self.swipe.take() else { return };
                match sw.axis {
                    Axis::Vertical if self.mode == Mode::TaskView => {
                        let p = self.finger_progress(sw.from_tv);
                        let v = -vy * 2.4;
                        let target = if p + v * 0.18 > 0.5 { 1.0 } else { 0.0 };
                        for c in &mut self.cards {
                            c.prog.velocity = v;
                            c.prog.set_with(target, c.organic);
                        }
                        if target == 0.0 {
                            self.exit(None);
                        }
                    }
                    // (No cards: Alt+Tab took over mid-swipe and is still pending.)
                    Axis::Horizontal if self.mode == Mode::Flow && !self.cards.is_empty() => {
                        let v = -vx * CARDS_PER_PAD;
                        let hi = (self.cards.len() - 1) as f64;
                        let target = snap_target(self.scroll.value, v, 0.0, hi);
                        self.scroll.velocity = v;
                        self.scroll.set_with(target, motion::FLING);
                        let i = target as usize;
                        self.sel = i;
                        self.exit(Some(self.cards[i].w.hwnd));
                    }
                    _ => {}
                }
                motion::request_frame();
            }
        }
    }

    /// Task View progress from the smoothed finger (rubber-banded at both ends).
    fn finger_progress(&self, from_tv: bool) -> f64 {
        let p = if from_tv { 1.0 - self.fy.value * 2.4 } else { -self.fy.value * 2.4 };
        if p > 1.0 {
            1.0 + rubberband(p - 1.0, 0.25)
        } else if p < 0.0 {
            rubberband(p, 0.1)
        } else {
            p
        }
    }

    // ───────── frame ─────────

    fn tick_flow(&mut self) {
        let m = self.mon.rect;
        let p = self.flow.value.clamp(0.0, 1.05);
        let pc = p.min(1.0);
        // Strip geometry from live widths (dead cards collapse so the gap closes smoothly).
        self.widths.clear();
        self.widths.extend(self.cards.iter().map(|c| c.sw * c.alive.value.clamp(0.0, 1.0)));
        let gap = m.w * 0.03;
        strip_centers(&self.widths, gap, &mut self.centers);
        let u = unit(&self.centers, m.h * FLOW_H);
        let s = self.scroll.value;
        let xs = x_at(&self.centers, s, u);
        // The "home" card: the current window while browsing, the chosen one while landing.
        let home = match (self.exiting, self.chosen) {
            (true, Some(h)) => self.cards.iter().position(|c| c.w.hwnd == h),
            (true, None) | (false, _) => Some(self.anchor),
        };
        let focus = (s.round().clamp(0.0, (self.cards.len() - 1) as f64)) as usize;
        let mut focus_rect = Rect::default();
        for (i, c) in self.cards.iter_mut().enumerate() {
            let d = (self.centers[i] - xs) / u;
            let f = magnify(d);
            let sc = 0.8 + 0.2 * f;
            let cx = m.w / 2.0 + self.centers[i] - xs;
            let cy = m.h * 0.45 + (1.0 - f) * sd(28.0) - f * sd(10.0);
            let strip = Rect::centered(cx, cy, c.sw * sc, c.sh * sc);
            let strip_op = 0.65 + 0.35 * f;
            let rect = Rect::lerp(c.real, strip, p);
            let op = if Some(i) == home { lerp(1.0, strip_op, pc) } else { strip_op * pc };
            c.focus.set(if i == focus && !self.exiting { 1.0 } else { 0.0 });
            c.place(rect, op, 0.0);
            if i == focus {
                focus_rect = c.rect;
            }
        }
        self.chip(focus, focus_rect, remap01(p, 0.55, 1.0));
        if let Some(ov) = &self.ov {
            ov.backdrop.opacity(pc as f32);
            ov.dim.visual.opacity(pc as f32);
        }
        // Hand focus over just before the chosen card lands (the overlay still covers it).
        if self.exiting && !self.activated && p < 0.2 {
            self.activated = true;
            if let Some(h) = self.chosen.filter(|&h| h != self.prev_fg || shell::foreground() != h) {
                win::force_foreground(win::hwnd_of(h));
            }
        }
    }

    /// Glass capsule under the focused card: icon + app + title; dips and re-rises on change.
    fn chip(&mut self, i: usize, r: Rect, vis: f64) {
        let Some(c) = self.cards.get(i) else { return };
        let key = (c.w.hwnd, c.icon_loaded);
        let Some(ov) = &mut self.ov else { return };
        if self.chip_for != Some(key) {
            if self.chip_for.map(|k| k.0) != Some(key.0) {
                self.chip_t.snap(0.35);
                self.chip_t.set(1.0);
                ov.chip_app.set_text(&app_label(&c.w));
                ov.chip_title.set_text(&c.w.title);
            }
            ov.chip_icon.set_image(c.icon_src.as_ref(), s(40.0), s(40.0));
            self.chip_for = Some(key);
        }
        let (isz, pad, gap) = (sd(22.0), sd(12.0), sd(8.0));
        let (aw, tw) = (ov.chip_app.w as f64, ov.chip_title.w as f64);
        let w = pad * 2.0 + isz + gap + aw + gap + tw;
        let h = sd(40.0);
        let t = self.chip_t.value;
        let x = r.cx() - w / 2.0;
        let y = r.bottom() + sd(22.0) + (1.0 - t) * sd(6.0);
        ov.chip.set(Rect::new(x, y, w, h), h / 2.0);
        ov.chip.set_opacity((vis * t.clamp(0.0, 1.0)) as f32);
        let cy = y + h / 2.0;
        let o = (vis * t.clamp(0.0, 1.0)) as f32;
        ov.chip_icon.frame((x + pad) as f32, (cy - isz / 2.0) as f32, isz as f32, isz as f32, 0.0);
        ov.chip_icon.visual.opacity(o);
        ov.chip_app.pos((x + pad + isz + gap) as f32, (cy - ov.chip_app.h as f64 / 2.0) as f32);
        ov.chip_app.visual.opacity(o);
        ov.chip_title.pos((x + pad + isz + gap + aw + gap) as f32, (cy - ov.chip_title.h as f64 / 2.0) as f32);
        ov.chip_title.visual.opacity(o * 0.75);
    }

    fn tick_task_view(&mut self) {
        // While a finger drives Task View, every card chases the smoothed finger on a quick
        // spring; on release each settles on its own organic spring carrying the velocity.
        if let Some(sw) = self.swipe.filter(|s| s.axis == Axis::Vertical) {
            let p = self.finger_progress(sw.from_tv);
            for c in &mut self.cards {
                c.prog.set_with(p, SpringSpec { response: c.organic.response * 0.45, damping: 1.0 });
            }
        }
        let (sel, exiting) = (self.sel, self.exiting);
        let mut sum = 0.0;
        for (i, c) in self.cards.iter_mut().enumerate() {
            let p = c.prog.value;
            sum += p.clamp(0.0, 1.0);
            c.focus.set(if i == sel && !exiting { 1.0 } else { 0.0 });
            let rect = Rect::lerp(c.real, c.layout.get(), p.min(1.12));
            let op = if c.min { p.clamp(0.0, 1.0) } else { 1.0 };
            c.place(rect, op, remap01(p, 0.55, 1.0));
        }
        let bg = (sum / self.cards.len().max(1) as f64) as f32;
        if let Some(ov) = &self.ov {
            ov.backdrop.opacity(bg);
            ov.dim.visual.opacity(bg);
        }
        if self.exiting && !self.activated {
            if let Some(h) = self.chosen {
                if self.cards.iter().find(|c| c.w.hwnd == h).map(|c| c.prog.value < 0.25).unwrap_or(true) {
                    self.activated = true;
                    win::force_foreground(win::hwnd_of(h));
                }
            }
        }
    }
}

impl Plugin for Multitask {
    fn name(&self) -> &'static str {
        "multitask"
    }

    fn init(&mut self) {
        let id = win::new_id();
        let Ok(hwnd) = win::create(win::WinCfg { id, ..Default::default() }, "LumiBar Multitasking") else { return };
        let Ok(interop) = comp().cast::<ICompositorDesktopInterop>() else { return };
        let Ok(target) = (unsafe { interop.CreateDesktopWindowTarget(hwnd, true) }) else { return };
        let root = container();
        let _ = target.SetRoot(&root);
        let backdrop = sprite();
        if let Ok(b) = comp().CreateHostBackdropBrush() {
            let _ = backdrop.SetBrush(&b);
        }
        let p = palette();
        let dim = Fill::new(p.dim);
        let layer = container();
        add(&root, &backdrop);
        add(&root, &dim.visual);
        add(&root, &layer);
        let chip = Glass::new(true, s(20.0));
        let chip_icon = Img::new();
        let chip_app = Label::new("", Font::semibold(13.0), p.text, s(220.0));
        let chip_title = Label::new("", Font::text(12.5), p.text, s(420.0));
        add(&root, &chip.root);
        add(&root, &chip_icon.visual);
        add(&root, &chip_app.visual);
        add(&root, &chip_title.visual);
        chip.set_opacity(0.0);
        let Ok(shadow) = Shadow::new(s(12.0), s(34.0), s(14.0), 0.6) else { return };
        self.ov = Some(Ov { id, hwnd, _target: target, backdrop, dim, layer, shadow, chip, chip_icon, chip_app, chip_title });
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Hotkey(h) => self.hotkey(*h),
            Event::Timer(TIMER_ALTTAB_SHOW) => {
                if self.mode == Mode::Flow && self.pending.is_some() {
                    self.alt_show();
                }
            }
            Event::Mouse { win, ev } if *win == self.ov_id() => self.mouse(*ev),
            Event::Key { win, vk, down: true } if *win == self.ov_id() => self.key(*vk),
            Event::Activate { win, active: false } if *win == self.ov_id() => {
                if self.mode == Mode::TaskView && self.swipe.is_none() {
                    self.exit(None);
                }
            }
            // Never drop an End: an in-flight gesture must always resolve.
            Event::Gesture(g) => {
                if crate::theme::settings().gestures || self.swipe.is_some() {
                    self.gesture(*g);
                }
            }
            Event::Shell(ShellEv::Gone(h)) if self.mode != Mode::Idle => {
                if let Some(i) = self.cards.iter().position(|c| c.w.hwnd == *h && c.living()) {
                    self.cards[i].alive.set(0.0);
                    self.cards[i].thumb = None;
                    if !self.exiting {
                        self.after_removal(i);
                    }
                }
            }
            Event::ThemeChanged => {
                let p = palette();
                if let Some(ov) = &mut self.ov {
                    ov.dim.set_color(p.dim);
                    ov.chip.apply_theme();
                    ov.chip_app.set_color(p.text);
                    ov.chip_title.set_color(p.text);
                }
            }
            _ => {}
        }
    }

    fn tick(&mut self, dt: f64) -> bool {
        if self.mode == Mode::Idle || self.pending.is_some() {
            return false;
        }
        self.frames += 1;
        let mut m = self.fx.step(dt);
        m |= self.fy.step(dt);
        // While a finger scrolls the strip, the strip *is* the smoothed finger.
        if let Some(sw) = self.swipe.filter(|s| s.axis == Axis::Horizontal && self.mode == Mode::Flow) {
            let hi = (self.cards.len() - 1) as f64;
            let pos = sw.base - self.fx.value * CARDS_PER_PAD;
            let pos = if pos > hi { hi + rubberband(pos - hi, 0.4) } else if pos < 0.0 { rubberband(pos, 0.4) } else { pos };
            self.scroll.snap(pos);
        }
        m |= self.flow.step(dt);
        m |= self.scroll.step(dt);
        m |= self.chip_t.step(dt);
        for c in &mut self.cards {
            m |= c.layout.step(dt);
            m |= c.prog.step(dt);
            m |= c.alive.step(dt);
            m |= c.lift.step(dt);
            m |= c.focus.step(dt);
            if let Some(h) = &mut c.header {
                m |= h.close.tick(dt);
            }
        }
        // Deferred icons: one per frame, never on the gesture's first frame.
        if self.frames > 1 {
            if let Some(c) = self.cards.iter_mut().find(|c| !c.icon_loaded) {
                c.load_icon();
                m = true;
            }
        }
        match self.mode {
            Mode::Flow => self.tick_flow(),
            Mode::TaskView => self.tick_task_view(),
            Mode::Idle => {}
        }
        if self.exiting && !m {
            self.teardown();
            return false;
        }
        m
    }

    fn shutdown(&mut self) {
        self.teardown();
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Multitask {
        ov: None,
        mode: Mode::Idle,
        cards: Vec::new(),
        mon: win::primary_monitor(),
        flow: Spring::new(0.0, motion::SMOOTH),
        scroll: Spring::new(0.0, motion::SNAPPY),
        anchor: 0,
        sel: 0,
        chip_for: None,
        chip_t: Spring::new(1.0, motion::SNAPPY),
        fx: Spring::new(0.0, FINGER),
        fy: Spring::new(0.0, FINGER),
        pending: None,
        exiting: false,
        chosen: None,
        activated: false,
        prev_fg: 0,
        hover: None,
        pressed: None,
        swipe: None,
        frames: 0,
        widths: Vec::new(),
        centers: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_fits_area_without_overlap() {
        let area = Rect::new(0.0, 0.0, 1600.0, 900.0);
        let aspects = [1.6, 1.33, 2.2, 0.8, 1.0, 1.77, 1.5];
        let r = grid(&aspects, area, 20.0, 40.0, 500.0);
        for (i, a) in r.iter().enumerate() {
            assert!(a.x >= area.x - 0.5 && a.right() <= area.right() + 0.5 && a.y >= -0.5 && a.bottom() <= area.bottom() + 0.5, "{a:?}");
            assert!((a.w / a.h - aspects[i]).abs() < 1e-6);
            for b in &r[i + 1..] {
                let overlap = a.x < b.right() && b.x < a.right() && a.y < b.bottom() && b.y < a.bottom();
                assert!(!overlap);
            }
        }
        assert!(pack(&aspects, 100.0, 10_000.0, 10.0).iter().all(|row| row.len() <= 4));
    }

    #[test]
    fn flow_strip_snap_and_projection() {
        let mut c = Vec::new();
        strip_centers(&[100.0, 200.0, 100.0], 10.0, &mut c);
        assert_eq!(c, vec![0.0, 160.0, 320.0]);
        let u = unit(&c, 1.0);
        assert_eq!(u, 160.0);
        assert_eq!(x_at(&c, 0.5, u), 80.0);
        assert_eq!(x_at(&c, -0.5, u), -80.0); // extrapolates past the ends (rubber band)
        // A slow nudge stays put, a flick carries to the next card, range is respected.
        assert_eq!(snap_target(1.2, 0.0, 0.0, 2.0), 1.0);
        assert_eq!(snap_target(1.2, 2.0, 0.0, 2.0), 2.0);
        assert_eq!(snap_target(1.9, 9.0, 0.0, 2.0), 2.0);
        assert_eq!(snap_target(0.1, -9.0, 0.0, 2.0), 0.0);
        assert!((magnify(0.0) - 1.0).abs() < 1e-12 && magnify(1.5) < 1e-12 && magnify(0.75) > 0.4);
    }
}
