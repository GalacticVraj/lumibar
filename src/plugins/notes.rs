//! Invisible notes: a teleprompter card at the top of the screen (near the camera) that only you
//! can see. Windows leaves the window out of every capture (WDA_EXCLUDEFROMCAPTURE), so it stays
//! private even when Meet shares your entire screen or a recording runs.
//!
//! Double-tap Right Alt (or Win+Shift+N) shows / hides it. A button row: play / pause the auto-scroll,
//! slower / faster, smaller / bigger text, Paste (the clipboard becomes your notes) and Edit:
//! type right on the card (click to place the caret, arrows, Home/End, Backspace/Delete, Enter,
//! Ctrl+V; Esc or Edit again to finish). Every change saves. The wheel scrolls by hand. Text
//! lives in `notes.txt`, speed and size in `notes-prefs.json` (LumiBar's data folder).

use std::path::PathBuf;

use windows::Win32::Foundation::{BOOL, HWND};
use windows::Win32::Graphics::DirectWrite::DWRITE_HIT_TEST_METRICS;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL};
use windows::Win32::UI::WindowsAndMessaging::{SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE};
use windows::UI::Composition::{ContainerVisual, Visual};

use super::Plugin;
use crate::event::{Btn, Event, Hotkey, MouseEv, MouseKind};
use crate::gfx::*;
use crate::motion::Rect;
use crate::theme::palette;
use crate::toast::Toast;
use crate::ui::{Button, Fill, Label, View};

const CARD_W: f64 = 760.0;
const CARD_H: f64 = 230.0;
const BAR_H: f64 = 30.0;
/// Teleprompter speed at 1x (px/s at 100% scale), and text size bounds (DIPs).
const BASE_PX_S: f64 = 24.0;
const SPEEDS: [f32; 9] = [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0];
const SIZE_MIN: f64 = 13.0;
const SIZE_MAX: f64 = 34.0;
const WHEEL_PX: f64 = 46.0;

const STARTER: &str = "Your private notes go here.\n\n\
Nobody in your call can see this card, not even when you share your entire screen.\n\n\
\u{2022} Paste: copy your script anywhere, then press Paste here\n\
\u{2022} Play starts the teleprompter; \u{2212} / + change its speed\n\
\u{2022} A\u{2212} / A+ change the text size\n\
\u{2022} Double-tap Right Alt hides the card";

fn data(file: &str) -> PathBuf {
    crate::install::data_root("APPDATA").map(PathBuf::from).unwrap_or_default().join(crate::DATA_DIR).join(file)
}

fn load() -> String {
    let path = data("notes.txt");
    match super::snippets::read_or_aside(&path, |_| true) {
        Some(t) if !t.trim().is_empty() => t,
        _ => {
            if !path.exists() {
                save(STARTER);
            }
            STARTER.to_string()
        }
    }
}

fn save(text: &str) {
    let _ = crate::theme::write_atomic(&data("notes.txt"), text.as_bytes());
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Debug)]
#[serde(default)]
struct Prefs {
    /// Index into SPEEDS.
    speed: usize,
    size: f64,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs { speed: 2, size: 18.0 }
    }
}

impl Prefs {
    fn load() -> Prefs {
        std::fs::read_to_string(data("notes-prefs.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }
    fn save(&self) {
        let _ = crate::theme::write_atomic(&data("notes-prefs.json"), serde_json::to_string(self).unwrap_or_default().as_bytes());
    }
    fn faster(mut self, up: bool) -> Prefs {
        self.speed = if up { (self.speed + 1).min(SPEEDS.len() - 1) } else { self.speed.saturating_sub(1) };
        self
    }
    fn bigger(mut self, up: bool) -> Prefs {
        self.size = (self.size + if up { 2.0 } else { -2.0 }).clamp(SIZE_MIN, SIZE_MAX);
        self
    }
}

/// How far the text can move: never past its own end, never above the top.
fn clamp_scroll(y: f32, text_h: f32, view_h: f32) -> f32 {
    y.clamp(0.0, (text_h - view_h).max(0.0))
}

// ── editing (pure: text + caret as a byte index on a char boundary) ──

fn prev_char(t: &str, i: usize) -> usize {
    t[..i].char_indices().next_back().map(|(j, _)| j).unwrap_or(0)
}
fn next_char(t: &str, i: usize) -> usize {
    t[i..].chars().next().map(|c| i + c.len_utf8()).unwrap_or(i)
}
fn line_start(t: &str, i: usize) -> usize {
    t[..i].rfind('\n').map(|j| j + 1).unwrap_or(0)
}
fn line_end(t: &str, i: usize) -> usize {
    t[i..].find('\n').map(|j| i + j).unwrap_or(t.len())
}
fn insert(t: &mut String, i: usize, s: &str) -> usize {
    let s = s.replace("\r\n", "\n").replace('\r', "\n");
    t.insert_str(i, &s);
    i + s.len()
}
fn backspace(t: &mut String, i: usize) -> usize {
    let j = prev_char(t, i);
    t.replace_range(j..i, "");
    j
}
fn delete(t: &mut String, i: usize) {
    let j = next_char(t, i);
    t.replace_range(i..j, "");
}
/// Byte index <-> UTF-16 position (what DirectWrite hit-testing speaks).
fn utf16_at(t: &str, i: usize) -> u32 {
    t[..i].encode_utf16().count() as u32
}
fn byte_at(t: &str, u: u32) -> usize {
    let mut n = 0u32;
    for (j, c) in t.char_indices() {
        if n >= u {
            return j;
        }
        n += c.len_utf16() as u32;
    }
    t.len()
}

#[derive(Clone, Copy, PartialEq)]
enum Do {
    Play,
    Slower,
    Faster,
    Smaller,
    Bigger,
    Paste,
    Edit,
}

struct NotesView {
    root: ContainerVisual,
    clip: ContainerVisual,
    body: Label,
    buttons: Vec<(Do, Button)>,
    speed_label: Label,
    hint: Label,
    text: String,
    prefs: Prefs,
    w: f32,
    h: f32,
    top: f32,
    view_h: f32,
    scroll: f32,
    auto: bool,
    /// The card's window: it takes keyboard focus while editing.
    hwnd: HWND,
    editing: bool,
    /// Byte index into `text`.
    caret: usize,
    caret_bar: Fill,
}

impl NotesView {
    fn new(text: String, hwnd: HWND) -> NotesView {
        let p = palette();
        let prefs = Prefs::load();
        let (w, h, bar) = (s(CARD_W), s(CARD_H), s(BAR_H));
        let root = container();
        // Button row.
        let glyphs = [(Do::Play, "\u{E768}"), (Do::Slower, "\u{E738}"), (Do::Faster, "\u{E710}"), (Do::Smaller, "\u{E8E7}"), (Do::Bigger, "\u{E8E8}"), (Do::Paste, "\u{E77F}"), (Do::Edit, "\u{E70F}")];
        let mut buttons = Vec::new();
        let mut x = 0.0f64;
        let speed_label = Label::new("1\u{00D7}", Font::semibold(12.0), p.subtext, s(60.0));
        for (d, g) in glyphs {
            let mut b = Button::glyph(g, 13.0);
            b.set_rect(Rect::new(x, 0.0, bar as f64, bar as f64), bar / 2.0);
            add(&root, &b.root);
            x += bar as f64 + sd(4.0);
            if d == Do::Slower {
                // "1×" sits between − and +.
                speed_label.pos(x as f32, (bar - speed_label.h) / 2.0);
                x += sd(34.0);
            }
            if d == Do::Bigger {
                x += sd(10.0); // gap before Paste / Edit
            }
            buttons.push((d, b));
        }
        add(&root, &speed_label.visual);
        let hint = Label::new("hidden from screen share", Font::semibold(11.0), p.subtext, s(260.0));
        hint.pos(w - hint.w, (bar - hint.h) / 2.0);
        add(&root, &hint.visual);
        // Scrolling text.
        let top = bar + s(10.0);
        let view_h = h - top;
        let clip = container();
        clip.pos(0.0, top);
        clip.size(w, view_h);
        if let Ok(c) = comp().CreateInsetClip() {
            let _ = clip.SetClip(&c);
        }
        let body = Label::new(&text, Font::text(prefs.size).wrapped(), p.text, w);
        add(&clip, &body.visual);
        let caret_bar = Fill::new(p.accent);
        caret_bar.visual.opacity(0.0);
        add(&clip, &caret_bar.visual);
        add(&root, &clip);
        let mut v = NotesView { root, clip, body, buttons, speed_label, hint, text, prefs, w, h, top, view_h, scroll: 0.0, auto: false, hwnd, editing: false, caret: 0, caret_bar };
        v.refresh_bar();
        v
    }

    fn font(&self) -> Font {
        Font::text(self.prefs.size).wrapped()
    }

    fn scroll_to(&mut self, y: f32) {
        self.scroll = clamp_scroll(y, self.body.h, self.view_h);
        self.body.pos(0.0, -self.scroll);
        self.place_caret();
    }

    /// Re-lay the text (new words or size), keeping the reading position roughly where it was.
    fn rebuild_body(&mut self) {
        let frac = if self.body.h > 0.0 { self.scroll / self.body.h } else { 0.0 };
        self.relayout();
        self.scroll_to(frac * self.body.h);
    }

    fn relayout(&mut self) {
        remove(&self.clip, &self.body.visual);
        self.body = Label::new(if self.text.is_empty() { " " } else { &self.text }, self.font(), palette().text, self.w);
        add(&self.clip, &self.body.visual);
        // keep the caret above the text
        remove(&self.clip, &self.caret_bar.visual);
        add(&self.clip, &self.caret_bar.visual);
    }

    /// Caret (x, y, height) in text-local px.
    fn caret_xy(&self) -> (f32, f32, f32) {
        let Ok(l) = text_layout(&self.text, &self.font(), self.w, 100_000.0) else { return (0.0, 0.0, s(20.0)) };
        let (mut x, mut y, mut m) = (0.0f32, 0.0f32, DWRITE_HIT_TEST_METRICS::default());
        unsafe {
            let _ = l.HitTestTextPosition(utf16_at(&self.text, self.caret), false, &mut x, &mut y, &mut m);
        }
        (x, y, m.height.max(s(14.0)))
    }

    fn place_caret(&self) {
        if !self.editing {
            self.caret_bar.visual.opacity(0.0);
            return;
        }
        let (x, y, h) = self.caret_xy();
        self.caret_bar.frame(x.min(self.w - s(2.0)), y - self.scroll, s(2.0), h, s(1.0));
        self.caret_bar.visual.opacity(1.0);
    }

    /// After an edit: re-lay, save, keep the caret in view.
    fn edited(&mut self) {
        self.relayout();
        save(&self.text);
        let (_, y, h) = self.caret_xy();
        let s0 = if y < self.scroll { y } else if y + h > self.scroll + self.view_h { y + h - self.view_h } else { self.scroll };
        self.scroll_to(s0);
    }

    fn set_editing(&mut self, on: bool) {
        if on == self.editing {
            return;
        }
        self.editing = on;
        // The card takes keyboard focus only while you type in it.
        crate::win::set_noactivate(self.hwnd, !on);
        if on {
            self.auto = false;
            crate::win::force_foreground(self.hwnd);
            if self.caret > self.text.len() || !self.text.is_char_boundary(self.caret) {
                self.caret = self.text.len();
            }
            self.hint.set_text("editing \u{00B7} Esc to finish");
        } else {
            self.hint.set_text("hidden from screen share");
        }
        self.hint.pos(self.w - self.hint.w, (s(BAR_H) - self.hint.h) / 2.0);
        if let Some((_, b)) = self.buttons.iter_mut().find(|(d, _)| *d == Do::Edit) {
            b.active = on;
            b.theme_changed();
        }
        self.place_caret();
    }

    /// Caret to the character under a text-area point (view-local px).
    fn click_caret(&mut self, x: f32, y: f32) {
        let Ok(l) = text_layout(&self.text, &self.font(), self.w, 100_000.0) else { return };
        let (mut trailing, mut inside, mut m) = (BOOL(0), BOOL(0), DWRITE_HIT_TEST_METRICS::default());
        unsafe {
            let _ = l.HitTestPoint(x, y - self.top + self.scroll, &mut trailing, &mut inside, &mut m);
        }
        let pos = m.textPosition + if trailing.as_bool() { m.length } else { 0 };
        self.caret = byte_at(&self.text, pos);
        self.place_caret();
    }

    /// Up / down a visual line: hit-test one line above / below the caret.
    fn caret_line(&mut self, dir: f32) {
        let (x, y, h) = self.caret_xy();
        let target = y + h / 2.0 + dir * h;
        if target < 0.0 {
            self.caret = 0;
        } else {
            self.click_caret(x, target + self.top - self.scroll);
        }
        self.place_caret();
    }

    fn refresh_bar(&mut self) {
        self.speed_label.set_text(&format!("{}\u{00D7}", SPEEDS[self.prefs.speed]));
        if let Some((_, b)) = self.buttons.iter_mut().find(|(d, _)| *d == Do::Play) {
            if let crate::ui::Content::Glyph(l) = &mut b.content {
                l.set_text(if self.auto { "\u{E769}" } else { "\u{E768}" });
            }
            b.active = self.auto;
            b.theme_changed();
        }
    }

    fn act(&mut self, d: Do) {
        match d {
            Do::Play => {
                if !self.auto && self.scroll >= (self.body.h - self.view_h).max(0.0) {
                    self.scroll_to(0.0); // at the end: play from the top again
                }
                self.auto = !self.auto;
            }
            Do::Slower | Do::Faster => {
                self.prefs = self.prefs.faster(d == Do::Faster);
                self.prefs.save();
            }
            Do::Smaller | Do::Bigger => {
                self.prefs = self.prefs.bigger(d == Do::Bigger);
                self.prefs.save();
                self.rebuild_body();
            }
            Do::Paste => {
                let t = super::snippets::clipboard_text();
                if !t.trim().is_empty() {
                    save(&t);
                    self.text = t.replace("\r\n", "\n");
                    self.caret = 0;
                    self.scroll = 0.0;
                    self.auto = false;
                    self.rebuild_body();
                }
            }
            Do::Edit => self.set_editing(!self.editing),
        }
        self.refresh_bar();
        crate::motion::request_frame();
    }
}

impl View for NotesView {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let mut hit = None;
        for (d, b) in &mut self.buttons {
            if b.mouse(ev) && matches!(ev.kind, MouseKind::Up(Btn::Left)) {
                hit = Some(*d);
            }
        }
        crate::motion::request_frame(); // hover / press springs
        if let Some(d) = hit {
            self.act(d);
            return true;
        }
        match ev.kind {
            MouseKind::Wheel(n) => {
                self.scroll_to(self.scroll - n * s(WHEEL_PX));
                true
            }
            // Editing: a click on the text moves the caret there.
            MouseKind::Down(Btn::Left) if self.editing && ev.y > self.top => {
                self.click_caret(ev.x, ev.y);
                true
            }
            // Otherwise a click on the text plays / pauses.
            MouseKind::Up(Btn::Left) if !self.editing && ev.y > self.top => {
                self.act(Do::Play);
                true
            }
            _ => false,
        }
    }
    fn key(&mut self, vk: u32, down: bool) -> bool {
        if !self.editing || !down {
            return self.editing;
        }
        match vk {
            0x1B => return { self.set_editing(false); true }, // Esc
            0x26 => return { self.caret_line(-1.0); true },   // Up
            0x28 => return { self.caret_line(1.0); true },    // Down
            _ => {}
        }
        let (t, c) = (&mut self.text, self.caret);
        match vk {
            0x08 => self.caret = backspace(t, c),                        // Backspace
            0x2E if c < t.len() => delete(t, c),                         // Delete
            0x25 => self.caret = prev_char(t, c),                        // Left
            0x27 => self.caret = next_char(t, c),                        // Right
            0x24 => self.caret = line_start(t, c),                       // Home
            0x23 => self.caret = line_end(t, c),                         // End
            0x56 if unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0 => { // Ctrl+V
                let clip = super::snippets::clipboard_text();
                self.caret = insert(t, c, &clip);
            }
            _ => return true,
        }
        if matches!(vk, 0x08 | 0x2E | 0x56) {
            self.edited();
        } else {
            self.place_caret();
        }
        true
    }
    fn char(&mut self, ch: char) -> bool {
        if !self.editing {
            return false;
        }
        let s = match ch {
            '\r' | '\n' => "\n".to_string(),
            c if (c as u32) < 0x20 || c == '\u{7f}' => return true, // control chars are keys
            c => c.to_string(),
        };
        self.caret = insert(&mut self.text, self.caret, &s);
        self.edited();
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        let mut busy = false;
        for (_, b) in &mut self.buttons {
            busy |= b.tick(dt);
        }
        if self.auto {
            self.scroll_to(self.scroll + s(BASE_PX_S * SPEEDS[self.prefs.speed] as f64) * dt as f32);
            if self.scroll >= (self.body.h - self.view_h).max(0.0) {
                self.auto = false; // reached the end
                self.refresh_bar();
            }
        }
        busy || self.auto
    }
    fn theme_changed(&mut self) {
        let p = palette();
        self.hint.set_color(p.subtext);
        self.speed_label.set_color(p.subtext);
        self.body.set_color(p.text);
        for (_, b) in &mut self.buttons {
            b.theme_changed();
        }
    }
}

#[derive(Default)]
struct Notes {
    card: Option<Toast>,
}

impl Notes {
    fn toggle(&mut self) {
        if let Some(c) = self.card.as_mut().filter(|c| c.visible()) {
            c.key(0x1B, true); // finish editing (gives the keyboard back)
            c.hide();
            return;
        }
        if self.card.is_none() {
            self.card = Toast::new().ok();
            if let Some(c) = &self.card {
                // The whole point: you see it, the screen share and recordings don't.
                let ok = unsafe { SetWindowDisplayAffinity(c.hwnd(), WDA_EXCLUDEFROMCAPTURE) }.is_ok();
                crate::dlog(&format!("notes: hidden from capture: {ok}"));
            }
        }
        if let Some(c) = &mut self.card {
            let hwnd = c.hwnd();
            c.show_with_radius(Box::new(NotesView::new(load(), hwnd)), Some(s(18.0)));
        }
    }
}

impl Plugin for Notes {
    fn name(&self) -> &'static str {
        "notes"
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Hotkey(Hotkey::Notes) => self.toggle(),
            Event::Mouse { win, ev } => {
                if let Some(c) = self.card.as_mut().filter(|c| c.id() == *win) {
                    c.mouse(*ev);
                }
            }
            Event::Key { win, vk, down } => {
                if let Some(c) = self.card.as_mut().filter(|c| c.id() == *win) {
                    c.key(*vk, *down);
                }
            }
            Event::Char { win, ch } => {
                if let Some(c) = self.card.as_mut().filter(|c| c.id() == *win) {
                    c.char(*ch);
                }
            }
            // Clicked away while editing: stop editing (the card goes back to never taking focus).
            Event::Activate { win, active: false } => {
                if let Some(c) = self.card.as_mut().filter(|c| c.id() == *win) {
                    c.key(0x1B, true);
                }
            }
            _ => {}
        }
    }

    fn tick(&mut self, dt: f64) -> bool {
        self.card.as_mut().is_some_and(|c| c.tick(dt))
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Notes::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_stays_inside_the_text() {
        assert_eq!(clamp_scroll(-30.0, 800.0, 160.0), 0.0);
        assert_eq!(clamp_scroll(100.0, 800.0, 160.0), 100.0);
        assert_eq!(clamp_scroll(5000.0, 800.0, 160.0), 640.0);
        assert_eq!(clamp_scroll(50.0, 100.0, 160.0), 0.0); // short notes don't scroll
    }

    #[test]
    fn editing_text() {
        let mut t = String::from("Hello\nwörld");
        let mut c = t.len();
        c = backspace(&mut t, c);
        assert_eq!((t.as_str(), c), ("Hello\nwörl", t.len()));
        c = line_start(&t, c);
        assert_eq!(&t[c..], "wörl");
        c = insert(&mut t, c, "big\r\n");
        assert_eq!(t, "Hello\nbig\nwörl");
        assert_eq!(line_end(&t, 0), 5);
        let o = t.find('ö').unwrap();
        assert_eq!(next_char(&t, o), o + 2); // ö is two bytes
        assert_eq!(prev_char(&t, o + 2), o);
        delete(&mut t, o);
        assert_eq!(t, "Hello\nbig\nwrl");
        assert_eq!(backspace(&mut t, 0), 0); // nothing before the start
        assert!(c > 0);
        let u = "añb😀c";
        for i in [0, 1, 3, 4, 8, 9] {
            assert_eq!(byte_at(u, utf16_at(u, i)), i);
        }
    }

    #[test]
    fn speed_and_size_stay_in_range() {
        let p = Prefs::default();
        assert_eq!(SPEEDS[p.speed], 1.0);
        let mut q = p;
        for _ in 0..20 {
            q = q.faster(true).bigger(true);
        }
        assert_eq!((SPEEDS[q.speed], q.size), (3.0, SIZE_MAX));
        for _ in 0..20 {
            q = q.faster(false).bigger(false);
        }
        assert_eq!((SPEEDS[q.speed], q.size), (0.5, SIZE_MIN));
    }
}
