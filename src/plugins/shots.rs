//! Screenshot quick actions. When a screenshot lands (notify.rs watches the folder), the island
//! shows it: [thumbnail] Copied  [pin Keep] [clock 10 min] [trash].
//! The pointer on it holds it open.
//! Keep moves it to Screenshots\Keep. Deletes always go to the Recycle Bin, never for good.
//! Timed deletes are saved to screenshot-expiry.json so a restart doesn't forget them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::Win32::Graphics::Imaging::IWICBitmapSource;
use windows::UI::Composition::{ContainerVisual, Visual};

use super::notify::{toast, transient, Icon};
use super::Plugin;
use crate::event::{Btn, Event, MouseEv, MouseKind};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::theme::palette;
use crate::ui::{self, Button, Img, Label, View};
use crate::win;

const KEY: &str = "screenshot";
const TIMER_DUE: usize = 0x5407;
/// A capture reached the clipboard: check that it also reached the folder.
const TIMER_SAVE: usize = 0x5408;
/// How long Snipping Tool gets to save a capture before LumiBar saves it instead.
const SAVE_GRACE_MS: u32 = 4000;
/// The timed delete, in minutes (Settings: Productivity > Screenshots > Timed delete).
fn later_min() -> u64 {
    crate::theme::settings().shot_delete_min.clamp(1, 24 * 60) as u64
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn store_path() -> PathBuf {
    crate::install::data_root("APPDATA").map(PathBuf::from).unwrap_or_default().join(crate::DATA_DIR).join("screenshot-expiry.json")
}

/// File path → unix time it goes to the Recycle Bin.
fn load() -> HashMap<String, u64> {
    std::fs::read_to_string(store_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn save(m: &HashMap<String, u64>) {
    let _ = std::fs::write(store_path(), serde_json::to_string(m).unwrap_or_default());
}

/// One line in %APPDATA%\LumiBar\screenshots.log for everything done to a screenshot (who
/// deleted what, and when). Starts over past 256 KB.
fn audit(what: &str, p: &Path) {
    use std::io::Write;
    let log = store_path().with_file_name("screenshots.log");
    if std::fs::metadata(&log).is_ok_and(|m| m.len() > 256 * 1024) {
        let _ = std::fs::remove_file(&log);
    }
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
        let _ = writeln!(f, "{:04}-{:02}-{:02} {:02}:{:02}:{:02}  {what}  {name}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
    }
}

/// A real file that is not inside Keep\ (paths only ever come from the screenshots watcher).
fn deletable(p: &Path) -> bool {
    p.is_file() && p.parent().and_then(|d| d.file_name()).is_some_and(|n| !n.eq_ignore_ascii_case("Keep"))
}

/// Recycle what's due. Entries whose file is gone (kept, moved, deleted) are dropped;
/// a file that couldn't be recycled (open somewhere) is retried next minute.
fn run_due() {
    let mut m = load();
    if m.is_empty() {
        return;
    }
    let t = now();
    let due: Vec<PathBuf> = m.iter().filter(|(_, &at)| at <= t).map(|(p, _)| PathBuf::from(p)).filter(|p| deletable(p)).collect();
    if !due.is_empty() {
        super::cleanup::recycle(&due);
        due.iter().filter(|p| !p.exists()).for_each(|p| audit("timed delete ran", p));
    }
    let before = m.len();
    m.retain(|p, _| deletable(Path::new(p)));
    if m.len() != before || !due.is_empty() {
        save(&m);
    }
}

fn delete_later(p: &Path) {
    let mut m = load();
    m.insert(p.to_string_lossy().into_owned(), now() + later_min() * 60);
    save(&m);
}

/// Move into Screenshots\Keep. Returns false if the move failed.
/// `name` in `dir`, numbered if that's taken: "shot (2).png".
fn free_name(dir: &Path, name: &std::ffi::OsStr) -> PathBuf {
    let name = Path::new(name);
    let stem = name.file_stem().unwrap_or_default().to_string_lossy();
    let ext = name.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    std::iter::once(dir.join(name)).chain((2..).map(|i| dir.join(format!("{stem} ({i}){ext}")))).find(|p| !p.exists()).unwrap_or_else(|| dir.join(name))
}

fn move_to_keep(p: &Path) -> bool {
    let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else { return false };
    let k = dir.join("Keep");
    let _ = std::fs::create_dir_all(&k);
    std::fs::rename(p, free_name(&k, name)).is_ok()
}

thread_local! {
    /// A capture seen on the clipboard whose file hasn't appeared yet: (image, when, local time).
    static PENDING: std::cell::RefCell<Option<(IWICBitmapSource, windows::Win32::Foundation::SYSTEMTIME)>> = const { std::cell::RefCell::new(None) };
}

/// Snipping Tool put a capture on the clipboard. It usually saves a file too, but not always
/// (seen about 1 in 10, more via ms-screenclip:); without a file there's no popup. So if no
/// screenshot lands within a few seconds, save this one ourselves (the folder watcher then
/// shows the popup as usual).
pub(super) fn captured(img: IWICBitmapSource) {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    PENDING.with(|p| *p.borrow_mut() = Some((img, t)));
    win::set_timer(TIMER_SAVE, SAVE_GRACE_MS);
}

/// Save a capture Snipping Tool didn't, named the way it names them.
/// ponytail: if Snipping Tool saves very late (after the grace), both copies stay.
fn save_missed() {
    win::kill_timer(TIMER_SAVE);
    let Some((img, t)) = PENDING.with(|p| p.borrow_mut().take()) else { return };
    let Some(dir) = super::notify::screenshots_dir() else { return };
    let path = dir.join(format!("Screenshot {:04}-{:02}-{:02} {:02}{:02}{:02}.png", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond));
    if path.exists() {
        return;
    }
    if save_png(&img, &path).is_some() {
        audit("saved (Snipping Tool didn't)", &path);
    } else {
        let _ = std::fs::remove_file(&path); // never leave a half-written file
    }
}

/// Encode as PNG (24-bit: clipboard captures can carry a meaningless alpha channel).
fn save_png(img: &IWICBitmapSource, path: &Path) -> Option<()> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::GENERIC_WRITE;
    use windows::Win32::Graphics::Imaging::*;
    unsafe {
        let wic = &gfx().wic;
        let conv = wic.CreateFormatConverter().ok()?;
        conv.Initialize(img, &GUID_WICPixelFormat24bppBGR, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut).ok()?;
        let stream = wic.CreateStream().ok()?;
        stream.InitializeFromFilename(&HSTRING::from(path.as_os_str()), GENERIC_WRITE.0).ok()?;
        let enc = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null()).ok()?;
        enc.Initialize(&stream, WICBitmapEncoderNoCache).ok()?;
        let mut frame = None;
        let mut props = None;
        enc.CreateNewFrame(&mut frame, &mut props).ok()?;
        let frame = frame?;
        frame.Initialize(props.as_ref()).ok()?;
        frame.WriteSource(&conv, std::ptr::null()).ok()?;
        frame.Commit().ok()?;
        enc.Commit().ok()?;
    }
    Some(())
}

/// Show the quick-action popup for a freshly saved screenshot (UI thread).
pub(super) fn show(img: IWICBitmapSource, path: PathBuf) {
    PENDING.with(|p| p.borrow_mut().take()); // the file arrived: nothing to save
    win::kill_timer(TIMER_SAVE);
    island::show(Activity { key: KEY.into(), priority: 55, view: ui::view(Prompt::new(img, path)), expanded: None, duration: Some(8.0), on_click: None });
}

fn done(img: &IWICBitmapSource, title: &str, sub: &str, secs: f64) {
    transient(KEY, 55, secs, toast(Icon::Image(img.clone()), title, sub), None);
}

/// Did the capture also land on the clipboard? Snipping Tool copies by default; only say so if true.
fn clipboard_has_image() -> bool {
    use windows::Win32::System::DataExchange::IsClipboardFormatAvailable;
    unsafe { IsClipboardFormatAvailable(8).is_ok() || IsClipboardFormatAvailable(2).is_ok() } // CF_DIB, CF_BITMAP
}

#[derive(Clone, Copy)]
enum Act {
    Keep,
    Later,
    Delete,
}

struct Prompt {
    root: ContainerVisual,
    _thumb: Img,
    label: Label,
    /// (action, button, its glyph)
    buttons: Vec<(Act, Button, Label)>,
    img: IWICBitmapSource,
    path: PathBuf,
    w: f32,
}

impl Prompt {
    fn new(img: IWICBitmapSource, path: PathBuf) -> Prompt {
        let root = container();
        let h = island::content_height();
        let th = h.min(s(26.0));
        let (iw, ih) = image_size(&img);
        let tw = (th * iw as f32 / ih.max(1) as f32).clamp(th, th * 1.8);
        let mut thumb = Img::new();
        thumb.set_image(Some(&img), tw * 2.0, th * 2.0); // drawn at 2x so it stays crisp
        thumb.frame(0.0, ((h - th) / 2.0).round(), tw, th, s(5.0));
        add(&root, &thumb.visual);
        let title = if clipboard_has_image() { "Copied" } else { "Saved" };
        let label = Label::new(title, Font::text(12.5), palette().subtext, 200.0);
        label.pos(tw + s(9.0), (h - label.h) / 2.0);
        add(&root, &label.visual);
        let mut x = (tw + s(9.0) + label.w + s(14.0)) as f64;
        let mut buttons = Vec::new();
        for (act, glyph, text, accent) in [(Act::Keep, "\u{E718}", "Keep".to_string(), true), (Act::Later, "\u{E823}", format!("{} min", later_min()), false), (Act::Delete, "\u{E74D}", String::new(), false)] {
            let (b, g) = super::notify::pill(&root, &mut x, glyph, &text, accent);
            buttons.push((act, b, g));
        }
        Prompt { root, _thumb: thumb, label, buttons, img, path, w: (x - sd(7.0)) as f32 }
    }

    fn run(&self, act: Act) {
        let img = &self.img;
        audit(
            match act {
                Act::Keep => "Keep clicked",
                Act::Later => "timed delete clicked",
                Act::Delete => "Delete clicked",
            },
            &self.path,
        );
        match act {
            Act::Keep if move_to_keep(&self.path) => done(img, "Kept", "in Screenshots \u{203A} Keep", 2.5),
            Act::Later => {
                delete_later(&self.path);
                done(img, &format!("Deletes in {} min", later_min()), "to the Recycle Bin", 2.5);
            }
            Act::Delete if deletable(&self.path) && super::cleanup::recycle(&[self.path.clone()]) == 1 => done(img, "Deleted", "it's in the Recycle Bin", 2.5),
            Act::Keep | Act::Delete => done(img, "Couldn't do that", "the file moved or is open", 3.0),
        }
    }
}

impl View for Prompt {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, island::content_height())
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let up = matches!(ev.kind, MouseKind::Up(Btn::Left));
        let mut hit = None;
        for (act, b, _) in &mut self.buttons {
            if b.mouse(ev) && up {
                hit = Some(*act);
            }
        }
        if let Some(a) = hit {
            self.run(a);
        }
        let inside = ev.x >= 0.0 && ev.y >= 0.0 && ev.x < self.w && ev.y < island::content_height();
        (inside && ev.x > self.buttons[0].1.rect.x as f32) || hit.is_some()
    }
    fn tick(&mut self, dt: f64) -> bool {
        self.buttons.iter_mut().fold(false, |m, (_, b, _)| b.tick(dt) | m)
    }
    fn theme_changed(&mut self) {
        let p = palette();
        self.label.set_color(p.subtext);
        for (_, b, g) in &mut self.buttons {
            b.theme_changed();
            g.set_color(if b.active { p.on_accent } else { p.text });
        }
    }
}

struct Shots;

impl Plugin for Shots {
    fn name(&self) -> &'static str {
        "shots"
    }
    fn init(&mut self) {
        run_due(); // catch up on anything that came due while LumiBar was off
        win::set_timer(TIMER_DUE, 60_000);
    }
    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Timer(TIMER_DUE) => run_due(),
            Event::Timer(TIMER_SAVE) => save_missed(),
            _ => {}
        }
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Shots)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_folder_is_never_deletable() {
        let d = std::env::temp_dir().join(format!("lumibar-shots-{}", now()));
        let k = d.join("Keep");
        std::fs::create_dir_all(&k).unwrap();
        let (a, b) = (d.join("a.png"), k.join("b.png"));
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"x").unwrap();
        assert!(deletable(&a));
        assert!(!deletable(&b));
        assert!(!deletable(&d.join("missing.png")));
        assert!(move_to_keep(&a) && k.join("a.png").exists() && !a.exists());
        std::fs::write(&a, b"second").unwrap();
        assert!(move_to_keep(&a) && k.join("a (2).png").exists(), "a kept one is never overwritten");
        assert_eq!(std::fs::read(k.join("a.png")).unwrap(), b"x");
        let _ = std::fs::remove_dir_all(&d);
    }
}
