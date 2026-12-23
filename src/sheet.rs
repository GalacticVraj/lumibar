//! Sheets — the only "popup" in LumiBar. A sheet is a glass surface that grows out of the
//! element that summoned it (island capsule, tray cluster, dock edge, an icon), morphing
//! shape continuously with springs. Content scales with the surface while it emerges and
//! fades in once the shape is mostly there. Closing reverses into the source.
//!
//! A sheet can hold one more inside it (`within`): the options of a tile grow out of that tile as
//! a card over the dimmed panel, and closing them leaves the panel as it was.

use std::cell::RefCell;

use windows::UI::Composition::ContainerVisual;

use crate::event::{MouseEv, MouseKind};
use crate::gfx::*;
use crate::motion::{self, Rect, Spring, SpringRect};
use crate::theme::{palette, settings};
use crate::ui::{Fill, Glass, ViewRc};

/// Where a sheet grows from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Anchor {
    Island,
    Tray,
    /// The whole top edge of the dock (search).
    DockTop,
    /// A rect in dock-window px (e.g. a dock icon).
    Rect(Rect),
}

pub(crate) enum Cmd {
    /// `within`: as a card inside the open sheet, out of this rect of its view.
    Open { key: String, view: ViewRc, anchor: Anchor, keyboard: bool, within: Option<Rect> },
    Close(Option<String>),
}

thread_local! {
    static CMDS: RefCell<Vec<Cmd>> = const { RefCell::new(Vec::new()) };
    static OPEN_KEY: RefCell<Option<String>> = const { RefCell::new(None) };
    static CARD_KEY: RefCell<Option<String>> = const { RefCell::new(None) };
    static WITHIN: std::cell::Cell<Option<Rect>> = const { std::cell::Cell::new(None) };
    static ORIGIN: std::cell::Cell<(f64, f64, f64)> = const { std::cell::Cell::new((0.0, 0.0, 1.0)) };
}

/// Screen-px origin and scale of the open sheet's view: a view-local point (x, y) is at
/// (ox + x * s, oy + y * s) on screen. Use it to launch apps/files with a flight that grows
/// from the clicked row.
pub fn view_screen_origin() -> (f64, f64, f64) {
    ORIGIN.with(|o| o.get())
}

pub(crate) fn set_view_screen_origin(o: (f64, f64, f64)) {
    ORIGIN.with(|c| c.set(o));
}

/// Whatever `f` opens appears inside the open sheet, growing out of `from` (px in its view).
pub fn within(from: Rect, f: impl FnOnce()) {
    let was = WITHIN.with(|w| w.replace(Some(from)));
    f();
    WITHIN.with(|w| w.set(was));
}
/// Where things opened now would grow from, inside a `within`.
pub fn origin() -> Option<Rect> {
    WITHIN.with(|w| w.get())
}

/// Open (or morph into) a sheet. `keyboard` = the sheet needs typing focus.
pub fn open(key: &str, view: ViewRc, anchor: Anchor, keyboard: bool) {
    CMDS.with(|c| c.borrow_mut().push(Cmd::Open { key: key.into(), view, anchor, keyboard, within: origin() }));
    motion::request_frame();
}
/// Close the sheet (only if it is `key`, when given). With a card inside it: `None` closes just
/// the card, the card's key closes both (what it led to is elsewhere).
pub fn close(key: Option<&str>) {
    CMDS.with(|c| c.borrow_mut().push(Cmd::Close(key.map(String::from))));
    motion::request_frame();
}
pub fn is_open(key: &str) -> bool {
    OPEN_KEY.with(|k| k.borrow().as_deref() == Some(key)) || CARD_KEY.with(|k| k.borrow().as_deref() == Some(key))
}
pub fn toggle(key: &str, make: impl FnOnce() -> ViewRc, anchor: Anchor, keyboard: bool) {
    if is_open(key) {
        close(Some(key));
    } else {
        open(key, make(), anchor, keyboard);
    }
}

pub(crate) fn take_cmds() -> Vec<Cmd> {
    CMDS.with(|c| c.borrow_mut().drain(..).collect())
}

struct Leaving {
    view: ViewRc,
    t: Spring,
}

/// A sheet inside the sheet.
struct Card {
    key: String,
    view: ViewRc,
    host: ContainerVisual,
    rim: Fill,
    back: Fill,
    /// What it grows out of (px in the panel's view).
    from: Rect,
    /// Where it is now (px in the sheet).
    rect: Rect,
    t: Spring,
}

/// Gap between a card and the panel's edges, and between it and what it came from.
fn card_gap() -> f64 {
    s(10.0) as f64
}

/// Where a card of `size` goes in a panel: under `from`, centred on it, kept inside.
fn card_rect(from: Rect, size: (f64, f64), panel: (f64, f64), gap: f64) -> Rect {
    let fit = |v: f64, len: f64, max: f64| v.min(max - len - gap).max(gap);
    Rect::new(fit(from.cx() - size.0 / 2.0, size.0, panel.0), fit(from.bottom() + gap * 0.6, size.1, panel.1), size.0, size.1)
}

impl Card {
    fn paint(&mut self) {
        let p = palette();
        let solid = rgba(p.fill_strong.R, p.fill_strong.G, p.fill_strong.B, 255);
        let back = mix(solid, rgba(255, 255, 255, 255), if p.dark { 0.07 } else { 0.6 });
        self.back.set_color(back);
        self.rim.set_color(mix(back, rgba(p.text.R, p.text.G, p.text.B, 255), 0.16));
    }
}

pub struct Sheet {
    pub root: ContainerVisual,
    glass: Glass,
    content: ContainerVisual,
    content_clip: RoundClip,
    view: Option<(String, ViewRc)>,
    leaving: Vec<Leaving>,
    card: Option<Card>,
    cards_leaving: Vec<Card>,
    /// Dims the panel behind a card.
    veil: Fill,
    veil_o: Spring,
    rect: SpringRect,
    radius: Spring,
    reveal: Spring,
    pub open: bool,
    pub keyboard: bool,
    pub anchor: Anchor,
    from: Rect,
    from_radius: f64,
    alive: bool,
    /// (offset x, offset y, scale) of the view inside the sheet — for mouse mapping.
    xform: (f32, f32, f32),
}

impl Sheet {
    pub fn new() -> Sheet {
        let root = container();
        let glass = Glass::new(true, s(settings().radius));
        add(&root, &glass.root);
        let content = container();
        let content_clip = RoundClip::attach(&content);
        add(&root, &content);
        let veil = Fill::new(rgba(0, 0, 0, 255));
        veil.visual.opacity(0.0);
        root.visible(false);
        Sheet {
            root,
            glass,
            content,
            content_clip,
            view: None,
            leaving: Vec::new(),
            card: None,
            cards_leaving: Vec::new(),
            veil,
            veil_o: Spring::new(0.0, motion::SNAPPY),
            rect: SpringRect::new(Rect::default(), motion::MORPH),
            radius: Spring::px(0.0, motion::MORPH),
            reveal: Spring::new(0.0, motion::SMOOTH),
            open: false,
            keyboard: false,
            anchor: Anchor::DockTop,
            from: Rect::default(),
            from_radius: 0.0,
            alive: false,
            xform: (0.0, 0.0, 1.0),
        }
    }

    pub fn key(&self) -> Option<&str> {
        self.view.as_ref().map(|(k, _)| k.as_str())
    }

    /// Open `view` as a card inside the open sheet. False when there's no sheet to hold it.
    pub fn start_card(&mut self, key: String, view: ViewRc, from: Rect, keyboard: bool) -> bool {
        let Some((_, panel)) = self.view.as_ref().filter(|_| self.open) else { return false };
        // The pointer is over the card's business now: nothing in the panel stays lit.
        panel.borrow_mut().mouse(MouseEv { kind: MouseKind::Leave, x: -1.0, y: -1.0 });
        self.close_card();
        let host = container();
        let (rim, back) = (Fill::new(rgba(0, 0, 0, 0)), Fill::new(rgba(0, 0, 0, 0)));
        add(&host, &rim.visual);
        add(&host, &back.visual);
        add(&host, &view.borrow().root());
        host.opacity(0.0);
        remove(&self.content, &self.veil.visual);
        add(&self.content, &self.veil.visual);
        add(&self.content, &host);
        let mut t = Spring::new(0.0, motion::SNAPPY);
        t.set(1.0);
        let mut card = Card { key: key.clone(), view, host, rim, back, from, rect: Rect::default(), t };
        card.paint();
        self.card = Some(card);
        self.veil_o.set(1.0);
        self.keyboard = keyboard;
        CARD_KEY.with(|k| *k.borrow_mut() = Some(key));
        true
    }

    /// Close the card inside the sheet, if any; the panel stays.
    pub fn close_card(&mut self) -> bool {
        let Some(mut c) = self.card.take() else { return false };
        c.t.set(0.0);
        self.cards_leaving.push(c);
        self.veil_o.set(0.0);
        self.keyboard = false;
        CARD_KEY.with(|k| *k.borrow_mut() = None);
        motion::request_frame();
        true
    }

    pub fn card_key(&self) -> Option<&str> {
        self.card.as_ref().map(|c| c.key.as_str())
    }

    /// Begin opening from `from` (px). If already open, morph to the new content.
    pub fn start_open(&mut self, key: String, view: ViewRc, from: Rect, from_radius: f64, anchor: Anchor, keyboard: bool) {
        self.close_card();
        if let Some((_, old)) = self.view.take() {
            self.leaving.push(Leaving { view: old, t: Spring::new(self.reveal.value.min(1.0), motion::SNAPPY) });
        }
        add(&self.content, &view.borrow().root());
        view.borrow().root().opacity(0.0);
        if !self.alive {
            self.rect.snap(from);
            self.radius.snap(from_radius);
            self.reveal.snap(0.0);
        } else {
            self.reveal.snap(0.0);
        }
        self.from = from;
        self.from_radius = from_radius;
        self.anchor = anchor;
        self.keyboard = keyboard;
        self.view = Some((key.clone(), view));
        self.open = true;
        self.alive = true;
        self.root.visible(true);
        self.rect.set_spec(motion::MORPH);
        self.reveal.set(1.0);
        OPEN_KEY.with(|k| *k.borrow_mut() = Some(key));
    }

    /// Update where a closing sheet should collapse to (anchors move as the dock reflows).
    pub fn set_from(&mut self, from: Rect, radius: f64) {
        self.from = from;
        self.from_radius = radius;
    }

    pub fn start_close(&mut self) {
        if !self.open {
            return;
        }
        self.close_card();
        self.open = false;
        self.keyboard = false;
        self.reveal.set_with(0.0, motion::SNAPPY);
        self.rect.set_spec(motion::SMOOTH);
        self.rect.set(self.from);
        self.radius.set(self.from_radius);
        OPEN_KEY.with(|k| *k.borrow_mut() = None);
    }

    /// Target size (px) requested by the current view.
    pub fn wanted_size(&self) -> Option<(f32, f32)> {
        self.view.as_ref().map(|(_, v)| {
            let (w, h) = v.borrow().size();
            // Room for a card bigger than its panel.
            let need = self.card.as_ref().map_or((0.0, 0.0), |c| c.view.borrow().size());
            let gaps = card_gap() as f32 * 2.0;
            (w.max(need.0 + gaps), h.max(need.1 + gaps))
        })
    }

    /// Host supplies the open target rect every frame (follows content size changes).
    pub fn set_target(&mut self, r: Rect) {
        if self.open {
            self.rect.set(r);
            self.radius.set(s(settings().radius) as f64);
        }
    }

    /// View origin inside the dock window (px) and its current scale.
    pub fn view_offset(&self) -> (f64, f64, f64) {
        let r = self.rect.get();
        (r.x + self.xform.0 as f64, r.y + self.xform.1 as f64, self.xform.2 as f64)
    }

    pub fn visible_rect(&self) -> Option<Rect> {
        self.alive.then(|| self.rect.get())
    }

    pub fn tick(&mut self, dt: f64) -> bool {
        if !self.alive {
            return false;
        }
        let mut moving = self.rect.step(dt);
        moving |= self.radius.step(dt);
        // Content only starts revealing once the shape is ~40% grown (expand → then settle).
        moving |= self.reveal.step(dt);
        let shape_moving = moving;
        if let Some((_, v)) = &self.view {
            moving |= v.borrow_mut().tick(dt);
        }
        let r = self.rect.get();
        let rad = self.radius.value.min(r.h / 2.0).min(r.w / 2.0);
        self.glass.set(r, rad);
        self.content.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32);
        self.content_clip.set(0.0, 0.0, r.w as f32, r.h as f32, rad as f32);
        if let Some((_, v)) = &self.view {
            let v = v.borrow();
            let (tw, th) = v.size();
            // Content scales with the surface only while the sheet opens or closes. Once open,
            // a content resize must not squash the text: the surface's edge simply follows
            // (content stays 1:1, pinned to the edge the sheet grows from).
            let settled = self.open && self.reveal.f() >= 0.999;
            let sc = if settled { 1.0 } else { ((r.w as f32 / tw.max(1.0)).min(r.h as f32 / th.max(1.0))).clamp(0.5, 1.0) };
            let ox = (r.w as f32 - tw * sc) / 2.0;
            let oy = if settled && self.anchor == Anchor::Island { 0.0 } else { r.h as f32 - th * sc };
            let root = v.root();
            root.pos(ox, oy);
            root.scale_about(sc, 0.0, 0.0);
            let rev = self.reveal.f().clamp(0.0, 1.0);
            root.opacity(if self.open { ((rev - 0.25) / 0.75).clamp(0.0, 1.0) } else { rev });
            self.xform = (ox, oy, sc);
        }
        moving |= self.tick_cards(dt, r);
        let mut gone = Vec::new();
        for (i, l) in self.leaving.iter_mut().enumerate() {
            l.t.set(0.0);
            let m = l.t.step(dt);
            let lv = l.view.borrow();
            lv.root().opacity(l.t.f());
            if m {
                moving = true;
            } else {
                gone.push(i);
            }
        }
        for i in gone.into_iter().rev() {
            let l = self.leaving.remove(i);
            remove(&self.content, &l.view.borrow().root());
            l.view.borrow_mut().closed();
        }
        // Fully collapsed → retire. (Judged by the shape, not the view: a view that animates
        // forever, e.g. a spinner, must not keep an invisible sheet — and frames — alive.)
        if !self.open && !shape_moving && self.leaving.is_empty() && self.cards_leaving.is_empty() {
            if let Some((_, v)) = self.view.take() {
                remove(&self.content, &v.borrow().root());
                v.borrow_mut().closed();
            }
            self.alive = false;
            self.root.visible(false);
        }
        self.glass.set_opacity(if self.open { 1.0 } else { (self.reveal.f() * 1.6).clamp(0.0, 1.0) });
        moving
    }

    fn tick_cards(&mut self, dt: f64, r: Rect) -> bool {
        let mut moving = self.veil_o.step(dt);
        self.veil.frame(0.0, 0.0, r.w as f32, r.h as f32, 0.0);
        self.veil.visual.opacity(self.veil_o.f().clamp(0.0, 1.0) * if palette().dark { 0.45 } else { 0.22 });
        let (ox, oy) = (self.xform.0 as f64, self.xform.1 as f64);
        for c in self.card.iter_mut().chain(self.cards_leaving.iter_mut()) {
            moving |= c.t.step(dt) | c.view.borrow_mut().tick(dt);
            let (w, h) = c.view.borrow().size();
            c.rect = card_rect(c.from.offset(ox, oy), (w as f64, h as f64), (r.w, r.h), card_gap());
            let (t, rad) = (c.t.f().clamp(0.0, 1.0), s(18.0));
            c.rim.frame(-1.0, -1.0, w + 2.0, h + 2.0, rad + 1.0);
            c.back.frame(0.0, 0.0, w, h, rad);
            c.host.frame(c.rect.x as f32, c.rect.y as f32, w, h);
            // Out of the tile it belongs to, and back into it.
            c.host.scale_about(0.9 + 0.1 * t, (c.from.cx() + ox - c.rect.x) as f32, (c.from.cy() + oy - c.rect.y) as f32);
            c.host.opacity(t);
        }
        let content = self.content.clone();
        self.cards_leaving.retain_mut(|c| {
            let here = c.t.value > 0.02;
            if !here {
                remove(&content, &c.host);
                c.view.borrow_mut().closed();
            }
            here
        });
        moving || !self.cards_leaving.is_empty()
    }

    /// Mouse in dock-window px. Returns true if inside the sheet.
    pub fn mouse(&mut self, ev: MouseEv) -> bool {
        if !self.open {
            return false;
        }
        let r = self.rect.get();
        let inside = r.contains(ev.x as f64, ev.y as f64);
        if let Some(c) = &self.card {
            let on = c.rect.contains(ev.x as f64 - r.x, ev.y as f64 - r.y);
            if on || matches!(ev.kind, MouseKind::Up(_) | MouseKind::Move | MouseKind::Leave) {
                c.view.borrow_mut().mouse(ev.local((r.x + c.rect.x) as f32, (r.y + c.rect.y) as f32));
            } else if inside && matches!(ev.kind, MouseKind::Down(_)) {
                self.close_card(); // beside it: back to the panel
            }
            return inside;
        }
        if let Some((_, v)) = &self.view {
            let (ox, oy, sc) = self.xform;
            let local = MouseEv { kind: ev.kind, x: (ev.x - r.x as f32 - ox) / sc, y: (ev.y - r.y as f32 - oy) / sc };
            if inside || matches!(ev.kind, MouseKind::Up(_) | MouseKind::Move | MouseKind::Leave) {
                v.borrow_mut().mouse(local);
            }
        }
        inside
    }

    pub fn key_event(&mut self, vk: u32, down: bool) -> bool {
        if !self.open {
            return false;
        }
        if let Some(c) = &self.card {
            let used = c.view.borrow_mut().key(vk, down);
            if !used && down && vk == 0x1B {
                self.close_card();
            }
            return true;
        }
        if let Some((_, v)) = &self.view {
            if v.borrow_mut().key(vk, down) {
                return true;
            }
        }
        if down && vk == 0x1B {
            self.start_close();
            return true;
        }
        false
    }

    pub fn char_event(&mut self, ch: char) -> bool {
        if let Some(c) = &self.card {
            return c.view.borrow_mut().char(ch);
        }
        match &self.view {
            Some((_, v)) if self.open => v.borrow_mut().char(ch),
            _ => false,
        }
    }

    pub fn theme_changed(&mut self) {
        self.glass.apply_theme();
        if let Some((_, v)) = &self.view {
            v.borrow_mut().theme_changed();
        }
        if let Some(c) = &mut self.card {
            c.paint();
            c.view.borrow_mut().theme_changed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_opens_by_its_tile_and_stays_in_the_panel() {
        let panel = (380.0, 650.0);
        // Under the middle tile, centred on it.
        let mid = Rect::new(135.0, 16.0, 110.0, 80.0);
        assert_eq!(card_rect(mid, (200.0, 120.0), panel, 10.0), Rect::new(90.0, 102.0, 200.0, 120.0));
        // A corner tile: pushed in from the edge, still next to the tile.
        assert_eq!(card_rect(Rect::new(16.0, 16.0, 110.0, 80.0), (200.0, 120.0), panel, 10.0).x, 10.0);
        assert_eq!(card_rect(Rect::new(254.0, 106.0, 110.0, 80.0), (200.0, 120.0), panel, 10.0).x, 170.0);
        // Too tall for the space below: up, never off the top.
        assert_eq!(card_rect(mid, (360.0, 600.0), panel, 10.0).y, 40.0);
        assert_eq!(card_rect(mid, (360.0, 700.0), panel, 10.0).y, 10.0);
    }
}

impl Default for Sheet {
    fn default() -> Self {
        Self::new()
    }
}

