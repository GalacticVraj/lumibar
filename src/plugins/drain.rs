//! Background app guard: every 30 s one Toolhelp snapshot samples each process's CPU time and
//! memory (private working set, like Task Manager), grouped by app (Chrome's 20 processes count
//! as one Chrome). A background app that burns CPU, or sits on lots of RAM while unused, gets a
//! glass card at the top of the screen (visible over everything):
//! "Chrome is using 2.4 GB RAM · unused 45 min   [Close] [Ignore] ×".
//! Close is polite (closes its windows); an app without windows asks "Force close?" first.
//! Win+Space → "Heavy apps" lists the top background apps on demand.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::Instant;

use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX2};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, TerminateProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, PROCESS_VM_READ};
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
use windows::UI::Composition::{ContainerVisual, Visual};
use windows::core::PWSTR;

use super::Plugin;
use crate::event::{self, Action, Btn, Event, MouseEv, MouseKind, ShellEv};
use crate::gfx::*;
use crate::motion::{self, Rect};
use crate::sheet::{self, Anchor};
use crate::theme::{palette, settings};
use crate::toast::Toast;
use crate::ui::{self, Button, Content, Img, Label, View};
use crate::{apps, shell, win};

const TIMER_SAMPLE: usize = 0xD7A0;
/// Pop the card now for the heaviest background app (preview; via win::WM_POKE_NEXUS).
pub const TIMER_PREVIEW: usize = 0xD7A1;
const TIMER_HIDE: usize = 0xD7A2;
const TIMER_NEXT: usize = 0xD7A3;
const SAMPLE_MS: u32 = 30_000;
/// CPU is judged over this window.
const WINDOW_S: f64 = 180.0;
/// One card per app per hour.
const COOLDOWN_S: f64 = 3600.0;
/// "Useless": not in the foreground for this long.
const UNUSED_S: f64 = 1200.0;
const GB: u64 = 1 << 30;
const MB: u64 = 1 << 20;
const SHEET_KEY: &str = "heavy-apps";

// ───────────────────────────── rules (pure) ─────────────────────────────

/// System and critical processes are never blamed (lower-cased exe file name and full path).
pub(super) fn denied(name: &str, path: &str) -> bool {
    const DENY: [&str; 16] = [
        "system", "idle", "registry", "memory compression", "secure system", "csrss.exe", "dwm.exe", "svchost.exe", "msmpeng.exe", "searchindexer.exe", "audiodg.exe", "explorer.exe", "lumibar.exe", "wispr flow.exe", "wispr flow helper.exe", "obsidot.exe",
    ];
    // An empty path means we couldn't even look at it — protected, nothing we could close anyway.
    path.is_empty() || path.starts_with(r"c:\windows\") || DENY.contains(&name)
}

/// Never call out: system apps, the app you're using, apps playing sound or on a call, ignored.
fn excluded(name: &str, path: &str, foreground: bool, audio: bool, ignored: bool) -> bool {
    denied(name, path) || foreground || audio || ignored
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Why {
    /// % of one core, averaged over the window.
    Cpu(f64),
    Ram,
}

/// One app's numbers: CPU (% of one core over the window, None until it spans the window),
/// memory in bytes, seconds since it was last in the foreground.
#[derive(Clone, Copy, Debug)]
struct Stat {
    cpu: Option<f64>,
    mem: u64,
    idle_s: f64,
}

/// Is this background app worth a card? `total` = installed RAM, `load` = fraction in use,
/// `biggest_unused` = it's the largest unused background app (for the memory-pressure rule),
/// `big` = bytes an unused app may hold before it's flagged (`guard_threshold_gb`).
fn verdict(s: &Stat, total: u64, load: f64, biggest_unused: bool, big: u64) -> Option<Why> {
    if let Some(c) = s.cpu.filter(|&c| c >= 50.0) {
        return Some(Why::Cpu(c));
    }
    let unused = s.idle_s >= UNUSED_S;
    let big = s.mem >= big;
    let huge = s.mem >= total / 4;
    let pressure = load > 0.85 && biggest_unused && s.mem >= 600 * MB;
    ((unused && big) || huge || (unused && pressure)).then_some(Why::Ram)
}

/// Group per-process rows by app: (exe name, pid, path, cpu (Δ seconds, span seconds), memory).
fn aggregate<'a>(rows: impl Iterator<Item = (&'a str, u32, &'a str, Option<(f64, f64)>, u64)>) -> Vec<AppAgg> {
    let mut by: HashMap<String, AppAgg> = HashMap::new();
    for (name, pid, path, cpu, mem) in rows {
        let a = by.entry(name.to_string()).or_insert_with(|| AppAgg { exe: name.to_string(), path: path.to_string(), pids: Vec::new(), cpu_s: 0.0, span: 0.0, mem: 0 });
        a.pids.push(pid);
        a.mem += mem;
        if a.path.is_empty() {
            a.path = path.to_string();
        }
        if let Some((d, span)) = cpu {
            a.cpu_s += d;
            a.span = a.span.max(span);
        }
    }
    by.into_values().collect()
}

#[derive(Clone, Debug)]
struct AppAgg {
    exe: String,
    path: String,
    pids: Vec<u32>,
    cpu_s: f64,
    span: f64,
    mem: u64,
}

impl AppAgg {
    /// % of one core over the span, once it covers the whole window.
    fn cpu(&self, window: f64) -> Option<f64> {
        (self.span >= window - 1.0).then(|| self.cpu_s / self.span.max(1e-6) * 100.0)
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Hit {
    exe: String,
    name: String,
    path: String,
    mem: u64,
    idle_s: f64,
    why: Why,
}

/// Cooldown and the one-card-at-a-time queue.
#[derive(Default)]
struct Gate {
    /// exe → when its card was last shown (seconds).
    shown: HashMap<String, f64>,
    queue: VecDeque<Hit>,
}

impl Gate {
    /// Queue a flagged app unless it's cooling down or already waiting.
    fn offer(&mut self, h: Hit, now: f64) {
        let cooling = self.shown.get(&h.exe).is_some_and(|t| now - t < COOLDOWN_S);
        if !cooling && !self.queue.iter().any(|q| q.exe == h.exe) {
            self.queue.push_back(h);
        }
    }

    /// The next card to show (marks it shown).
    fn next(&mut self, now: f64) -> Option<Hit> {
        let h = self.queue.pop_front()?;
        self.shown.insert(h.exe.clone(), now);
        Some(h)
    }
}

/// Which sheet rows "Close all unused" closes: unused ≥ 20 min, has windows to close politely
/// (windowless apps are never force-killed in bulk), not excluded. Rows: (exe, idle s, has
/// windows, excluded).
fn bulk_targets(rows: &[(String, f64, bool, bool)]) -> Vec<String> {
    rows.iter().filter(|r| r.1 >= UNUSED_S && r.2 && !r.3).map(|r| r.0.clone()).collect()
}

/// Memory bar color: 0 green (< 70%), 1 amber (70–85%), 2 red (> 85%).
pub(crate) fn mem_level(frac: f64) -> u8 {
    if frac > 0.85 {
        2
    } else if frac >= 0.70 {
        1
    } else {
        0
    }
}

/// "Memory 9.8 / 16 GB · 61%" and the fraction in use — read once, when asked.
pub(crate) fn memory_line() -> (String, f64) {
    let (total, load) = memory();
    (format!("Memory {:.1} / {:.0} GB \u{00B7} {:.0}%", total as f64 * load / GB as f64, total as f64 / GB as f64, load * 100.0), load)
}

// ───────────────────────────── system reads ─────────────────────────────

fn ft(f: FILETIME) -> u64 {
    ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
}

/// (creation time, cpu time in 100 ns units, private working set bytes, lower-cased path if
/// asked) — one handle for all of it.
pub(super) fn probe(pid: u32, want_path: bool) -> Option<(u64, u64, u64, String)> {
    unsafe {
        let h: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, false, pid).or_else(|_| OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)).ok()?;
        let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        let times = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u).is_ok();
        let mut pm = PROCESS_MEMORY_COUNTERS_EX2 { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32, ..Default::default() };
        let mem = if K32GetProcessMemoryInfo(h, &mut pm as *mut _ as *mut PROCESS_MEMORY_COUNTERS, pm.cb).as_bool() { (if pm.PrivateWorkingSetSize > 0 { pm.PrivateWorkingSetSize } else { pm.WorkingSetSize }) as u64 } else { 0 };
        let mut path = String::new();
        if want_path {
            let mut buf = [0u16; 1024];
            let mut n = buf.len() as u32;
            if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n).is_ok() {
                path = String::from_utf16_lossy(&buf[..n as usize]).to_lowercase();
            }
        }
        let _ = CloseHandle(h);
        times.then(|| (ft(c), ft(k) + ft(u), mem, path))
    }
}

/// (pid, parent pid, exe file name lower-cased) of every process.
pub(super) fn snapshot() -> Vec<(u32, u32, String)> {
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            out.push((e.th32ProcessID, e.th32ParentProcessID, String::from_utf16_lossy(&e.szExeFile[..n]).to_lowercase()));
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// (installed RAM bytes, fraction in use).
pub(super) fn memory() -> (u64, f64) {
    let mut m = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    unsafe {
        if GlobalMemoryStatusEx(&mut m).is_err() || m.ullTotalPhys == 0 {
            return (8 * GB, 0.0);
        }
    }
    (m.ullTotalPhys, 1.0 - m.ullAvailPhys as f64 / m.ullTotalPhys as f64)
}

/// Pids with an active audio session: playing sound (`capture` false) or recording from a
/// microphone (`capture` true), on any device.
pub(crate) fn session_pids(capture: bool) -> HashSet<u32> {
    use windows::core::Interface;
    use windows::Win32::Foundation::S_OK;
    use windows::Win32::Media::Audio::{eCapture, eRender, AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE};
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
    let mut out = HashSet::new();
    unsafe {
        let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return out };
        let Ok(devices) = en.EnumAudioEndpoints(if capture { eCapture } else { eRender }, DEVICE_STATE_ACTIVE) else { return out };
        for i in 0..devices.GetCount().unwrap_or(0) {
            let Ok(dev) = devices.Item(i) else { continue };
            let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
            let Ok(list) = mgr.GetSessionEnumerator() else { continue };
            for j in 0..list.GetCount().unwrap_or(0) {
                let Ok(s) = list.GetSession(j) else { continue };
                if s.GetState().ok() != Some(AudioSessionStateActive) {
                    continue;
                }
                let Ok(s2) = s.cast::<IAudioSessionControl2>() else { continue };
                if s2.IsSystemSoundsSession() == S_OK {
                    continue;
                }
                if let Ok(pid) = s2.GetProcessId() {
                    out.insert(pid);
                }
            }
        }
    }
    out
}

fn ignore_file() -> Option<PathBuf> {
    crate::install::data_root("APPDATA").map(|a| PathBuf::from(a).join(crate::DATA_DIR).join("drain-ignore.json"))
}

fn ignored_list() -> Vec<String> {
    ignore_file().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn ignore(name: &str) {
    let mut list = ignored_list();
    if !list.iter().any(|n| n == name) {
        list.push(name.to_string());
    }
    save_ignored(&list);
}

fn save_ignored(list: &[String]) {
    if let (Some(p), Ok(json)) = (ignore_file(), serde_json::to_string_pretty(list)) {
        let _ = p.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(p, json);
    }
}

pub(super) fn file_name(path: &str) -> String {
    std::path::Path::new(path).file_name().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default()
}

pub(super) fn friendly(exe: &str) -> String {
    let stem = std::path::Path::new(exe).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    super::notify::friendly(&stem)
}

pub(super) fn fg_pid() -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(win::hwnd_of(shell::foreground()), Some(&mut pid)) };
    pid
}

thread_local! {
    /// exe → when it was last in the foreground (first seen counts as "used").
    static LAST_USED: RefCell<HashMap<String, Instant>> = RefCell::new(HashMap::new());
    /// What the card / sheet asked for (handled by the plugin after the click).
    static CMD: RefCell<Option<UiCmd>> = const { RefCell::new(None) };
}

fn touch(exe: &str) {
    LAST_USED.with(|m| {
        m.borrow_mut().insert(exe.to_string(), Instant::now());
    });
}

fn idle_s(exe: &str) -> f64 {
    LAST_USED.with(|m| m.borrow_mut().entry(exe.to_string()).or_insert_with(Instant::now).elapsed().as_secs_f64())
}

/// Close the app politely through its windows. Returns false if it has none.
fn close_app(exe: &str) -> bool {
    let wins: Vec<isize> = shell::windows().iter().filter(|w| file_name(&w.exe) == exe).map(|w| w.hwnd).collect();
    for h in &wins {
        event::action(Action::Close(*h));
    }
    !wins.is_empty()
}

/// End every process of the app (only after the user confirmed).
fn force_close(exe: &str) {
    for (pid, _, name) in snapshot() {
        if name == exe && pid != std::process::id() {
            unsafe {
                if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) {
                    let _ = TerminateProcess(h, 1);
                    let _ = CloseHandle(h);
                }
            }
        }
    }
}

pub(super) fn fmt_mem(b: u64) -> String {
    if b >= GB {
        format!("{:.1} GB", b as f64 / GB as f64)
    } else {
        format!("{} MB", b / MB)
    }
}

fn fmt_idle(s: f64) -> String {
    if s < 90.0 {
        "in use".into()
    } else if s < 3600.0 {
        format!("unused {} min", (s / 60.0).round())
    } else {
        format!("unused {:.1} h", s / 3600.0)
    }
}

// ───────────────────────────── the card ─────────────────────────────

#[derive(Clone, Debug, PartialEq)]
enum UiCmd {
    Close,
    Force,
    Ignore,
    Dismiss,
}

fn cmd(c: UiCmd) {
    CMD.with(|x| *x.borrow_mut() = Some(c));
}

enum Mode {
    Ask,
    Confirm,
    Done(String),
}

/// [icon] "Chrome is using 2.4 GB RAM · unused 45 min"   [Close] [Ignore] ×
struct Card {
    root: ContainerVisual,
    _icon: Option<Img>,
    _glyph: Option<Label>,
    label: Label,
    buttons: Vec<(Button, UiCmd)>,
    w: f32,
    h: f32,
}

impl Card {
    fn new(hit: &Hit, mode: Mode) -> Card {
        let p = palette();
        let root = container();
        let h = s(30.0);
        let mut x = 0.0;
        let icon = apps::icon(&hit.path).map(|src| {
            let mut img = Img::new();
            img.set_image(Some(&src), s(48.0), s(48.0));
            img.frame(0.0, (h - s(22.0)) / 2.0, s(22.0), s(22.0), s(5.0));
            add(&root, &img.visual);
            img
        });
        let glyph = icon.is_none().then(|| {
            let g = Label::new(if matches!(hit.why, Why::Cpu(_)) { "\u{E9D9}" } else { "\u{E964}" }, Font::icon(15.0), rgba(255, 184, 0, 255), 40.0);
            g.pos(0.0, ((h - g.h) / 2.0).round());
            add(&root, &g.visual);
            g
        });
        x += glyph.as_ref().map_or(s(30.0), |g| g.w + s(10.0));
        let text = match (&mode, hit.why) {
            (Mode::Done(t), _) => t.clone(),
            (_, Why::Cpu(c)) => format!("{} is using {:.0}% CPU in the background", hit.name, c),
            (_, Why::Ram) => format!("{} is using {} RAM \u{00B7} {}", hit.name, fmt_mem(hit.mem), fmt_idle(hit.idle_s)),
        };
        let label = Label::new(&text, Font::semibold(13.0), p.text, s(420.0));
        label.pos(x, ((h - label.h) / 2.0).round());
        add(&root, &label.visual);
        x += label.w;
        let mut buttons = Vec::new();
        if !matches!(mode, Mode::Done(_)) {
            x += s(14.0);
            let font = Font::semibold(12.0);
            let specs: [(&str, UiCmd, bool); 2] = [(if matches!(mode, Mode::Confirm) { "Force close?" } else { "Close" }, if matches!(mode, Mode::Confirm) { UiCmd::Force } else { UiCmd::Close }, true), ("Ignore", UiCmd::Ignore, false)];
            for (t, c, accent) in specs {
                let mut b = Button::text(t, font.clone());
                b.solid = true;
                b.active = accent;
                b.theme_changed();
                let bw = measure(t, &font, 200.0).0 + s(22.0);
                let bh = s(26.0);
                b.set_rect(Rect::new(x as f64, ((h - bh) / 2.0) as f64, bw as f64, bh as f64), bh / 2.0);
                add(&root, &b.root);
                x += bw + s(6.0);
                buttons.push((b, c));
            }
            let mut xb = Button::glyph("\u{E711}", 10.0);
            let d = s(24.0);
            xb.set_rect(Rect::new((x + s(2.0)) as f64, ((h - d) / 2.0) as f64, d as f64, d as f64), d / 2.0);
            add(&root, &xb.root);
            x += d + s(2.0);
            buttons.push((xb, UiCmd::Dismiss));
        }
        Card { root, _icon: icon, _glyph: glyph, label, buttons, w: x, h }
    }
}

impl View for Card {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let up = matches!(ev.kind, MouseKind::Up(Btn::Left));
        let mut any = false;
        for (b, c) in &mut self.buttons {
            if b.mouse(ev) && up {
                cmd(c.clone());
                any = true;
            }
        }
        any
    }
    fn tick(&mut self, dt: f64) -> bool {
        self.buttons.iter_mut().fold(false, |m, (b, _)| b.tick(dt) | m)
    }
    fn theme_changed(&mut self) {
        self.label.set_color(palette().text);
        for (b, _) in &mut self.buttons {
            b.theme_changed();
        }
    }
}

// ───────────────────────────── "Heavy apps" sheet ─────────────────────────────

struct Row {
    exe: String,
    mem: u64,
    detail: Label,
    close: Button,
    confirm: bool,
    done: bool,
}

struct HeavySheet {
    root: ContainerVisual,
    _labels: Vec<Label>,
    _icons: Vec<Img>,
    rows: Vec<Row>,
    /// "Close all unused (N)": what it would close, and the confirm window.
    bulk: Button,
    /// "Clean up…" → the Clean up sheet.
    clean: Button,
    targets: Vec<String>,
    confirm_until: Option<Instant>,
    w: f32,
    h: f32,
}

/// (exe, path, cpu % of one core, memory) per background app, heaviest first.
type Heavy = Vec<(String, String, f64, u64)>;

impl HeavySheet {
    fn new(apps_: &Heavy, total: u64, load: f64) -> HeavySheet {
        let p = palette();
        let root = container();
        let (w, pad) = (s(440.0), s(18.0));
        let mut labels = Vec::new();
        let mut icons = Vec::new();
        let mut rows = Vec::new();
        let mut y = pad;
        let title = Label::new("Heavy apps", Font::semibold(15.0), p.text, 300.0);
        title.pos(pad, y);
        add(&root, &title.visual);
        let ram = format!("RAM {:.0}% used \u{00B7} {} of {}", load * 100.0, fmt_mem((total as f64 * load) as u64), fmt_mem(total));
        let rl = Label::new(&ram, Font::text(12.5), p.subtext, s(260.0));
        rl.pos(w - pad - rl.w, y + s(3.0));
        add(&root, &rl.visual);
        labels.push(title);
        labels.push(rl);
        y += s(32.0);
        // Close all unused: apps unused 20+ min that have windows, minus calls/music/ignored.
        let audio: HashSet<u32> = session_pids(false).union(&session_pids(true)).copied().collect();
        let audio_names: HashSet<String> = audio.iter().map(|&pid| file_name(&shell::process_path(pid))).collect();
        let ignored = ignored_list();
        let wins = shell::windows();
        let info: Vec<(String, f64, bool, bool)> = apps_.iter().take(6).map(|(exe, _, _, _)| (exe.clone(), idle_s(exe), wins.iter().any(|w| file_name(&w.exe) == *exe), audio_names.contains(exe) || ignored.contains(exe))).collect();
        let targets = bulk_targets(&info);
        let font = Font::semibold(12.0);
        let bulk_text = if targets.is_empty() { "Nothing unused to close".to_string() } else { format!("Close all unused ({})", targets.len()) };
        let mut bulk = Button::text(&bulk_text, font.clone());
        bulk.solid = true;
        bulk.active = !targets.is_empty();
        bulk.enabled = !targets.is_empty();
        bulk.theme_changed();
        let bw = s(220.0);
        bulk.set_rect(Rect::new(pad as f64, y as f64, bw as f64, s(30.0) as f64), s(15.0));
        add(&root, &bulk.root);
        let mut clean = Button::text("Clean up\u{2026}", font.clone());
        clean.solid = true;
        clean.theme_changed();
        let cw = s(110.0);
        clean.set_rect(Rect::new((w - pad - cw) as f64, y as f64, cw as f64, s(30.0) as f64), s(15.0));
        add(&root, &clean.root);
        y += s(42.0);
        if apps_.is_empty() {
            let l = Label::new("Nothing heavy running in the background.", Font::text(13.0), p.subtext, s(380.0));
            l.pos(pad, y);
            add(&root, &l.visual);
            labels.push(l);
            y += s(26.0);
        }
        for (exe, path, cpu, mem) in apps_.iter().take(6) {
            let row = s(46.0);
            if let Some(src) = apps::icon(path) {
                let mut img = Img::new();
                img.set_image(Some(&src), s(48.0), s(48.0));
                img.frame(pad, y + (row - s(24.0)) / 2.0, s(24.0), s(24.0), s(5.0));
                add(&root, &img.visual);
                icons.push(img);
            }
            let name = Label::new(&friendly(exe), Font::semibold(13.0), p.text, s(220.0));
            name.pos(pad + s(36.0), y + s(5.0));
            add(&root, &name.visual);
            let detail = Label::new(&format!("{} \u{00B7} {:.0}% CPU \u{00B7} {}", fmt_mem(*mem), cpu, fmt_idle(idle_s(exe))), Font::text(12.0), p.subtext, s(260.0));
            detail.pos(pad + s(36.0), y + s(24.0));
            add(&root, &detail.visual);
            labels.push(name);
            let font = Font::semibold(12.0);
            let mut close = Button::text("Close", font.clone());
            close.solid = true;
            close.theme_changed();
            let (bw, bh) = (s(96.0), s(28.0));
            close.set_rect(Rect::new((w - pad - bw) as f64, (y + (row - bh) / 2.0) as f64, bw as f64, bh as f64), bh / 2.0);
            add(&root, &close.root);
            rows.push(Row { exe: exe.clone(), mem: *mem, detail, close, confirm: false, done: false });
            y += row;
        }
        y += s(6.0);
        let foot = Label::new("Close is polite: apps can save first. Apps without windows ask before ending.", Font::text(11.5), p.subtext, w - pad * 2.0);
        foot.pos(pad, y);
        add(&root, &foot.visual);
        y += foot.h + pad;
        labels.push(foot);
        HeavySheet { root, _labels: labels, _icons: icons, rows, bulk, clean, targets, confirm_until: None, w, h: y }
    }
}

pub(super) fn set_button_text(b: &mut Button, t: &str) {
    let (Content::Text(l) | Content::Glyph(l)) = &mut b.content;
    l.set_text(t);
    let (r, rad) = (b.rect, b.radius);
    b.set_rect(r, rad);
}

impl View for HeavySheet {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let up = matches!(ev.kind, MouseKind::Up(Btn::Left));
        if self.clean.mouse(ev) && up {
            super::cleanup::open();
        }
        if self.bulk.mouse(ev) && up && !self.targets.is_empty() {
            if self.confirm_until.is_some_and(|t| Instant::now() < t) {
                self.close_all();
            } else {
                self.confirm_until = Some(Instant::now() + std::time::Duration::from_secs(3));
                set_button_text(&mut self.bulk, &format!("Sure? Close {} apps", self.targets.len()));
            }
        }
        for r in &mut self.rows {
            if r.close.mouse(ev) && up && !r.done {
                if r.confirm {
                    force_close(&r.exe);
                    r.done = true;
                } else if close_app(&r.exe) {
                    r.done = true;
                } else {
                    r.confirm = true;
                    set_button_text(&mut r.close, "Force close?");
                    r.close.active = true;
                    r.close.theme_changed();
                    continue;
                }
                set_button_text(&mut r.close, "Closed");
                r.close.enabled = false;
                r.close.theme_changed();
                r.detail.set_text("Closing\u{2026}");
            }
        }
        motion::request_frame();
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        // The confirm offer lapses after 3 s.
        let confirming = match self.confirm_until {
            Some(t) if Instant::now() >= t => {
                self.confirm_until = None;
                set_button_text(&mut self.bulk, &format!("Close all unused ({})", self.targets.len()));
                false
            }
            Some(_) => true,
            None => false,
        };
        let m = self.rows.iter_mut().fold(false, |m, r| r.close.tick(dt) | m);
        self.bulk.tick(dt) | self.clean.tick(dt) | m | confirming
    }
}

impl HeavySheet {
    /// Close every target politely; report what was freed.
    fn close_all(&mut self) {
        let mut n = 0;
        let mut freed = 0u64;
        for r in &mut self.rows {
            if self.targets.contains(&r.exe) && !r.done && close_app(&r.exe) {
                n += 1;
                freed += r.mem;
                r.done = true;
                set_button_text(&mut r.close, "Closed");
                r.close.enabled = false;
                r.close.theme_changed();
                r.detail.set_text("Closing\u{2026}");
            }
        }
        self.confirm_until = None;
        self.targets.clear();
        set_button_text(&mut self.bulk, &format!("Closed {n} app{} \u{00B7} freed ~{}", if n == 1 { "" } else { "s" }, fmt_mem(freed)));
        self.bulk.active = false;
        self.bulk.enabled = false;
        self.bulk.theme_changed();
    }
}

/// Win+Space → "Heavy apps": measure everything fresh (1 s CPU sample) off the UI thread,
/// then show the top background apps with a Close button each.
pub fn open_heavy() {
    if sheet::is_open(SHEET_KEY) {
        sheet::close(Some(SHEET_KEY));
        return;
    }
    std::thread::spawn(|| {
        let snap = snapshot();
        let me = std::process::id();
        let first: HashMap<u32, (u64, u64)> = snap.iter().filter(|p| p.0 != 0 && p.0 != me).filter_map(|p| probe(p.0, false).map(|(c, cpu, _, _)| (p.0, (c, cpu)))).collect();
        std::thread::sleep(std::time::Duration::from_secs(1));
        let mut rows: Vec<(String, u32, String, Option<(f64, f64)>, u64)> = Vec::new();
        for (pid, _, name) in &snap {
            let Some(&(created, cpu0)) = first.get(pid) else { continue };
            let Some((c, cpu1, mem, path)) = probe(*pid, true) else { continue };
            if c != created || denied(name, &path) {
                continue;
            }
            rows.push((name.clone(), *pid, path, Some((cpu1.saturating_sub(cpu0) as f64 / 1e7, 1.0)), mem));
        }
        let mut list: Heavy = aggregate(rows.iter().map(|r| (r.0.as_str(), r.1, r.2.as_str(), r.3, r.4))).into_iter().map(|a| (a.exe.clone(), a.path.clone(), a.cpu(1.0).unwrap_or(0.0), a.mem)).collect();
        let (total, load) = memory();
        event::run_on_ui(move || {
            let fg = file_name(&shell::process_path(fg_pid()));
            list.retain(|a| a.0 != fg);
            // Impact: memory (GB) plus CPU (half a core ≈ 1 GB).
            list.sort_by(|a, b| (b.3 as f64 / GB as f64 + b.2 / 50.0).total_cmp(&(a.3 as f64 / GB as f64 + a.2 / 50.0)));
            sheet::open(SHEET_KEY, ui::view(HeavySheet::new(&list, total, load)), Anchor::Island, false);
        });
    });
}

// ───────────────────────────── board ─────────────────────────────
// Called from the board's server thread: no thread-locals, no UI.

/// `guard_threshold_gb` in bytes (clamped to the board's 0.5–8 GB range).
fn threshold_bytes(gb: f64) -> u64 {
    (gb.clamp(0.5, 8.0) * GB as f64) as u64
}

/// One app in the board's "heavy apps" list. `name` is the exe ("chrome.exe": what `close`,
/// `ignored` and `set_ignored` take), `cpu_pct` is a share of the whole CPU, like Task Manager.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub(crate) struct HeavyApp {
    pub name: String,
    pub label: String,
    pub mem_mb: u64,
    pub cpu_pct: f32,
}

/// The previous `heavy()` probe: when, and pid → (creation time, cpu time).
static HEAVY_PREV: std::sync::Mutex<Option<(Instant, HashMap<u32, (u64, u64)>)>> = std::sync::Mutex::new(None);

/// The heaviest apps right now (memory + CPU), not system or ignored ones, top 8. CPU is measured
/// since the previous call (the board polls); the first call waits 0.5 s for a baseline, so call
/// it off the UI thread.
pub(crate) fn heavy() -> Vec<HeavyApp> {
    let mut prev = HEAVY_PREV.lock().unwrap_or_else(|e| e.into_inner());
    let me = std::process::id();
    let snap: Vec<(u32, u32, String)> = snapshot().into_iter().filter(|p| p.0 != 0 && p.0 != me).collect();
    if prev.as_ref().map_or(true, |(t, _)| t.elapsed().as_secs() > 30) {
        let base = snap.iter().filter_map(|p| probe(p.0, false).map(|(c, cpu, _, _)| (p.0, (c, cpu)))).collect();
        *prev = Some((Instant::now(), base));
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let (t0, before) = prev.take().unwrap_or_else(|| (Instant::now(), HashMap::new()));
    let span = t0.elapsed().as_secs_f64().max(0.05);
    let mut now = HashMap::new();
    let mut rows: Vec<(String, u32, String, Option<(f64, f64)>, u64)> = Vec::new();
    for (pid, _, name) in &snap {
        let Some((c, cpu, mem, path)) = probe(*pid, true) else { continue };
        now.insert(*pid, (c, cpu));
        if denied(name, &path) {
            continue;
        }
        // A process born since the last probe has no baseline: its CPU isn't counted yet.
        let d = before.get(pid).filter(|b| b.0 == c).map(|b| (cpu.saturating_sub(b.1) as f64 / 1e7, span));
        rows.push((name.clone(), *pid, path, d, mem));
    }
    *prev = Some((Instant::now(), now));
    drop(prev);
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
    let ignored = ignored_list();
    let mut list: Vec<(HeavyApp, String)> = aggregate(rows.iter().map(|r| (r.0.as_str(), r.1, r.2.as_str(), r.3, r.4)))
        .into_iter()
        .filter(|a| !ignored.contains(&a.exe) && !BOARD_SKIP.contains(&a.exe.as_str()))
        .map(|a| (HeavyApp { label: String::new(), mem_mb: a.mem / MB, cpu_pct: (a.cpu_s / span * 100.0 / cores) as f32, name: a.exe }, a.path))
        .filter(|(a, _)| worth_listing(a))
        .collect();
    // Impact: memory (GB) plus CPU (a quarter of the machine ≈ 1 GB).
    let impact = |a: &HeavyApp| a.mem_mb as f64 / 1024.0 + a.cpu_pct as f64 / 25.0;
    list.sort_by(|a, b| impact(&b.0).total_cmp(&impact(&a.0)));
    list.truncate(8);
    list.into_iter().map(|(a, path)| HeavyApp { label: label(&a.name, &path), ..a }).collect()
}

/// Shared WebView2 runtime processes (the board's own host among them): closing one breaks
/// every app embedding it, and they'd all read "Edge".
const BOARD_SKIP: [&str; 1] = ["msedgewebview2.exe"];

/// Small, idle helpers (a shell, a 30 MB terminal) aren't "heavy".
fn worth_listing(a: &HeavyApp) -> bool {
    a.mem_mb >= 100 || a.cpu_pct >= 10.0
}

/// A known short name ("Chrome"), else the exe's own description ("Windows Terminal"), else
/// the capitalised exe name.
fn label(exe: &str, path: &str) -> String {
    let f = friendly(exe);
    let stem = std::path::Path::new(exe).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    if !f.eq_ignore_ascii_case(&stem) {
        return f;
    }
    let desc = super::tune::version_strings(path).0;
    if (1..=40).contains(&desc.chars().count()) { desc } else { f }
}

/// Close an app politely (WM_CLOSE to each of its windows, on the UI thread). False when it isn't
/// running or has no window to close (the board doesn't force-close).
pub(crate) fn close(name: &str) -> bool {
    let exe = name.to_lowercase();
    let pids: HashSet<u32> = snapshot().into_iter().filter(|p| p.2 == exe && p.0 != std::process::id()).map(|p| p.0).collect();
    let wins = app_windows(&pids);
    for h in &wins {
        event::action(Action::Close(*h));
    }
    !wins.is_empty()
}

/// Visible, unowned top-level windows of these processes.
fn app_windows(pids: &HashSet<u32>) -> Vec<isize> {
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindow, IsWindowVisible, GW_OWNER};
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
        let st = &mut *(lp.0 as *mut (&HashSet<u32>, Vec<isize>));
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        if st.0.contains(&pid) && IsWindowVisible(h).as_bool() && !GetWindow(h, GW_OWNER).is_ok_and(|o| !o.0.is_null()) {
            st.1.push(h.0 as isize);
        }
        BOOL(1)
    }
    if pids.is_empty() {
        return Vec::new();
    }
    let mut st = (pids, Vec::new());
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut st as *mut _ as isize));
    }
    st.1
}

/// Apps the guard never calls out (exe names, lower-cased).
pub(crate) fn ignored() -> Vec<String> {
    ignored_list()
}

pub(crate) fn set_ignored(list: Vec<String>) {
    let mut out: Vec<String> = Vec::new();
    for n in list.iter().map(|n| n.trim().to_lowercase()).filter(|n| !n.is_empty()) {
        if !out.contains(&n) {
            out.push(n);
        }
    }
    save_ignored(&out);
}

// ───────────────────────────── plugin ─────────────────────────────

struct Proc {
    /// Identity: the pid can be reused, the creation time can't.
    created: u64,
    name: String,
    path: String,
    parent: u32,
    mem: u64,
    samples: VecDeque<(f64, u64)>,
}

struct Drain {
    t0: Instant,
    procs: HashMap<u32, Proc>,
    gate: Gate,
    toast: Option<Toast>,
    current: Option<Hit>,
    on: bool,
}

impl Drain {
    fn now(&self) -> f64 {
        self.t0.elapsed().as_secs_f64()
    }

    fn apply_settings(&mut self) {
        let on = settings().drain_guard;
        if on != self.on {
            self.on = on;
            if on {
                win::set_timer(TIMER_SAMPLE, SAMPLE_MS);
            } else {
                win::kill_timer(TIMER_SAMPLE);
                self.procs.clear();
            }
        }
    }

    fn sample(&mut self) {
        let now = self.now();
        let snap = snapshot();
        let alive: HashSet<u32> = snap.iter().map(|p| p.0).collect();
        self.procs.retain(|pid, _| alive.contains(pid));
        let me = std::process::id();
        for (pid, parent, name) in snap {
            if pid == 0 || pid == me {
                continue;
            }
            let known = self.procs.get(&pid).map(|p| p.created);
            let Some((created, cpu, mem, path)) = probe(pid, known.is_none()) else { continue };
            if known != Some(created) {
                let path = if known.is_none() { path } else { probe(pid, true).map(|x| x.3).unwrap_or_default() };
                self.procs.insert(pid, Proc { created, name, path, parent, mem, samples: VecDeque::new() });
            }
            let p = self.procs.get_mut(&pid).expect("inserted above");
            p.mem = mem;
            p.samples.push_back((now, cpu));
            while p.samples.len() > 2 && now - p.samples[1].0 >= WINDOW_S {
                p.samples.pop_front();
            }
        }
        let fg = file_name(&shell::process_path(fg_pid()));
        if !fg.is_empty() {
            touch(&fg);
        }
        self.check(now);
    }

    fn apps(&self) -> Vec<AppAgg> {
        aggregate(self.procs.iter().map(|(&pid, p)| {
            let cpu = match (p.samples.front(), p.samples.back()) {
                (Some(&(t0, c0)), Some(&(t1, c1))) if t1 > t0 => Some((c1.saturating_sub(c0) as f64 / 1e7, t1 - t0)),
                _ => None,
            };
            (p.name.as_str(), pid, p.path.as_str(), cpu, p.mem)
        }))
    }

    /// Background apps we may talk about: not system, not in use, not playing sound / on a call,
    /// not ignored.
    fn candidates(&self) -> Vec<AppAgg> {
        let fgp = fg_pid();
        let fg_name = self.procs.get(&fgp).map(|p| p.name.clone()).unwrap_or_default();
        let audio: HashSet<u32> = session_pids(false).union(&session_pids(true)).copied().collect();
        let audio_names: HashSet<String> = audio.iter().filter_map(|pid| self.procs.get(pid).map(|p| p.name.clone())).collect();
        let ignored = ignored_list();
        self.apps()
            .into_iter()
            .filter(|a| {
                let foreground = a.exe == fg_name || a.pids.iter().any(|&pid| pid == fgp || self.descends_from(pid, fgp));
                let sound = audio_names.contains(&a.exe);
                !excluded(&a.exe, &a.path, foreground, sound, ignored.contains(&a.exe))
            })
            .collect()
    }

    fn check(&mut self, now: f64) {
        let (total, load) = memory();
        let mut cands = self.candidates();
        cands.sort_by(|a, b| b.mem.cmp(&a.mem));
        let biggest_unused = cands.iter().find(|a| idle_s(&a.exe) >= UNUSED_S).map(|a| a.exe.clone());
        let big = threshold_bytes(settings().guard_threshold_gb);
        for a in &cands {
            let st = Stat { cpu: a.cpu(WINDOW_S), mem: a.mem, idle_s: idle_s(&a.exe) };
            if let Some(why) = verdict(&st, total, load, biggest_unused.as_deref() == Some(a.exe.as_str()), big) {
                self.gate.offer(Hit { exe: a.exe.clone(), name: friendly(&a.exe), path: a.path.clone(), mem: a.mem, idle_s: st.idle_s, why }, now);
            }
        }
        self.show_next();
    }

    fn show_next(&mut self) {
        if self.toast.as_ref().is_some_and(|t| t.visible()) {
            return;
        }
        let now = self.now();
        // Skip queued apps that have exited meanwhile (no card about an app that's gone).
        while let Some(h) = self.gate.next(now) {
            if self.procs.values().any(|p| p.name == h.exe) {
                self.show(h, Mode::Ask);
                break;
            }
        }
    }

    fn show(&mut self, h: Hit, mode: Mode) {
        if self.toast.is_none() {
            self.toast = Toast::new().ok();
        }
        let done = matches!(mode, Mode::Done(_));
        if let Some(t) = &mut self.toast {
            t.show(Box::new(Card::new(&h, mode)));
        }
        self.current = Some(h);
        win::set_timer(TIMER_HIDE, if done { 3000 } else { 15_000 });
        motion::request_frame();
    }

    fn hide(&mut self) {
        win::kill_timer(TIMER_HIDE);
        if let Some(t) = &mut self.toast {
            t.hide();
        }
        self.current = None;
        if !self.gate.queue.is_empty() {
            win::set_timer(TIMER_NEXT, 1500);
        }
    }

    fn handle_cmd(&mut self) {
        let Some(c) = CMD.with(|x| x.borrow_mut().take()) else { return };
        let Some(h) = self.current.clone() else { return };
        match c {
            UiCmd::Close => {
                if close_app(&h.exe) {
                    self.freed(h);
                } else {
                    self.show(h, Mode::Confirm);
                }
            }
            UiCmd::Force => {
                force_close(&h.exe);
                self.freed(h);
            }
            UiCmd::Ignore => {
                ignore(&h.exe);
                self.hide();
            }
            UiCmd::Dismiss => self.hide(),
        }
    }

    fn freed(&mut self, h: Hit) {
        let text = if h.mem >= 100 * MB { format!("Closed {} \u{00B7} freed ~{}", h.name, fmt_mem(h.mem)) } else { format!("Closed {}", h.name) };
        self.show(h, Mode::Done(text));
    }

    /// Preview: the heaviest background app right now, rules aside.
    fn preview(&mut self) {
        if self.procs.is_empty() {
            self.sample();
        }
        let mut cands = self.candidates();
        cands.sort_by(|a, b| b.mem.cmp(&a.mem));
        if let Some(a) = cands.first() {
            let h = Hit { exe: a.exe.clone(), name: friendly(&a.exe), path: a.path.clone(), mem: a.mem, idle_s: idle_s(&a.exe), why: Why::Ram };
            self.show(h, Mode::Ask);
        }
    }

    fn descends_from(&self, mut pid: u32, root: u32) -> bool {
        if root == 0 {
            return false;
        }
        for _ in 0..16 {
            match self.procs.get(&pid) {
                Some(p) if p.parent == root => return true,
                Some(p) if p.parent != 0 && p.parent != pid => pid = p.parent,
                _ => return false,
            }
        }
        false
    }
}

impl Plugin for Drain {
    fn name(&self) -> &'static str {
        "drain"
    }

    fn init(&mut self) {
        self.apply_settings();
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Timer(TIMER_SAMPLE) => self.sample(),
            Event::Timer(TIMER_PREVIEW) => self.preview(),
            Event::Timer(TIMER_HIDE) => self.hide(),
            Event::Timer(TIMER_NEXT) => {
                win::kill_timer(TIMER_NEXT);
                self.show_next();
            }
            Event::ThemeChanged => self.apply_settings(),
            Event::Shell(ShellEv::Foreground(h)) => {
                let exe = file_name(&shell::exe_of(win::hwnd_of(*h)).0);
                if !exe.is_empty() {
                    touch(&exe);
                }
            }
            Event::Mouse { win: id, ev } if self.toast.as_ref().is_some_and(|t| t.id() == *id) => {
                if let Some(t) = &mut self.toast {
                    t.mouse(*ev);
                }
                motion::request_frame();
                self.handle_cmd();
            }
            _ => {}
        }
    }

    fn tick(&mut self, dt: f64) -> bool {
        self.toast.as_mut().is_some_and(|t| t.tick(dt))
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Drain { t0: Instant::now(), procs: HashMap::new(), gate: Gate::default(), toast: None, current: None, on: false })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOTAL: u64 = 16 * GB;
    const BIG: u64 = 2 * GB;

    fn st(cpu: Option<f64>, mem_gb: f64, idle_min: f64) -> Stat {
        Stat { cpu, mem: (mem_gb * GB as f64) as u64, idle_s: idle_min * 60.0 }
    }

    #[test]
    fn grouping_sums_processes_per_app() {
        let rows = [("chrome.exe", 1, r"c:\chrome.exe", Some((60.0, 180.0)), GB), ("chrome.exe", 2, "", Some((30.0, 170.0)), GB / 2), ("code.exe", 3, r"c:\code.exe", None, 100 * MB)];
        let mut apps = aggregate(rows.iter().map(|r| (r.0, r.1, r.2, r.3, r.4)));
        apps.sort_by(|a, b| a.exe.cmp(&b.exe));
        let chrome = &apps[0];
        assert_eq!(chrome.pids.len(), 2);
        assert_eq!(chrome.mem, GB + GB / 2);
        assert_eq!(chrome.path, r"c:\chrome.exe");
        assert!((chrome.cpu(WINDOW_S).unwrap() - 50.0).abs() < 1e-9); // 90 s over 180 s = half a core
        assert_eq!(apps[1].cpu(WINDOW_S), None); // no history yet
    }

    #[test]
    fn cpu_rule() {
        assert_eq!(verdict(&st(Some(63.0), 0.2, 0.0), TOTAL, 0.5, false, BIG), Some(Why::Cpu(63.0)));
        assert_eq!(verdict(&st(Some(30.0), 0.2, 0.0), TOTAL, 0.5, false, BIG), None);
        assert_eq!(verdict(&st(None, 0.2, 0.0), TOTAL, 0.5, false, BIG), None); // not enough history
    }

    #[test]
    fn ram_rules() {
        // Big (≥ the 2 GB threshold) only counts when unused 20 min.
        assert_eq!(verdict(&st(None, 2.4, 45.0), TOTAL, 0.5, false, BIG), Some(Why::Ram));
        assert_eq!(verdict(&st(None, 2.4, 5.0), TOTAL, 0.5, false, BIG), None);
        assert_eq!(verdict(&st(None, 1.5, 45.0), TOTAL, 0.5, false, BIG), None); // below 2 GB
        assert_eq!(verdict(&st(None, 1.5, 45.0), TOTAL, 0.5, false, threshold_bytes(1.0)), Some(Why::Ram)); // 1 GB threshold
        assert_eq!(threshold_bytes(0.1), GB / 2);
        assert_eq!(threshold_bytes(20.0), 8 * GB);
        // Huge (≥ 25% of RAM): even if used recently.
        assert_eq!(verdict(&st(None, 4.5, 1.0), TOTAL, 0.5, false, BIG), Some(Why::Ram));
        // Memory pressure: the biggest unused app over 600 MB.
        assert_eq!(verdict(&st(None, 0.7, 30.0), TOTAL, 0.9, true, BIG), Some(Why::Ram));
        assert_eq!(verdict(&st(None, 0.7, 30.0), TOTAL, 0.9, false, BIG), None);
        assert_eq!(verdict(&st(None, 0.7, 30.0), TOTAL, 0.8, true, BIG), None);
        assert_eq!(verdict(&st(None, 0.4, 30.0), TOTAL, 0.9, true, BIG), None);
    }

    #[test]
    fn exclusions() {
        assert!(excluded("svchost.exe", r"c:\windows\system32\svchost.exe", false, false, false));
        assert!(excluded("someapp.exe", r"c:\windows\systemapps\x\someapp.exe", false, false, false));
        assert!(excluded("wispr flow.exe", r"c:\users\u\wispr flow.exe", false, false, false));
        assert!(excluded("protected.exe", "", false, false, false));
        let chrome = r"c:\program files\google\chrome\application\chrome.exe";
        assert!(!excluded("chrome.exe", chrome, false, false, false));
        assert!(excluded("chrome.exe", chrome, true, false, false)); // in use
        assert!(excluded("chrome.exe", chrome, false, true, false)); // playing / on a call
        assert!(excluded("chrome.exe", chrome, false, false, true)); // ignored
    }

    #[test]
    fn board_heavy_list_rules() {
        let app = |mem_mb, cpu_pct| HeavyApp { name: "x.exe".into(), label: String::new(), mem_mb, cpu_pct };
        assert!(worth_listing(&app(2150, 0.0)) && worth_listing(&app(30, 25.0)));
        assert!(!worth_listing(&app(4, 0.0)) && !worth_listing(&app(32, 1.0)));
        assert!(BOARD_SKIP.contains(&"msedgewebview2.exe"));
        // No version resource to read: known name, else the capitalised exe.
        assert_eq!(label("msedge.exe", ""), "Edge");
        assert_eq!(label("python.exe", ""), "Python");
    }

    fn hit(exe: &str) -> Hit {
        Hit { exe: exe.into(), name: exe.into(), path: String::new(), mem: GB, idle_s: 0.0, why: Why::Ram }
    }

    #[test]
    fn bulk_close_selection() {
        let rows = vec![
            ("chrome.exe".to_string(), 45.0 * 60.0, true, false), // unused, has windows → closed
            ("code.exe".to_string(), 5.0 * 60.0, true, false),    // used recently → kept
            ("helper.exe".to_string(), 60.0 * 60.0, false, false), // no windows → never bulk-killed
            ("spotify.exe".to_string(), 90.0 * 60.0, true, true),  // playing / ignored → kept
        ];
        assert_eq!(bulk_targets(&rows), vec!["chrome.exe".to_string()]);
    }

    #[test]
    fn memory_bar_thresholds() {
        assert_eq!(mem_level(0.61), 0);
        assert_eq!(mem_level(0.70), 1);
        assert_eq!(mem_level(0.85), 1);
        assert_eq!(mem_level(0.86), 2);
    }

    #[test]
    fn cooldown_and_queue() {
        let mut g = Gate::default();
        g.offer(hit("a.exe"), 0.0);
        g.offer(hit("b.exe"), 0.0);
        g.offer(hit("a.exe"), 0.0); // already waiting
        assert_eq!(g.queue.len(), 2);
        assert_eq!(g.next(0.0).unwrap().exe, "a.exe"); // one at a time, in order
        g.offer(hit("a.exe"), 1200.0); // shown 20 min ago: cooling down
        assert_eq!(g.queue.len(), 1);
        assert_eq!(g.next(10.0).unwrap().exe, "b.exe");
        assert!(g.next(20.0).is_none());
        g.offer(hit("a.exe"), 3700.0); // an hour later: again
        assert_eq!(g.next(3700.0).unwrap().exe, "a.exe");
    }
}
