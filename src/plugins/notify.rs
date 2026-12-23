//! Island providers: everything the system wants to tell you arrives as a morph of the island,
//! never as a popup — screenshots, downloads, power, Bluetooth, camera/mic privacy.
//!
//! Watchers run on their own threads (blocking ReadDirectoryChangesW, WinRT callbacks) and send
//! plain data through a channel; the UI thread only wakes when something actually happened.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

use windows::core::HSTRING;
use windows::Devices::Bluetooth::{BluetoothConnectionStatus, BluetoothDevice};
use windows::Devices::Enumeration::{DeviceInformation, DeviceInformationUpdate, DeviceWatcher};
use windows::Devices::Power::Battery;
use windows::Foundation::{AsyncStatus, IAsyncOperation, TypedEventHandler};
use windows::System::Power::BatteryStatus;
use windows::UI::Notifications::Management::{UserNotificationListener, UserNotificationListenerAccessStatus};
use windows::UI::Notifications::{KnownNotificationBindings, NotificationKinds, UserNotification};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Shell::{SHGetKnownFolderPath, FOLDERID_Downloads, FOLDERID_Screenshots, KF_FLAG_DEFAULT};
use windows::UI::Color;
use windows::UI::Composition::{ContainerVisual, Visual};

use super::Plugin;
use crate::event::{self, Action, Btn, Event, MouseEv, MouseKind};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion::{self, Rect};
use crate::sheet::{self, Anchor};
use crate::theme::{palette, settings};
use crate::ui::{Button, Content, Fill, Img, Label, View, ViewRc};
use crate::{apps, win};

const TIMER_PRIVACY: usize = 0x4E02;
const TIMER_DL: usize = 0x4E03;
const TIMER_SHOT: usize = 0x4E04;

pub(super) const GREEN: Color = rgba(48, 209, 88, 255);
pub(super) const ORANGE: Color = rgba(255, 159, 10, 255);
pub(super) const RED: Color = rgba(255, 69, 58, 255);

// ───────────────────────────── toast view ─────────────────────────────

#[derive(Clone)]
pub(super) enum Icon {
    Image(IWICBitmapSource),
    Glyph(&'static str, Color),
    Dot(Color),
}

/// Compact island content: [icon] Title  subtitle
pub(super) struct Toast {
    root: ContainerVisual,
    /// Kept so the fullscreen toast can rebuild this card (`View::mirror`).
    icon: Icon,
    badge: Fill,
    img: Img,
    glyph: Option<Label>,
    dot: bool,
    /// Aspect-fit image size inside the 24-dip icon box.
    fit: (f32, f32),
    title: Label,
    sub: Label,
}

impl Toast {
    fn new(icon: Icon, title: &str, sub: &str) -> Toast {
        let p = palette();
        let root = container();
        let mut badge = Fill::new(Color::default());
        let mut img = Img::new();
        add(&root, &badge.visual);
        add(&root, &img.visual);
        let (mut glyph, mut dot) = (None, false);
        let a = s(24.0);
        let mut fit = (a, a);
        match icon.clone() {
            Icon::Image(src) => {
                let (w, h) = image_size(&src);
                let k = a / (w.max(h).max(1) as f32);
                fit = ((w as f32 * k).max(1.0), (h as f32 * k).max(1.0));
                img.set_image(Some(&src), fit.0, fit.1);
            }
            Icon::Glyph(g, c) => {
                badge.set_color(with_alpha(c, 0.22));
                let l = Label::new(g, Font::icon(13.0), c, 100.0);
                add(&root, &l.visual);
                glyph = Some(l);
            }
            Icon::Dot(c) => {
                badge.set_color(c);
                dot = true;
            }
        }
        let title = Label::new(title, Font::semibold(13.0), p.text, s(150.0));
        let sub = Label::new(sub, Font::text(12.5), p.subtext, s(190.0));
        add(&root, &title.visual);
        add(&root, &sub.visual);
        let mut t = Toast { root, icon, badge, img, glyph, dot, fit, title, sub };
        t.layout();
        t
    }

    fn icon_w(&self) -> f32 {
        if self.dot { s(8.0) } else { s(24.0) }
    }

    fn layout(&mut self) {
        let (_, h) = self.size();
        let a = self.icon_w();
        let y = (h - a) / 2.0;
        self.badge.frame(0.0, y, a, a, if self.dot { a / 2.0 } else { s(7.0) });
        let (fw, fh) = self.fit;
        self.img.frame((a - fw) / 2.0, (h - fh) / 2.0, fw, fh, s(5.0));
        if let Some(g) = &self.glyph {
            g.pos((a - g.w) / 2.0, y + (a - g.h) / 2.0);
        }
        let tx = a + s(9.0);
        self.title.pos(tx, (h - self.title.h) / 2.0);
        self.sub.pos(tx + self.title.w + s(7.0), (h - self.sub.h) / 2.0);
    }

    fn set_sub(&mut self, t: &str) {
        self.sub.set_text(t);
        self.layout();
        motion::request_frame();
    }
}

impl View for Toast {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        let a = self.icon_w();
        let sub_w = if self.sub.text().is_empty() { 0.0 } else { s(7.0) + self.sub.w };
        (a + s(9.0) + self.title.w + sub_w, s(24.0).max(self.title.h))
    }
    fn theme_changed(&mut self) {
        let p = palette();
        self.title.set_color(p.text);
        self.sub.set_color(p.subtext);
    }
    fn mirror(&self) -> Option<Box<dyn View>> {
        Some(Box::new(Toast::new(self.icon.clone(), self.title.text(), self.sub.text())))
    }
}

pub(super) fn toast(icon: Icon, title: &str, sub: &str) -> Rc<RefCell<Toast>> {
    Rc::new(RefCell::new(Toast::new(icon, title, sub)))
}

/// An island pill button: Segoe Fluent glyph + text, or a round icon-only one when `text` is
/// empty. Full island height, so it's an easy target. Returns the button and its glyph label.
pub(super) fn pill(root: &ContainerVisual, x: &mut f64, glyph: &str, text: &str, accent: bool) -> (Button, Label) {
    let h = island::content_height();
    let font = Font::semibold(13.5);
    let mut b = Button::text(text, font.clone());
    b.solid = true;
    b.active = accent;
    b.theme_changed();
    let bh = h as f64;
    let gw = sd(16.0);
    let tw = if text.is_empty() { 0.0 } else { measure(text, &font, 200.0).0 as f64 };
    let bw = if text.is_empty() { bh * 1.25 } else { sd(14.0) + gw + sd(6.0) + tw + sd(16.0) };
    b.set_rect(Rect::new(*x, 0.0, bw, bh), (bh / 2.0) as f32);
    let g = Label::new(glyph, Font::icon(14.5), if accent { palette().on_accent } else { palette().text }, 100.0);
    let gx = if text.is_empty() { (bw - g.w as f64) / 2.0 } else { sd(14.0) + (gw - g.w as f64) / 2.0 };
    g.pos(gx as f32, ((bh - g.h as f64) / 2.0) as f32);
    add(&b.root, &g.visual);
    if let Content::Text(l) = &b.content {
        l.pos((sd(14.0) + gw + sd(6.0)) as f32, ((bh - l.h as f64) / 2.0) as f32);
    }
    add(root, &b.root);
    *x += bw + sd(7.0);
    (b, g)
}

/// A one-line island question: "Title   [glyph Choice] [glyph Choice]". A click runs that
/// choice and closes it; ignored, it leaves after `secs`.
pub(super) fn ask(key: &str, priority: i32, secs: f64, title: &str, choices: Vec<(&'static str, &str, bool, Rc<dyn Fn()>)>) {
    island::show(Activity { key: key.into(), priority, view: crate::ui::view(Ask::new(key, title, choices)), expanded: None, duration: Some(secs), on_click: None });
}

struct Ask {
    root: ContainerVisual,
    key: String,
    title: Label,
    choices: Vec<(Button, Label, Rc<dyn Fn()>)>,
    w: f32,
}

impl Ask {
    fn new(key: &str, title: &str, choices: Vec<(&'static str, &str, bool, Rc<dyn Fn()>)>) -> Ask {
        let root = container();
        let h = island::content_height();
        let t = Label::new(title, Font::semibold(13.0), palette().text, s(320.0));
        t.pos(s(4.0), (h - t.h) / 2.0);
        add(&root, &t.visual);
        let mut x = (s(4.0) + t.w + s(14.0)) as f64;
        let choices = choices.into_iter().map(|(g, text, accent, f)| {
            let (b, l) = pill(&root, &mut x, g, text, accent);
            (b, l, f)
        }).collect();
        Ask { root, key: key.into(), title: t, choices, w: (x - sd(7.0)) as f32 }
    }
}

impl View for Ask {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, island::content_height())
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let up = matches!(ev.kind, MouseKind::Up(Btn::Left));
        let mut hit = None;
        for (b, _, f) in &mut self.choices {
            if b.mouse(ev) && up {
                hit = Some(f.clone());
            }
        }
        if let Some(f) = hit {
            island::hide(&self.key);
            f();
            return true;
        }
        ev.x >= 0.0 && ev.y >= 0.0 && ev.x < self.w && ev.y < island::content_height()
    }
    fn tick(&mut self, dt: f64) -> bool {
        self.choices.iter_mut().fold(false, |m, (b, _, _)| b.tick(dt) | m)
    }
    fn theme_changed(&mut self) {
        let p = palette();
        self.title.set_color(p.text);
        for (b, g, _) in &mut self.choices {
            b.theme_changed();
            g.set_color(if b.active { p.on_accent } else { p.text });
        }
    }
}

thread_local! {
    /// This batch's WhatsApp notifications LumiBar's own WhatsApp had already shown.
    static WA_DUP: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
}

/// A notification from WhatsApp (WhatsApp Web in a browser, or the app)?
pub(super) fn is_whatsapp(site: Option<&str>, aumid: &str) -> bool {
    site.is_some_and(|s| s.eq_ignore_ascii_case("web.whatsapp.com")) || aumid.to_lowercase().contains("whatsapp")
}

thread_local! {
    /// The island pill of a copy or move in Lumi Files, while it runs.
    static FILEOP: RefCell<Option<Rc<RefCell<Toast>>>> = const { RefCell::new(None) };
}

/// A copy or move in Lumi Files is `pct` done: a live pill in the island ("Copying 3 items · 42%").
pub(crate) fn fileop_progress(moving: bool, items: usize, pct: u32) {
    let title = format!("{} {}", if moving { "Moving" } else { "Copying" }, if items == 1 { "1 item".to_string() } else { format!("{items} items") });
    let sub = format!("{pct}%");
    FILEOP.with(|f| {
        let mut f = f.borrow_mut();
        match &*f {
            Some(v) => {
                let mut v = v.borrow_mut();
                v.sub.set_text(&sub);
                v.layout();
            }
            None => {
                let v = toast(Icon::Glyph(if moving { "\u{E8DE}" } else { "\u{E8C8}" }, palette().accent), &title, &sub);
                let view: ViewRc = v.clone();
                island::show(Activity { key: "fileop".into(), priority: 32, view, expanded: None, duration: None, on_click: None });
                *f = Some(v);
            }
        }
    });
    motion::request_frame();
}

/// The copy or move finished: the pill gives way to a short "Copied" moment.
pub(crate) fn fileop_done(moving: bool, ok: bool) {
    if FILEOP.with(|f| f.borrow_mut().take()).is_none() {
        return;
    }
    island::hide("fileop");
    let v = if ok { toast(Icon::Glyph("\u{E73E}", GREEN), if moving { "Moved" } else { "Copied" }, "All done") } else { toast(Icon::Glyph("\u{E783}", palette().text), "Stopped", "Not everything got there") };
    transient("fileop-done", 50, 3.0, v, None);
}

pub(super) fn transient(key: &str, priority: i32, secs: f64, view: ViewRc, click: Option<Rc<dyn Fn()>>) {
    island::show(Activity { key: key.into(), priority, view, expanded: None, duration: Some(secs), on_click: click });
}

// ───────────────────────────── background sources ─────────────────────────────

enum Note {
    /// Directory change: (is_screenshots, action, name, previous name for renames).
    Fs { shots: bool, action: u32, name: String, old: Option<String> },
    Battery { pct: f64, charging: bool },
    Bluetooth(String),
    BluetoothGone,
    /// Current Windows toasts (newest first); `baseline` = the snapshot taken at startup.
    Toasts { list: Vec<Notif>, baseline: bool },
}

fn nudge() {
    event::run_on_ui(|| {});
}

/// The user's Screenshots folder (it can be moved, so ask Windows).
pub(super) fn screenshots_dir() -> Option<PathBuf> {
    known_folder(&FOLDERID_Screenshots)
}

pub(super) fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, HANDLE::default()).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s.map(PathBuf::from)
    }
}

/// Blocking directory watcher thread (zero CPU while idle). `on(action, name, old name)`
/// returns true when the UI thread should wake.
fn watch_dir(dir: PathBuf, on: impl Fn(u32, String, Option<String>) -> bool + Send + 'static) {
    std::thread::spawn(move || unsafe {
        let wide = HSTRING::from(dir.as_os_str());
        let Ok(h) = CreateFileW(
            &wide,
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            HANDLE::default(),
        ) else {
            return;
        };
        let mut buf = vec![0u32; 16 * 1024];
        let mut old: Option<String> = None;
        loop {
            let mut got = 0u32;
            let ok = ReadDirectoryChangesW(
                h,
                buf.as_mut_ptr() as _,
                (buf.len() * 4) as u32,
                false,
                FILE_NOTIFY_CHANGE_FILE_NAME,
                Some(&mut got),
                None,
                None,
            );
            if ok.is_err() {
                break;
            }
            let bytes = std::slice::from_raw_parts(buf.as_ptr() as *const u8, got as usize);
            let mut off = 0usize;
            let mut any = false;
            while off + 12 <= bytes.len() {
                let rd = |o: usize| u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
                let (next, action, len) = (rd(off), rd(off + 4), rd(off + 8) as usize);
                let name_bytes = &bytes[off + 12..(off + 12 + len).min(bytes.len())];
                let name16: Vec<u16> = name_bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                let name = String::from_utf16_lossy(&name16);
                if action == FILE_ACTION_RENAMED_OLD_NAME.0 {
                    old = Some(name);
                } else {
                    let prev = if action == FILE_ACTION_RENAMED_NEW_NAME.0 { old.take() } else { None };
                    any |= on(action, name, prev);
                }
                if next == 0 {
                    break;
                }
                off += next as usize;
            }
            if any {
                nudge();
            }
        }
        let _ = CloseHandle(h);
    });
}

/// Site icons Chrome / Edge drop into "Notification Resources" right before a web
/// notification shows (WhatsApp Web, Gmail, claude.ai…): (when, image bytes), newest last.
static SITE_ICONS: std::sync::Mutex<Vec<(std::time::Instant, Vec<u8>)>> = std::sync::Mutex::new(Vec::new());

fn watch_site_icons() {
    let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else { return };
    for app in [r"Google\Chrome", r"Microsoft\Edge", r"BraveSoftware\Brave-Browser"] {
        let user = local.join(app).join("User Data");
        if !user.is_dir() {
            continue;
        }
        let dir = user.join("Notification Resources");
        let _ = std::fs::create_dir_all(&dir); // the browser makes it lazily; watch it from now on
        let d2 = dir.clone();
        watch_dir(dir, move |action, name, _| {
            if action == FILE_ACTION_ADDED.0 || action == FILE_ACTION_RENAMED_NEW_NAME.0 {
                let path = d2.join(&name);
                // The browser may still be writing: a few short retries.
                for _ in 0..4 {
                    std::thread::sleep(std::time::Duration::from_millis(120));
                    if let Ok(b) = std::fs::read(&path) {
                        if b.len() > 64 {
                            let mut v = SITE_ICONS.lock().unwrap();
                            v.push((std::time::Instant::now(), b));
                            let n = v.len();
                            if n > 8 {
                                v.drain(..n - 8);
                            }
                            break;
                        }
                    }
                }
            }
            false
        });
    }
}

/// The site icon a browser saved for the web notification that just arrived (at most 20 s old).
fn fresh_site_icon() -> Option<IWICBitmapSource> {
    let v = SITE_ICONS.lock().unwrap();
    let (t, bytes) = v.last()?;
    (t.elapsed().as_secs() <= 20).then(|| decode_image(bytes)).flatten()
}

fn is_browser(aumid: &str) -> bool {
    let a = aumid.to_ascii_lowercase();
    ["chrome", "msedge", "brave"].iter().any(|b| a.contains(b))
}

fn read_battery(b: &Battery) -> Option<Note> {
    let r = b.GetReport().ok()?;
    let status = r.Status().ok()?;
    if status == BatteryStatus::NotPresent {
        return None;
    }
    let rem = r.RemainingCapacityInMilliwattHours().ok()?.Value().ok()? as f64;
    let full = r.FullChargeCapacityInMilliwattHours().ok()?.Value().ok()? as f64;
    let pct = if full > 0.0 { (rem / full * 100.0).clamp(0.0, 100.0) } else { 0.0 };
    Some(Note::Battery { pct, charging: status != BatteryStatus::Discharging })
}

fn watch_bluetooth(tx: Sender<Note>) -> Option<DeviceWatcher> {
    let sel = BluetoothDevice::GetDeviceSelectorFromConnectionStatus(BluetoothConnectionStatus::Connected).ok()?;
    let w = DeviceInformation::CreateWatcherAqsFilter(&sel).ok()?;
    let ready = Arc::new(AtomicBool::new(false));
    let (r2, r3, tx2) = (ready.clone(), ready.clone(), tx.clone());
    w.Added(&TypedEventHandler::new(move |_, info: &Option<DeviceInformation>| {
        // Skip the initial enumeration burst: only *new* connections are news.
        if r2.load(Ordering::Acquire) {
            if let Some(i) = info {
                let name = i.Name().map(|n| n.to_string()).unwrap_or_default();
                if !name.is_empty() && tx.send(Note::Bluetooth(name)).is_ok() {
                    nudge();
                }
            }
        }
        Ok(())
    }))
    .ok()?;
    w.Updated(&TypedEventHandler::new(|_, _: &Option<DeviceInformationUpdate>| Ok(()))).ok()?;
    w.Removed(&TypedEventHandler::new(move |_, _: &Option<DeviceInformationUpdate>| {
        if r3.load(Ordering::Acquire) && tx2.send(Note::BluetoothGone).is_ok() {
            nudge();
        }
        Ok(())
    }))
    .ok()?;
    w.EnumerationCompleted(&TypedEventHandler::new(move |_, _| {
        ready.store(true, Ordering::Release);
        Ok(())
    }))
    .ok()?;
    w.Start().ok()?;
    Some(w)
}

// ───────────────────────────── camera / microphone privacy ─────────────────────────────

const CONSENT: &str = r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore";

fn subkeys(k: HKEY) -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        for i in 0.. {
            let mut buf = [0u16; 512];
            let mut n = buf.len() as u32;
            if RegEnumKeyExW(k, i, windows::core::PWSTR(buf.as_mut_ptr()), &mut n, None, windows::core::PWSTR::null(), None, None).is_err() {
                break;
            }
            out.push(String::from_utf16_lossy(&buf[..n as usize]));
        }
    }
    out
}

fn qword(k: HKEY, sub: &str, value: &str) -> Option<u64> {
    let mut v = 0u64;
    let mut n = 8u32;
    unsafe {
        RegGetValueW(k, &HSTRING::from(sub), &HSTRING::from(value), RRF_RT_REG_QWORD, None, Some(&mut v as *mut _ as _), Some(&mut n)).ok().ok()?;
    }
    Some(v)
}

/// Name of an app currently using the capability ("webcam" / "microphone"), if any.
/// Is a process with this exe file name running? (Only asked while a record says "in use".)
fn running(file: &str) -> bool {
    use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return true };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut found = false;
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            if String::from_utf16_lossy(&e.szExeFile[..n]).eq_ignore_ascii_case(file) {
                found = true;
                break;
            }
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = windows::Win32::Foundation::CloseHandle(snap);
        found
    }
}

/// "msedge" → "Edge", "MSTeams" → "Teams", "zoom" → "Zoom".
pub(crate) fn friendly(stem: &str) -> String {
    // "Wispr Flow Helper" → "Wispr Flow" (apps often capture audio from a helper process).
    let stem = if stem.to_ascii_lowercase().ends_with(" helper") { &stem[..stem.len() - 7] } else { stem };
    let known = match stem.to_ascii_lowercase().as_str() {
        "chrome" => "Chrome",
        "msedge" | "msedgewebview2" => "Edge",
        "firefox" => "Firefox",
        "brave" => "Brave",
        "opera" => "Opera",
        "zoom" => "Zoom",
        "ms-teams" | "msteams" | "teams" => "Teams",
        "discord" => "Discord",
        "slack" => "Slack",
        "whatsapp" | "whatsappdesktop" => "WhatsApp",
        "skype" => "Skype",
        "obs64" | "obs" => "OBS",
        "wispr flow" => "Wispr Flow",
        "windowssoundrecorder" => "Sound Recorder",
        "phoneexperiencehost" | "yourphone" => "Phone Link",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_string();
    }
    let mut c = stem.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

pub(crate) fn in_use(cap: &str) -> Option<String> {
    unsafe {
        let mut root = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, &HSTRING::from(format!("{CONSENT}\\{cap}")), 0, KEY_READ, &mut root).is_err() {
            return None;
        }
        let active = |k: HKEY, sub: &str| qword(k, sub, "LastUsedTimeStop") == Some(0) && qword(k, sub, "LastUsedTimeStart").unwrap_or(0) > 0;
        let mut found = None;
        for sub in subkeys(root) {
            if sub == "NonPackaged" {
                let mut np = HKEY::default();
                if RegOpenKeyExW(root, &HSTRING::from("NonPackaged"), 0, KEY_READ, &mut np).is_ok() {
                    for exe in subkeys(np) {
                        // A crashed app can leave its record "in use" forever: it must be running.
                        let path = exe.replace('#', "\\");
                        let file = Path::new(&path).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                        if active(np, &exe) && running(&file) {
                            found = Path::new(&path).file_stem().map(|s| friendly(&s.to_string_lossy()));
                            break;
                        }
                    }
                    let _ = RegCloseKey(np);
                }
            } else if active(root, &sub) {
                found = Some(friendly(sub.split('_').next().unwrap_or(&sub).rsplit('.').next().unwrap_or(&sub)));
            }
            if found.is_some() {
                break;
            }
        }
        let _ = RegCloseKey(root);
        found
    }
}

// ───────────────────────────── other apps' notifications ─────────────────────────────

/// One Windows toast from another app (plain data, built on the watcher thread).
#[derive(Clone)]
pub(super) struct Notif {
    id: u32,
    aumid: String,
    app: String,
    title: String,
    body: String,
    /// Unix seconds.
    time: i64,
    /// A browser's web notification: the site's host ("web.whatsapp.com").
    site: Option<String>,
}

/// Sources that only echo what LumiBar already shows (screenshots), or LumiBar itself.
const NOISE: [&str; 2] = ["lumibar", "microsoft.screensketch"];
const SHEET: &str = "notifications";

thread_local! {
    /// Current Windows notifications, newest first.
    static LIST: RefCell<Vec<Notif>> = const { RefCell::new(Vec::new()) };
    /// Ids already seen (present at startup, or shown in the list sheet).
    static SEEN: RefCell<HashSet<u32>> = RefCell::new(HashSet::new());
    static OPEN: RefCell<Weak<RefCell<NotifSheet>>> = const { RefCell::new(Weak::new()) };
    static ICONS: RefCell<HashMap<String, Option<IWICBitmapSource>>> = RefCell::new(HashMap::new());
}

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// "now", "5 m", "3 h", "2 d".
fn ago(secs: i64) -> String {
    match secs.max(0) {
        s if s < 60 => "now".into(),
        s if s < 3600 => format!("{} m", s / 60),
        s if s < 86400 => format!("{} h", s / 3600),
        s => format!("{} d", s / 86400),
    }
}

/// Group a newest-first list by app; apps ordered by their newest notification.
fn group(list: &[Notif]) -> Vec<Vec<&Notif>> {
    let mut out: Vec<Vec<&Notif>> = Vec::new();
    for n in list {
        match out.iter_mut().find(|g| g[0].aumid == n.aumid) {
            Some(g) => g.push(n),
            None => out.push(vec![n]),
        }
    }
    out
}

/// Busy: fullscreen, presenting, on a call (corners' "meeting" quiet) or in a focus session.
fn busy() -> bool {
    island::is_quiet() || super::focus::focus_running() || crate::shell::foreground_fullscreen()
}

/// Hold app notifications? Quiet holds everything; `notify_hold` "never" shows them even while busy.
fn holds(mode: &str, quiet: bool, busy: impl FnOnce() -> bool) -> bool {
    quiet || (mode != "never" && busy())
}

fn holding() -> bool {
    let s = settings();
    holds(&s.notify_hold, s.quiet, busy)
}

/// App notifications seen today (since LumiBar started), per app, and how many are held now.
/// Kept outside the UI thread's state so the board's server can read it.
#[derive(Default)]
struct Stats {
    day: (u16, u16, u16),
    today: u32,
    held: u32,
    by_app: Vec<(String, u32)>,
}

impl Stats {
    fn roll(&mut self, day: (u16, u16, u16)) {
        if day != self.day {
            self.day = day;
            self.today = 0;
            self.by_app.clear();
        }
    }

    fn count(&mut self, day: (u16, u16, u16), app: &str) {
        self.roll(day);
        self.today += 1;
        match self.by_app.iter_mut().find(|(a, _)| a == app) {
            Some((_, n)) => *n += 1,
            None => self.by_app.push((app.to_string(), 1)),
        }
    }
}

static STATS: std::sync::Mutex<Stats> = std::sync::Mutex::new(Stats { day: (0, 0, 0), today: 0, held: 0, by_app: Vec::new() });

pub(crate) fn local_day() -> (u16, u16, u16) {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    (t.wYear, t.wMonth, t.wDay)
}

fn stats_mut<R>(f: impl FnOnce(&mut Stats) -> R) -> R {
    f(&mut STATS.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Board (any thread): (notifications today, held now, per app, most first).
pub(crate) fn stats() -> (u32, u32, Vec<(String, u32)>) {
    stats_mut(|s| {
        s.roll(local_day());
        let mut by = s.by_app.clone();
        by.sort_by(|a, b| b.1.cmp(&a.1));
        (s.today, s.held, by)
    })
}

/// Unread count for the tray tile.
pub(super) fn unread() -> usize {
    SEEN.with(|s| LIST.with(|l| l.borrow().iter().filter(|n| !s.borrow().contains(&n.id)).count()))
}

/// Wait for a WinRT async op by polling its status, with a deadline. Never `.get()` here: for the
/// notification platform's ops on this unpackaged MTA thread its completion callback can never
/// arrive (seen: hangs forever), while the op itself finishes in ~50 ms.
pub(crate) fn wait<T: windows::core::RuntimeType + 'static>(op: &IAsyncOperation<T>, ms: u128) -> Option<T> {
    let t = std::time::Instant::now();
    loop {
        match op.Status().ok()? {
            AsyncStatus::Completed => return op.GetResults().ok(),
            AsyncStatus::Started if t.elapsed().as_millis() < ms => std::thread::sleep(std::time::Duration::from_millis(40)),
            _ => {
                let _ = op.Cancel();
                return None;
            }
        }
    }
}

fn read_notif(n: &UserNotification) -> Option<Notif> {
    let info = n.AppInfo().ok()?;
    let aumid = info.AppUserModelId().map(|h| h.to_string()).unwrap_or_default();
    let lower = aumid.to_lowercase();
    if NOISE.iter().any(|k| lower.contains(k)) {
        return None;
    }
    let disp = info.DisplayInfo().ok();
    let app = disp.as_ref().and_then(|d| d.DisplayName().ok()).map(|h| h.to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| aumid.clone());
    let mut texts = (|| -> windows::core::Result<Vec<String>> {
        let b = n.Notification()?.Visual()?.GetBinding(&KnownNotificationBindings::ToastGeneric()?)?;
        Ok(b.GetTextElements()?.into_iter().filter_map(|e| e.Text().ok()).map(|t| t.to_string().split_whitespace().collect::<Vec<_>>().join(" ")).filter(|t| !t.is_empty()).collect())
    })()
    .unwrap_or_default();
    // Chrome and Edge end a web notification with its site ("web.whatsapp.com"): take it off
    // the text, and show that site's name and logo instead of the browser's.
    let site = if is_browser(&aumid) && texts.len() >= 2 { texts.last().and_then(|t| super::sitelogo::host_of(t)) } else { None };
    let app = match &site {
        Some(host) => {
            texts.pop();
            super::screentime::site_name(host).unwrap_or(app)
        }
        None => app,
    };
    let (title, body) = match texts.split_first() {
        Some((t, rest)) if !rest.is_empty() => (t.clone(), rest.join(" ")),
        Some((t, _)) => (app.clone(), t.clone()),
        None => return None,
    };
    let time = n.CreationTime().map(|t| t.UniversalTime / 10_000_000 - 11_644_473_600).unwrap_or_else(|_| unix_now());
    Some(Notif { id: n.Id().ok()?, aumid, app, title, body, time, site })
}

/// Windows doesn't let us read notifications: say where to allow it, once per install (UI thread).
fn offer_access() {
    let seen = crate::install::data_root("APPDATA").map(PathBuf::from).unwrap_or_default().join(crate::DATA_DIR).join("notify-access-asked");
    if seen.exists() || island::is_quiet() {
        return; // (quiet: the card would be dropped; asked again in 30 s)
    }
    if crate::theme::write_atomic(&seen, b"").is_err() {
        return; // can't remember it was asked: never nag
    }
    let open: Rc<dyn Fn()> = Rc::new(|| {
        apps::launch("ms-settings:privacy-notifications");
    });
    ask("notify-access", 70, 20.0, "Let LumiBar show your notifications?", vec![("\u{E713}", "Open settings", true, open)]);
}

/// Watch Windows' notification list. NotificationChanged needs package identity, so poll.
fn watch_toasts(tx: Sender<Note>) {
    std::thread::spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let Ok(l) = UserNotificationListener::Current() else { return };
        // Not allowed yet: keep checking (cheap), so granting access later works without a restart.
        if l.GetAccessStatus().ok() != Some(UserNotificationListenerAccessStatus::Allowed) {
            crate::dlog("notifications: listener access not allowed");
            while l.GetAccessStatus().ok() != Some(UserNotificationListenerAccessStatus::Allowed) {
                std::thread::sleep(std::time::Duration::from_secs(30));
                if l.GetAccessStatus().ok() != Some(UserNotificationListenerAccessStatus::Allowed) {
                    event::run_on_ui(offer_access);
                }
            }
        }
        // ponytail: 2.5 s poll (one RPC; details are read only for new ids). Use NotificationChanged if LumiBar ever gets package identity.
        let mut known: HashMap<u32, Option<Notif>> = HashMap::new();
        let mut first = true;
        loop {
            if let Some(v) = l.GetNotificationsAsync(NotificationKinds::Toast).ok().and_then(|op| wait(&op, 5000)) {
                let cur: Vec<UserNotification> = v.into_iter().collect();
                let changed = first || cur.len() != known.len() || cur.iter().any(|n| !n.Id().is_ok_and(|id| known.contains_key(&id)));
                if changed {
                    let mut next = HashMap::new();
                    for n in &cur {
                        let Ok(id) = n.Id() else { continue };
                        let item = known.remove(&id).unwrap_or_else(|| read_notif(n));
                        next.insert(id, item);
                    }
                    known = next;
                    let mut list: Vec<Notif> = known.values().flatten().cloned().collect();
                    list.sort_by_key(|n| std::cmp::Reverse((n.time, n.id)));
                    if tx.send(Note::Toasts { list, baseline: first }).is_err() {
                        return;
                    }
                    nudge();
                    first = false;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(2500));
        }
    });
}

/// Run a listener call off the UI thread (it's a cross-process RPC).
fn with_listener(f: impl FnOnce(&UserNotificationListener) + Send + 'static) {
    std::thread::spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        if let Ok(l) = UserNotificationListener::Current() {
            f(&l);
        }
    });
}

fn dismiss(id: u32) {
    LIST.with(|l| l.borrow_mut().retain(|n| n.id != id));
    SEEN.with(|s| s.borrow_mut().insert(id));
    with_listener(move |l| {
        let _ = l.RemoveNotification(id);
    });
}

fn clear_all() {
    LIST.with(|l| l.borrow_mut().clear());
    with_listener(|l| {
        let _ = l.ClearNotifications();
    });
}

/// Open what a notification came from: a web notification's own tab (WhatsApp, ChatGPT…),
/// else the app.
fn open_source(n: &Notif) {
    match &n.site {
        Some(host) => super::screentime::open_tab(&n.title, host, &n.aumid),
        None => open_app(&n.aumid),
    }
}

/// Bring the source app forward: its open window if we know one, else launch it.
pub(super) fn open_app(aumid: &str) {
    match crate::shell::mru().into_iter().find(|w| w.aumid.as_deref() == Some(aumid)) {
        Some(w) => event::action(if w.minimized { Action::Restore(w.hwnd) } else { Action::Activate(w.hwnd) }),
        None if !aumid.is_empty() => {
            apps::launch(&format!("shell:AppsFolder\\{aumid}"));
        }
        None => {}
    }
}

fn app_icon(n: &Notif) -> Option<IWICBitmapSource> {
    ICONS.with(|c| c.borrow_mut().entry(n.aumid.clone()).or_insert_with(|| apps::icon(&format!("shell:AppsFolder\\{}", n.aumid))).clone())
}

/// Open (or close) the notification list sheet.
pub(super) fn open_list(anchor: Anchor) {
    sheet::toggle(
        SHEET,
        || {
            SEEN.with(|s| LIST.with(|l| s.borrow_mut().extend(l.borrow().iter().map(|n| n.id))));
            let v = Rc::new(RefCell::new(NotifSheet::new()));
            OPEN.with(|o| *o.borrow_mut() = Rc::downgrade(&v));
            v
        },
        anchor,
        false,
    );
}

fn clicked(b: &mut Button, ev: MouseEv) -> bool {
    b.mouse(ev) && matches!(ev.kind, MouseKind::Up(Btn::Left))
}

/// Text capsule sized to its label; `x` is its right edge when `right`.
fn text_button(parent: &ContainerVisual, t: &str, x: f32, y: f32, right: bool) -> Button {
    let mut b = Button::text(t, Font::text(12.5));
    let lw = match &b.content {
        Content::Text(l) | Content::Glyph(l) => l.w,
    };
    let (w, h) = (lw + s(26.0), s(32.0));
    let x = if right { x - w } else { x };
    b.set_rect(Rect::new(x as f64, y as f64, w as f64, h as f64), h / 2.0);
    add(parent, &b.root);
    b
}

struct NRow {
    n: Notif,
    row: Button,
    x: Button,
}

/// The notification list: grouped by app, newest first; click = open app, × = dismiss.
struct NotifSheet {
    root: ContainerVisual,
    body: ContainerVisual,
    rows: Vec<NRow>,
    clear: Button,
    centre: Button,
    h: f32,
}

impl NotifSheet {
    fn new() -> NotifSheet {
        let root = container();
        let body = container();
        add(&root, &body);
        let mut v = NotifSheet { root, body, rows: Vec::new(), clear: Button::text("", Font::text(12.5)), centre: Button::text("", Font::text(12.5)), h: 0.0 };
        v.build();
        v
    }

    /// Rebuild from LIST (on open, on change, on theme change). Static visuals: no per-frame work.
    fn build(&mut self) {
        remove(&self.root, &self.body);
        self.body = container();
        add(&self.root, &self.body);
        let (p, body) = (palette(), self.body.clone());
        let (w, pad) = (s(360.0), s(16.0));
        let inner = w - pad * 2.0;
        let label = |parent: &ContainerVisual, t: &str, font: Font, c: Color, max: f32| {
            let l = Label::new(t, font, c, max);
            add(parent, &l.visual);
            l
        };
        let mut y = pad;
        let title = label(&body, "Notifications", Font::semibold(15.0), p.text, w);
        title.pos(pad + s(4.0), y + (s(32.0) - title.h) / 2.0);
        let list = LIST.with(|l| l.borrow().clone());
        self.clear = text_button(&body, "Clear all", w - pad, y, true);
        self.clear.root.visible(!list.is_empty());
        self.clear.enabled = !list.is_empty();
        y += s(44.0);
        self.rows.clear();
        if list.is_empty() {
            let g = label(&body, "\u{E73E}", Font::icon(26.0), p.subtext, w);
            g.pos((w - g.w) / 2.0, y + s(8.0));
            let t = label(&body, "You're all caught up", Font::text(13.0), p.subtext, w);
            t.pos((w - t.w) / 2.0, y + s(48.0));
            y += s(84.0);
        }
        let (rh, a, tx, now) = (s(58.0), s(28.0), s(50.0), unix_now());
        // ponytail: sheets don't scroll, so only the newest 6 are listed (10 rows in 10 app groups ran ~1000 DIP, off a 1080p/125% screen); add scrolling if people keep more.
        let mut left = 6usize;
        for items in group(&list) {
            if left == 0 {
                break;
            }
            label(&body, &items[0].app.to_uppercase(), Font::semibold(11.5), p.subtext, inner).pos(pad + s(6.0), y);
            y += s(22.0);
            for n in items.into_iter().take(left) {
                left -= 1;
                let mut row = Button::text("", Font::text(12.5));
                row.set_rect(Rect::new(pad as f64, y as f64, inner as f64, rh as f64), s(14.0));
                add(&body, &row.root);
                let r = &row.root;
                match n.site.as_deref().and_then(super::sitelogo::logo).or_else(|| app_icon(n)) {
                    Some(src) => {
                        let mut img = Img::new();
                        img.set_image(Some(&src), a, a);
                        img.frame(s(12.0), (rh - a) / 2.0, a, a, s(7.0));
                        add(r, &img.visual);
                    }
                    None => label(r, "\u{EA8F}", Font::icon(16.0), p.text, a).pos(s(12.0) + s(6.0), (rh - s(16.0)) / 2.0),
                }
                let time = label(r, &ago(now - n.time), Font::text(11.0), p.subtext, s(60.0));
                time.pos(inner - s(40.0) - time.w, s(11.0));
                let t = label(r, &n.title, Font::semibold(13.0), p.text, inner - tx - s(48.0) - time.w);
                t.pos(tx, s(9.0));
                label(r, &n.body, Font::text(12.0), p.subtext, inner - tx - s(14.0)).pos(tx, s(11.0) + t.h);
                let mut x = Button::glyph("\u{E711}", 10.0);
                let xs = s(24.0);
                x.set_rect(Rect::new((pad + inner - xs - s(8.0)) as f64, (y + s(7.0)) as f64, xs as f64, xs as f64), xs / 2.0);
                add(&body, &x.root);
                self.rows.push(NRow { n: n.clone(), row, x });
                y += rh + s(4.0);
            }
            y += s(8.0);
        }
        self.centre = text_button(&body, "Windows notification centre", pad, y, false);
        self.h = y + s(32.0) + pad;
        motion::request_frame();
    }
}

impl View for NotifSheet {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (s(360.0), self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let (mut gone, mut open) = (None, None);
        for r in &mut self.rows {
            if clicked(&mut r.x, ev) {
                gone = Some(r.n.id);
            }
            if clicked(&mut r.row, ev) {
                open = Some(r.n.clone());
            }
        }
        // The × sits on its row: it wins over the row click.
        if let Some(id) = gone {
            dismiss(id);
            self.build();
        } else if let Some(n) = open {
            sheet::close(Some(SHEET));
            open_source(&n);
            dismiss(n.id);
        }
        if clicked(&mut self.clear, ev) {
            clear_all();
            self.build();
        }
        if clicked(&mut self.centre, ev) {
            sheet::close(Some(SHEET));
            apps::launch("ms-actioncenter:");
        }
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        let mut m = self.clear.tick(dt) | self.centre.tick(dt);
        for r in &mut self.rows {
            m |= r.row.tick(dt) | r.x.tick(dt);
        }
        m
    }
    fn theme_changed(&mut self) {
        self.build();
    }
}

// ───────────────────────────── plugin ─────────────────────────────

fn is_partial(name: &str) -> bool {
    let n = name.to_lowercase();
    [".crdownload", ".part", ".partial", ".download", ".opdownload"].iter().any(|e| n.ends_with(e))
}

fn strip_partial(name: &str) -> &str {
    name.rsplit_once('.').filter(|_| is_partial(name)).map(|(a, _)| a).unwrap_or(name)
}

fn size_text(p: &Path) -> String {
    let b = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) as f64;
    if b >= 1e9 { format!("{:.2} GB", b / 1e9) } else if b >= 1e6 { format!("{:.1} MB", b / 1e6) } else { format!("{:.0} KB", b / 1e3) }
}

struct Notify {
    tx: Sender<Note>,
    rx: Receiver<Note>,
    downloads: Option<PathBuf>,
    shots: Option<PathBuf>,
    dl: Option<(PathBuf, Rc<RefCell<Toast>>)>,
    /// (partial file size, seconds it hasn't grown).
    dl_stall: (u64, u32),
    shot: Option<(PathBuf, u8)>,
    battery: Option<Battery>,
    power: Option<(f64, bool)>,
    _bt: Option<DeviceWatcher>,
    privacy: (Option<String>, Option<String>),
    /// App notifications that arrived while busy (summarized when it ends).
    held: usize,
}

impl Notify {
    fn toasts(&mut self, mut list: Vec<Notif>, baseline: bool) {
        // Windows doesn't say which site sent a browser notification, but its title is usually
        // its tab's (a ChatGPT chat, a Gmail subject): screen time saw that tab's site.
        for n in list.iter_mut().filter(|n| n.site.is_none() && is_browser(&n.aumid)) {
            if let Some(host) = super::screentime::host_for_title(&n.title) {
                n.app = super::screentime::site_name(&host).unwrap_or_else(|| n.app.clone());
                n.site = Some(host);
            }
        }
        let old: HashSet<u32> = LIST.with(|l| l.borrow().iter().map(|n| n.id).collect());
        let open = OPEN.with(|o| o.borrow().upgrade());
        let fresh: Vec<Notif> = SEEN.with(|s| {
            let mut s = s.borrow_mut();
            let fresh = if baseline { Vec::new() } else { list.iter().filter(|n| !old.contains(&n.id) && !s.contains(&n.id)).cloned().collect() };
            s.retain(|id| list.iter().any(|n| n.id == *id));
            if baseline || open.is_some() {
                s.extend(list.iter().map(|n| n.id));
            }
            fresh
        });
        LIST.with(|l| *l.borrow_mut() = list);
        if let Some(v) = open {
            v.borrow_mut().build();
        }
        if !fresh.is_empty() {
            let day = local_day();
            stats_mut(|st| fresh.iter().for_each(|n| st.count(day, &n.app)));
            // The app's dock icon hops and keeps a badge until you switch to it.
            // (A browser's WhatsApp copy LumiBar's own WhatsApp already showed is left out.)
            let dup = |n: &Notif| is_whatsapp(n.site.as_deref(), &n.aumid) && super::whatsapp::already_have(&n.title, &n.body);
            crate::dock::app_notified(fresh.iter().filter(|n| !dup(n)).flat_map(|n| [n.aumid.clone(), n.app.clone()]).collect());
            // WhatsApp goes to its own pill (count, peek, held through calls). A copy it already
            // has is dropped there; one it didn't have still shows as the usual card below.
            let wa_dup: Vec<u32> = fresh.iter().filter(|n| is_whatsapp(n.site.as_deref(), &n.aumid) && super::whatsapp::already_have(&n.title, &n.body)).map(|n| n.id).collect();
            WA_DUP.with(|d| *d.borrow_mut() = wa_dup);
            for n in fresh.iter().filter(|n| is_whatsapp(n.site.as_deref(), &n.aumid)) {
                super::whatsapp::from_toast(&n.title, &n.body, n.site.clone(), &n.aumid);
            }
        }
        // A browser's WhatsApp copy of a message LumiBar's own WhatsApp already showed isn't
        // mirrored again.
        let dups = WA_DUP.with(|d| std::mem::take(&mut *d.borrow_mut()));
        let fresh: Vec<Notif> = fresh.into_iter().filter(|n| !dups.contains(&n.id)).collect();
        let Some(n) = fresh.first().filter(|_| settings().mirror_notifications) else { return };
        if holding() {
            self.held += fresh.len();
            stats_mut(|st| st.held = self.held as u32);
            return;
        }
        let src = n.clone();
        // A web notification shows the site's own logo (WhatsApp, Gmail…), not the browser's.
        let site = n.site.as_deref().and_then(super::sitelogo::logo).or_else(|| if is_browser(&n.aumid) { fresh_site_icon() } else { None });
        let icon = site.or_else(|| app_icon(n)).map(Icon::Image).unwrap_or(Icon::Glyph("\u{EA8F}", palette().accent));
        transient("notif", 50, 5.0, toast(icon, &n.title, &n.body), Some(Rc::new(move || {
            open_source(&src);
            dismiss(src.id);
        })));
    }

    /// Busy ended: one summary instead of the pile that was held back.
    fn release_held(&mut self) {
        if self.held == 0 || holding() {
            return;
        }
        let n = std::mem::take(&mut self.held);
        stats_mut(|st| st.held = 0);
        let title = if n == 1 { "1 notification".to_string() } else { format!("{n} notifications") };
        let v = toast(Icon::Glyph("\u{EA8F}", palette().accent), &title, "while you were busy");
        transient("notif", 50, 6.0, v, Some(Rc::new(|| open_list(Anchor::Island))));
    }

    fn drain(&mut self) {
        while let Ok(n) = self.rx.try_recv() {
            match n {
                Note::Fs { shots: true, action, name, .. } => {
                    let lower = name.to_lowercase();
                    let image = [".png", ".jpg", ".jpeg"].iter().any(|e| lower.ends_with(e));
                    if image && (action == FILE_ACTION_ADDED.0 || action == FILE_ACTION_RENAMED_NEW_NAME.0) {
                        if let Some(d) = &self.shots {
                            self.shot = Some((d.join(&name), 0));
                            win::set_timer(TIMER_SHOT, 400); // let the writer finish
                        }
                    }
                }
                Note::Fs { shots: false, action, name, old } => self.download_change(action, &name, old.as_deref()),
                Note::Battery { pct, charging } => self.power_change(pct, charging),
                Note::Bluetooth(name) => {
                    let v = toast(Icon::Glyph("\u{E702}", palette().accent), &name, "Connected");
                    transient("bluetooth", 50, 3.0, v, None);
                    super::tray::buds_kick(); // its battery lands a moment later: the tray morphs this in
                }
                Note::BluetoothGone => super::tray::buds_kick(),
                Note::Toasts { list, baseline } => self.toasts(list, baseline),
            }
        }
    }

    fn download_change(&mut self, action: u32, name: &str, old: Option<&str>) {
        let Some(dir) = self.downloads.clone() else { return };
        let path = dir.join(name);
        let renamed = action == FILE_ACTION_RENAMED_NEW_NAME.0;
        if is_partial(name) && (action == FILE_ACTION_ADDED.0 || renamed) {
            let label = strip_partial(name).to_string();
            match &self.dl {
                Some((_, v)) => v.borrow_mut().title.set_text(&label),
                None => {
                    let v = toast(Icon::Glyph("\u{E896}", palette().accent), &label, "Starting…");
                    let view: ViewRc = v.clone();
                    let folder = dir.to_string_lossy().to_string();
                    island::show(Activity { key: "download".into(), priority: 30, view, expanded: None, duration: None, on_click: Some(Rc::new(move || {
                        apps::launch(&folder);
                    })) });
                    self.dl = Some((path.clone(), v));
                    self.dl_stall = (0, 0);
                    win::set_timer(TIMER_DL, 1000);
                }
            }
            if let Some((p, v)) = &mut self.dl {
                *p = path;
                v.borrow_mut().layout();
            }
            motion::request_frame();
        } else if renamed && old.map(is_partial).unwrap_or(false) && !is_partial(name) {
            self.finish_download(Some(path));
        }
    }

    fn finish_download(&mut self, done: Option<PathBuf>) {
        win::kill_timer(TIMER_DL);
        self.dl = None;
        island::hide("download");
        let Some(path) = done else { return };
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let icon = match apps::icon(&path.to_string_lossy()) {
            Some(i) => Icon::Image(i),
            None => Icon::Glyph("\u{E73E}", GREEN),
        };
        let p = path.to_string_lossy().to_string();
        transient("download-done", 50, 4.0, toast(icon, "Downloaded", &name), Some(Rc::new(move || apps::reveal_in_explorer(&p))));
    }

    fn power_change(&mut self, pct: f64, charging: bool) {
        let prev = self.power.replace((pct, charging));
        let Some((ppct, pch)) = prev else { return }; // baseline
        let label = format!("{:.0}%", pct);
        if charging != pch {
            let v = if charging { toast(Icon::Glyph("\u{E945}", GREEN), "Charging", &label) } else { toast(Icon::Glyph("\u{E83F}", palette().text), "On battery", &label) };
            transient("power", 50, 3.0, v, None);
        } else if !charging {
            for limit in [20.0, 10.0] {
                if ppct > limit && pct <= limit {
                    let v = toast(Icon::Glyph("\u{E850}", RED), "Low battery", &label);
                    transient("power", 80, 5.0, v, Some(Rc::new(|| {
                        apps::launch("ms-settings:batterysaver");
                    })));
                }
            }
        }
    }

    fn screenshot(&mut self) {
        let Some((path, tries)) = self.shot.take() else { return };
        let img = std::fs::read(&path).ok().and_then(|b| decode_image(&b));
        match img {
            Some(img) => {
                win::kill_timer(TIMER_SHOT);
                super::shots::show(img, path);
            }
            None if tries < 4 => self.shot = Some((path, tries + 1)), // still being written; timer repeats
            None => win::kill_timer(TIMER_SHOT),
        }
    }

    fn privacy_poll(&mut self) {
        let now = (in_use("webcam"), in_use("microphone"));
        if now == self.privacy {
            return;
        }
        self.privacy = now.clone();
        match now {
            (None, None) => island::hide("privacy"),
            (cam, mic) => {
                let (color, what, app) = match (&cam, &mic) {
                    (Some(a), Some(_)) => (GREEN, "Camera & mic", a.clone()),
                    (Some(a), None) => (GREEN, "Camera", a.clone()),
                    (None, Some(a)) => (ORANGE, "Microphone", a.clone()),
                    _ => unreachable!(),
                };
                let v: ViewRc = toast(Icon::Dot(color), what, &format!("in use · {app}"));
                let page = if cam.is_some() { "ms-settings:privacy-webcam" } else { "ms-settings:privacy-microphone" };
                island::show(Activity { key: "privacy".into(), priority: 40, view: v, expanded: None, duration: None, on_click: Some(Rc::new(move || {
                    apps::launch(page);
                })) });
            }
        }
    }
}

impl Plugin for Notify {
    fn name(&self) -> &'static str {
        "notify"
    }

    fn init(&mut self) {
        for (d, shots) in [(self.downloads.clone(), false), (self.shots.clone(), true)] {
            if let Some(d) = d {
                let tx = self.tx.clone();
                watch_dir(d, move |action, name, old| tx.send(Note::Fs { shots, action, name, old }).is_ok());
            }
        }
        watch_site_icons();
        if let Ok(b) = Battery::AggregateBattery() {
            if let Some(Note::Battery { pct, charging }) = read_battery(&b) {
                self.power = Some((pct, charging));
                let tx = self.tx.clone();
                let _ = b.ReportUpdated(&TypedEventHandler::new(move |b: &Option<Battery>, _| {
                    if let Some(n) = b.as_ref().and_then(read_battery) {
                        if tx.send(n).is_ok() {
                            nudge();
                        }
                    }
                    Ok(())
                }));
                self.battery = Some(b);
            }
        }
        self._bt = watch_bluetooth(self.tx.clone());
        watch_toasts(self.tx.clone());
        win::set_timer(TIMER_PRIVACY, 2000);
        self.privacy_poll();
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Run(_) => self.drain(),
            Event::Timer(TIMER_SHOT) => self.screenshot(),
            Event::Timer(TIMER_PRIVACY) => {
                self.privacy_poll();
                self.release_held();
            }
            Event::Timer(TIMER_DL) => {
                if let Some((p, v)) = &self.dl {
                    if p.exists() {
                        // No growth for 3 min: paused, or left behind by a browser that quit
                        // (a stale .crdownload would pin the island and this timer forever).
                        let len = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                        self.dl_stall = if len == self.dl_stall.0 { (len, self.dl_stall.1 + 1) } else { (len, 0) };
                        if self.dl_stall.1 >= 180 {
                            self.finish_download(None);
                        } else {
                            v.borrow_mut().set_sub(&size_text(p));
                        }
                    } else {
                        // Partial vanished without a rename we saw: completed or cancelled.
                        let done = p.parent().map(|d| d.join(strip_partial(&p.file_name().unwrap_or_default().to_string_lossy()))).filter(|f| f.exists());
                        self.finish_download(done);
                    }
                }
            }
            Event::ThemeChanged => {
                if let Some((_, v)) = &self.dl {
                    v.borrow_mut().theme_changed();
                }
            }
            _ => {}
        }
    }

    fn tick(&mut self, _dt: f64) -> bool {
        self.drain();
        false
    }
}

pub fn create() -> Box<dyn Plugin> {
    let (tx, rx) = channel();
    Box::new(Notify {
        tx,
        rx,
        downloads: known_folder(&FOLDERID_Downloads),
        shots: known_folder(&FOLDERID_Screenshots),
        dl: None,
        dl_stall: (0, 0),
        shot: None,
        battery: None,
        power: None,
        _bt: None,
        privacy: (None, None),
        held: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_whatsapp_notifications_apart() {
        assert!(is_whatsapp(Some("web.whatsapp.com"), "Chrome"));
        assert!(is_whatsapp(None, "5319275A.WhatsAppDesktop_cv1g1gvanyjgm!App"));
        assert!(!is_whatsapp(Some("mail.google.com"), "Chrome"));
    }

    #[test]
    fn partial_downloads() {
        assert!(is_partial("movie.mp4.crdownload"));
        assert!(is_partial("a.zip.part"));
        assert!(!is_partial("a.zip"));
        assert_eq!(strip_partial("movie.mp4.crdownload"), "movie.mp4");
        assert_eq!(strip_partial("a.zip"), "a.zip");
    }

    #[test]
    fn notif_time_and_grouping() {
        assert_eq!(ago(-5), "now");
        assert_eq!(ago(59), "now");
        assert_eq!(ago(120), "2 m");
        assert_eq!(ago(3 * 3600 + 5), "3 h");
        assert_eq!(ago(2 * 86400), "2 d");
        let n = |id, aumid: &str| Notif { id, aumid: aumid.into(), app: aumid.into(), title: String::new(), body: String::new(), time: 0, site: None };
        let list = [n(4, "wa"), n(3, "teams"), n(2, "wa"), n(1, "chrome")];
        let ids: Vec<Vec<u32>> = group(&list).iter().map(|g| g.iter().map(|n| n.id).collect()).collect();
        assert_eq!(ids, vec![vec![4, 2], vec![3], vec![1]]);
    }
}

#[cfg(test)]
mod name_tests {
    use super::{friendly, holds, Stats};

    #[test]
    fn friendly_names() {
        assert_eq!(friendly("msedge"), "Edge");
        assert_eq!(friendly("MSTeams"), "Teams");
        assert_eq!(friendly("zoom"), "Zoom");
        assert_eq!(friendly("myrecorder"), "Myrecorder");
        assert_eq!(friendly(""), "");
        assert_eq!(friendly("Wispr Flow Helper"), "Wispr Flow");
        assert_eq!(friendly("wispr flow helper"), "Wispr Flow");
    }

    #[test]
    fn hold_rules() {
        assert!(holds("busy", false, || true));
        assert!(!holds("busy", false, || false));
        assert!(!holds("never", false, || true));
        assert!(holds("never", true, || false)); // quiet holds everything
        assert!(holds("busy", true, || false));
    }

    #[test]
    fn stats_count_and_roll_daily() {
        let mut s = Stats::default();
        s.count((2026, 11, 19), "WhatsApp");
        s.count((2026, 11, 19), "WhatsApp");
        s.count((2026, 11, 19), "Outlook");
        assert_eq!(s.today, 3);
        assert_eq!(s.by_app, vec![("WhatsApp".to_string(), 2), ("Outlook".to_string(), 1)]);
        s.count((2026, 11, 20), "Outlook");
        assert_eq!((s.today, s.by_app.len()), (1, 1));
    }
}
