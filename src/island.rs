//! Dynamic Island â€” the morphing capsule at the heart of the dock.
//!
//! Plugins publish `Activity`s (music, download, clipboard, batteryâ€¦). The highest-priority
//! activity owns the capsule. Changing owner is one continuous gesture:
//! the capsule compresses, the old content shrinks away, the capsule morphs to the new
//! width, and the new content expands in and settles. Clicking opens its expanded view as a
//! sheet that grows out of the capsule.

use std::cell::RefCell;
use std::rc::Rc;

use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::UI::Color;
use windows::UI::Composition::{ContainerVisual, Visual};

use crate::event::{Btn, MouseEv, MouseKind};
use crate::gfx::*;
use crate::motion::{self, Rect, Spring};
use crate::theme::palette;
use crate::ui::{self, Fill, Label, View, ViewRc};

pub struct Activity {
    /// Unique key; showing an activity with an existing key replaces it in place.
    pub key: String,
    /// Higher wins. Conventions: clock 0, live media 20, live progress 30, transient 50, alerts 80.
    pub priority: i32,
    /// Compact content shown inside the capsule (its height should fit `island::content_height()`).
    pub view: ViewRc,
    /// Builds the expanded view (shown in a sheet growing from the capsule) on click.
    pub expanded: Option<Rc<dyn Fn() -> ViewRc>>,
    /// Auto-dismiss after this many seconds (transient activities).
    pub duration: Option<f64>,
    /// Called on click when there is no expanded view.
    pub on_click: Option<Rc<dyn Fn()>>,
}

enum Cmd {
    Show(Activity),
    Hide(String),
}

thread_local! {
    static CMDS: RefCell<Vec<Cmd>> = const { RefCell::new(Vec::new()) };
    /// Sources currently asking for quiet (e.g. "focus", "meeting").
    static QUIET: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    static CLOCK_CLICK: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
    /// 0 = cool, 1 = running hot (plugins::heat). Tints the capsule amber, then red.
    static HEAT: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
}

/// How hot the PC runs, 0..1 (UI thread). The capsule eases toward the new tint.
pub fn set_heat(t: f64) {
    HEAT.with(|h| h.set(t.clamp(0.0, 1.0)));
    motion::request_frame();
}

const HEAT_AMBER: Color = rgba(255, 159, 10, 255);
const HEAT_RED: Color = rgba(255, 69, 58, 255);

/// Do Not Disturb: while on, transient activities below alert priority (80) are dropped.
/// Quiet on behalf of source; the island stays quiet while any source asks for it.
pub fn set_quiet_for(source: &'static str, on: bool) {
    QUIET.with(|q| {
        let mut q = q.borrow_mut();
        q.retain(|s| *s != source);
        if on {
            q.push(source);
        }
    });
}

/// Is any source (focus, meeting/fullscreen/mic) asking for quiet?
pub fn is_quiet() -> bool {
    QUIET.with(|q| !q.borrow().is_empty())
}

pub fn set_quiet(on: bool) {
    set_quiet_for("focus", on);
}

/// What clicking the idle clock capsule does while the Settings board isn't served.
pub fn set_clock_click(f: Rc<dyn Fn()>) {
    CLOCK_CLICK.with(|c| *c.borrow_mut() = Some(f));
}

/// Publish or replace an activity (UI thread).
pub fn show(a: Activity) {
    if a.duration.is_some() && a.priority < 80 && is_quiet() {
        return;
    }
    CMDS.with(|c| c.borrow_mut().push(Cmd::Show(a)));
    motion::request_frame();
}
/// Remove an activity by key.
pub fn hide(key: &str) {
    CMDS.with(|c| c.borrow_mut().push(Cmd::Hide(key.to_string())));
    motion::request_frame();
}

/// Activities that echo the user's own keystroke (they already know): never pop the dock.
const NO_PEEK: [&str; 4] = ["clipboard", "copied-answer", "snippet", "volume"];

/// Should a freshly shown activity (new key, or new content for its key) bring a tucked-away
/// dock up for a moment? Live media / progress (< 40) and own-action echoes don't; while quiet
/// (focus, meeting, fullscreen) or the mic is live, only alerts (>= 80) do.
pub fn should_peek(key: &str, priority: i32, hush: bool) -> bool {
    priority >= 40 && !NO_PEEK.contains(&key) && (!hush || priority >= 80)
}

/// Height (px) available to compact views inside the capsule.
pub fn content_height() -> f32 {
    let st = crate::theme::settings();
    s(st.icon_size * 0.8 - 10.0)
}

struct Live {
    a: Activity,
    expires: Option<std::time::Instant>,
}

struct Leaving {
    view: ViewRc,
    t: Spring,
    /// Scroll direction it leaves in (0 = shrink in place, 1 = up and away, -1 = down).
    dir: f32,
}

/// Resting the pointer this long on an activity opens its expanded view.
const REST_OPEN_S: f64 = 0.6;

pub struct Island {
    pub root: ContainerVisual,
    capsule: Fill,
    content: ContainerVisual,
    content_clip: RoundClip,
    acts: Vec<Live>,
    pub(crate) current: Option<String>,
    /// Wraps capsule + content; plugins may animate its Scale (center kept at the middle).
    pub(crate) breath: ContainerVisual,
    current_view: Option<ViewRc>,
    leaving: Vec<Leaving>,
    /// The time, kept visible at the right edge while an activity owns the capsule.
    tail: TimeTail,
    /// 0 = clock owns the capsule (no tail), 1 = tail shown.
    tail_t: Spring,
    width: Spring,
    reveal: Spring,
    squish: Spring,
    hover: Spring,
    heat: Spring,
    /// Page dots in a gutter at the left edge, one per live activity, once more than one runs;
    /// a brighter thumb glides to the one showing.
    dots: Vec<Fill>,
    thumb: Fill,
    thumb_at: Spring,
    /// 0 = no gutter, 1 = dot gutter open.
    gutter: Spring,
    /// Scroll direction the current content arrived in (see `Leaving::dir`).
    slide: f32,
    wheel_at: std::time::Instant,
    last_step: std::time::Instant,
    /// A touchpad swipe already stepped: ignore the rest of it (and its inertia).
    wheel_spent: bool,
    /// The activity the user scrolled to; it keeps the capsule until it ends, an alert (>= 80)
    /// arrives, or a new activity starts.
    pinned: Option<String>,
    /// Wheel notches not yet turned into a step (touchpads send fractions).
    wheel: f32,
    pub rect: Rect,
    hovered: bool,
    down: bool,
    /// Resting on an activity that has an expanded view: since when, and whether it opened.
    rest: Option<std::time::Instant>,
    rest_opened: bool,
    /// The open request came from resting, not a click: it never closes an open view.
    pub open_by_rest: bool,
    /// Set when a click wants the expanded view: (key, builder).
    pub open_request: Option<(String, Rc<dyn Fn() -> ViewRc>)>,
    pub last_moving: bool,
    /// An activity just appeared (or changed content) and now owns the capsule:
    /// (key, priority, duration, view). The dock takes it to decide whether to peek.
    pub fresh: Option<(String, i32, Option<f64>, ViewRc)>,
}

impl Island {
    pub fn new() -> Island {
        let root = container();
        let breath = container();
        add(&root, &breath);
        let capsule = Fill::new(palette().inner);
        add(&breath, &capsule.visual);
        let content = container();
        let content_clip = RoundClip::attach(&content);
        add(&breath, &content);
        let tail = TimeTail::new(&breath);
        let thumb = Fill::new(palette().text);
        add(&breath, &thumb.visual);
        let mut isl = Island {
            root,
            capsule,
            content,
            content_clip,
            acts: Vec::new(),
            current: None,
            breath,
            current_view: None,
            leaving: Vec::new(),
            tail,
            tail_t: Spring::new(0.0, motion::MORPH),
            width: Spring::px(s(120.0) as f64, motion::MORPH),
            reveal: Spring::new(0.0, motion::BOUNCY),
            squish: Spring::new(1.0, motion::BOUNCY),
            hover: Spring::new(0.0, motion::SNAPPY),
            heat: Spring::new(0.0, motion::GENTLE),
            dots: Vec::new(),
            thumb,
            thumb_at: Spring::new(0.0, motion::SNAPPY),
            gutter: Spring::new(0.0, motion::MORPH),
            slide: 0.0,
            wheel_at: std::time::Instant::now(),
            last_step: std::time::Instant::now(),
            wheel_spent: false,
            pinned: None,
            wheel: 0.0,
            rect: Rect::default(),
            hovered: false,
            down: false,
            rest: None,
            rest_opened: false,
            open_by_rest: false,
            open_request: None,
            last_moving: false,
            fresh: None,
        };
        let clock = ui::view(Clock::new());
        // The resting capsule opens Focus & workspaces (the dashboard is a button in there).
        let click: Rc<dyn Fn()> = Rc::new(|| {
            if let Some(f) = CLOCK_CLICK.with(|c| c.borrow().clone()) {
                f();
            }
        });
        isl.apply(Cmd::Show(Activity { key: "clock".into(), priority: 0, view: clock, expanded: None, duration: None, on_click: Some(click) }));
        isl
    }

    /// Current capsule width in px (the dock lays out around it).
    pub fn width(&self) -> f64 {
        self.width.value
    }

    fn apply(&mut self, c: Cmd) {
        match c {
            Cmd::Show(a) => {
                let fresh = (a.key.clone(), a.priority, a.duration, a.view.clone());
                let new_content = !self.acts.iter().any(|l| l.a.key == a.key && Rc::ptr_eq(&l.a.view, &a.view));
                let expires = a.duration.map(|d| std::time::Instant::now() + std::time::Duration::from_secs_f64(d));
                // A fresh alert (new content at 80+) interrupts even if you'd scrolled away.
                if new_content && a.priority >= 80 {
                    self.pinned = None;
                }
                if let Some(l) = self.acts.iter_mut().find(|l| l.a.key == a.key) {
                    let same_view = Rc::ptr_eq(&l.a.view, &a.view);
                    if !same_view && self.current.as_deref() == Some(a.key.as_str()) {
                        // Replace content in place with a quick crossfade.
                        let old = l.a.view.clone();
                        self.leaving.push(Leaving { view: old, t: Spring::new(1.0, motion::SNAPPY), dir: 0.0 });
                        attach(&self.content, &mut self.leaving, &a.view);
                        self.current_view = Some(a.view.clone());
                        self.reveal.snap(0.6);
                        self.reveal.set(1.0);
                    }
                    l.a = a;
                    l.expires = expires;
                    if self.current.as_deref() == Some(l.a.key.as_str()) && l.a.duration.is_some() {
                        self.squish.kick(-1.6);
                    }
                } else {
                    self.pinned = None; // something new started: let priority pick again
                    self.acts.push(Live { a, expires });
                }
                self.choose();
                if new_content && self.current.as_deref() == Some(fresh.0.as_str()) {
                    self.fresh = Some(fresh);
                }
                return;
            }
            Cmd::Hide(k) => {
                if k != "clock" {
                    self.acts.retain(|l| l.a.key != k);
                }
            }
        }
        self.choose();
    }

    fn choose(&mut self) {
        self.choose_dir(0);
    }

    /// `dir` != 0: the user scrolled, so the content rolls vertically like a wheel instead of
    /// the squish-and-pop used when something new arrives.
    fn choose_dir(&mut self, dir: i32) {
        let top = self.acts.iter().max_by_key(|l| l.a.priority).map(|l| (l.a.key.as_str(), l.a.priority));
        let pin = self.pinned.as_ref().and_then(|k| self.acts.iter().find(|l| &l.a.key == k)).map(|l| (l.a.key.as_str(), l.a.priority));
        let (best, keep) = pick(pin, top);
        if !keep {
            self.pinned = None;
        }
        if best == self.current {
            return;
        }
        // Old content leaves: compress + fade (or rolls away when scrolled).
        let dirf = dir.signum() as f32;
        if let Some(v) = self.current_view.take() {
            self.leaving.push(Leaving { view: v, t: Spring::new(1.0, motion::SNAPPY), dir: dirf });
        }
        self.current = best;
        if let Some(v) = self.cur().map(|l| l.a.view.clone()) {
            attach(&self.content, &mut self.leaving, &v);
            v.borrow().root().opacity(0.0);
            self.current_view = Some(v);
        }
        self.slide = dirf;
        self.reveal.snap(0.0);
        if dir == 0 {
            // Compress -> expand -> settle.
            self.squish.kick(-2.2);
            self.reveal.set_with(1.0, motion::BOUNCY);
        } else {
            self.reveal.set_with(1.0, motion::SMOOTH);
        }
    }


    /// The click action of a live activity (the fullscreen alert card runs it too).
    pub fn on_click_for(&self, key: &str) -> Option<Rc<dyn Fn()>> {
        self.acts.iter().find(|l| l.a.key == key).and_then(|l| l.a.on_click.clone())
    }

    /// Live activities in scroll order (highest priority first). The clock only counts alone.
    fn order(&self) -> Vec<String> {
        let mut v: Vec<&Live> = self.acts.iter().filter(|l| l.a.key != "clock").collect();
        v.sort_by_key(|l| -l.a.priority); // stable: equal priorities keep arrival order
        v.into_iter().map(|l| l.a.key.clone()).collect()
    }

    /// Scroll over the capsule: show the next (`dir` 1) or previous (-1) live activity.
    fn scroll(&mut self, dir: i32) {
        let order = self.order();
        if let Some(k) = cycle(&order, self.current.as_deref(), dir) {
            if Some(k.as_str()) != self.current.as_deref() {
                self.pinned = Some(k.clone());
                self.choose_dir(dir);
            }
        }
    }

    /// Wheel over the capsule. A mouse notch is one step; a touchpad swipe (small deltas) is
    /// one step however long it runs, so its inertia can't fling through every activity.
    fn wheel(&mut self, d: f32) {
        let now = std::time::Instant::now();
        if now.duration_since(self.wheel_at).as_millis() > 300 {
            self.wheel = 0.0;
            self.wheel_spent = false;
        }
        self.wheel_at = now;
        let notch = d.abs() >= 1.0;
        if notch {
            if now.duration_since(self.last_step).as_millis() < 400 {
                return; // keep each roll readable on a fast spin
            }
        } else {
            if self.wheel_spent {
                return;
            }
            self.wheel += d;
            if self.wheel.abs() < 1.5 {
                return;
            }
            self.wheel_spent = true;
        }
        let up = if notch { d > 0.0 } else { self.wheel > 0.0 };
        self.wheel = 0.0;
        self.last_step = now;
        self.scroll(if up { -1 } else { 1 });
    }

    /// Width of the dot gutter while it is open.
    fn gutter_w() -> f32 {
        s(12.0)
    }

    /// Content x for a view `vw` wide in a capsule `w` wide: centred in what's left once the
    /// time tail (right) and the dot gutter (left) take their share.
    fn content_x(&self, w: f32, vw: f32) -> f32 {
        let g = Self::gutter_w() * self.gutter.f().clamp(0.0, 1.0);
        tail_layout(w - g, pad(), vw, self.tail.width(), self.tail_t.f().clamp(0.0, 1.0)).0 + g
    }

    fn place_dots(&mut self, h: f32) {
        let order = self.order();
        let n = order.len().min(MAX_DOTS);
        let p = palette();
        while self.dots.len() < n {
            let d = Fill::new(p.text);
            add(&self.breath, &d.visual);
            self.dots.push(d);
        }
        let g = self.gutter.f().clamp(0.0, 1.0);
        let (d, gap) = (s(4.0), s(3.0));
        let x = ((pad() + Self::gutter_w() * g - d) / 2.0).round();
        let y0 = (h - (n as f32 * d + n.saturating_sub(1) as f32 * gap)) / 2.0;
        for (i, dot) in self.dots.iter_mut().enumerate() {
            dot.set_color(p.text);
            dot.frame(x, (y0 + i as f32 * (d + gap)).round(), d, d, d / 2.0);
            dot.visual.opacity(if i < n { 0.26 * g } else { 0.0 });
        }
        self.thumb.set_color(p.text);
        self.thumb.frame(x, y0 + self.thumb_at.f() * (d + gap), d, d, d / 2.0);
        self.thumb.visual.opacity(0.92 * g);
    }

    fn cur(&self) -> Option<&Live> {
        let k = self.current.as_ref()?;
        self.acts.iter().find(|l| &l.a.key == k)
    }

    /// Dock positions the capsule (px, dock-window coordinates).
    pub fn place(&mut self, r: Rect) {
        self.rect = r;
        let (w, h) = (r.w as f32, r.h as f32);
        self.root.frame(r.x as f32, r.y as f32, w, h);
        let sq = self.squish.f();
        // Squish: horizontally stretch / vertically compress slightly around center.
        let sx = 1.0 + (1.0 - sq) * 0.35;
        let sy = sq;
        self.root.scale_xy(sx, sy, w / 2.0, h / 2.0);
        self.breath.frame(0.0, 0.0, w, h);
        let _ = self.breath.vis().SetCenterPoint(v3(w / 2.0, h / 2.0));
        self.capsule.frame(0.0, 0.0, w, h, h / 2.0);
        self.content.frame(0.0, 0.0, w, h);
        self.content_clip.set(0.0, 0.0, w, h, h / 2.0);
        self.place_dots(h);
        let rev = self.reveal.f().clamp(0.0, 1.2);
        let tail_t = self.tail_t.f().clamp(0.0, 1.0);
        self.tail.place(tail_layout(w, pad(), 0.0, self.tail.width(), tail_t).1, h, tail_t);
        let roll = h * 0.6; // how far content rolls when scrolled
        if let Some(l) = self.cur() {
            let v = l.a.view.borrow();
            let (vw, vh) = v.size();
            let root = v.root();
            let r1 = rev.min(1.0);
            let dy = (1.0 - r1) * self.slide * roll;
            root.pos(self.content_x(w, vw).round(), ((h - vh) / 2.0 + dy).round());
            root.opacity(r1);
            let k = if self.slide == 0.0 { 0.86 + 0.14 * rev } else { 0.94 + 0.06 * r1 };
            root.scale_about(k, vw / 2.0, vh / 2.0);
        }
        for l in &self.leaving {
            let v = l.view.borrow();
            let (vw, vh) = v.size();
            let root = v.root();
            let t = l.t.f().clamp(0.0, 1.0);
            let dy = -(1.0 - t) * l.dir * roll;
            root.pos(self.content_x(w, vw).round(), ((h - vh) / 2.0 + dy).round());
            root.opacity(t * t);
            let k = if l.dir == 0.0 { 0.8 + 0.2 * t } else { 0.94 + 0.06 * t };
            root.scale_about(k, vw / 2.0, vh / 2.0);
        }
    }

    pub fn tick(&mut self, dt: f64) -> bool {
        let cmds: Vec<Cmd> = CMDS.with(|c| c.borrow_mut().drain(..).collect());
        for c in cmds {
            self.apply(c);
        }
        // Resting on the island opens its expanded view, as a click would.
        let mut resting = false;
        if let Some(t) = self.rest.filter(|_| !self.rest_opened && !self.down) {
            if t.elapsed().as_secs_f64() >= REST_OPEN_S {
                if let Some(l) = self.cur() {
                    if let Some(b) = &l.a.expanded {
                        self.open_request = Some((l.a.key.clone(), b.clone()));
                        self.open_by_rest = true;
                    }
                }
                self.rest_opened = true;
            } else {
                resting = true;
            }
        }
        // Expire transients. The pointer on one holds it: it leaves 2 s after the pointer does.
        let now = std::time::Instant::now();
        if self.hovered {
            let hold = now + std::time::Duration::from_secs(2);
            for l in self.acts.iter_mut().filter(|l| self.current.as_deref() == Some(l.a.key.as_str())) {
                if let Some(e) = &mut l.expires {
                    *e = (*e).max(hold);
                }
            }
        }
        let before = self.acts.len();
        self.acts.retain(|l| l.expires.map(|e| e > now).unwrap_or(true));
        if self.acts.len() != before {
            self.choose();
        }
        let mut moving = false;
        let tail_on = self.current.as_deref().is_some_and(|k| k != "clock");
        if tail_on {
            self.tail.refresh(); // redraws only when the minute turned
        }
        self.tail_t.set(tail_on as u8 as f64);
        if let Some(v) = self.current_view.clone() {
            let (vw, _) = v.borrow().size();
            let order = self.order();
            let many = order.len() >= 2;
            self.gutter.set(many as u8 as f64);
            if let Some(i) = self.current.as_ref().and_then(|c| order.iter().position(|k| k == c)) {
                self.thumb_at.set(i.min(MAX_DOTS - 1) as f64);
            }
            let g = if many { Self::gutter_w() } else { 0.0 };
            self.width.set((capsule_width(vw, pad(), self.tail.width(), tail_on) + g) as f64);
            moving |= v.borrow_mut().tick(dt);
        }
        moving |= self.tail_t.step(dt);
        moving |= self.gutter.step(dt);
        moving |= self.thumb_at.step(dt);
        moving |= self.width.step(dt);
        moving |= self.reveal.step(dt);
        moving |= self.squish.step(dt);
        self.heat.set(HEAT.with(|h| h.get()));
        let (hv, ht) = (self.hover.step(dt), self.heat.step(dt));
        if hv || ht {
            moving = true;
            self.capsule.set_color(self.capsule_color());
        }
        let mut gone = Vec::new();
        for (i, l) in self.leaving.iter_mut().enumerate() {
            l.t.set(0.0);
            if l.t.step(dt) {
                moving = true;
            } else {
                gone.push(i);
            }
        }
        for i in gone.into_iter().rev() {
            let l = self.leaving.remove(i);
            remove(&self.content, &l.view.borrow().root());
        }
        // Transients keep frames alive so expiry is noticed even without other motion.
        // Expiry is wall-clock: once settled, sleep until the next transient ends (a timer,
        // not 144 Hz frames).
        if let Some(next) = self.acts.iter().filter_map(|l| l.expires).min() {
            let ms = next.saturating_duration_since(now).as_millis() as u32;
            crate::win::set_timer(TIMER_EXPIRE, ms.max(15));
        }
        let busy = moving || resting; // keep frames coming until the rest opens the view
        self.last_moving = busy;
        busy
    }

    /// Mouse in island-local px.
    pub fn mouse(&mut self, ev: MouseEv) -> bool {
        let inside = ev.x >= 0.0 && ev.y >= 0.0 && (ev.x as f64) < self.rect.w && (ev.y as f64) < self.rect.h && ev.kind != MouseKind::Leave;
        // Only an activity that does something on click glows, squishes and takes the hand
        // cursor (the volume HUD, "Copied", progress notesâ€¦ are read-only).
        let clickable = self.cur().is_some_and(|l| l.a.expanded.is_some() || (l.a.on_click.is_some() && (l.a.key != "clock" || crate::plugins::board::api::url().is_some() || CLOCK_CLICK.with(|c| c.borrow().is_some()))));
        let live = inside && clickable;
        if live != self.hovered {
            self.hovered = live;
            self.hover.set(if live { 1.0 } else { 0.0 });
        }
        let expands = inside && self.cur().is_some_and(|l| l.a.expanded.is_some());
        if !expands {
            self.rest = None;
            self.rest_opened = false;
        } else if self.rest.is_none() && !self.rest_opened {
            self.rest = Some(std::time::Instant::now());
            crate::motion::request_frame();
        }
        if matches!(ev.kind, MouseKind::Down(_)) {
            self.rest_opened = true; // a press decides by itself
        }
        // Scroll flips through what's running (media, Claude, heat...). Checked before the
        // compact view, which may swallow every event over it (media does).
        if let MouseKind::Wheel(d) = ev.kind {
            if inside && self.order().len() >= 2 {
                self.wheel(d);
                return true;
            }
        }
        // Compact views get first refusal (e.g. inline play/pause).
        if let Some(l) = self.cur() {
            let v = l.a.view.clone();
            let (vw, vh) = v.borrow().size();
            let ox = self.content_x(self.rect.w as f32, vw);
            let oy = (self.rect.h as f32 - vh) / 2.0;
            if v.borrow_mut().mouse(ev.local(ox, oy)) {
                return true;
            }
        }
        match ev.kind {
            MouseKind::Down(Btn::Left) if live => {
                self.down = true;
                self.squish.set_with(0.9, motion::PRESS);
                true
            }
            MouseKind::Up(Btn::Left) if self.down => {
                self.down = false;
                self.squish.set_with(1.0, motion::BOUNCY);
                if inside {
                    if let Some(l) = self.cur() {
                        if let Some(b) = &l.a.expanded {
                            self.open_request = Some((l.a.key.clone(), b.clone()));
                            self.open_by_rest = false;
                        } else if let Some(c) = &l.a.on_click {
                            c();
                        }
                    }
                }
                true
            }
            MouseKind::Leave => {
                if self.down {
                    self.down = false;
                    self.squish.set_with(1.0, motion::BOUNCY);
                }
                false
            }
            // Right-click on the island stays the island's (never the pill's settings shortcut).
            MouseKind::Up(Btn::Right) => inside,
            _ => live,
        }
    }

    /// Rest / hover tint, warmed toward amber â†’ red by the heat level.
    fn capsule_color(&self) -> Color {
        let p = palette();
        let base = mix(p.inner, p.inner_hover, self.hover.get());
        let t = self.heat.get().clamp(0.0, 1.0);
        mix(base, mix(HEAT_AMBER, HEAT_RED, t), 0.6 * t)
    }

    pub fn theme_changed(&mut self) {
        self.capsule.set_color(self.capsule_color());
        self.tail.theme_changed();
        motion::request_frame(); // dots pick up the new text colour in place()
        for l in &self.acts {
            l.a.view.borrow_mut().theme_changed();
        }
    }

    pub fn on_timer(&mut self, id: usize) {
        if id == TIMER_EXPIRE {
            crate::win::kill_timer(TIMER_EXPIRE);
            motion::request_frame(); // the next tick retires the expired activity
            return;
        }
        if id == TIMER_CLOCK {
            if let Some(l) = self.acts.iter().find(|l| l.a.key == "clock") {
                l.a.view.borrow_mut().tick(0.0);
            }
            motion::request_frame();
        }
    }
}

/// Put `v` in the capsule. If it is still fading out from a moment ago (an activity hidden and
/// shown again, or a short-lived one ending), take it back: otherwise the end of that fade
/// would remove the visual that is now current and leave the capsule blank.
fn attach(content: &ContainerVisual, leaving: &mut Vec<Leaving>, v: &ViewRc) {
    if let Some(i) = leaving.iter().position(|l| Rc::ptr_eq(&l.view, v)) {
        leaving.remove(i);
        remove(content, &v.borrow().root());
    }
    add(content, &v.borrow().root());
}

impl Default for Island {
    fn default() -> Self {
        Self::new()
    }
}

/// Most page dots shown (they must fit the capsule height).
const MAX_DOTS: usize = 5;

/// The key `dir` steps from `cur` in `order`, wrapping. Not in the list (clock): the first.
/// What the capsule shows: the activity you scrolled to while it lives (even over an alert:
/// an alert interrupts when it arrives, since anything new clears the scroll, but you can
/// always scroll away from it), else the highest priority. Returns (key, keep the scroll).
fn pick(pinned: Option<(&str, i32)>, top: Option<(&str, i32)>) -> (Option<String>, bool) {
    match pinned {
        Some((k, _)) => (Some(k.to_string()), true),
        None => (top.map(|(k, _)| k.to_string()), false),
    }
}

fn cycle<'a>(order: &'a [String], cur: Option<&str>, dir: i32) -> Option<&'a String> {
    let n = order.len() as i32;
    let i = match cur.and_then(|c| order.iter().position(|k| k == c)) {
        Some(i) => (i as i32 + dir).rem_euclid(n.max(1)),
        None => 0,
    };
    order.get(i as usize)
}

// â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€ time tail â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

/// Horizontal padding inside the capsule.
fn pad() -> f32 {
    s(14.0)
}

/// Capsule width for content `vw` wide, plus the time tail while an activity shows.
fn capsule_width(vw: f32, pad: f32, tail_w: f32, tail_on: bool) -> f32 {
    vw + pad * 2.0 + if tail_on { tail_w } else { 0.0 }
}

/// (content x, tail x) in a capsule `w` wide. The tail hugs the right padding; the content is
/// centred in what's left of it, gliding over as the tail fades in (`t` 0 â†’ 1).
fn tail_layout(w: f32, pad: f32, vw: f32, tail_w: f32, t: f32) -> (f32, f32) {
    ((w - tail_w * t - vw) / 2.0, w - pad - tail_w)
}

/// "H:MM", the island clock's format.
pub fn time_text() -> String {
    let t = unsafe { GetLocalTime() };
    let h12 = match t.wHour % 12 {
        0 => 12,
        h => h,
    };
    format!("{}:{:02}", h12, t.wMinute)
}

/// Hairline + compact time, at the right edge of whatever the capsule shows.
struct TimeTail {
    root: ContainerVisual,
    sep: Fill,
    time: Label,
}

impl TimeTail {
    fn new(parent: &ContainerVisual) -> TimeTail {
        let p = palette();
        let root = container();
        let sep = Fill::new(with_alpha(p.text, 0.16));
        let time = Label::new(&time_text(), Font::display(13.0, 600), p.text, 100.0);
        add(&root, &sep.visual);
        add(&root, &time.visual);
        add(parent, &root);
        root.opacity(0.0);
        TimeTail { root, sep, time }
    }
    fn gap() -> f32 {
        s(10.0)
    }
    /// Gap, hairline, gap, time.
    fn width(&self) -> f32 {
        Self::gap() * 2.0 + 1.0 + self.time.w
    }
    fn height(&self) -> f32 {
        self.time.h
    }
    fn place(&self, x: f32, h: f32, opacity: f32) {
        let sh = (h * 0.42).round();
        self.sep.frame((x + Self::gap()).round(), ((h - sh) / 2.0).round(), 1.0, sh, 0.5);
        self.time.pos(x + Self::gap() * 2.0 + 1.0, (h - self.time.h) / 2.0);
        self.root.opacity(opacity);
    }
    fn refresh(&mut self) {
        self.time.set_text(&time_text());
    }
    fn theme_changed(&mut self) {
        let p = palette();
        self.sep.set_color(with_alpha(p.text, 0.16));
        self.time.set_color(p.text);
    }
}

/// The fullscreen alert card's content with the time at its right edge (the dock, and with it
/// the island clock, is hidden then).
pub fn with_time(inner: Box<dyn View>) -> Box<dyn View> {
    let root = container();
    add(&root, &inner.root());
    let tail = TimeTail::new(&root);
    let t = Timed { root, inner, tail };
    let (iw, ih) = t.inner.size();
    let h = ih.max(t.tail.height());
    t.tail.place(iw, h, 1.0);
    t.inner.root().pos(0.0, t.inner_y());
    Box::new(t)
}

struct Timed {
    root: ContainerVisual,
    inner: Box<dyn View>,
    tail: TimeTail,
}

impl Timed {
    fn inner_y(&self) -> f32 {
        let (_, ih) = self.inner.size();
        ((ih.max(self.tail.height()) - ih) / 2.0).round()
    }
}

impl View for Timed {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        let (iw, ih) = self.inner.size();
        (iw + self.tail.width(), ih.max(self.tail.height()))
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let y = self.inner_y();
        self.inner.mouse(ev.local(0.0, y))
    }
    fn tick(&mut self, dt: f64) -> bool {
        self.inner.tick(dt)
    }
    fn theme_changed(&mut self) {
        self.inner.theme_changed();
        self.tail.theme_changed();
    }
}

// â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€ built-in idle activity: clock â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

pub const TIMER_CLOCK: usize = 0xC10C;
pub const TIMER_EXPIRE: usize = 0xC10D;

struct Clock {
    root: ContainerVisual,
    time: Label,
    date: Label,
    minute: u16,
}

const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

impl Clock {
    fn new() -> Clock {
        let p = palette();
        let root = container();
        let time = Label::new("", Font::display(15.0, 600), p.text, 200.0);
        let date = Label::new("", Font::text(12.0), p.subtext, 200.0);
        add(&root, &time.visual);
        add(&root, &date.visual);
        let mut c = Clock { root, time, date, minute: u16::MAX };
        c.update();
        c
    }
    fn update(&mut self) {
        let t = unsafe { GetLocalTime() };
        if t.wMinute == self.minute {
            return;
        }
        self.minute = t.wMinute;
        self.time.set_text(&time_text());
        self.date.set_text(&format!("{} {} {}", DAYS[t.wDayOfWeek as usize % 7], MONTHS[(t.wMonth as usize + 11) % 12], t.wDay));
        let gap = s(8.0);
        let h = self.time.h.max(self.date.h);
        self.time.pos(0.0, (h - self.time.h) / 2.0);
        self.date.pos(self.time.w + gap, (h - self.date.h) / 2.0 + s(1.0));
        // Re-arm exactly at the next minute boundary (no busy polling).
        let ms_left = (60 - t.wSecond as u32) * 1000 - t.wMilliseconds as u32 + 30;
        crate::win::set_timer(TIMER_CLOCK, ms_left.max(500));
    }
}

impl View for Clock {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.time.w + s(8.0) + self.date.w, self.time.h.max(self.date.h))
    }
    fn tick(&mut self, _dt: f64) -> bool {
        self.update();
        false
    }
    fn theme_changed(&mut self) {
        let p = palette();
        self.time.set_color(p.text);
        self.date.set_color(p.subtext);
    }
}

#[cfg(test)]
mod tests {
    use super::{capsule_width, cycle, pick, should_peek, tail_layout};

    #[test]
    fn scroll_cycles_and_wraps() {
        let o: Vec<String> = ["heat", "claude", "media"].iter().map(|s| s.to_string()).collect();
        assert_eq!(cycle(&o, Some("heat"), 1).unwrap(), "claude");
        assert_eq!(cycle(&o, Some("media"), 1).unwrap(), "heat");
        assert_eq!(cycle(&o, Some("heat"), -1).unwrap(), "media");
        assert_eq!(cycle(&o, Some("clock"), 1).unwrap(), "heat");
        assert!(cycle(&[], None, 1).is_none());
    }

    #[test]
    fn scrolling_away_from_an_alert_sticks() {
        // Nothing scrolled to: the highest priority shows ("Done" at 80 over music at 20).
        assert_eq!(pick(None, Some(("claude-done", 80))), (Some("claude-done".to_string()), false));
        // Scrolled to the music while "Done" or "Claude needs you" is up: the music stays.
        assert_eq!(pick(Some(("media", 20)), Some(("claude-done", 80))), (Some("media".to_string()), true));
        assert_eq!(pick(Some(("media", 20)), Some(("claude-alert", 85))), (Some("media".to_string()), true));
        // The scrolled-to activity ended: back to the highest priority.
        assert_eq!(pick(None, Some(("media", 20))), (Some("media".to_string()), false));
        assert_eq!(pick(None, None), (None, false));
    }

    #[test]
    fn time_tail_layout() {
        let (pad, vw, tw) = (14.0, 180.0, 52.0);
        // Activity settled: content on the left, tail on the right, same padding, no overlap.
        let w = capsule_width(vw, pad, tw, true);
        let (cx, tx) = tail_layout(w, pad, vw, tw, 1.0);
        assert_eq!(cx, pad);
        assert_eq!(cx + vw, tx, "content ends where the tail's gap begins");
        assert_eq!(tx + tw, w - pad);
        // Clock only: no tail, content centred exactly as before.
        let w0 = capsule_width(vw, pad, tw, false);
        assert_eq!(w0, vw + pad * 2.0);
        assert_eq!(tail_layout(w0, pad, vw, tw, 0.0).0, pad);
        // Mid-morph: the content glides monotonically from centred to its slot.
        let xs: Vec<f32> = (0..=10).map(|i| tail_layout(w, pad, vw, tw, i as f32 / 10.0).0).collect();
        assert!(xs.windows(2).all(|p| p[1] <= p[0]));
    }

    #[test]
    fn peek_rules() {
        assert!(should_peek("notif", 50, false));
        assert!(should_peek("privacy", 40, false));
        assert!(!should_peek("download", 30, false)); // live progress
        assert!(!should_peek("media", 20, false));
        assert!(!should_peek("clipboard", 50, false)); // echo of the user's own Ctrl+C
        assert!(!should_peek("notif", 50, true)); // quiet / mic live
        assert!(should_peek("calendar", 80, true)); // alerts still get through
    }
}
