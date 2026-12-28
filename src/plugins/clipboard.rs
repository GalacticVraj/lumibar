//! Clipboard history: the last 30 copies (text, images, files) in memory, pinned text kept on
//! disk. Win+Shift+V or a click on the "Copied" island toast opens a searchable sheet; picking
//! an entry puts it back on the clipboard, returns focus to the previous window and pastes.
//! Content apps mark as private (password managers) is never recorded.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use windows::core::HSTRING;
use windows::Win32::Foundation::{BOOL, HANDLE, HGLOBAL, POINT};
use windows::Win32::Graphics::Imaging::{IWICBitmapSource, WICBitmapCacheOnLoad, WICBitmapInterpolationModeFant};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::Input::KeyboardAndMouse::{keybd_event, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VK_CONTROL, VK_V};
use windows::Win32::UI::Shell::{DragQueryFileW, DROPFILES, HDROP};
use windows::UI::Composition::{ContainerVisual, Visual};

use super::notify::{toast, Icon};
use super::Plugin;
use crate::event::{Btn, Event, Hotkey, MouseEv, MouseKind};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion::{self, Rect, Spring};
use crate::sheet::{self, Anchor};
use crate::theme::palette;
use crate::ui::{view, Fill, Img, Label, View};
use crate::{shell, win};

const TIMER_READ: usize = 0xC1B0;
const TIMER_PASTE: usize = 0xC1B1;
const KEY: &str = "clipboard";
const MAX_UNPINNED: usize = 30;
/// Memory budget for unpinned entries (images and big text copies; oldest go first).
const MAX_BYTES: usize = 60 * 1024 * 1024;

const CF_UNICODETEXT: u32 = 13;
const CF_DIB: u32 = 8;
const CF_HDROP: u32 = 15;

// ───────────────────────────── model ─────────────────────────────

enum Kind {
    Text(String),
    /// CF_DIB bytes (for re-pasting) + a small thumbnail.
    Image { dib: Arc<Mutex<Blob>>, thumb: Option<IWICBitmapSource> },
    Files(Vec<String>),
}

/// Image bytes, compressed soon after the copy: a full-screen capture is 16 MB raw, and the
/// history keeps up to 30.
struct Blob {
    bytes: Vec<u8>,
    /// The raw size, once `bytes` is compressed.
    raw: Option<usize>,
}

impl Blob {
    /// Lossless; stays raw if Windows can't make it smaller.
    fn pack(&mut self) {
        use windows::Win32::Storage::Compression::*;
        if self.raw.is_some() {
            return;
        }
        let mut out = vec![0u8; self.bytes.len()];
        let mut n = 0;
        unsafe {
            let mut h = COMPRESSOR_HANDLE::default();
            if CreateCompressor(COMPRESS_ALGORITHM_XPRESS_HUFF, None, &mut h).is_err() {
                return;
            }
            let ok = Compress(h, Some(self.bytes.as_ptr() as _), self.bytes.len(), Some(out.as_mut_ptr() as _), out.len(), &mut n).is_ok();
            let _ = CloseCompressor(h);
            if !ok {
                return;
            }
        }
        self.raw = Some(self.bytes.len());
        self.bytes = out[..n].to_vec();
    }
    fn unpacked(&self) -> Option<Vec<u8>> {
        use windows::Win32::Storage::Compression::*;
        let Some(raw) = self.raw else { return Some(self.bytes.clone()) };
        let mut out = vec![0u8; raw];
        unsafe {
            let mut h = DECOMPRESSOR_HANDLE::default();
            CreateDecompressor(COMPRESS_ALGORITHM_XPRESS_HUFF, None, &mut h).ok()?;
            let r = Decompress(h, Some(self.bytes.as_ptr() as _), self.bytes.len(), Some(out.as_mut_ptr() as _), raw, None);
            let _ = CloseDecompressor(h);
            r.ok()?;
        }
        Some(out)
    }
}

struct Entry {
    kind: Kind,
    pinned: bool,
    preview: String,
    /// Lower-cased text used by the search filter.
    search: String,
}

impl Entry {
    fn text(t: &str) -> Entry {
        Entry { kind: Kind::Text(t.to_string()), pinned: false, preview: preview(t), search: t.to_lowercase() }
    }
    fn files(paths: Vec<String>) -> Entry {
        let preview = match paths.len() {
            1 => file_name(&paths[0]),
            n => format!("{n} files"),
        };
        let search = paths.join(" ").to_lowercase();
        Entry { kind: Kind::Files(paths), pinned: false, preview, search }
    }
    /// Memory held: image bytes, or the text plus its lower-cased search copy.
    fn bytes(&self) -> usize {
        match &self.kind {
            Kind::Image { dib, .. } => dib.lock().unwrap().bytes.len(),
            Kind::Text(t) => t.len() + self.search.len(),
            Kind::Files(_) => 0,
        }
    }
    fn same(&self, o: &Entry) -> bool {
        match (&self.kind, &o.kind) {
            (Kind::Text(a), Kind::Text(b)) => a == b,
            (Kind::Files(a), Kind::Files(b)) => a == b,
            _ => false,
        }
    }
}

/// Newest first. Pinned entries are never evicted.
#[derive(Default)]
struct History {
    items: Vec<Entry>,
    /// Bumped on every push: an open sheet's row → item indices are stale after one.
    gen: u64,
}

impl History {
    fn push(&mut self, e: Entry) {
        self.gen += 1;
        // A repeat copy moves to the top (keeping its pin).
        let pinned = match self.items.iter().position(|o| o.same(&e)) {
            Some(i) => self.items.remove(i).pinned,
            None => false,
        };
        self.items.insert(0, Entry { pinned, ..e });
        // Cap the unpinned count and the memory held (newest kept first; what doesn't fit goes).
        let mut unpinned = 0;
        let mut bytes = 0;
        self.items.retain(|o| {
            if o.pinned {
                return true;
            }
            let keep = unpinned < MAX_UNPINNED && bytes + o.bytes() <= MAX_BYTES;
            if keep {
                unpinned += 1;
                bytes += o.bytes();
            }
            keep
        });
    }
    /// Display order: pinned first, then the rest; each newest first. Returns item indices.
    fn order(&self, query: &str) -> Vec<usize> {
        let q = query.to_lowercase();
        let hit = |i: &usize| q.is_empty() || self.items[*i].search.contains(&q) || self.items[*i].preview.to_lowercase().contains(&q);
        let pinned = (0..self.items.len()).filter(|&i| self.items[i].pinned).filter(hit);
        let rest = (0..self.items.len()).filter(|&i| !self.items[i].pinned).filter(hit);
        pinned.chain(rest).collect()
    }
    fn pinned_texts(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|e| e.pinned)
            .filter_map(|e| match &e.kind {
                Kind::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    }
}

thread_local! {
    static HIST: RefCell<History> = RefCell::new(History::default());
    /// Clipboard sequence number right after our own write (so it isn't recorded again).
    static OWN_SEQ: Cell<u32> = const { Cell::new(0) };
    static RETRIES: Cell<u32> = const { Cell::new(0) };
    /// Window to return focus to (and paste into) after picking an entry.
    static TARGET: Cell<isize> = const { Cell::new(0) };
}

fn preview(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let mut s: String = line.chars().take(60).collect();
    if line.chars().count() > 60 {
        s.push('…');
    }
    s
}

fn file_name(p: &str) -> String {
    std::path::Path::new(p).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| p.to_string())
}

fn pins_path() -> PathBuf {
    crate::install::data_root("APPDATA").map(PathBuf::from).unwrap_or_default().join(crate::DATA_DIR).join("clipboard-pins.json")
}

fn save_pins() {
    let pins = HIST.with(|h| h.borrow().pinned_texts());
    if let Ok(j) = serde_json::to_string(&pins) {
        let _ = crate::theme::write_atomic(&pins_path(), j.as_bytes());
    }
}

/// Apps mark sensitive copies (passwords) with these; such content is never recorded.
fn is_private(format_names: &[String], can_include_in_history: Option<u32>) -> bool {
    can_include_in_history == Some(0) || format_names.iter().any(|n| n == "ExcludeClipboardContentFromMonitorProcessing" || n == "Clipboard Viewer Ignore")
}

// ───────────────────────────── clipboard I/O ─────────────────────────────

enum Read {
    /// Another app holds the clipboard: try again shortly.
    Busy,
    /// Nothing to record (empty, private, our own write, unsupported).
    Skip,
    Got(Entry),
}

unsafe fn global_bytes(h: HANDLE) -> Option<Vec<u8>> {
    let g = HGLOBAL(h.0);
    let n = GlobalSize(g);
    let p = GlobalLock(g) as *const u8;
    if p.is_null() || n == 0 {
        return None;
    }
    let v = std::slice::from_raw_parts(p, n).to_vec();
    let _ = GlobalUnlock(g);
    Some(v)
}

/// CF_UNICODETEXT from a clipboard handle, bounded by the block's size (another app's missing
/// terminator must not make us read past the end).
pub(super) unsafe fn global_text(h: HANDLE) -> Option<String> {
    let b = global_bytes(h)?;
    let w: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&u| u != 0).collect();
    Some(String::from_utf16_lossy(&w))
}

fn read_clipboard() -> Read {
    unsafe {
        let seq = GetClipboardSequenceNumber();
        if seq != 0 && seq == OWN_SEQ.with(|s| s.get()) {
            return Read::Skip;
        }
        if OpenClipboard(win::msg_hwnd()).is_err() {
            return Read::Busy;
        }
        let out = (|| {
            // Privacy first: registered format names + the CanIncludeInClipboardHistory DWORD.
            let mut names = Vec::new();
            let mut f = EnumClipboardFormats(0);
            while f != 0 {
                if f >= 0xC000 {
                    let mut buf = [0u16; 128];
                    let n = GetClipboardFormatNameW(f, &mut buf);
                    if n > 0 {
                        names.push(String::from_utf16_lossy(&buf[..n as usize]));
                    }
                }
                f = EnumClipboardFormats(f);
            }
            let can = RegisterClipboardFormatW(&HSTRING::from("CanIncludeInClipboardHistory"));
            let can_val = if can != 0 && IsClipboardFormatAvailable(can).is_ok() {
                GetClipboardData(can).ok().and_then(|h| global_bytes(h)).filter(|b| b.len() >= 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            } else {
                None
            };
            if is_private(&names, can_val) {
                return Read::Skip;
            }
            // Text first (asking for a bitmap makes apps like Excel render one on every copy).
            if IsClipboardFormatAvailable(CF_UNICODETEXT).is_ok() {
                let Some(text) = GetClipboardData(CF_UNICODETEXT).ok().and_then(|h| global_text(h)) else { return Read::Skip };
                return if text.trim().is_empty() { Read::Skip } else { Read::Got(Entry::text(&text)) };
            }
            if IsClipboardFormatAvailable(CF_HDROP).is_ok() {
                let Some(h) = GetClipboardData(CF_HDROP).ok() else { return Read::Skip };
                let drop = HDROP(h.0);
                let n = DragQueryFileW(drop, u32::MAX, None);
                let paths: Vec<String> = (0..n)
                    .filter_map(|i| {
                        let mut buf = vec![0u16; 1024];
                        let len = DragQueryFileW(drop, i, Some(&mut buf));
                        (len > 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
                    })
                    .collect();
                return if paths.is_empty() { Read::Skip } else { Read::Got(Entry::files(paths)) };
            }
            if IsClipboardFormatAvailable(CF_DIB).is_ok() {
                let Some(dib) = GetClipboardData(CF_DIB).ok().and_then(|h| global_bytes(h)) else { return Read::Skip };
                return Read::Got(Entry { kind: Kind::Image { dib: Arc::new(Mutex::new(Blob { bytes: dib, raw: None })), thumb: None }, pinned: false, preview: "Image".into(), search: "image".into() });
            }
            Read::Skip
        })();
        let _ = CloseClipboard();
        out
    }
}

/// The full image from CF_DIB bytes (prepend a BMP file header and let WIC decode it).
fn dib_image(dib: &[u8]) -> Option<IWICBitmapSource> {
    if dib.len() < 40 {
        return None;
    }
    let header_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]) as usize;
    let bit_count = u16::from_le_bytes([dib[14], dib[15]]);
    let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
    let colors = u32::from_le_bytes([dib[32], dib[33], dib[34], dib[35]]) as usize;
    let masks = if compression == 3 && header_size == 40 { 12 } else { 0 };
    let palette = if bit_count <= 8 { (if colors == 0 { 1 << bit_count } else { colors }) * 4 } else { 0 };
    let offset = 14 + header_size + masks + palette;
    let mut bmp = Vec::with_capacity(14 + dib.len());
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&((14 + dib.len()) as u32).to_le_bytes());
    bmp.extend_from_slice(&[0, 0, 0, 0]);
    bmp.extend_from_slice(&(offset as u32).to_le_bytes());
    bmp.extend_from_slice(dib);
    decode_image(&bmp)
}

/// Did Snipping Tool (PrtSc / Win+Shift+S) put this on the clipboard?
fn from_snipping_tool() -> bool {
    use windows::Win32::System::DataExchange::GetClipboardOwner;
    let Ok(h) = (unsafe { GetClipboardOwner() }) else { return false };
    let exe = crate::shell::exe_of(h).0.to_ascii_lowercase();
    ["snippingtool", "screenclippinghost", "screensketch"].iter().any(|k| exe.contains(k))
}

/// A small thumbnail from CF_DIB bytes.
fn dib_thumbnail(dib: &[u8]) -> Option<IWICBitmapSource> {
    let img = dib_image(dib)?;
    unsafe {
        let wic = &gfx().wic;
        let (w, h) = image_size(&img);
        let k = 120.0 / (w.max(h).max(1) as f64);
        let (tw, th) = (((w as f64 * k).round() as u32).max(1), ((h as f64 * k).round() as u32).max(1));
        let sc = wic.CreateBitmapScaler().ok()?;
        sc.Initialize(&img, tw, th, WICBitmapInterpolationModeFant).ok()?;
        let copy = wic.CreateBitmapFromSource(&sc, WICBitmapCacheOnLoad).ok()?;
        windows::core::Interface::cast(&copy).ok()
    }
}

unsafe fn alloc_global(bytes: &[u8]) -> Option<HANDLE> {
    let g = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).ok()?;
    let p = GlobalLock(g) as *mut u8;
    if p.is_null() {
        return None;
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
    let _ = GlobalUnlock(g);
    Some(HANDLE(g.0))
}

/// Put an entry back on the clipboard (marked as our own write).
fn write_clipboard(kind: &Kind) -> bool {
    // Unpacked first: if that fails, what's on the clipboard now stays.
    let image = match kind {
        Kind::Image { dib, .. } => match dib.lock().unwrap().unpacked() {
            Some(b) => b,
            None => return false,
        },
        _ => Vec::new(),
    };
    unsafe {
        if OpenClipboard(win::msg_hwnd()).is_err() {
            return false;
        }
        let _ = EmptyClipboard();
        let (format, bytes) = match kind {
            Kind::Text(t) => {
                let w: Vec<u16> = t.encode_utf16().chain(Some(0)).collect();
                (CF_UNICODETEXT, std::slice::from_raw_parts(w.as_ptr() as *const u8, w.len() * 2).to_vec())
            }
            Kind::Image { .. } => (CF_DIB, image),
            Kind::Files(paths) => {
                // DROPFILES header + double-null-terminated wide paths.
                let df = DROPFILES { pFiles: std::mem::size_of::<DROPFILES>() as u32, pt: POINT::default(), fNC: BOOL(0), fWide: BOOL(1) };
                let mut b = std::slice::from_raw_parts(&df as *const DROPFILES as *const u8, std::mem::size_of::<DROPFILES>()).to_vec();
                for p in paths {
                    for u in p.encode_utf16().chain(Some(0)) {
                        b.extend_from_slice(&u.to_le_bytes());
                    }
                }
                b.extend_from_slice(&[0, 0]);
                (CF_HDROP, b)
            }
        };
        let ok = alloc_global(&bytes).map(|h| SetClipboardData(format, h).is_ok()).unwrap_or(false);
        let _ = CloseClipboard();
        OWN_SEQ.with(|s| s.set(GetClipboardSequenceNumber()));
        ok
    }
}

fn paste_into_target() {
    let t = TARGET.with(|t| t.get());
    if t != 0 && shell::is_app_window(win::hwnd_of(t)) {
        win::force_foreground(win::hwnd_of(t));
    }
    unsafe {
        let tag = crate::input::NEXUS_TAG;
        keybd_event(VK_CONTROL.0 as u8, 0, KEYBD_EVENT_FLAGS(0), tag);
        keybd_event(VK_V.0 as u8, 0, KEYBD_EVENT_FLAGS(0), tag);
        keybd_event(VK_V.0 as u8, 0, KEYEVENTF_KEYUP, tag);
        keybd_event(VK_CONTROL.0 as u8, 0, KEYEVENTF_KEYUP, tag);
    }
}

fn open_history() {
    if sheet::is_open(KEY) {
        sheet::close(Some(KEY));
        return;
    }
    TARGET.with(|t| t.set(shell::foreground()));
    sheet::open(KEY, view(HistoryView::new()), Anchor::Island, true);
}

// ───────────────────────────── history sheet ─────────────────────────────

struct Row {
    item: usize,
    bg_rect: Rect,
    icon: Option<Img>,
    glyph: Option<Label>,
    title: Label,
    sub: Label,
    pin: Option<Label>,
    del: Label,
}

struct HistoryView {
    root: ContainerVisual,
    field: Fill,
    query_label: Label,
    query: String,
    highlight: Fill,
    hl_y: Spring,
    rows: Vec<Row>,
    sel: usize,
    w: f32,
    h: f32,
    pressed: Option<usize>,
    /// History::gen the rows were built from.
    gen: u64,
}

const MAX_ROWS: usize = 10;

impl HistoryView {
    fn new() -> HistoryView {
        let p = palette();
        let root = container();
        let field = Fill::new(p.inner);
        add(&root, &field.visual);
        let query_label = Label::new("", Font::text(13.5), p.subtext, s(360.0));
        add(&root, &query_label.visual);
        let highlight = Fill::new(p.inner_hover);
        add(&root, &highlight.visual);
        let mut v = HistoryView { root, field, query_label, query: String::new(), highlight, hl_y: Spring::px(0.0, motion::SNAPPY), rows: Vec::new(), sel: 0, w: s(420.0), h: s(100.0), pressed: None, gen: 0 };
        v.rebuild();
        v
    }

    fn metrics() -> (f64, f64, f64, f64) {
        // (pad, field height, row height, width)
        (sd(14.0), sd(38.0), sd(46.0), sd(420.0))
    }

    fn rebuild(&mut self) {
        let p = palette();
        for r in self.rows.drain(..) {
            if let Some(i) = &r.icon {
                remove(&self.root, &i.visual);
            }
            if let Some(g) = &r.glyph {
                remove(&self.root, &g.visual);
            }
            for l in [Some(&r.title), Some(&r.sub), r.pin.as_ref(), Some(&r.del)].into_iter().flatten() {
                remove(&self.root, &l.visual);
            }
        }
        let (pad, fh, rh, w) = Self::metrics();
        self.field.frame(pad as f32, pad as f32, (w - pad * 2.0) as f32, fh as f32, s(10.0));
        let (qt, qc) = if self.query.is_empty() { ("Search clipboard history".to_string(), p.subtext) } else { (format!("{}\u{258F}", self.query), p.text) };
        self.query_label.set_text(&qt);
        self.query_label.set_color(qc);
        self.query_label.pos((pad + sd(12.0)) as f32, (pad + (fh - self.query_label.h as f64) / 2.0) as f32);
        let (order, gen) = HIST.with(|h| (h.borrow().order(&self.query), h.borrow().gen));
        self.gen = gen;
        let mut y = pad + fh + sd(8.0);
        HIST.with(|h| {
            let h = h.borrow();
            for &i in order.iter().take(MAX_ROWS) {
                let e = &h.items[i];
                let bg_rect = Rect::new(pad, y, w - pad * 2.0, rh);
                let ix = pad + sd(10.0);
                let a = sd(28.0);
                let (mut icon, mut glyph) = (None, None);
                match &e.kind {
                    Kind::Image { thumb: Some(t), .. } => {
                        let mut img = Img::new();
                        let (tw, th) = image_size(t);
                        let k = a / tw.max(th).max(1) as f64;
                        let (dw, dh) = (tw as f64 * k, th as f64 * k);
                        img.set_image(Some(t), dw as f32, dh as f32);
                        img.frame((ix + (a - dw) / 2.0) as f32, (y + (rh - dh) / 2.0) as f32, dw as f32, dh as f32, s(4.0));
                        add(&self.root, &img.visual);
                        icon = Some(img);
                    }
                    k => {
                        let g = match k {
                            Kind::Files(_) => "\u{E8B7}",
                            Kind::Image { .. } => "\u{EB9F}",
                            _ => "\u{E8C8}",
                        };
                        let l = Label::new(g, Font::icon(15.0), p.accent, 60.0);
                        l.pos((ix + (a - l.w as f64) / 2.0) as f32, (y + (rh - l.h as f64) / 2.0) as f32);
                        add(&self.root, &l.visual);
                        glyph = Some(l);
                    }
                }
                let tx = ix + a + sd(12.0);
                let title = Label::new(&e.preview, Font::text(13.5), p.text, (w - tx - pad - sd(70.0)) as f32);
                let sub_text = match &e.kind {
                    _ if e.pinned => "Pinned",
                    Kind::Text(_) => "Text",
                    Kind::Image { .. } => "Image",
                    Kind::Files(_) => "Files",
                };
                let sub = Label::new(sub_text, Font::text(11.5), p.subtext, 200.0);
                let th = title.h as f64 + sub.h as f64;
                title.pos(tx as f32, (y + (rh - th) / 2.0) as f32);
                sub.pos(tx as f32, (y + (rh - th) / 2.0 + title.h as f64) as f32);
                add(&self.root, &title.visual);
                add(&self.root, &sub.visual);
                // Hover actions: pin (text only) and delete.
                let pin = matches!(e.kind, Kind::Text(_)).then(|| {
                    let l = Label::new(if e.pinned { "\u{E77A}" } else { "\u{E718}" }, Font::icon(13.0), p.text, 40.0);
                    l.pos((w - pad - sd(56.0)) as f32, (y + (rh - l.h as f64) / 2.0) as f32);
                    add(&self.root, &l.visual);
                    l
                });
                let del = Label::new("\u{E74D}", Font::icon(13.0), p.text, 40.0);
                del.pos((w - pad - sd(26.0)) as f32, (y + (rh - del.h as f64) / 2.0) as f32);
                add(&self.root, &del.visual);
                self.rows.push(Row { item: i, bg_rect, icon, glyph, title, sub, pin, del });
                y += rh;
            }
        });
        if self.rows.is_empty() {
            let msg = if self.query.is_empty() { "Nothing copied yet" } else { "No matches" };
            let l = Label::new(msg, Font::text(13.0), p.subtext, 300.0);
            l.pos(((w - l.w as f64) / 2.0) as f32, (y + sd(10.0)) as f32);
            add(&self.root, &l.visual);
            // Keep it with the rows so the next rebuild removes it.
            self.rows.push(Row { item: usize::MAX, bg_rect: Rect::default(), icon: None, glyph: None, title: l, sub: Label::new("", Font::text(11.0), p.subtext, 10.0), pin: None, del: Label::new("", Font::text(11.0), p.subtext, 10.0) });
            y += sd(40.0);
        }
        self.sel = self.sel.min(self.real_rows().saturating_sub(1));
        self.w = w as f32;
        self.h = (y + pad) as f32;
        self.place_highlight(true);
    }

    fn real_rows(&self) -> usize {
        self.rows.iter().filter(|r| r.item != usize::MAX).count()
    }

    fn place_highlight(&mut self, snap: bool) {
        let Some(r) = self.rows.get(self.sel).filter(|r| r.item != usize::MAX) else {
            self.highlight.visual.opacity(0.0);
            return;
        };
        if snap {
            self.hl_y.snap(r.bg_rect.y);
        } else {
            self.hl_y.set(r.bg_rect.y);
        }
        self.highlight.visual.opacity(1.0);
        let b = r.bg_rect;
        self.highlight.frame(b.x as f32, self.hl_y.f(), b.w as f32, b.h as f32, s(10.0));
        for (i, row) in self.rows.iter().enumerate() {
            let on = if i == self.sel { 1.0 } else { 0.0 };
            row.del.visual.opacity(on);
            if let Some(p) = &row.pin {
                p.visual.opacity(on);
            }
        }
        motion::request_frame();
    }

    /// Something was copied while the sheet is open: the rows point at the wrong items now.
    /// Redraw instead of acting on them (it would paste / delete a different entry).
    fn stale(&mut self) -> bool {
        let stale = HIST.with(|h| h.borrow().gen) != self.gen;
        if stale {
            self.rebuild();
        }
        stale
    }

    fn choose(&mut self, row: usize) {
        if self.stale() {
            return;
        }
        let Some(item) = self.rows.get(row).map(|r| r.item).filter(|&i| i != usize::MAX) else { return };
        let written = HIST.with(|h| h.borrow().items.get(item).map(|e| write_clipboard(&e.kind)).unwrap_or(false));
        if written {
            // Move it to the top, as a fresh copy would.
            HIST.with(|h| {
                let mut h = h.borrow_mut();
                let e = h.items.remove(item);
                h.items.insert(0, e);
            });
        }
        sheet::close(Some(KEY));
        if written {
            // Let the sheet hand focus back first, then paste into that window.
            win::set_timer(TIMER_PASTE, 80);
        }
    }

    fn toggle_pin(&mut self, row: usize) {
        if self.stale() {
            return;
        }
        let Some(item) = self.rows.get(row).map(|r| r.item) else { return };
        HIST.with(|h| {
            if let Some(e) = h.borrow_mut().items.get_mut(item) {
                e.pinned = !e.pinned;
            }
        });
        save_pins();
        self.rebuild();
    }

    fn delete(&mut self, row: usize) {
        if self.stale() {
            return;
        }
        let Some(item) = self.rows.get(row).map(|r| r.item) else { return };
        let was_pinned = HIST.with(|h| {
            let mut h = h.borrow_mut();
            (item < h.items.len()).then(|| h.items.remove(item).pinned).unwrap_or(false)
        });
        if was_pinned {
            save_pins();
        }
        self.rebuild();
    }

    /// Which row (and which part: 0 body, 1 pin, 2 delete) is under a view-local point.
    fn hit(&self, x: f64, y: f64) -> Option<(usize, u8)> {
        let (pad, _, _, w) = Self::metrics();
        let i = self.rows.iter().position(|r| r.item != usize::MAX && r.bg_rect.contains(x, y))?;
        let part = if x >= w - pad - sd(36.0) {
            2
        } else if x >= w - pad - sd(66.0) && self.rows[i].pin.is_some() {
            1
        } else {
            0
        };
        Some((i, part))
    }
}

impl View for HistoryView {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let hit = self.hit(ev.x as f64, ev.y as f64);
        match ev.kind {
            MouseKind::Move => {
                if let Some((i, _)) = hit {
                    if i != self.sel {
                        self.sel = i;
                        self.place_highlight(false);
                    }
                }
                win::set_hand_cursor(hit.is_some());
            }
            MouseKind::Down(Btn::Left) => self.pressed = hit.map(|h| h.0),
            MouseKind::Up(Btn::Left) => {
                if let (Some(p), Some((i, part))) = (self.pressed.take(), hit) {
                    if p == i {
                        match part {
                            1 => self.toggle_pin(i),
                            2 => self.delete(i),
                            _ => self.choose(i),
                        }
                    }
                }
            }
            _ => {}
        }
        true
    }
    fn key(&mut self, vk: u32, down: bool) -> bool {
        if !down {
            return false;
        }
        let n = self.real_rows();
        match vk {
            0x26 if n > 0 => {
                self.sel = (self.sel + n - 1) % n;
                self.place_highlight(false);
                true
            }
            0x28 if n > 0 => {
                self.sel = (self.sel + 1) % n;
                self.place_highlight(false);
                true
            }
            0x0D => {
                let s = self.sel;
                self.choose(s);
                true
            }
            0x08 => {
                self.query.pop();
                self.sel = 0;
                self.rebuild();
                true
            }
            _ => false,
        }
    }
    fn char(&mut self, ch: char) -> bool {
        if ch.is_control() || self.query.chars().count() >= 40 {
            return false;
        }
        self.query.push(ch);
        self.sel = 0;
        self.rebuild();
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        let m = self.hl_y.step(dt);
        if m {
            if let Some(r) = self.rows.get(self.sel) {
                let b = r.bg_rect;
                self.highlight.frame(b.x as f32, self.hl_y.f(), b.w as f32, b.h as f32, s(10.0));
            }
        }
        m
    }
    fn theme_changed(&mut self) {
        let p = palette();
        self.field.set_color(p.inner);
        self.highlight.set_color(p.inner_hover);
        self.rebuild();
    }
}

// ───────────────────────────── plugin ─────────────────────────────

struct Clipboard;

impl Clipboard {
    fn read(&mut self) {
        match read_clipboard() {
            Read::Busy => {
                // Another app still holds the clipboard: retry a few times.
                if RETRIES.with(|r| r.replace(r.get() + 1)) < 4 {
                    win::set_timer(TIMER_READ, 120);
                }
            }
            Read::Skip => {}
            Read::Got(mut e) => {
                let mut pack = None;
                if let Kind::Image { dib, thumb } = &mut e.kind {
                    pack = Some(dib.clone());
                    let dib = &dib.lock().unwrap().bytes;
                    *thumb = dib_thumbnail(dib);
                    // A screen capture: if Snipping Tool doesn't also save it, LumiBar will.
                    if from_snipping_tool() {
                        if let Some(img) = dib_image(dib) {
                            super::shots::captured(img);
                        }
                    }
                }
                let icon = match &e.kind {
                    Kind::Image { thumb: Some(t), .. } => Icon::Image(t.clone()),
                    Kind::Files(_) => Icon::Glyph("\u{E8B7}", palette().accent),
                    _ => Icon::Glyph("\u{E8C8}", palette().accent),
                };
                let sub = format!("\u{00B7} {}", e.preview);
                // A calendar link: offer to add it instead of the "Copied" toast.
                let offered = matches!(&e.kind, Kind::Text(t) if super::calendar::offer_feed(t));
                HIST.with(|h| h.borrow_mut().push(e));
                if let Some(b) = pack {
                    std::thread::spawn(move || b.lock().unwrap().pack());
                }
                if offered {
                    return;
                }
                island::show(Activity {
                    key: "clipboard".into(),
                    priority: 50,
                    view: toast(icon, "Copied", &sub),
                    expanded: None,
                    duration: Some(2.6),
                    // Click the toast → the whole history (with typing for search).
                    on_click: Some(Rc::new(open_history)),
                });
            }
        }
    }
}

impl Plugin for Clipboard {
    fn name(&self) -> &'static str {
        "clipboard"
    }

    fn init(&mut self) {
        // Pinned text survives restarts.
        let text = super::snippets::read_or_aside(&pins_path(), |t| serde_json::from_str::<Vec<String>>(t).is_ok());
        let pins: Vec<String> = text.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        HIST.with(|h| {
            let mut h = h.borrow_mut();
            for t in pins.iter().rev() {
                h.items.insert(0, Entry { pinned: true, ..Entry::text(t) });
            }
        });
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            // Debounce multi-format writes.
            Event::Clipboard => {
                RETRIES.with(|r| r.set(0));
                win::set_timer(TIMER_READ, 150);
            }
            Event::Timer(TIMER_READ) => {
                win::kill_timer(TIMER_READ);
                self.read();
            }
            Event::Timer(TIMER_PASTE) => {
                win::kill_timer(TIMER_PASTE);
                paste_into_target();
            }
            Event::Hotkey(Hotkey::ClipboardHistory) => open_history(),
            _ => {}
        }
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Clipboard)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_content_is_never_recorded() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_private(&names(&["ExcludeClipboardContentFromMonitorProcessing"]), None));
        assert!(is_private(&names(&["Clipboard Viewer Ignore", "HTML Format"]), None));
        assert!(is_private(&names(&[]), Some(0)));
        assert!(!is_private(&names(&["HTML Format"]), Some(1)));
        assert!(!is_private(&names(&[]), None));
    }

    #[test]
    fn history_order_dedupe_pins_and_cap() {
        let mut h = History::default();
        h.push(Entry::text("a"));
        h.push(Entry::text("b"));
        h.push(Entry::text("a")); // repeat moves to the top, no duplicate
        assert_eq!(h.items.len(), 2);
        assert!(matches!(&h.items[0].kind, Kind::Text(t) if t == "a"));
        h.items[1].pinned = true; // pin "b"
        h.push(Entry::text("c"));
        let first = h.order("")[0];
        assert!(matches!(&h.items[first].kind, Kind::Text(t) if t == "b"), "pinned first");
        assert_eq!(h.order("c").len(), 1);
        for i in 0..40 {
            h.push(Entry::text(&format!("x{i}")));
        }
        assert_eq!(h.items.iter().filter(|e| !e.pinned).count(), MAX_UNPINNED);
        assert!(h.items.iter().any(|e| e.pinned), "pins are never evicted");
        assert_eq!(h.pinned_texts(), vec!["b".to_string()]);
    }

    #[test]
    fn images_are_kept_small_and_paste_back_exactly() {
        // Screen-like: flat areas with some detail.
        let raw: Vec<u8> = (0..4_000_000u32).map(|i| if i % 4000 < 3600 { 0xF0 } else { (i * 31 % 251) as u8 }).collect();
        let mut b = Blob { bytes: raw.clone(), raw: None };
        b.pack();
        assert!(b.bytes.len() < raw.len() / 4, "{} of {}", b.bytes.len(), raw.len());
        b.pack(); // twice is harmless
        assert!(b.unpacked().unwrap() == raw, "the same bytes come back");
        // Too small to shrink: kept as it is.
        let mut tiny = Blob { bytes: vec![1, 2, 3], raw: None };
        tiny.pack();
        assert_eq!(tiny.unpacked().unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn huge_copies_dont_pin_memory() {
        let mut h = History::default();
        h.push(Entry::text("a"));
        h.push(Entry::text(&"x".repeat(MAX_BYTES / 2 - 1))); // text + search copy ≈ the whole budget
        assert_eq!(h.items.len(), 2);
        h.push(Entry::text("b"));
        h.push(Entry::text("c")); // over budget: older entries go until it fits again
        let lens: Vec<usize> = h.items.iter().filter_map(|e| if let Kind::Text(t) = &e.kind { Some(t.len()) } else { None }).collect();
        assert_eq!(lens, vec![1, 1]);
    }
}
