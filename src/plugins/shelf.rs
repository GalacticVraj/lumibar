//! The shelf: drop files on the island while dragging from anywhere, and they wait there as a
//! small fanned stack of their previews. Drag the stack (or one item from the opened shelf) out
//! onto any folder, the desktop or an app; items leave the shelf once they've been dropped.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use windows::core::HSTRING;
use windows::Win32::Graphics::Imaging::IWICBitmapSource;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, IDataObject, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{SHCreateDataObject, SHDoDragDrop, SHParseDisplayName};
use windows::UI::Composition::{ContainerVisual, Visual};

use crate::event::{self, Btn, MouseEv, MouseKind};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion::{self, Rect, Spring};
use crate::theme::palette;
use crate::ui::{self, Button, Fill, Img, Label, View};

const KEY: &str = "shelf";

/// The files on the shelf, oldest first.
#[derive(Default)]
pub(crate) struct Shelf {
    items: Vec<String>,
}

impl Shelf {
    pub(crate) fn add(&mut self, paths: &[String]) {
        for p in paths {
            if !self.items.iter().any(|x| x.eq_ignore_ascii_case(p)) {
                self.items.push(p.clone());
            }
        }
    }
    pub(crate) fn remove(&mut self, paths: &[String]) {
        self.items.retain(|x| !paths.iter().any(|p| p.eq_ignore_ascii_case(x)));
    }
    pub(crate) fn clear(&mut self) {
        self.items.clear();
    }
    pub(crate) fn paths(&self) -> Vec<String> {
        self.items.clone()
    }
}

thread_local! {
    static SHELF: RefCell<Shelf> = RefCell::new(Shelf::default());
    /// Bumped on every change: open views rebuild when it moves.
    static GEN: Cell<u64> = const { Cell::new(0) };
    /// Previews still on their way from the shell.
    static PENDING: RefCell<HashMap<String, Receiver<Option<isize>>>> = RefCell::new(HashMap::new());
    static THUMBS: RefCell<HashMap<String, Option<IWICBitmapSource>>> = RefCell::new(HashMap::new());
    /// The drag hint's lit target (drag_target's state).
    static HINT: Cell<u8> = const { Cell::new(0) };
    /// How many files the island last showed: more now means one just landed (it drops in).
    static SHOWN: Cell<usize> = const { Cell::new(0) };
}

fn items() -> Vec<String> {
    SHELF.with(|s| s.borrow().paths())
}
fn gen() -> u64 {
    GEN.with(|g| g.get())
}
fn changed() {
    GEN.with(|g| g.set(g.get() + 1));
    refresh();
}

/// Files dropped on the island: keep them.
pub fn take(paths: Vec<String>) {
    crate::dlog(&format!("shelf: take {} file(s)", paths.len()));
    if paths.is_empty() {
        return;
    }
    SHELF.with(|s| s.borrow_mut().add(&paths));
    changed();
}

fn drop_items(paths: &[String]) {
    SHELF.with(|s| s.borrow_mut().remove(paths));
    THUMBS.with(|t| paths.iter().for_each(|p| drop(t.borrow_mut().remove(p))));
    changed();
}

fn clear_all() {
    SHELF.with(|s| s.borrow_mut().clear());
    THUMBS.with(|t| t.borrow_mut().clear());
    changed();
}

/// While a file drag is over the dock: 0 = gone, 1 = on the dock, 2 = over the island's shelf
/// half, 3 = over its phone half. The island shows both targets, the one under the file lit.
pub fn drag_target(state: u8) {
    const K: &str = "shelf-target";
    crate::dlog(&format!("shelf: drag target {state}"));
    if state == 0 {
        island::hide(K);
        HINT.with(|h| h.set(0));
        return;
    }
    let was = HINT.with(|h| h.replace(state));
    if was == 0 {
        island::show(Activity { key: K.into(), priority: 95, view: ui::view(Hint::new()), expanded: None, duration: None, on_click: None });
    }
}

fn refresh() {
    if items().is_empty() {
        SHOWN.with(|n| n.set(0));
        island::hide(KEY);
        return;
    }
    island::show(Activity {
        key: KEY.into(),
        // Above live media (20): you put these here on purpose, just now.
        priority: 25,
        view: ui::view(Peek::new()),
        expanded: Some(Rc::new(|| ui::view(Sheet::new()))),
        duration: None,
        on_click: None,
    });
}

/// The file's preview (a photo's thumbnail, else its app icon). Cached. Loaded on a thread of its
/// own: a file on a dead share or only in the cloud can take many seconds. A quick one is there
/// at once; the views redraw when a slow one arrives.
// ponytail: one thread per file; a small pool if shelves of hundreds become common.
fn thumb(path: &str) -> Option<IWICBitmapSource> {
    if let Some(t) = THUMBS.with(|t| t.borrow().get(path).cloned()) {
        return t;
    }
    if PENDING.with(|p| p.borrow().contains_key(path)) {
        return None;
    }
    let (tx, rx) = channel();
    let p = path.to_string();
    let _ = std::thread::Builder::new().name("shelf-thumb".into()).spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let _ = tx.send(crate::apps::icon_hbitmap(&p, 128, false));
        unsafe { CoUninitialize() };
        event::run_on_ui(move || arrived(&p));
    });
    // Wait a moment, but never for one after another.
    let wait = Duration::from_millis(if PENDING.with(|p| p.borrow().is_empty()) { 80 } else { 0 });
    match rx.recv_timeout(wait) {
        Ok(h) => {
            let t = h.and_then(crate::apps::icon_from_hbitmap);
            THUMBS.with(|c| c.borrow_mut().insert(path.to_string(), t.clone()));
            t
        }
        Err(_) => {
            PENDING.with(|p| p.borrow_mut().insert(path.to_string(), rx));
            None
        }
    }
}

/// A slow preview is ready: keep it and redraw, if the file is still on the shelf.
fn arrived(path: &str) {
    let Some(rx) = PENDING.with(|p| p.borrow_mut().remove(path)) else { return };
    let t = rx.try_recv().ok().flatten().and_then(crate::apps::icon_from_hbitmap);
    if items().iter().any(|x| x == path) {
        let some = t.is_some();
        THUMBS.with(|c| c.borrow_mut().insert(path.to_string(), t));
        if some {
            changed();
        }
    }
}

/// The shell's data object for files anywhere (absolute IDs, no common folder needed).
fn data_object(paths: &[String]) -> Option<IDataObject> {
    unsafe {
        let mut pidls: Vec<*mut ITEMIDLIST> = Vec::new();
        for p in paths {
            let mut pidl = std::ptr::null_mut();
            if SHParseDisplayName(&HSTRING::from(p.as_str()), None, &mut pidl, 0, None).is_ok() {
                pidls.push(pidl);
            }
        }
        let ptrs: Vec<*const ITEMIDLIST> = pidls.iter().map(|&p| p as *const _).collect();
        // Absolute IDs are relative to the desktop: say so, or the object carries no file list.
        let desktop = [0u16; 1];
        let root = desktop.as_ptr() as *const ITEMIDLIST;
        let r = if ptrs.is_empty() { None } else { SHCreateDataObject::<_, IDataObject>(Some(root), Some(&ptrs), None).ok() };
        pidls.iter().for_each(|&p| CoTaskMemFree(Some(p as _)));
        r
    }
}

/// The files in a data object, as any app reads them (what a drop target sees).
#[cfg(test)]
fn hdrop(data: &IDataObject) -> Vec<String> {
    use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
    use windows::Win32::System::Ole::ReleaseStgMedium;
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    let fmt = FORMATETC { cfFormat: 15, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
    let mut out = Vec::new();
    unsafe {
        let Ok(mut m) = data.GetData(&fmt) else { return out };
        let h = HDROP(m.u.hGlobal.0);
        for i in 0..DragQueryFileW(h, u32::MAX, None) {
            let n = DragQueryFileW(h, i, None) as usize;
            let mut buf = vec![0u16; n + 1];
            DragQueryFileW(h, i, Some(&mut buf));
            out.push(String::from_utf16_lossy(&buf[..n]));
        }
        ReleaseStgMedium(&mut m);
    }
    out
}

/// Drag `paths` out with Windows' own drag. Afterwards, whatever was dropped (or moved away)
/// leaves the shelf. Runs after the current event (the drag loop is modal).
fn drag_out(paths: Vec<String>) {
    // After the current event, so LumiBar keeps running during the drag (see crate::later).
    crate::later(move || {
        let Some(data) = data_object(&paths) else { return };
        let effect = crate::modal(|| unsafe { SHDoDragDrop(None, &data, None, DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK) }).unwrap_or(DROPEFFECT_NONE);
        // A move between folders on one drive reports no effect: the file being gone says it.
        let gone: Vec<String> = paths.iter().filter(|p| effect != DROPEFFECT_NONE || !std::path::Path::new(p).exists()).cloned().collect();
        if !gone.is_empty() {
            event::run_on_ui(move || drop_items(&gone));
        }
    });
}

fn file_name(p: &str) -> String {
    std::path::Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.to_string())
}

// ───────────────────────────── views ─────────────────────────────

/// While dragging over the dock: two targets on the island, "Keep" (the shelf) and "Phone".
/// Both halves are the same width, so the island's middle is where one ends and the other starts.
struct Hint {
    root: ContainerVisual,
    pads: [Fill; 2],
    glyphs: [Label; 2],
    labels: [Label; 2],
    half: f32,
    lit: u8,
}
impl Hint {
    fn new() -> Hint {
        let p = palette();
        let root = container();
        let ch = island::content_height();
        let mk = |g: &str, t: &str| (Fill::new(p.inner), Label::new(g, Font::icon(14.0), p.text, 40.0), Label::new(t, Font::semibold(13.0), p.text, s(200.0)));
        let (a, b) = (mk("\u{E7B8}", "Keep"), mk("\u{E8EA}", "Phone"));
        let half = (a.1.w + s(8.0) + a.2.w).max(b.1.w + s(8.0) + b.2.w) + s(28.0);
        let pads = [a.0, b.0];
        let glyphs = [a.1, b.1];
        let labels = [a.2, b.2];
        for i in 0..2 {
            add(&root, &pads[i].visual);
            add(&root, &glyphs[i].visual);
            add(&root, &labels[i].visual);
            let x0 = i as f32 * (half + s(4.0));
            pads[i].frame(x0, s(1.0), half, ch - s(2.0), (ch - s(2.0)) / 2.0);
            let w = glyphs[i].w + s(8.0) + labels[i].w;
            glyphs[i].pos(x0 + (half - w) / 2.0, (ch - glyphs[i].h) / 2.0);
            labels[i].pos(x0 + (half - w) / 2.0 + glyphs[i].w + s(8.0), (ch - labels[i].h) / 2.0);
        }
        let mut h = Hint { root, pads, glyphs, labels, half, lit: 255 };
        h.paint();
        h
    }
    fn paint(&mut self) {
        let lit = HINT.with(|h| h.get());
        if lit == self.lit {
            return;
        }
        self.lit = lit;
        let p = palette();
        for i in 0..2 {
            let on = lit == 2 + i as u8;
            self.pads[i].set_color(if on { p.accent } else { p.inner });
            self.glyphs[i].set_color(if on { p.on_accent } else { p.text });
            self.labels[i].set_color(if on { p.on_accent } else { p.text });
        }
    }
}
impl View for Hint {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.half * 2.0 + s(4.0), island::content_height())
    }
    fn tick(&mut self, _dt: f64) -> bool {
        self.paint();
        false
    }
}

/// A file as a little card: its preview on a tile, which can tilt.
struct Card {
    root: ContainerVisual,
    /// Kept: they own the tile's visuals.
    _bg: Fill,
    _img: Img,
}
impl Card {
    fn new(path: &str, w: f32, h: f32) -> Card {
        let p = palette();
        let root = container();
        let bg = Fill::new(p.inner_hover);
        let mut img = Img::new();
        add(&root, &bg.visual);
        add(&root, &img.visual);
        bg.frame(0.0, 0.0, w, h, s(5.0));
        let pad = s(3.0);
        img.set_image(thumb(path).as_ref(), (w - 2.0 * pad).max(1.0) * 2.0, (h - 2.0 * pad).max(1.0) * 2.0);
        img.frame(pad, pad, w - 2.0 * pad, h - 2.0 * pad, s(3.0));
        root.size(w, h);
        Card { root, _bg: bg, _img: img }
    }
    fn place(&self, x: f32, y: f32, deg: f32, w: f32, h: f32) {
        let v = self.root.vis();
        let _ = v.SetCenterPoint(v3(w / 2.0, h));
        let _ = v.SetRotationAngleInDegrees(deg);
        self.root.pos(x, y);
    }
}

/// The island's compact view: the newest files fanned like cards on a desk, and how many.
/// Hover spreads the fan; press and drag carries them all out.
struct Peek {
    root: ContainerVisual,
    cards: Vec<Card>,
    label: Label,
    fan: Spring,
    /// The newest card falling into the stack: 1 = above, 0 = landed.
    fall: Spring,
    hover: bool,
    press: Option<(f32, f32)>,
    gen: u64,
    cw: f32,
}

impl Peek {
    fn new() -> Peek {
        let p = palette();
        let root = container();
        let ch = island::content_height();
        let cw = ch * 0.82;
        let all = items();
        let cards: Vec<Card> = all.iter().rev().take(3).rev().map(|path| Card::new(path, cw, ch)).collect();
        cards.iter().for_each(|c| add(&root, &c.root));
        let text = if all.len() == 1 { file_name(&all[0]) } else { format!("{} files", all.len()) };
        let label = Label::new(&text, Font::semibold(13.0), p.text, s(220.0));
        add(&root, &label.visual);
        let landed = all.len() > SHOWN.with(|n| n.replace(all.len()));
        let mut fall = Spring::new(if landed { 1.0 } else { 0.0 }, motion::BOUNCY);
        fall.set(0.0);
        let mut v = Peek { root, cards, label, fan: Spring::new(0.0, motion::SNAPPY), fall, hover: false, press: None, gen: gen(), cw };
        v.layout();
        v
    }
    fn stack_w(&self) -> f32 {
        let n = self.cards.len() as f32;
        self.cw + (n - 1.0).max(0.0) * self.cw * (0.38 + 0.22 * self.fan.value as f32)
    }
    fn layout(&mut self) {
        let ch = island::content_height();
        let f = self.fan.value as f32;
        let n = self.cards.len();
        let step = self.cw * (0.38 + 0.22 * f);
        let drop = self.fall.value as f32;
        for (i, c) in self.cards.iter().enumerate() {
            let k = i as f32 - (n as f32 - 1.0) / 2.0;
            let newest = i + 1 == n;
            let (dy, dr) = if newest { (-drop * ch * 1.1, -drop * 16.0) } else { (0.0, 0.0) };
            c.place(i as f32 * step, dy, k * (7.0 + 5.0 * f) + dr, self.cw, ch);
        }
        self.label.pos(self.stack_w() + s(10.0), (ch - self.label.h) / 2.0);
    }
}

impl View for Peek {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.stack_w() + s(10.0) + self.label.w, island::content_height())
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let over = Rect::new(0.0, 0.0, self.stack_w() as f64, island::content_height() as f64).contains(ev.x as f64, ev.y as f64);
        if over != self.hover && !matches!(ev.kind, MouseKind::Leave) {
            self.hover = over;
            self.fan.set(if over { 1.0 } else { 0.0 });
            motion::request_frame();
        }
        match ev.kind {
            MouseKind::Leave => {
                self.hover = false;
                self.press = None;
                self.fan.set(0.0);
                motion::request_frame();
                false
            }
            MouseKind::Down(Btn::Left) if over => {
                self.press = Some((ev.x, ev.y));
                false
            }
            MouseKind::Move => {
                if let Some((x, y)) = self.press {
                    if (ev.x - x).hypot(ev.y - y) > s(6.0) {
                        self.press = None;
                        drag_out(items());
                        return true;
                    }
                }
                false
            }
            MouseKind::Up(_) => {
                self.press = None;
                false
            }
            _ => false,
        }
    }
    fn tick(&mut self, dt: f64) -> bool {
        if self.gen != gen() {
            // The shelf changed under us (an item dropped out): the island shows a fresh view.
            return false;
        }
        let moving = self.fan.step(dt) | self.fall.step(dt);
        if moving {
            self.layout();
        }
        moving
    }
}

/// The opened shelf: every file as a card you can drag out on its own, and what to do with them.
struct Sheet {
    root: ContainerVisual,
    title: Label,
    sub: Label,
    phone: Button,
    clear: Button,
    tiles: Vec<(String, Card, Label, Button, Rect)>,
    press: Option<(usize, f32, f32)>,
    hover: Option<usize>,
    gen: u64,
    w: f32,
    h: f32,
}

const COLS: usize = 4;

impl Sheet {
    fn new() -> Sheet {
        let p = palette();
        let root = container();
        let title = Label::new("Shelf", Font::display(17.0, 600), p.text, s(200.0));
        let sub = Label::new("", Font::text(12.0), p.subtext, s(300.0));
        let phone = Button::text("Send to phone", Font::semibold(12.5));
        let clear = Button::text("Clear", Font::semibold(12.5));
        add(&root, &title.visual);
        add(&root, &sub.visual);
        add(&root, &phone.root);
        add(&root, &clear.root);
        let mut v = Sheet { root, title, sub, phone, clear, tiles: Vec::new(), press: None, hover: None, gen: u64::MAX, w: 0.0, h: 0.0 };
        v.rebuild();
        v
    }

    fn rebuild(&mut self) {
        let p = palette();
        for (_, c, l, x, _) in self.tiles.drain(..) {
            remove(&self.root, &c.root);
            remove(&self.root, &l.visual);
            remove(&self.root, &x.root);
        }
        let all = items();
        self.gen = gen();
        let (pad, tw, th, gap) = (s(18.0), s(96.0), s(84.0), s(10.0));
        let cols = all.len().clamp(1, COLS);
        self.w = (pad * 2.0 + cols as f32 * tw + (cols as f32 - 1.0) * gap).max(s(380.0));
        self.title.pos(pad, pad);
        self.sub.set_text(&match all.len() {
            0 => "Drop files on the island to keep them here.".to_string(),
            1 => "1 file · drag it anywhere".to_string(),
            n => format!("{n} files · drag them anywhere"),
        });
        self.sub.pos(pad, pad + self.title.h + s(2.0));
        let top = pad + self.title.h + self.sub.h + s(16.0);
        for (i, path) in all.iter().enumerate() {
            let (c, r) = (i % COLS, i / COLS);
            let x = pad + c as f32 * (tw + gap);
            let y = top + r as f32 * (th + s(30.0) + gap);
            let card = Card::new(path, tw, th);
            card.place(x, y, 0.0, tw, th);
            let label = Label::new(&file_name(path), Font::text(11.5), p.text, tw);
            label.pos(x + (tw - label.w) / 2.0, y + th + s(6.0));
            let mut x_btn = Button::glyph("\u{E711}", 9.0);
            x_btn.set_rect(Rect::new((x + tw - s(22.0)) as f64, (y + s(4.0)) as f64, s(18.0) as f64, s(18.0) as f64), s(9.0));
            x_btn.root.opacity(0.0);
            add(&self.root, &card.root);
            add(&self.root, &label.visual);
            add(&self.root, &x_btn.root);
            self.tiles.push((path.clone(), card, label, x_btn, Rect::new(x as f64, y as f64, tw as f64, (th + s(24.0)) as f64)));
        }
        let rows = all.len().div_ceil(COLS).max(1);
        let by = top + rows as f32 * (th + s(30.0) + gap) + s(4.0);
        let bw = |b: &Button| match &b.content {
            ui::Content::Text(l) | ui::Content::Glyph(l) => l.w + s(28.0),
        };
        let (pw, cw) = (bw(&self.phone), bw(&self.clear));
        self.phone.set_rect(Rect::new(pad as f64, by as f64, pw as f64, s(32.0) as f64), s(16.0));
        self.clear.set_rect(Rect::new((pad + pw + s(8.0)) as f64, by as f64, cw as f64, s(32.0) as f64), s(16.0));
        self.phone.solid = true;
        self.clear.solid = true;
        self.phone.enabled = !all.is_empty();
        self.clear.enabled = !all.is_empty();
        self.h = by + s(32.0) + pad;
    }
}

impl View for Sheet {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        if self.phone.mouse(ev) && matches!(ev.kind, MouseKind::Up(_)) {
            crate::plugins::phonedrop::share(items());
            return true;
        }
        if self.clear.mouse(ev) && matches!(ev.kind, MouseKind::Up(_)) {
            clear_all();
            return true;
        }
        let at = self.tiles.iter().position(|t| t.4.contains(ev.x as f64, ev.y as f64));
        if at != self.hover {
            if let Some(i) = self.hover {
                if let Some(t) = self.tiles.get(i) {
                    t.3.root.opacity(0.0);
                }
            }
            if let Some(i) = at {
                self.tiles[i].3.root.opacity(1.0);
            }
            self.hover = at;
        }
        for i in 0..self.tiles.len() {
            if self.tiles[i].3.mouse(ev) && matches!(ev.kind, MouseKind::Up(_)) {
                let p = self.tiles[i].0.clone();
                drop_items(&[p]);
                return true;
            }
        }
        match ev.kind {
            MouseKind::Down(Btn::Left) => {
                if let Some(i) = at {
                    self.press = Some((i, ev.x, ev.y));
                    return true;
                }
                false
            }
            MouseKind::Move => {
                if let Some((i, x, y)) = self.press {
                    if (ev.x - x).hypot(ev.y - y) > s(6.0) {
                        self.press = None;
                        if let Some(t) = self.tiles.get(i) {
                            drag_out(vec![t.0.clone()]);
                        }
                        return true;
                    }
                }
                false
            }
            MouseKind::Up(_) | MouseKind::Leave => {
                self.press = None;
                false
            }
            _ => false,
        }
    }
    fn tick(&mut self, dt: f64) -> bool {
        if self.gen != gen() {
            self.rebuild();
        }
        let mut moving = self.phone.tick(dt);
        moving |= self.clear.tick(dt);
        for t in &mut self.tiles {
            moving |= t.3.tick(dt);
        }
        moving
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lumibar-shelf-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn keeps_each_file_once_in_order() {
        let mut s = Shelf::default();
        s.add(&["C:\\a.txt".into(), "C:\\b.png".into()]);
        s.add(&["c:\\A.TXT".into(), "C:\\c.pdf".into()]);
        assert_eq!(s.paths(), ["C:\\a.txt", "C:\\b.png", "C:\\c.pdf"], "same file (any case) once; newest last");
        s.remove(&["C:\\b.png".into()]);
        assert_eq!(s.paths(), ["C:\\a.txt", "C:\\c.pdf"]);
        s.clear();
        assert!(s.paths().is_empty());
    }

    #[test]
    fn drag_carries_files_from_different_folders() {
        let (d1, d2) = (tmp("one"), tmp("two"));
        let (a, b) = (d1.join("a.txt"), d2.join("b.txt"));
        std::fs::write(&a, b"A").unwrap();
        std::fs::write(&b, b"B").unwrap();
        let want = vec![a.to_string_lossy().to_string(), b.to_string_lossy().to_string()];
        let w2 = want.clone();
        let got = std::thread::spawn(move || unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            data_object(&w2).map(|o| hdrop(&o))
        })
        .join()
        .unwrap();
        assert_eq!(got, Some(want));
    }
}
