//! Window previews: rest on a running app's dock icon and a glass panel rises above it with a
//! live thumbnail and title for each of its windows. Click a preview to switch to it; hover it
//! for a close button. Thumbnails are DWM live previews drawn into the dock window itself.

use windows::Win32::Foundation::HWND;
use windows::UI::Composition::ContainerVisual;

use crate::event::{self, Action, Btn, MouseEv, MouseKind};
use crate::ghost::Thumb;
use crate::gfx::*;
use crate::motion::{self, Rect, Spring, SpringRect};
use crate::shell;
use crate::theme::palette;
use crate::ui::{Button, Fill, Glass, Label};
use crate::win;

const MAX: usize = 5;

/// The window's size for aspect fitting. A minimized window's thumbnail reports its tiny
/// minimized frame (≈160×28), so fall back to where it will restore to.
pub(crate) fn source_size(thumb: Option<&Thumb>, h: isize) -> (f64, f64) {
    let (w, ht) = thumb.map(|t| t.source_size()).unwrap_or((0.0, 0.0));
    if w >= 240.0 && ht >= 140.0 {
        return (w, ht);
    }
    let r = shell::restored_rect(win::hwnd_of(h));
    if r.w >= 1.0 && r.h >= 1.0 { (r.w, r.h) } else { (16.0, 10.0) }
}

/// How many tiles (1..=MAX) fit side by side in a panel no wider than `room` px.
fn fit_tiles(room: f64, tw: f64, gap: f64, pad: f64) -> usize {
    (((room - pad * 2.0 + gap) / (tw + gap)).floor().max(1.0) as usize).min(MAX)
}

struct Tile {
    hwnd: isize,
    thumb: Option<Thumb>,
    title: Label,
    /// The ×: shown while the tile is hovered, on a soft circle that brightens under the pointer.
    close: Button,
    bg: Fill,
    hover: Spring,
    rect: Rect,
    /// Thumbnail destination inside the tile (panel-relative), aspect-fitted.
    shot: Rect,
    close_r: Rect,
}

pub struct Preview {
    root: ContainerVisual,
    glass: Glass,
    tiles: Vec<Tile>,
    /// Which app (dock id) the panel is for.
    pub app: Option<String>,
    open: Spring,
    /// Panel rect in dock-window px (at full open).
    pub rect: Rect,
    /// Press in progress: (window, began on its ×). By window, not index — the tiles can be
    /// rebuilt between press and release (a window opened or closed meanwhile).
    pressed: Option<(isize, bool)>,
    pointer_inside: bool,
    /// Tile under the pointer (Space peeks at it).
    hovered: Option<usize>,
    /// The big live view while Space is held.
    peek: Option<Peek>,
    peek_root: ContainerVisual,
}

struct Peek {
    hwnd: isize,
    thumb: Option<Thumb>,
    glass: Glass,
    rect: SpringRect,
    from: Rect,
    closing: bool,
}

impl Preview {
    pub fn new(parent: &ContainerVisual) -> Preview {
        let root = container();
        let glass = Glass::new(true, s(18.0));
        add(&root, &glass.root);
        add(parent, &root);
        root.visible(false);
        let peek_root = container();
        add(parent, &peek_root);
        Preview { root, glass, tiles: Vec::new(), app: None, open: Spring::new(0.0, motion::SpringSpec { response: 0.32, damping: 0.82 }), rect: Rect::default(), pressed: None, pointer_inside: false, hovered: None, peek: None, peek_root }
    }

    pub fn visible(&self) -> bool {
        self.open.value > 0.01 || self.open.target > 0.0
    }

    /// Show previews of `windows` for app `id`, anchored above `icon` (dock px).
    pub fn show(&mut self, dock: HWND, id: &str, windows: &[isize], icon: Rect, frame_w: f64) {
        // Same app and same windows: keep the panel. A window closed (e.g. from its tile) or
        // opened meanwhile rebuilds the tiles in place instead of leaving a dead one behind.
        let (tw, sh, head, pad, gap) = (sd(230.0), sd(132.0), sd(30.0), sd(10.0), sd(10.0));
        // Never wider than the screen (5 tiles at 125 %+ on a small display would overflow).
        let max = fit_tiles(frame_w - sd(16.0), tw, gap, pad);
        if self.app.as_deref() == Some(id) && self.open.target > 0.0 && self.tiles.iter().map(|t| t.hwnd).eq(windows.iter().take(max).copied()) {
            return;
        }
        self.clear();
        let p = palette();
        for &h in windows.iter().take(max) {
            let hw = win::hwnd_of(h);
            let title_text = shell::window_title(hw);
            let bg = Fill::new(with_alpha(p.inner_hover, 0.0));
            let title = Label::new(&title_text, Font::text(12.5), p.text, (tw - sd(72.0)) as f32);
            let mut close = Button::glyph("\u{E8BB}", 10.0);
            close.solid = true;
            close.theme_changed();
            for v in [&bg.visual, &title.visual] {
                add(&self.root, v);
            }
            add(&self.root, &close.root);
            close.root.opacity(0.0);
            self.tiles.push(Tile { hwnd: h, thumb: crate::ghost::Thumb::new(dock, hw), title, close, bg, hover: Spring::new(0.0, motion::SNAPPY), rect: Rect::default(), shot: Rect::default(), close_r: Rect::default() });
        }
        if self.tiles.is_empty() {
            return;
        }
        let n = self.tiles.len() as f64;
        let w = n * tw + (n - 1.0) * gap + pad * 2.0;
        let h = pad + head + sh + pad;
        // min/max, not clamp: clamp panics if the panel is ever wider than the room.
        let x = (icon.cx() - w / 2.0).min(frame_w - w - sd(8.0)).max(sd(8.0));
        let y = icon.y - sd(16.0) - h;
        self.rect = Rect::new(x, y, w, h);
        for (i, t) in self.tiles.iter_mut().enumerate() {
            let tx = pad + i as f64 * (tw + gap);
            t.rect = Rect::new(tx, pad, tw, head + sh);
            // Aspect-fit the live window into the shot area.
            let (srcw, srch) = source_size(t.thumb.as_ref(), t.hwnd);
            let k = ((tw - sd(12.0)) / srcw.max(1.0)).min((sh - sd(6.0)) / srch.max(1.0));
            let (dw, dh) = (srcw * k, srch * k);
            t.shot = Rect::new(tx + (tw - dw) / 2.0, pad + head + (sh - dh) / 2.0, dw, dh);
            // A 28 dip target at the header's right end (the header is 30 dip tall).
            let cs = sd(28.0);
            t.close_r = Rect::new(tx + tw - cs - sd(3.0), pad + (head - cs) / 2.0, cs, cs);
            t.close.set_rect(t.close_r, (cs / 2.0) as f32);
            t.bg.frame(t.rect.x as f32, t.rect.y as f32, t.rect.w as f32, t.rect.h as f32, s(12.0));
            t.title.pos((tx + sd(10.0)) as f32, (pad + (head - t.title.h as f64) / 2.0) as f32);
        }
        self.app = Some(id.to_string());
        self.root.visible(true);
        self.open.set(1.0);
        motion::request_frame();
    }

    /// Keep an open panel in step with its app's windows (`icon` = where the app's icon is now).
    pub fn refresh(&mut self, dock: HWND, windows: &[isize], icon: Rect, frame_w: f64) {
        if self.open.target <= 0.0 {
            return;
        }
        let Some(id) = self.app.clone() else { return };
        if windows.is_empty() {
            self.hide();
        } else {
            self.show(dock, &id, windows, icon, frame_w);
        }
    }

    /// Space held on a hovered preview: that window grows from its tile into a large live view;
    /// released, it shrinks back. area is the dock window's size (dock px).
    pub fn peek(&mut self, on: bool, dock: HWND, area: Rect) {
        if on {
            let Some(i) = self.hovered.filter(|&i| i < self.tiles.len()) else { return };
            if self.peek.as_ref().is_some_and(|p| !p.closing) {
                return;
            }
            // Pressed again while the last peek was still shrinking away: drop it first.
            if let Some(old) = self.peek.take() {
                remove(&self.peek_root, &old.glass.root);
            }
            let t = &self.tiles[i];
            let hwnd = t.hwnd;
            let from = t.shot.offset(self.rect.x, self.rect.y);
            let thumb = crate::ghost::Thumb::new(dock, win::hwnd_of(hwnd));
            let (sw, sh) = source_size(thumb.as_ref(), hwnd);
            let (maxw, maxh) = (area.w * 0.78, (self.rect.y - sd(24.0)).max(area.h * 0.4));
            let k = (maxw / sw.max(1.0)).min(maxh / sh.max(1.0));
            let to = Rect::new((area.w - sw * k) / 2.0, ((self.rect.y - sh * k) / 2.0).max(sd(12.0)), sw * k, sh * k);
            let glass = Glass::new(true, s(16.0));
            add(&self.peek_root, &glass.root);
            let mut rect = SpringRect::new(from, motion::SpringSpec { response: 0.36, damping: 0.8 });
            rect.set(to);
            self.peek = Some(Peek { hwnd, thumb, glass, rect, from, closing: false });
        } else if let Some(p) = &mut self.peek {
            p.closing = true;
            p.rect.set(p.from);
        }
        motion::request_frame();
    }

    /// The big peek view's rect (dock px), for the dock's click-through region.
    pub fn peek_rect(&self) -> Option<Rect> {
        self.peek.as_ref().map(|p| p.rect.get())
    }

    /// A peek is up (held or still shrinking back).
    pub fn peeking(&self) -> bool {
        self.peek.is_some()
    }

    /// Click on the big view: switch to that window.
    fn peek_click(&mut self, x: f64, y: f64) -> bool {
        let Some(p) = self.peek.as_mut().filter(|p| !p.closing) else { return false };
        if !p.rect.get().contains(x, y) {
            return false;
        }
        event::action(Action::Activate(p.hwnd));
        p.closing = true;
        p.rect.set(p.from);
        self.hide();
        true
    }

    fn tick_peek(&mut self, dt: f64) -> bool {
        let panel = self.open.value.clamp(0.0, 1.0);
        let Some(p) = &mut self.peek else { return false };
        let m = p.rect.step(dt);
        let r = p.rect.get();
        let grow = motion::remap01(r.w, p.from.w, p.from.w * 2.0);
        let pad = sd(10.0) * grow;
        p.glass.set(r.inflate(pad, pad), sd(16.0) * grow.max(0.4));
        p.glass.set_opacity(grow as f32);
        if let Some(th) = &p.thumb {
            // Shrinking back into a tile that has gone away: fade out instead of popping.
            th.update(r, if p.closing { grow.max(panel) } else { 1.0 });
        }
        if p.closing && !m {
            remove(&self.peek_root, &p.glass.root);
            self.peek = None;
            return false;
        }
        m
    }

    pub fn hide(&mut self) {
        crate::input::PEEK_ARMED.store(false, std::sync::atomic::Ordering::Relaxed);
        self.hovered = None;
        if self.open.target > 0.0 {
            self.open.set(0.0);
            self.pressed = None;
            motion::request_frame();
        }
    }

    fn clear(&mut self) {
        for t in self.tiles.drain(..) {
            for v in [&t.bg.visual, &t.title.visual] {
                remove(&self.root, v);
            }
            remove(&self.root, &t.close.root);
        }
        self.app = None;
        self.pressed = None;
    }

    /// The pointer left (or we stopped trusting where it is): nothing is hovered.
    pub fn leave(&mut self) {
        self.pointer_inside = false;
        self.hovered = None;
        crate::input::PEEK_ARMED.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn pointer_inside(&self) -> bool {
        self.pointer_inside
    }

    /// A tile or its × is held down: the panel stays until the release decides.
    pub fn pressing(&self) -> bool {
        self.pressed.is_some()
    }

    pub fn tick(&mut self, dt: f64) -> bool {
        let peeking = self.tick_peek(dt);
        let r = self.tick_panel(dt);
        // A held peek only needs frames while it moves (its content is live via DWM).
        r || peeking
    }

    fn tick_panel(&mut self, dt: f64) -> bool {
        if self.tiles.is_empty() && self.open.value <= 0.0 {
            return false;
        }
        let mut m = self.open.step(dt);
        let o = self.open.value.clamp(0.0, 1.0);
        // Rises a few px and fades in; settles with the spring.
        let rise = (1.0 - o) * sd(10.0);
        let r = self.rect.offset(0.0, rise);
        self.root.pos(r.x as f32, r.y as f32);
        self.glass.set(Rect::new(0.0, 0.0, r.w, r.h), sd(18.0));
        self.root.opacity(o as f32);
        for t in &mut self.tiles {
            m |= t.hover.step(dt);
            m |= t.close.tick(dt);
            let p = palette();
            t.bg.set_color(with_alpha(p.inner_hover, t.hover.value * p.inner_hover.A as f64 / 255.0 * 1.3));
            t.close.root.opacity(t.hover.f());
            if let Some(th) = &t.thumb {
                th.update(t.shot.offset(r.x, r.y), o);
            }
        }
        if !m && self.open.value <= 0.001 {
            self.clear();
            self.root.visible(false);
        }
        m
    }

    /// Mouse in dock-window px. Returns true if the event belongs to the panel.
    pub fn mouse(&mut self, ev: MouseEv) -> bool {
        if self.peek.is_some() {
            if let MouseKind::Down(Btn::Left) = ev.kind {
                if self.peek_click(ev.x as f64, ev.y as f64) {
                    return true;
                }
            }
            if self.peek_rect().is_some_and(|r| r.contains(ev.x as f64, ev.y as f64)) {
                win::set_hand_cursor(true);
                return true;
            }
        }
        if self.tiles.is_empty() || self.open.target <= 0.0 {
            self.pointer_inside = false;
            return false;
        }
        let (lx, ly) = (ev.x as f64 - self.rect.x, ev.y as f64 - self.rect.y);
        let inside = ev.kind != MouseKind::Leave && Rect::new(0.0, 0.0, self.rect.w, self.rect.h + sd(18.0)).contains(lx, ly);
        self.pointer_inside = inside;
        let hit = self.tiles.iter().position(|t| t.rect.contains(lx, ly)).filter(|_| inside);
        let on_close = hit.is_some_and(|i| self.tiles[i].close_r.contains(lx, ly));
        self.hovered = hit;
        crate::input::PEEK_ARMED.store(hit.is_some(), std::sync::atomic::Ordering::Relaxed);
        for (i, t) in self.tiles.iter_mut().enumerate() {
            t.hover.set(if hit == Some(i) { 1.0 } else { 0.0 });
            // Hover / press look only; the release below decides what happens.
            t.close.mouse(MouseEv { kind: if inside { ev.kind } else { MouseKind::Leave }, x: lx as f32, y: ly as f32 });
        }
        match ev.kind {
            MouseKind::Down(Btn::Left) => {
                self.pressed = hit.map(|i| (self.tiles[i].hwnd, on_close));
            }
            MouseKind::Up(Btn::Left) => {
                // Acts only when released on the same tile, and the same part of it, as pressed.
                let same = self.pressed.take().and_then(|(h, was_close)| hit.filter(|&i| self.tiles[i].hwnd == h && was_close == on_close));
                if let Some(i) = same {
                    let h = self.tiles[i].hwnd;
                    if on_close {
                        event::action(Action::Close(h));
                        if self.tiles.len() == 1 {
                            self.hide();
                        }
                    } else {
                        event::action(Action::Activate(h));
                        self.hide();
                    }
                }
            }
            _ => {}
        }
        if inside {
            win::set_hand_cursor(hit.is_some());
        }
        inside
    }

    pub fn theme_changed(&mut self) {
        self.glass.apply_theme();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_never_outgrows_the_screen() {
        let (tw, gap, pad) = (230.0, 10.0, 10.0);
        let width = |n: usize| n as f64 * tw + (n as f64 - 1.0) * gap + pad * 2.0;
        assert_eq!(fit_tiles(10_000.0, tw, gap, pad), MAX);
        // 1366 px at 125 %: five tiles (1512 px) would overflow — and used to panic in clamp.
        let k = 1.25;
        let room = 1366.0 - 16.0 * k;
        let n = fit_tiles(room, tw * k, gap * k, pad * k);
        assert!(n < MAX && width(n) * k <= room && width(n + 1) * k > room);
        assert_eq!(fit_tiles(100.0, tw, gap, pad), 1); // always at least one
    }
}
