//! Text snippets: type a short trigger like `;mail` anywhere and it turns into your saved text.
//! The input thread watches what's typed (input.rs) and posts `Hotkey::Snippet(i)` the moment a
//! trigger completes; here we erase the trigger and type the text in its place. Triggers must
//! start with `;` so ordinary typing never expands. Snippets live in
//! %APPDATA%\LumiBar\snippets.json and are edited from a sheet ("Text snippets" in search).

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_RETURN, VK_SHIFT, VK_TAB};
use windows::UI::Composition::{ContainerVisual, Visual};

use super::notify::{toast, Icon};
use super::Plugin;
use crate::event::{Btn, Event, Hotkey, MouseEv, MouseKind};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion::{self, Rect};
use crate::sheet::{self, Anchor};
use crate::theme::{palette, settings};
use crate::ui::{view, Fill, Label, View};
use crate::win;

const KEY: &str = "snippets";
/// Every trigger starts with this, so normal typing is never expanded.
pub const PREFIX: char = ';';
const MAX_TYPED: usize = 48;

// ───────────────────────────── matching (input thread) ─────────────────────────────

/// Rolling buffer of the characters just typed, owned by the keyboard-hook thread.
pub struct Typed {
    buf: String,
}

impl Typed {
    pub const fn new() -> Typed {
        Typed { buf: String::new() }
    }
    pub fn reset(&mut self) {
        self.buf.clear();
    }
    pub fn back(&mut self) {
        self.buf.pop();
    }
    pub fn push(&mut self, c: char) {
        self.buf.push(c);
        let n = self.buf.chars().count();
        if n > MAX_TYPED {
            self.buf = self.buf.chars().skip(n - MAX_TYPED).collect();
        }
    }
    /// Index of the longest trigger the buffer now ends with (triggers are lower-case;
    /// matching ignores case so Caps Lock doesn't matter).
    pub fn matched(&self, triggers: &[String]) -> Option<usize> {
        let typed = self.buf.to_lowercase();
        triggers.iter().enumerate().filter(|(_, t)| typed.ends_with(t.as_str())).max_by_key(|(_, t)| t.len()).map(|(i, _)| i)
    }
}

impl Typed {
    /// The buffer ends with `word` (lower-case) typed as the start of a word, not inside one.
    pub fn ends_with_word(&self, word: &str) -> bool {
        let typed = self.buf.to_lowercase();
        typed.strip_suffix(word).is_some_and(|before| !before.chars().last().is_some_and(char::is_alphanumeric))
    }
}

pub fn valid_trigger(t: &str) -> bool {
    t.starts_with(PREFIX) && t.chars().count() >= 3 && !t.chars().any(|c| c.is_whitespace() || c.is_control())
}

// ───────────────────────────── storage ─────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Snip {
    trigger: String,
    text: String,
}

thread_local! {
    static SNIPS: RefCell<Vec<Snip>> = const { RefCell::new(Vec::new()) };
    /// Published trigger index → SNIPS index.
    static MAP: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    static ANNOUNCED: Cell<bool> = const { Cell::new(false) };
}

fn file() -> PathBuf {
    crate::install::data_root("APPDATA").map(PathBuf::from).unwrap_or_default().join(crate::DATA_DIR).join("snippets.json")
}

fn seed() -> Vec<Snip> {
    vec![
        Snip { trigger: ";mail".into(), text: "you@example.com".into() },
        Snip { trigger: ";date".into(), text: "{date}".into() },
        Snip { trigger: ";shrug".into(), text: "¯\\_(ツ)_/¯".into() },
    ]
}

/// A state file's text, or None when there is none yet. One that can't be read (or isn't `valid`)
/// is moved aside as "<name>.<seconds>.bad" and reads as "", so saving never destroys it.
pub(super) fn read_or_aside(path: &Path, valid: impl Fn(&str) -> bool) -> Option<String> {
    match std::fs::read_to_string(path) {
        Ok(t) if valid(&t) => return Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        _ => {}
    }
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let mut bad = path.as_os_str().to_owned();
    bad.push(format!(".{secs}.bad"));
    let moved = std::fs::rename(path, &bad);
    crate::dlog(&format!("unreadable {}: set aside ({})", path.display(), moved.is_ok()));
    Some(String::new())
}

/// The saved list; a missing file is seeded with examples (a broken one is left alone).
fn parse(text: Option<&str>) -> (Vec<Snip>, bool) {
    match text {
        None => (seed(), true),
        Some(t) => (serde_json::from_str(t).unwrap_or_default(), false),
    }
}

fn load() {
    let text = read_or_aside(&file(), |t| serde_json::from_str::<Vec<Snip>>(t).is_ok());
    let (list, seeded) = parse(text.as_deref());
    SNIPS.with(|s| *s.borrow_mut() = list);
    if seeded {
        save();
    }
}

fn save() {
    let json = SNIPS.with(|s| serde_json::to_string_pretty(&*s.borrow()).unwrap_or_default());
    let _ = crate::theme::write_atomic(&file(), json.as_bytes());
}

/// Board (any thread): the saved (trigger, text) pairs, read from the file the UI keeps current.
pub(crate) fn list() -> Vec<(String, String)> {
    parse(std::fs::read_to_string(file()).ok().as_deref()).0.into_iter().map(|s| (s.trigger, s.text)).collect()
}

/// Board (any thread): replace every snippet. Invalid triggers, empty texts and repeated
/// triggers are dropped (`list()` shows what was kept); the UI thread reloads and re-arms.
pub(crate) fn set_all(list: Vec<(String, String)>) {
    let clean = sanitize(list);
    let _ = crate::theme::write_atomic(&file(), serde_json::to_string_pretty(&clean).unwrap_or_default().as_bytes());
    crate::event::run_on_ui(|| {
        load();
        publish();
    });
}

fn sanitize(list: Vec<(String, String)>) -> Vec<Snip> {
    let mut out: Vec<Snip> = Vec::new();
    for (trigger, text) in list {
        let trigger = trigger.trim().to_string();
        if valid_trigger(&trigger) && !text.is_empty() && !out.iter().any(|s| s.trigger.eq_ignore_ascii_case(&trigger)) {
            out.push(Snip { trigger, text });
        }
    }
    out
}

/// Hand the input thread the triggers to watch (none when the feature is off).
fn publish() {
    let on = settings().snippets;
    let (triggers, map): (Vec<String>, Vec<usize>) = SNIPS.with(|s| s.borrow().iter().enumerate().filter(|(_, x)| on && valid_trigger(&x.trigger)).map(|(i, x)| (x.trigger.to_lowercase(), i)).unzip());
    MAP.with(|m| *m.borrow_mut() = map);
    if let Ok(mut t) = crate::input::SNIPPET_TRIGGERS.lock() {
        *t = triggers;
    }
}

// ───────────────────────────── expansion ─────────────────────────────

/// Longer expansions (or several lines) are pasted, not typed: apps like Windows 11 Notepad drop
/// and repeat characters when hundreds of injected keystrokes arrive at once, and chat boxes
/// would send at the first typed Enter.
const TYPE_MAX: usize = 32;
/// Your own clipboard comes back this long after a pasted expansion.
const TIMER_RESTORE: usize = 0x5E51;
const RESTORE_MS: u32 = 700;

thread_local! {
    /// The clipboard to put back after a pasted expansion: (format, bytes).
    static RESTORE: RefCell<Option<Clip>> = const { RefCell::new(None) };
}

type Clip = Vec<(u32, Vec<u8>)>;
const CF_UNICODETEXT: u32 = 13;

/// Everything on the clipboard we can put back: text, rich text, a picture, copied files.
/// ponytail: only these formats; app-private ones (Excel cells as cells, files inside a zip) are
/// not kept. Add their format name here if one is missed.
fn clipboard_all() -> Clip {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{IsClipboardFormatAvailable, RegisterClipboardFormatW};
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    const CF_DIB: u32 = 8;
    const CF_HDROP: u32 = 15;
    let mut out = Clip::new();
    unsafe {
        if OpenClipboard(win::msg_hwnd()).is_err() {
            return out;
        }
        let named = ["HTML Format", "Rich Text Format", "PNG", "Preferred DropEffect"].map(|n| RegisterClipboardFormatW(&HSTRING::from(n)));
        for f in [CF_UNICODETEXT, CF_DIB, CF_HDROP].into_iter().chain(named) {
            if IsClipboardFormatAvailable(f).is_err() {
                continue;
            }
            let Ok(h) = GetClipboardData(f) else { continue };
            let g = HGLOBAL(h.0);
            let n = GlobalSize(g);
            let p = GlobalLock(g) as *const u8;
            if !p.is_null() {
                out.push((f, std::slice::from_raw_parts(p, n).to_vec()));
                let _ = GlobalUnlock(g);
            }
        }
        let _ = CloseClipboard();
    }
    out
}

fn clip_text(clip: &Clip) -> String {
    let Some((_, b)) = clip.iter().find(|(f, _)| *f == CF_UNICODETEXT) else { return String::new() };
    let w: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&u| u != 0).collect();
    String::from_utf16_lossy(&w)
}

/// What the user had on the clipboard: a restore still pending wins, because then the clipboard
/// holds our previous expansion.
fn users_clip(pending: Option<Clip>, now: impl FnOnce() -> Clip) -> Clip {
    pending.unwrap_or_else(now)
}

/// Fill in {date}, {time} and {clipboard} ({paste} is the same: whatever you copied).
fn expand_tokens(text: &str, date: &str, time: &str, clip: &str) -> String {
    text.replace("{date}", date).replace("{time}", time).replace("{clipboard}", clip).replace("{paste}", clip)
}

fn pasted(text: &str) -> bool {
    text.chars().count() > TYPE_MAX || text.contains('\n')
}

/// Put `text` on the clipboard marked private: Windows clipboard history and LumiBar's own
/// history (plugins::clipboard::is_private) both skip it.
fn set_private_clipboard(text: &str) -> bool {
    set_clipboard(&[(CF_UNICODETEXT, text.encode_utf16().chain(Some(0)).flat_map(u16::to_le_bytes).collect())])
}

/// The same for any formats. False = nothing was put there.
fn set_clipboard(clip: &[(u32, Vec<u8>)]) -> bool {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{EmptyClipboard, RegisterClipboardFormatW, SetClipboardData};
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    unsafe fn put(format: u32, bytes: &[u8]) -> Option<()> {
        let h: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1)).ok()?;
        let p = GlobalLock(h) as *mut u8;
        if p.is_null() {
            return None;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let _ = GlobalUnlock(h);
        SetClipboardData(format, HANDLE(h.0)).ok().map(|_| ())
    }
    unsafe {
        if OpenClipboard(win::msg_hwnd()).is_err() {
            return false;
        }
        let ok = EmptyClipboard().is_ok() && clip.iter().fold(false, |ok, (f, b)| put(*f, b).is_some() || ok);
        let _ = put(RegisterClipboardFormatW(&HSTRING::from("ExcludeClipboardContentFromMonitorProcessing")), &[0]);
        let _ = put(RegisterClipboardFormatW(&HSTRING::from("CanIncludeInClipboardHistory")), &0u32.to_le_bytes());
        let _ = CloseClipboard();
        ok
    }
}

fn now_strings() -> (String, String) {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let month = MONTHS.get((t.wMonth as usize).wrapping_sub(1)).copied().unwrap_or("");
    (format!("{} {} {}", t.wDay, month, t.wYear), format!("{:02}:{:02}", t.wHour, t.wMinute))
}

pub(super) fn clipboard_text() -> String {
    unsafe {
        if OpenClipboard(win::msg_hwnd()).is_err() {
            return String::new();
        }
        // CF_UNICODETEXT
        let out = GetClipboardData(13).ok().and_then(|h| super::clipboard::global_text(h)).unwrap_or_default();
        let _ = CloseClipboard();
        out
    }
}

/// Typing into a password box, or into LumiBar itself: leave it alone.
fn unsafe_target() -> bool {
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};
    let fg = crate::shell::foreground();
    let (_, pid) = crate::shell::exe_of(win::hwnd_of(fg));
    if pid == std::process::id() {
        return true;
    }
    unsafe {
        let Ok(ui) = CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER) else { return false };
        ui.GetFocusedElement().ok().and_then(|e| e.CurrentIsPassword().ok()).is_some_and(|b| b.as_bool())
    }
}

pub(super) fn key_input(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: crate::input::NEXUS_TAG } } }
}

/// The keystrokes that erase `erase` characters and type `text` (all tagged as ours).
pub(super) fn keystrokes(erase: usize, text: &str) -> Vec<INPUT> {
    let mut v = Vec::new();
    let tap = |v: &mut Vec<INPUT>, vk: VIRTUAL_KEY| {
        v.push(key_input(vk, 0, KEYBD_EVENT_FLAGS(0)));
        v.push(key_input(vk, 0, KEYEVENTF_KEYUP));
    };
    for _ in 0..erase {
        tap(&mut v, VK_BACK);
    }
    for c in text.chars() {
        match c {
            '\r' => {}
            '\n' => tap(&mut v, VK_RETURN),
            '\t' => tap(&mut v, VK_TAB),
            _ => {
                let mut units = [0u16; 2];
                for &u in c.encode_utf16(&mut units).iter() {
                    v.push(key_input(VIRTUAL_KEY(0), u, KEYEVENTF_UNICODE));
                    v.push(key_input(VIRTUAL_KEY(0), u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                }
            }
        }
    }
    v
}

fn expand(published: usize) {
    let Some(snip) = MAP.with(|m| m.borrow().get(published).copied()).and_then(|i| SNIPS.with(|s| s.borrow().get(i).cloned())) else { return };
    if unsafe_target() {
        return;
    }
    let (date, time) = now_strings();
    let pending = RESTORE.with(|r| r.borrow_mut().take());
    let waiting = pending.is_some();
    let old = users_clip(pending, clipboard_all);
    let text = expand_tokens(&snip.text, &date, &time, &clip_text(&old));
    let erase = snip.trigger.chars().count();
    let inputs = if pasted(&text) && set_private_clipboard(&text) {
        // Erase the trigger, Ctrl+V, then give the clipboard back once the app has pasted.
        let mut v = keystrokes(erase, "");
        v.push(key_input(VK_CONTROL, 0, KEYBD_EVENT_FLAGS(0)));
        v.push(key_input(VIRTUAL_KEY(b'V' as u16), 0, KEYBD_EVENT_FLAGS(0)));
        v.push(key_input(VIRTUAL_KEY(b'V' as u16), 0, KEYEVENTF_KEYUP));
        v.push(key_input(VK_CONTROL, 0, KEYEVENTF_KEYUP));
        RESTORE.with(|r| *r.borrow_mut() = Some(old));
        win::set_timer(TIMER_RESTORE, RESTORE_MS);
        v
    } else {
        if waiting {
            RESTORE.with(|r| *r.borrow_mut() = Some(old)); // typed: the earlier restore still runs
        }
        keystrokes(erase, &text)
    };
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
    if !ANNOUNCED.with(|a| a.replace(true)) {
        island::show(Activity {
            key: "snippet".into(),
            priority: 50,
            view: toast(Icon::Glyph("\u{E8C8}", palette().accent), &format!("Snippet {} expanded", snip.trigger), ""),
            expanded: None,
            duration: Some(2.4),
            on_click: Some(std::rc::Rc::new(open_sheet)),
        });
    }
}

// ───────────────────────────── editor sheet ─────────────────────────────

pub fn open_sheet() {
    if sheet::is_open(KEY) {
        sheet::close(Some(KEY));
        return;
    }
    sheet::open(KEY, view(SnippetsView::new()), Anchor::Island, true);
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    New,
    Row(usize),
    Delete(usize),
    Trigger,
    Text,
    Save,
    Cancel,
}

struct Edit {
    idx: Option<usize>,
    trigger: String,
    text: String,
    /// 0 = trigger field, 1 = text field.
    field: u8,
    error: String,
}

struct SnippetsView {
    root: ContainerVisual,
    fills: Vec<Fill>,
    labels: Vec<Label>,
    hits: Vec<(Rect, Hit)>,
    hover: Fill,
    edit: Option<Edit>,
    pressed: Option<Hit>,
    w: f32,
    h: f32,
}

const MAX_ROWS: usize = 8;

fn one_line(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', " \u{21B5} ")
}

impl SnippetsView {
    fn new() -> SnippetsView {
        let root = container();
        let hover = Fill::new(palette().inner_hover);
        add(&root, &hover.visual);
        hover.visual.opacity(0.0);
        let mut v = SnippetsView { root, fills: Vec::new(), labels: Vec::new(), hits: Vec::new(), hover, edit: None, pressed: None, w: s(440.0), h: s(120.0) };
        v.rebuild();
        v
    }

    fn fill(&mut self, r: Rect, color: windows::UI::Color, radius: f64) {
        let f = Fill::new(color);
        f.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32, radius as f32);
        add(&self.root, &f.visual);
        self.fills.push(f);
    }

    fn label(&mut self, text: &str, font: Font, color: windows::UI::Color, x: f64, y: f64, max_w: f64) -> (f64, f64) {
        let l = Label::new(text, font, color, max_w as f32);
        l.pos(x as f32, y as f32);
        add(&self.root, &l.visual);
        let size = (l.w as f64, l.h as f64);
        self.labels.push(l);
        size
    }

    fn rebuild(&mut self) {
        for f in self.fills.drain(..) {
            remove(&self.root, &f.visual);
        }
        for l in self.labels.drain(..) {
            remove(&self.root, &l.visual);
        }
        self.hits.clear();
        self.hover.visual.opacity(0.0);
        let p = palette();
        let (pad, w) = (sd(14.0), sd(440.0));
        let inner = w - pad * 2.0;
        let mut y = pad;
        if let Some(e) = self.edit.take() {
            let cap = |s: &mut Self, t: &str, y: f64| s.label(t, Font::text(11.5), p.subtext, pad + sd(2.0), y, inner).1;
            for (i, (name, value, hint, hit)) in [("Trigger", &e.trigger, "e.g. ;addr", Hit::Trigger), ("Text", &e.text, "What it expands to · {date} {time} {clipboard}", Hit::Text)].into_iter().enumerate() {
                y += cap(self, name, y) + sd(4.0);
                let fh = sd(36.0);
                let r = Rect::new(pad, y, inner, fh);
                let active = e.field == i as u8;
                self.fill(r, if active { p.inner_hover } else { p.inner }, sd(10.0));
                let (text, color) = if value.is_empty() && !active { (hint.to_string(), p.subtext) } else { (format!("{}{}", one_line(value), if active { "\u{258F}" } else { "" }), p.text) };
                let lh = measure(&text, &Font::text(13.5), (inner - sd(24.0)) as f32).1 as f64;
                self.label(&text, Font::text(13.5), color, pad + sd(12.0), y + (fh - lh) / 2.0, inner - sd(24.0));
                self.hits.push((r, hit));
                y += fh + sd(10.0);
            }
            if !e.error.is_empty() {
                y += self.label(&e.error, Font::text(12.0), rgba(255, 105, 97, 255), pad + sd(2.0), y, inner).1 + sd(8.0);
            }
            let (bw, bh) = (sd(96.0), sd(34.0));
            let save = Rect::new(w - pad - bw, y, bw, bh);
            let cancel = Rect::new(save.x - sd(8.0) - bw, y, bw, bh);
            self.fill(save, p.accent, sd(10.0));
            self.fill(cancel, p.inner, sd(10.0));
            for (r, t, c, hit) in [(save, "Save", rgba(255, 255, 255, 255), Hit::Save), (cancel, "Cancel", p.text, Hit::Cancel)] {
                let (lw, lh) = measure(t, &Font::semibold(13.0), 200.0);
                self.label(t, Font::semibold(13.0), c, r.cx() - lw as f64 / 2.0, r.cy() - lh as f64 / 2.0, 200.0);
                self.hits.push((r, hit));
            }
            y += bh + sd(6.0);
            self.label("Tab next field · Shift+Enter new line · Enter save · Esc cancel", Font::text(11.0), p.subtext, pad + sd(2.0), y, inner);
            y += sd(18.0);
            self.edit = Some(e);
        } else {
            let (_, th) = self.label("Text snippets", Font::semibold(15.0), p.text, pad + sd(2.0), y + sd(4.0), inner);
            let nb = Rect::new(w - pad - sd(84.0), y, sd(84.0), sd(30.0));
            self.fill(nb, p.inner, sd(10.0));
            let (lw, lh) = measure("+  New", &Font::semibold(12.5), 200.0);
            self.label("+  New", Font::semibold(12.5), p.text, nb.cx() - lw as f64 / 2.0, nb.cy() - lh as f64 / 2.0, 200.0);
            self.hits.push((nb, Hit::New));
            y += (th + sd(8.0)).max(sd(38.0));
            let snips = SNIPS.with(|s| s.borrow().clone());
            let rh = sd(44.0);
            for (i, sn) in snips.iter().enumerate().take(MAX_ROWS) {
                let r = Rect::new(pad, y, inner, rh);
                let (tw, tlh) = self.label(&sn.trigger, Font::semibold(13.5), p.accent, pad + sd(12.0), y + (rh - sd(18.0)) / 2.0, sd(120.0));
                let _ = tlh;
                let tx = pad + sd(12.0) + tw.max(sd(70.0)) + sd(12.0);
                self.label(&one_line(&sn.text), Font::text(13.0), p.subtext, tx, y + (rh - sd(18.0)) / 2.0, w - tx - pad - sd(44.0));
                let del = Rect::new(w - pad - sd(36.0), y + (rh - sd(28.0)) / 2.0, sd(28.0), sd(28.0));
                let (dw, dh) = measure("\u{E74D}", &Font::icon(13.0), 40.0);
                self.label("\u{E74D}", Font::icon(13.0), p.subtext, del.cx() - dw as f64 / 2.0, del.cy() - dh as f64 / 2.0, 40.0);
                self.hits.push((del, Hit::Delete(i)));
                self.hits.push((r, Hit::Row(i)));
                y += rh;
            }
            if snips.is_empty() {
                y += self.label("No snippets yet — add one with New", Font::text(13.0), p.subtext, pad + sd(12.0), y + sd(6.0), inner).1 + sd(14.0);
            } else if snips.len() > MAX_ROWS {
                // ponytail: no scrolling; past 8 snippets the rest still expand but aren't listed.
                y += self.label(&format!("+ {} more in snippets.json", snips.len() - MAX_ROWS), Font::text(12.0), p.subtext, pad + sd(12.0), y + sd(4.0), inner).1 + sd(8.0);
            }
            y += sd(6.0);
            let note = if settings().snippets { "Type a trigger anywhere and it expands · {date} {time} {clipboard}" } else { "Snippets are off in LumiBar settings" };
            y += self.label(note, Font::text(11.5), p.subtext, pad + sd(2.0), y, inner).1;
        }
        self.w = w as f32;
        self.h = (y + pad) as f32;
        motion::request_frame();
    }

    fn hit(&self, x: f64, y: f64) -> Option<Hit> {
        self.hits.iter().find(|(r, _)| r.contains(x, y)).map(|(_, h)| *h)
    }

    fn start_edit(&mut self, idx: Option<usize>) {
        let (trigger, text) = idx.and_then(|i| SNIPS.with(|s| s.borrow().get(i).cloned())).map(|s| (s.trigger, s.text)).unwrap_or_else(|| (PREFIX.to_string(), String::new()));
        self.edit = Some(Edit { idx, trigger, text, field: if idx.is_some() { 1 } else { 0 }, error: String::new() });
        self.rebuild();
    }

    fn commit(&mut self) {
        let Some(e) = self.edit.as_mut() else { return };
        let trigger = e.trigger.trim().to_string();
        let taken = SNIPS.with(|s| s.borrow().iter().enumerate().any(|(i, x)| Some(i) != e.idx && x.trigger.eq_ignore_ascii_case(&trigger)));
        e.error = if !valid_trigger(&trigger) {
            format!("A trigger starts with {PREFIX}, has 3+ characters and no spaces")
        } else if taken {
            "That trigger is already used".into()
        } else if e.text.is_empty() {
            "Add the text it expands to".into()
        } else {
            String::new()
        };
        if e.error.is_empty() {
            let snip = Snip { trigger, text: e.text.clone() };
            SNIPS.with(|s| {
                let mut s = s.borrow_mut();
                match e.idx {
                    Some(i) if i < s.len() => s[i] = snip,
                    _ => s.push(snip),
                }
            });
            save();
            publish();
            self.edit = None;
        }
        self.rebuild();
    }

    fn delete(&mut self, i: usize) {
        SNIPS.with(|s| {
            let mut s = s.borrow_mut();
            if i < s.len() {
                s.remove(i);
            }
        });
        save();
        publish();
        self.rebuild();
    }

    fn field_mut(&mut self) -> Option<&mut String> {
        self.edit.as_mut().map(|e| if e.field == 0 { &mut e.trigger } else { &mut e.text })
    }

    fn act(&mut self, h: Hit) {
        match h {
            Hit::New => self.start_edit(None),
            Hit::Row(i) => self.start_edit(Some(i)),
            Hit::Delete(i) => self.delete(i),
            Hit::Trigger | Hit::Text => {
                if let Some(e) = self.edit.as_mut() {
                    e.field = if h == Hit::Trigger { 0 } else { 1 };
                }
                self.rebuild();
            }
            Hit::Save => self.commit(),
            Hit::Cancel => {
                self.edit = None;
                self.rebuild();
            }
        }
    }
}

impl View for SnippetsView {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let hit = self.hit(ev.x as f64, ev.y as f64);
        match ev.kind {
            MouseKind::Move | MouseKind::Leave => {
                let row = match hit {
                    Some(Hit::Row(i) | Hit::Delete(i)) if ev.kind == MouseKind::Move => self.hits.iter().find(|(_, h)| *h == Hit::Row(i)).map(|(r, _)| *r),
                    _ => None,
                };
                match row {
                    Some(r) => {
                        self.hover.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32, s(10.0));
                        self.hover.visual.opacity(1.0);
                    }
                    None => self.hover.visual.opacity(0.0),
                }
                win::set_hand_cursor(hit.is_some());
            }
            MouseKind::Down(Btn::Left) => self.pressed = hit,
            MouseKind::Up(Btn::Left) => {
                if let (Some(p), Some(h)) = (self.pressed.take(), hit) {
                    if p == h {
                        self.act(h);
                    }
                }
            }
            _ => {}
        }
        true
    }
    fn key(&mut self, vk: u32, down: bool) -> bool {
        if !down || self.edit.is_none() {
            return false;
        }
        let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
        let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
        match vk {
            0x1B => {
                self.edit = None;
                self.rebuild();
            }
            0x09 => {
                if let Some(e) = self.edit.as_mut() {
                    e.field ^= 1;
                }
                self.rebuild();
            }
            0x0D if shift && self.edit.as_ref().is_some_and(|e| e.field == 1) => {
                if let Some(f) = self.field_mut() {
                    f.push('\n');
                }
                self.rebuild();
            }
            0x0D => {
                if self.edit.as_ref().is_some_and(|e| e.field == 0) {
                    if let Some(e) = self.edit.as_mut() {
                        e.field = 1;
                    }
                    self.rebuild();
                } else {
                    self.commit();
                }
            }
            0x08 => {
                if let Some(f) = self.field_mut() {
                    f.pop();
                }
                self.rebuild();
            }
            0x56 if ctrl => {
                let clip = clipboard_text();
                let trigger_field = self.edit.as_ref().is_some_and(|e| e.field == 0);
                if let Some(f) = self.field_mut() {
                    if trigger_field {
                        f.extend(clip.chars().filter(|c| !c.is_whitespace()).take(24));
                    } else {
                        f.push_str(&clip.replace("\r\n", "\n"));
                    }
                }
                self.rebuild();
            }
            _ => return false,
        }
        true
    }
    fn char(&mut self, ch: char) -> bool {
        let Some(e) = self.edit.as_ref() else { return false };
        if ch.is_control() || (e.field == 0 && (ch.is_whitespace() || e.trigger.chars().count() >= 24)) || (e.field == 1 && e.text.chars().count() >= 2000) {
            return e.field == 0 || !ch.is_control();
        }
        if let Some(f) = self.field_mut() {
            f.push(ch);
        }
        self.rebuild();
        true
    }
    fn theme_changed(&mut self) {
        self.hover.set_color(palette().inner_hover);
        self.rebuild();
    }
}

// ───────────────────────────── plugin ─────────────────────────────

struct Snippets;

impl Plugin for Snippets {
    fn name(&self) -> &'static str {
        "snippets"
    }

    fn init(&mut self) {
        load();
        publish();
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Hotkey(Hotkey::Snippet(i)) if settings().snippets => expand(*i as usize),
            Event::Timer(TIMER_RESTORE) => {
                win::kill_timer(TIMER_RESTORE);
                if let Some(old) = RESTORE.with(|r| r.borrow_mut().take()) {
                    set_clipboard(&old); // nothing was there: emptied again
                }
            }
            Event::ThemeChanged => publish(),
            _ => {}
        }
    }

    fn shutdown(&mut self) {
        if let Ok(mut t) = crate::input::SNIPPET_TRIGGERS.lock() {
            t.clear();
        }
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Snippets)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trig(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn buffer_matching_and_resets() {
        let t = trig(&[";mail", "il", ";date"]);
        let mut b = Typed::new();
        for c in "hi ;mai".chars() {
            b.push(c);
        }
        assert_eq!(b.matched(&t), None); // not complete yet
        b.push('l');
        assert_eq!(b.matched(&t), Some(0)); // ";mail" and "il" both end it: longest wins
        b.back();
        b.back();
        assert_eq!(b.matched(&t), None); // ";ma" after backspaces
        b.reset();
        for c in ";DATE".chars() {
            b.push(c);
        }
        assert_eq!(b.matched(&t), Some(2)); // Caps Lock doesn't matter
        // Rolling buffer stays bounded and still matches at the end.
        let mut b = Typed::new();
        for _ in 0..200 {
            b.push('x');
        }
        for c in ";mail".chars() {
            b.push(c);
        }
        assert_eq!(b.matched(&t), Some(0));
        assert!(b.buf.chars().count() <= MAX_TYPED);
    }

    #[test]
    fn only_prefixed_triggers() {
        assert!(valid_trigger(";mail"));
        assert!(valid_trigger(";ok"));
        assert!(!valid_trigger(";a")); // too short
        assert!(!valid_trigger("mail")); // no prefix: ordinary words never expand
        assert!(!valid_trigger(";my mail"));
    }

    #[test]
    fn tokens() {
        assert_eq!(expand_tokens("Today is {date} at {time}: {clipboard}", "18 Nov 2026", "07:40", "hello"), "Today is 18 Nov 2026 at 07:40: hello");
        assert_eq!(expand_tokens("no tokens", "d", "t", "c"), "no tokens");
    }

    #[test]
    fn load_and_seed() {
        let (list, seeded) = parse(None);
        assert!(seeded);
        assert_eq!(list.len(), 3);
        assert!(list.iter().all(|s| valid_trigger(&s.trigger)));
        let (list, seeded) = parse(Some(r#"[{"trigger":";hi","text":"Hello!"}]"#));
        assert!(!seeded);
        assert_eq!(list, vec![Snip { trigger: ";hi".into(), text: "Hello!".into() }]);
        let (list, seeded) = parse(Some("not json"));
        assert!(!seeded && list.is_empty()); // a broken file is never overwritten with examples
    }

    #[test]
    fn unreadable_files_are_set_aside() {
        let dir = std::env::temp_dir().join(format!("lumibar-aside-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("notes.txt");
        assert_eq!(read_or_aside(&f, |_| true), None); // missing: seed it
        std::fs::write(&f, "hello").unwrap();
        assert_eq!(read_or_aside(&f, |_| true).as_deref(), Some("hello"));
        std::fs::write(&f, b"caf\xE9").unwrap(); // saved as ANSI
        assert_eq!(read_or_aside(&f, |_| true).as_deref(), Some(""));
        assert!(!f.exists());
        let kept: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read(kept[0].path()).unwrap(), b"caf\xE9");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_users_clipboard_survives_two_expansions() {
        let text = |t: &str| -> Clip { vec![(CF_UNICODETEXT, t.encode_utf16().chain(Some(0)).flat_map(u16::to_le_bytes).collect())] };
        assert_eq!(clip_text(&text("héllo")), "héllo");
        assert_eq!(clip_text(&vec![(8, vec![1, 2, 3])]), ""); // a picture has no text
        assert_eq!(users_clip(None, || text("mine")), text("mine"));
        assert_eq!(users_clip(Some(text("mine")), || text("our last expansion")), text("mine"));
    }

    #[test]
    fn board_set_all_drops_invalid() {
        let v = |a: &str, b: &str| (a.to_string(), b.to_string());
        let got = sanitize(vec![v(" ;sig ", "Regards"), v(";SIG", "dupe"), v("sig", "no prefix"), v(";x", "short"), v(";empty", ""), v(";a b", "space")]);
        assert_eq!(got, vec![Snip { trigger: ";sig".into(), text: "Regards".into() }]);
    }

    #[test]
    fn keystrokes_erase_then_type() {
        let k = keystrokes(5, "a\nb");
        // 5 backspaces (down+up) + 'a' (down+up) + Enter (down+up) + 'b' (down+up)
        assert_eq!(k.len(), 10 + 2 + 2 + 2);
        // Short single lines are typed; long or multi-line expansions are pasted.
        assert!(!pasted("Thank you very much!"));
        assert!(pasted("Line one\nLine two"));
        assert!(pasted(&"x".repeat(TYPE_MAX + 1)));
        assert_eq!(expand_tokens("Case:\n{paste}", "", "", "copied"), "Case:\ncopied");
        let emoji = keystrokes(0, "😀");
        assert_eq!(emoji.len(), 4); // surrogate pair
    }
}
