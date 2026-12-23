//! Screen time — private, on-device. Time in the foreground app is credited in ≤30 s chunks,
//! stopping 3 minutes after the last input (idle / locked), split at local midnight, and
//! counted separately while a focus session runs. Stored per day in
//! `%APPDATA%\LumiBar\screentime.json` (35 days).

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use windows::Win32::System::SystemInformation::{GetLocalTime, GetTickCount};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::UI::Composition::{ContainerVisual, Visual};

use super::Plugin;
use crate::event::{Event, ShellEv};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion::{self, Spring, SpringSpec};
use crate::sheet::{self, Anchor};
use crate::theme::palette;
use crate::ui::{self, Fill, Img, Label, View};
use crate::{apps, shell, win};

const TIMER_TICK: usize = 0x57A1;
const TIMER_FLUSH: usize = 0x57A2;
const IDLE_MS: u64 = 180_000;
const KEEP_DAYS: i64 = 35;
/// Longest stretch one attribution may credit (2 ticks).
const MAX_CHUNK_MS: u64 = 60_000;

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
struct Day {
    /// App name → milliseconds in the foreground.
    apps: HashMap<String, u64>,
    /// Milliseconds counted while a focus session ran.
    focus: u64,
    /// Milliseconds per local hour (24 entries once anything is counted).
    hours: Vec<u64>,
}

impl Day {
    fn total(&self) -> u64 {
        self.apps.values().sum()
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Store {
    /// "YYYY-MM-DD" → day.
    days: BTreeMap<String, Day>,
    /// App name → shell icon source.
    icons: HashMap<String, String>,
    /// Day the evening summary was shown.
    noted: String,
}

struct Current {
    key: String,
    since: Instant,
    hwnd: isize,
}

thread_local! {
    static STORE: RefCell<Store> = RefCell::new(load());
    static CUR: RefCell<Option<Current>> = const { RefCell::new(None) };
    /// exe / AUMID → display name (naming a Store app touches the shell; do it once).
    static NAMES: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
}

fn path() -> PathBuf {
    crate::install::data_root("APPDATA").map(PathBuf::from).unwrap_or_default().join(crate::DATA_DIR).join("screentime.json")
}

fn load() -> Store {
    std::fs::read_to_string(path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn flush() {
    attribute();
    let today = local_now().0;
    STORE.with(|s| {
        let mut s = s.borrow_mut();
        let oldest = date_key(today - KEEP_DAYS + 1);
        s.days.retain(|k, _| *k >= oldest);
        let p = path();
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if let Ok(j) = serde_json::to_string(&*s) {
            let tmp = p.with_extension("tmp");
            if std::fs::write(&tmp, j).is_ok() {
                let _ = std::fs::rename(&tmp, &p);
            }
        }
    });
}

// ───────────────────────────── time arithmetic (pure, tested) ─────────────────────────────

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

fn date_key(day: i64) -> String {
    let (y, m, d) = civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}

/// (local day number, milliseconds since local midnight).
fn local_now() -> (i64, u64) {
    let t = unsafe { GetLocalTime() };
    let day = days_from_civil(t.wYear as i64, t.wMonth as i64, t.wDay as i64);
    let ms = ((t.wHour as u64 * 60 + t.wMinute as u64) * 60 + t.wSecond as u64) * 1000 + t.wMilliseconds as u64;
    (day, ms)
}

/// How much of `elapsed` ms (ending now) was active: counting stops IDLE_MS after the last input.
fn active_ms(elapsed: u64, idle: u64) -> u64 {
    elapsed.saturating_sub(idle.saturating_sub(IDLE_MS))
}

/// Split `ms` ending at `sod` (ms since local midnight of `day`) across midnight.
fn split_days(day: i64, sod: u64, ms: u64) -> Vec<(i64, u64)> {
    if ms <= sod {
        vec![(day, ms)]
    } else {
        vec![(day - 1, ms - sod), (day, sod)]
    }
}

// ───────────────────────────── tracking ─────────────────────────────

fn idle_ms() -> u64 {
    unsafe {
        let mut li = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
        if GetLastInputInfo(&mut li).as_bool() {
            GetTickCount().wrapping_sub(li.dwTime) as u64
        } else {
            0
        }
    }
}

/// Display name (and icon source) of the app owning a window; None for non-app surfaces
/// (desktop, LumiBar itself, tool windows).
fn app_of(h: isize) -> Option<(String, String)> {
    let hw = win::hwnd_of(h);
    if h == 0 || !shell::is_app_window(hw) {
        return None;
    }
    let w = shell::find(h)?;
    let src = w.icon_source();
    if src.is_empty() {
        return None;
    }
    let name = NAMES.with(|n| n.borrow().get(&src).cloned()).unwrap_or_else(|| {
        let name = match &w.aumid {
            Some(_) => apps::display_name(&src),
            None => title_case(&w.app_name()),
        };
        NAMES.with(|n| n.borrow_mut().insert(src.clone(), name.clone()));
        name
    });
    Some((name, src))
}

fn title_case(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// Credit the time since the last call to the app that was in front.
fn attribute() {
    let idle = idle_ms();
    let (day, sod) = local_now();
    let focus = super::focus::focus_running();
    CUR.with(|c| {
        let mut c = c.borrow_mut();
        let Some(cur) = c.as_mut() else { return };
        // Chunks are ≤ 30 s (the tick); a longer gap is sleep / hibernate (or a stalled UI
        // thread) and must not be credited to whatever app was in front before it.
        let elapsed = (cur.since.elapsed().as_millis() as u64).min(MAX_CHUNK_MS);
        cur.since = Instant::now();
        let ms = active_ms(elapsed, idle);
        if ms == 0 {
            return;
        }
        STORE.with(|s| {
            let mut s = s.borrow_mut();
            for (d, part) in split_days(day, sod, ms) {
                let e = s.days.entry(date_key(d)).or_default();
                *e.apps.entry(cur.key.clone()).or_default() += part;
                // Today's share lands in the current hour; a slice from before midnight, in 23:00.
                let h = if d == day { ((sod / 3_600_000) as usize).min(23) } else { 23 };
                e.hours.resize(24, 0);
                e.hours[h] += part;
                if focus {
                    e.focus += part;
                }
            }
        });
    });
}

// ───────────────────────────── browsers: time per site ─────────────────────────────
// A browser's time is credited to the site in front ("ChatGPT", "YouTube"), read from its
// address bar with UI Automation, so study and video stop sharing one "Chrome" line. Tab
// titles alone can't say which site (a ChatGPT tab is titled with the chat's name).

thread_local! {
    /// Browser window → (title when read, (host, site name), read at). Re-read when the title changes.
    static SITES: RefCell<HashMap<isize, (String, Option<(String, String)>, Instant)>> = RefCell::new(HashMap::new());
    /// Recent browser window titles and their site host, newest last (for web notifications).
    static TITLES: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
}

/// The site of a browser tab whose title starts with `title`. A web notification's title is
/// usually its tab's (a ChatGPT chat's name), and Windows doesn't tell apps which site sent it.
/// ponytail: in memory, so after a LumiBar restart a tab is matched once it's been in front.
pub(crate) fn host_for_title(title: &str) -> Option<String> {
    let t = title.trim();
    if t.chars().count() < 4 {
        return None;
    }
    // The tab title is followed by the browser's separator: "… - Google Chrome", "… — Mozilla Firefox".
    let (dash, em) = (format!("{t} - "), format!("{t} \u{2014} "));
    TITLES.with(|v| v.borrow().iter().rev().find(|(w, _)| w == t || w.starts_with(&dash) || w.starts_with(&em)).map(|(_, h)| h.clone()))
}

fn remember_title(title: &str, host: &str) {
    TITLES.with(|v| {
        let mut v = v.borrow_mut();
        v.retain(|(w, _)| w != title);
        v.push((title.to_string(), host.to_string()));
        if v.len() > 300 {
            v.remove(0);
        }
    });
}

pub(crate) fn is_browser(exe: &str) -> bool {
    let e = exe.to_lowercase();
    ["chrome", "msedge", "brave", "firefox", "opera", "vivaldi"].iter().any(|b| e.contains(b))
}

/// The site host last read from browser window `h`'s address bar (None if never in front).
pub(crate) fn window_host(h: isize) -> Option<String> {
    SITES.with(|s| s.borrow().get(&h).and_then(|e| e.1.as_ref().map(|(host, _)| host.clone())))
}

/// "https://www.youtube.com/watch?v=…" → "YouTube"; unknown sites keep their host.
pub(crate) fn site_name(url: &str) -> Option<String> {
    // None for an empty bar, a search being typed, a new tab or chrome://settings.
    let host = super::sitelogo::host_of(url)?;
    // More specific hosts first: mail.google.com before google.com.
    const NAMES: [(&str, &str); 20] = [
        ("chatgpt.com", "ChatGPT"), ("chat.openai.com", "ChatGPT"), ("youtube.com", "YouTube"), ("web.whatsapp.com", "WhatsApp"),
        ("claude.ai", "Claude"), ("gemini.google.com", "Gemini"), ("mail.google.com", "Gmail"), ("docs.google.com", "Google Docs"),
        ("drive.google.com", "Google Drive"), ("classroom.google.com", "Google Classroom"), ("google.com", "Google"), ("perplexity.ai", "Perplexity"),
        ("instagram.com", "Instagram"), ("github.com", "GitHub"), ("linkedin.com", "LinkedIn"), ("netflix.com", "Netflix"),
        ("reddit.com", "Reddit"), ("x.com", "X"), ("twitter.com", "X"), ("facebook.com", "Facebook"),
    ];
    let known = NAMES.iter().find(|(d, _)| host == *d || host.ends_with(&format!(".{d}")));
    Some(known.map_or(host.clone(), |(_, n)| n.to_string()))
}

/// The address bar's text (worker thread; UI Automation, the same way screen readers see it).
pub(crate) fn read_url(hwnd: isize) -> Option<String> {
    use windows::core::{BSTR, VARIANT};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
    use windows::Win32::UI::Accessibility::{CUIAutomation8, IUIAutomation, TreeScope_Descendants, UIA_ControlTypePropertyId, UIA_EditControlTypeId, UIA_ValueValuePropertyId};
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let ua: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
        let root = ua.ElementFromHandle(HWND(hwnd as _)).ok()?;
        // The first edit box in the window's tree is the address bar (browser UI precedes the page).
        let cond = ua.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_EditControlTypeId.0)).ok()?;
        let edit = root.FindFirst(TreeScope_Descendants, &cond).ok()?;
        let v = edit.GetCurrentPropertyValue(UIA_ValueValuePropertyId).ok()?;
        BSTR::try_from(&v).ok().map(|b| b.to_string())
    }
}

/// A web notification was clicked: bring its site's tab forward. Prefers the tab titled like
/// the notification (that ChatGPT chat), then any tab seen on that site or named after it
/// ("(3) WhatsApp"); with no such tab open, opens the site in the browser that sent it (where
/// you're signed in), not the default browser.
pub(crate) fn open_tab(title: &str, host: &str, browser_aumid: &str) {
    let mut wanted = vec![title.trim().to_string()];
    TITLES.with(|v| wanted.extend(v.borrow().iter().rev().filter(|(_, h)| h == host).map(|(w, _)| w.clone())));
    let name = site_name(host).unwrap_or_default();
    let wins: Vec<isize> = shell::mru().into_iter().filter(|w| is_browser(&w.app_name())).map(|w| w.hwnd).collect();
    let host = host.to_string();
    let exe = browser_exe(browser_aumid);
    std::thread::spawn(move || {
        let hit = select_tab(&wins, &wanted, &name);
        crate::event::run_on_ui(move || match hit {
            Some(h) => crate::event::action(crate::event::Action::Activate(h)),
            None => {
                let url = format!("https://{host}");
                if !crate::apps::launch_with(exe, &url) {
                    crate::apps::launch(&url);
                }
            }
        });
    });
}

/// A web notification's sender (its AUMID: "Chrome", "MSEdge"…) → that browser's exe name.
fn browser_exe(aumid: &str) -> &'static str {
    let a = aumid.to_lowercase();
    [("edge", "msedge.exe"), ("brave", "brave.exe"), ("firefox", "firefox.exe"), ("opera", "opera.exe"), ("vivaldi", "vivaldi.exe")].iter().find(|(k, _)| a.contains(k)).map_or("chrome.exe", |(_, e)| e)
}

/// Does a tab's name (Chrome adds " - Memory usage - 511 MB") match a wanted title? `wanted`
/// may be a whole window title ("Chat - Google Chrome") or a notification's title.
fn tab_matches(tab: &str, wanted: &str) -> bool {
    let tab = tab.split(" - Memory usage").next().unwrap_or(tab).trim();
    let wanted = wanted.trim();
    // Edge titles a window with more tabs "Chat and 2 more pages - Personal - Microsoft Edge".
    tab.chars().count() >= 3 && (tab == wanted || [" - ", " \u{2014} ", " and "].iter().any(|sep| wanted.starts_with(&format!("{tab}{sep}"))))
}

/// Worker thread: find the best tab among the browser windows and select it (UI Automation).
fn select_tab(wins: &[isize], wanted: &[String], name: &str) -> Option<isize> {
    use windows::core::{Interface, VARIANT};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
    use windows::Win32::UI::Accessibility::*;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let ua: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
        let cond = ua.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_TabItemControlTypeId.0)).ok()?;
        let mut tabs = Vec::new(); // (window, tab, its name)
        for &h in wins {
            let Ok(all) = ua.ElementFromHandle(HWND(h as _)).and_then(|r| r.FindAll(TreeScope_Descendants, &cond)) else { continue };
            for i in 0..all.Length().unwrap_or(0) {
                if let Ok(t) = all.GetElement(i) {
                    let n = t.CurrentName().map(|b| b.to_string()).unwrap_or_default();
                    tabs.push((h, t, n));
                }
            }
        }
        let by_title = wanted.iter().find_map(|w| tabs.iter().find(|t| tab_matches(&t.2, w)));
        let lname = name.to_lowercase();
        let by_name = || tabs.iter().find(|t| !lname.is_empty() && t.2.to_lowercase().contains(&lname));
        let (h, tab, _) = by_title.or_else(by_name)?;
        if let Ok(sel) = tab.GetCurrentPattern(UIA_SelectionItemPatternId).and_then(|p| p.cast::<IUIAutomationSelectionItemPattern>()) {
            let _ = sel.Select();
        }
        Some(*h)
    }
}

/// The site in front of browser window `h`, from cache; a changed title (new tab or page)
/// starts a background read, which re-attributes when it lands.
fn browser_site(h: isize, title: &str) -> Option<(String, String)> {
    let cached = SITES.with(|s| s.borrow().get(&h).cloned());
    if let Some((t, site, at)) = &cached {
        // Same page, or read moments ago (titles that tick, like "(3) YouTube"): keep it.
        if t == title || at.elapsed().as_secs() < 5 {
            return site.clone();
        }
    }
    let stale = cached.and_then(|c| c.1);
    SITES.with(|s| {
        let mut s = s.borrow_mut();
        if s.len() > 64 {
            s.clear(); // closed windows; cheap to forget
        }
        s.insert(h, (title.to_string(), stale.clone(), Instant::now()));
    });
    // ponytail: one short-lived thread per page change; a hung browser parks only its thread.
    let title = title.to_string();
    std::thread::spawn(move || {
        let site = read_url(h).and_then(|u| {
            let host = super::sitelogo::host_of(&u)?;
            let name = site_name(&host)?;
            Some((host, name))
        });
        if let Some((host, _)) = &site {
            super::sitelogo::prefetch(host); // ready for the sheet and the site's notifications
        }
        crate::event::run_on_ui(move || {
            if let Some((host, _)) = &site {
                remember_title(&title, host);
            }
            SITES.with(|s| {
                if let Some(e) = s.borrow_mut().get_mut(&h) {
                    e.1 = site;
                }
            });
            if CUR.with(|c| c.borrow().as_ref().is_some_and(|c| c.hwnd == h)) {
                switch_to(h);
            }
        });
    });
    stale
}

/// The foreground changed (or the 30 s tick, or a title change): close the previous chunk,
/// start a new one. A browser's time goes to its site when known.
fn switch_to(h: isize) {
    attribute();
    let next = app_of(h).map(|(name, src)| match shell::find(h).filter(|w| is_browser(&w.app_name())).and_then(|w| browser_site(h, &w.title)) {
        Some((host, site)) => (site, format!("site:{host}"), true),
        None => (name, src, false),
    });
    if let Some((name, src, site)) = &next {
        STORE.with(|s| {
            let icons = &mut s.borrow_mut().icons;
            if *site {
                icons.insert(name.clone(), src.clone()); // the site's own logo
            } else {
                icons.entry(name.clone()).or_insert_with(|| src.clone());
            }
        });
    }
    CUR.with(|c| *c.borrow_mut() = next.map(|(key, _, _)| Current { key, since: Instant::now(), hwnd: h }));
}

fn today() -> Day {
    attribute();
    let k = date_key(local_now().0);
    STORE.with(|s| s.borrow().days.get(&k).cloned().unwrap_or_default())
}

/// The board (UI thread): (today's ms, yesterday's ms if recorded, today's apps, most used first).
pub(crate) fn summary() -> (u64, Option<u64>, Vec<(String, u64)>, Vec<u64>) {
    let d = today();
    let total = d.total();
    let yesterday = STORE.with(|s| s.borrow().days.get(&date_key(local_now().0 - 1)).map(Day::total));
    let hours = d.hours.clone();
    let mut top: Vec<(String, u64)> = d.apps.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1));
    (total, yesterday, top, hours)
}

fn fmt(ms: u64) -> String {
    let m = ms / 60_000;
    match (m / 60, m % 60) {
        (0, 0) => "< 1 min".into(),
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

/// Once a day, the first time you're active after 20:00.
fn maybe_evening_note() {
    let (day, sod) = local_now();
    if sod < 20 * 3_600_000 || idle_ms() > 60_000 {
        return;
    }
    let key = date_key(day);
    if STORE.with(|s| s.borrow().noted == key) {
        return;
    }
    let d = today();
    if d.total() < 60_000 {
        return;
    }
    STORE.with(|s| s.borrow_mut().noted = key);
    let text = format!("Today: {} \u{00B7} {} focus", fmt(d.total()), fmt(d.focus));
    island::show(Activity { key: "screentime".into(), priority: 50, view: ui::view(Line::new(&text)), expanded: None, duration: Some(6.0), on_click: Some(std::rc::Rc::new(open)) });
}

/// Open the Screen time sheet.
pub fn open() {
    sheet::open("screentime", ui::view(Sheet::new()), Anchor::Island, false);
}

// ───────────────────────────── views ─────────────────────────────

struct Line {
    root: ContainerVisual,
    label: Label,
}

impl Line {
    fn new(text: &str) -> Line {
        let root = container();
        let label = Label::new(text, Font::semibold(13.0), palette().text, 360.0);
        add(&root, &label.visual);
        label.pos(0.0, (island::content_height() - label.h) / 2.0);
        Line { root, label }
    }
}

impl View for Line {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.label.w, island::content_height())
    }
}

/// A bar that grows to its value on its own (slightly staggered) spring.
struct Bar {
    fill: Fill,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    grow: Spring,
    vertical: bool,
}

impl Bar {
    fn new(root: &ContainerVisual, color: windows::UI::Color, (x, y, w, h): (f32, f32, f32, f32), frac: f64, i: usize, vertical: bool) -> Bar {
        let fill = Fill::new(color);
        add(root, &fill.visual);
        let mut grow = Spring::new(0.0, SpringSpec { response: 0.42 + 0.05 * i as f64, damping: 0.78 });
        grow.set(frac.clamp(0.0, 1.0));
        let b = Bar { fill, x, y, w, h, grow, vertical };
        b.layout();
        b
    }
    fn layout(&self) {
        let g = self.grow.f().max(0.0);
        if self.vertical {
            let hh = (self.h * g).max(s(3.0));
            self.fill.frame(self.x, self.y + self.h - hh, self.w, hh, (self.w / 2.0).min(s(4.0)));
        } else {
            let ww = (self.w * g).max(s(4.0));
            self.fill.frame(self.x, self.y, ww, self.h, self.h / 2.0);
        }
    }
}

struct Sheet {
    root: ContainerVisual,
    _labels: Vec<Label>,
    _imgs: Vec<Img>,
    bars: Vec<Bar>,
    w: f32,
    h: f32,
}

impl Sheet {
    fn new() -> Sheet {
        let p = palette();
        let root = container();
        let mut labels = Vec::new();
        let mut imgs = Vec::new();
        let mut bars = Vec::new();
        let (w, pad) = (s(400.0), s(18.0));
        let mut label = |text: &str, font: Font, color, max_w: f32, x: f32, y: f32| {
            let l = Label::new(text, font, color, max_w);
            l.pos(x, y);
            add(&root, &l.visual);
            let size = (l.w, l.h);
            labels.push(l);
            size
        };
        let d = today();
        let mut y = pad;
        label("Screen time", Font::semibold(15.0), p.text, 200.0, pad, y);
        let (dw, _) = measure("Today", &Font::text(12.5), 200.0);
        label("Today", Font::text(12.5), p.subtext, 200.0, w - pad - dw, y + s(2.0));
        y += s(30.0);
        let (_, th) = label(&fmt(d.total()), Font::display(30.0, 600), p.text, 360.0, pad, y);
        y += th + s(2.0);
        let sessions = super::focus::sessions_today();
        let focus_line = format!("Focus today: {} \u{00B7} {} session{}", fmt(d.focus), sessions, if sessions == 1 { "" } else { "s" });
        label(&focus_line, Font::text(12.5), p.subtext, 360.0, pad, y);
        y += s(28.0);

        // Top apps: icon, name, a bar that grows in, minutes.
        let mut top: Vec<(String, u64)> = d.apps.iter().map(|(k, v)| (k.clone(), *v)).collect();
        top.sort_by(|a, b| b.1.cmp(&a.1));
        let max = top.first().map(|t| t.1).unwrap_or(1).max(1);
        let icons = STORE.with(|s| s.borrow().icons.clone());
        if top.is_empty() {
            label("Nothing tracked yet today.", Font::text(13.0), p.subtext, 360.0, pad, y);
            y += s(26.0);
        }
        for (i, (name, ms)) in top.iter().take(8).enumerate() {
            let row = s(34.0);
            if let Some(src) = icons.get(name) {
                let mut img = Img::new();
                let icon = match src.strip_prefix("site:") {
                    Some(host) => super::sitelogo::logo(host),
                    None => apps::icon(src),
                };
                img.set_image(icon.as_ref(), s(40.0), s(40.0));
                img.frame(pad, y + (row - s(20.0)) / 2.0, s(20.0), s(20.0), 0.0);
                add(&root, &img.visual);
                imgs.push(img);
            }
            let name_h = measure(name, &Font::text(13.0), s(110.0)).1;
            label(name, Font::text(13.0), p.text, s(110.0), pad + s(30.0), y + (row - name_h) / 2.0);
            let t = fmt(*ms);
            let (tw, tth) = measure(&t, &Font::text(12.5), 200.0);
            label(&t, Font::text(12.5), p.subtext, 200.0, w - pad - tw, y + (row - tth) / 2.0);
            let bx = pad + s(146.0);
            let bw = w - pad - tw - s(12.0) - bx;
            let color = if i == 0 { p.accent } else { with_alpha(p.accent, 0.55) };
            bars.push(Bar::new(&root, color, (bx, y + (row - s(8.0)) / 2.0, bw, s(8.0)), *ms as f64 / max as f64, i, false));
            y += row;
        }
        y += s(14.0);

        // Last 7 days.
        label("Last 7 days", Font::semibold(13.0), p.text, 200.0, pad, y);
        y += s(26.0);
        let today_n = local_now().0;
        let week: Vec<(i64, u64)> = (0..7).rev().map(|k| today_n - k).map(|n| (n, STORE.with(|s| s.borrow().days.get(&date_key(n)).map(|d| d.total()).unwrap_or(0)))).collect();
        let wmax = week.iter().map(|w| w.1).max().unwrap_or(1).max(1);
        let (chart_h, col_w) = (s(70.0), s(26.0));
        let gap = (w - pad * 2.0 - col_w * 7.0) / 6.0;
        const DAYS: [&str; 7] = ["S", "M", "T", "W", "T", "F", "S"];
        for (i, (n, ms)) in week.iter().enumerate() {
            let x = pad + i as f32 * (col_w + gap);
            let is_today = *n == today_n;
            let color = if is_today { p.accent } else { with_alpha(p.text, 0.22) };
            bars.push(Bar::new(&root, color, (x, y, col_w, chart_h), *ms as f64 / wmax as f64, i, true));
            let letter = DAYS[(n + 4).rem_euclid(7) as usize];
            let (lw, _) = measure(letter, &Font::text(11.5), 40.0);
            label(letter, Font::text(11.5), if is_today { p.text } else { p.subtext }, 40.0, x + (col_w - lw) / 2.0, y + chart_h + s(6.0));
        }
        y += chart_h + s(26.0);
        label("Private: stays on this PC.", Font::text(11.5), p.subtext, 360.0, pad, y);
        y += s(18.0) + pad;
        motion::request_frame();
        Sheet { root, _labels: labels, _imgs: imgs, bars, w, h: y }
    }
}

impl View for Sheet {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, _ev: crate::event::MouseEv) -> bool {
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        let mut m = false;
        for b in &mut self.bars {
            if b.grow.step(dt) {
                m = true;
                b.layout();
            }
        }
        m
    }
}

// ───────────────────────────── plugin ─────────────────────────────

struct ScreenTime;

impl Plugin for ScreenTime {
    fn name(&self) -> &'static str {
        "screentime"
    }

    fn init(&mut self) {
        switch_to(shell::foreground());
        win::set_timer(TIMER_TICK, 30_000);
        win::set_timer(TIMER_FLUSH, 300_000);
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Shell(ShellEv::Foreground(h)) => switch_to(*h),
            // A browser tab switch only changes the title: re-check which site is in front.
            Event::Shell(ShellEv::Title(h)) if *h == shell::foreground() && shell::find(*h).is_some_and(|w| is_browser(&w.app_name())) => switch_to(*h),
            Event::Timer(TIMER_TICK) => {
                // Re-check the foreground too (a window can become an app window late).
                switch_to(shell::foreground());
                maybe_evening_note();
            }
            Event::Timer(TIMER_FLUSH) => flush(),
            _ => {}
        }
    }

    fn shutdown(&mut self) {
        flush();
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(ScreenTime)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_titles_match_tabs() {
        remember_title("ML exam pattern analysis - Google Chrome", "chatgpt.com");
        remember_title("Inbox (3) - you@x.com - Gmail - Google Chrome", "mail.google.com");
        assert_eq!(host_for_title("ML exam pattern analysis"), Some("chatgpt.com".into()));
        assert_eq!(host_for_title("ML exam"), None); // a prefix of the title, not the whole title
        assert_eq!(host_for_title("Hi"), None); // too short to trust
        assert_eq!(host_for_title("Something else"), None);
    }

    #[test]
    fn notification_finds_its_tab() {
        let tab = "ML exam pattern analysis - Memory usage - 511 MB";
        assert!(tab_matches(tab, "ML exam pattern analysis")); // the notification's title
        assert!(tab_matches(tab, "ML exam pattern analysis - Google Chrome")); // a window title seen on the site
        assert!(!tab_matches(tab, "ML exam"));
        assert!(!tab_matches("(3) WhatsApp", "Mom"));
        assert!(!tab_matches("", ""));
        assert!(tab_matches("BetaTab", "BetaTab and 1 more page - Personal - Microsoft Edge"));
        assert_eq!(browser_exe("Chrome"), "chrome.exe");
        assert_eq!(browser_exe("MSEdge"), "msedge.exe");
    }

    #[test]
    fn sites_from_address_bar() {
        let n = |u| site_name(u);
        assert_eq!(n("chatgpt.com/c/6afbbeda"), Some("ChatGPT".into()));
        assert_eq!(n("https://www.youtube.com/watch?v=x"), Some("YouTube".into()));
        assert_eq!(n("m.youtube.com"), Some("YouTube".into()));
        assert_eq!(n("mail.google.com/mail/u/0"), Some("Gmail".into())); // not "Google"
        assert_eq!(n("google.com/search?q=dp"), Some("Google".into()));
        assert_eq!(n("geeksforgeeks.org/job-sequencing"), Some("geeksforgeeks.org".into()));
        assert_eq!(n("localhost:3000"), None);
        assert_eq!(n("chrome://newtab"), None);
        assert_eq!(n("job sequencing pyq"), None); // typing a search
        assert_eq!(n(""), None);
        assert!(is_browser("chrome") && is_browser("msedge") && !is_browser("windowsterminal"));
    }

    #[test]
    fn idle_cutoff() {
        // Active the whole time.
        assert_eq!(active_ms(30_000, 1_000), 30_000);
        // Idle 4 min: the last minute of the chunk doesn't count.
        assert_eq!(active_ms(120_000, 240_000), 60_000);
        // Idle far longer than the chunk: nothing counts.
        assert_eq!(active_ms(30_000, 600_000), 0);
    }

    #[test]
    fn day_rollover() {
        // 30 s chunk ending 10 s after midnight: 20 s yesterday, 10 s today.
        assert_eq!(split_days(100, 10_000, 30_000), vec![(99, 20_000), (100, 10_000)]);
        assert_eq!(split_days(100, 50_000, 30_000), vec![(100, 30_000)]);
        // Calendar maths round-trips, incl. leap days.
        for (y, m, d) in [(1970, 1, 1), (2024, 2, 29), (2026, 11, 17), (2000, 3, 1)] {
            assert_eq!(civil_from_days(days_from_civil(y, m, d)), (y, m, d));
        }
        assert_eq!(date_key(days_from_civil(2026, 1, 1) - 1), "2025-12-31");
    }
}
