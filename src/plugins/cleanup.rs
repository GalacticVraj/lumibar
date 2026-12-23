//! Clean up: one sheet that frees disk space and memory â€” temp files, the Recycle Bin, old
//! installers in Downloads (to the Recycle Bin, never deleted outright), Chrome/Edge caches and
//! thumbnails, and a working-set trim of background apps. Sizes are scanned on a worker thread
//! when the sheet opens; the result is measured (disk free space and available RAM before/after).
//! Every delete goes through `inside()`, which refuses anything outside the category's roots.
//! A 60 s timer nudges in the island when C: or RAM runs low (once a day / once an hour).

use std::cell::RefCell;
use std::collections::HashSet;
use std::fs::Metadata;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant, SystemTime};

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_APARTMENTTHREADED};
use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_SET_QUOTA};
use windows::Win32::UI::Shell::{SHEmptyRecycleBinW, SHGetKnownFolderPath, SHQueryRecycleBinW, FOLDERID_Downloads, KF_FLAG_DEFAULT, SHERB_NOCONFIRMATION, SHERB_NOPROGRESSUI, SHERB_NOSOUND, SHQUERYRBINFO};
use windows::UI::Composition::{ContainerVisual, Visual};

use super::drain::{self, fmt_mem, set_button_text};
use super::notify::{toast, Icon};
use super::Plugin;
use crate::event::{self, Btn, Event, MouseEv, MouseKind};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion::{self, Rect};
use crate::sheet::{self, Anchor};
use crate::theme::{palette, settings};
use crate::ui::{Button, Label, View, ViewRc};
use crate::{shell, win};

const TIMER_WATCH: usize = 0xC1EA;
/// Open the sheet / show the low-disk nudge now (previews; via win::WM_POKE_NEXUS).
pub const TIMER_PREVIEW: usize = 0xC1EB;
pub const TIMER_PREVIEW_NUDGE: usize = 0xC1EC;
const WATCH_MS: u32 = 60_000;
const SHEET_KEY: &str = "clean-up";
const GB: u64 = 1 << 30;
const MB: u64 = 1 << 20;
const DAY_S: f64 = 86_400.0;
const HEAVY: &str = "Close heavy unused apps\u{2026}";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Cat {
    Temp,
    Bin,
    Installers,
    Caches,
    Ram,
}

// â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€ rules (pure) â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

/// Is `p` strictly inside one of `roots`? Refuses relative paths, `..`, and the roots themselves.
fn inside(p: &Path, roots: &[PathBuf]) -> bool {
    let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase();
    if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir)) {
        return false;
    }
    let ps = norm(p);
    roots.iter().any(|r| {
        let rs = norm(r);
        r.is_absolute() && rs.len() > 3 && ps.len() > rs.len() + 1 && ps.starts_with(&rs) && ps.as_bytes()[rs.len()] == b'\\'
    })
}

/// A temp root must really be a temp folder (guards against TEMP=C:\ and the like).
fn temp_root_ok(p: &Path) -> bool {
    let name = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    p.is_absolute() && (name == "temp" || name == "tmp")
}

/// An installer or archive in Downloads that nobody touched for 30+ days.
fn old_installer(name: &str, age_days: f64) -> bool {
    let ext = Path::new(name).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "exe" | "msi" | "msix" | "msixbundle" | "appx" | "appxbundle" | "zip") && age_days >= 30.0
}

fn disk_low(free: u64, total: u64) -> bool {
    free < total / 10 || free < 15 * GB
}

/// When to nudge: low disk at most once a day; RAM > 85% on 3 samples in a row (2+ min at
/// 60 s) at most once an hour. Times in seconds.
#[derive(Default)]
struct Watch {
    ram_high: u32,
    last_disk: Option<f64>,
    last_ram: Option<f64>,
}

impl Watch {
    /// (nudge disk, nudge RAM).
    fn step(&mut self, now: f64, low_disk: bool, ram_load: f64) -> (bool, bool) {
        self.ram_high = if ram_load > 0.85 { self.ram_high + 1 } else { 0 };
        let disk = low_disk && self.last_disk.is_none_or(|t| now - t >= DAY_S);
        let ram = self.ram_high >= 3 && self.last_ram.is_none_or(|t| now - t >= 3600.0);
        if disk {
            self.last_disk = Some(now);
        }
        if ram {
            self.last_ram = Some(now);
        }
        (disk, ram)
    }
}

/// "Freed 3.4 GB Â· RAM +1.2 GB Â· 4 installers to Recycle Bin".
fn result_text(disk_picked: bool, freed: u64, ram_picked: bool, ram_gain: i64, moved: usize) -> String {
    let mut parts = Vec::new();
    if disk_picked {
        parts.push(if freed >= MB { format!("Freed {}", fmt_mem(freed)) } else { "No disk space freed".into() });
    }
    if ram_picked {
        parts.push(if ram_gain >= 50 * MB as i64 { format!("RAM +{}", fmt_mem(ram_gain as u64)) } else { "RAM unchanged".into() });
    }
    if moved > 0 {
        parts.push(format!("{moved} to Recycle Bin"));
    }
    parts.join(" \u{00B7} ")
}

// â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€ system reads / writes â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

fn com_init() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
}

fn env_path(k: &str) -> Option<PathBuf> {
    std::env::var_os(k).map(PathBuf::from)
}

/// (free, total) bytes on the system drive.
pub(crate) fn disk_space() -> (u64, u64) {
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    let (mut free, mut total) = (0u64, 0u64);
    unsafe {
        let _ = GetDiskFreeSpaceExW(&HSTRING::from(format!("{drive}\\")), None, Some(&mut total), Some(&mut free));
    }
    (free, total)
}

fn avail_ram() -> u64 {
    let (total, load) = drain::memory();
    (total as f64 * (1.0 - load)) as u64
}

fn age_days(m: &Metadata) -> f64 {
    let newest = [m.modified(), m.created()].into_iter().flatten().max().unwrap_or(SystemTime::now());
    SystemTime::now().duration_since(newest).map_or(0.0, |d| d.as_secs_f64() / DAY_S)
}

/// Junctions and symlinks are never followed or deleted.
fn reparse(m: &Metadata) -> bool {
    m.file_attributes() & 0x400 != 0
}

/// Bytes of the files under `dir` that `keep` doesn't protect â€” counted, or deleted when
/// `delete` (then only what really went away counts). Empty old subfolders go too.
fn sweep(dir: &Path, roots: &[PathBuf], depth: u32, keep: &dyn Fn(&Path, &Metadata) -> bool, delete: bool) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    let mut n = 0;
    for e in rd.flatten() {
        let p = e.path();
        let Ok(m) = e.metadata() else { continue };
        if reparse(&m) || keep(&p, &m) {
            continue;
        }
        if m.is_dir() {
            if depth > 0 {
                n += sweep(&p, roots, depth - 1, keep, delete);
                if delete && inside(&p, roots) {
                    let _ = std::fs::remove_dir(&p); // only succeeds when empty
                }
            }
        } else if !delete {
            n += m.len();
        } else if inside(&p, roots) && std::fs::remove_file(&p).is_ok() {
            n += m.len();
        }
    }
    n
}

fn temp_roots() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = [env_path("TEMP"), env_path("TMP"), env_path("SystemRoot").map(|r| r.join("Temp"))].into_iter().flatten().filter(|p| temp_root_ok(p)).collect();
    v.dedup_by(|a, b| a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()));
    v
}

/// Temp files untouched for a day (anything in use fails to delete and is skipped).
fn temp(delete: bool) -> u64 {
    let roots = temp_roots();
    roots.iter().map(|r| sweep(r, &roots, 32, &|_, m| age_days(m) < 1.0, delete)).sum()
}

fn running() -> HashSet<String> {
    drain::snapshot().into_iter().map(|p| p.2).collect()
}

/// Cache folders of browsers that aren't running, and the names of those that are.
fn cache_dirs(running: &HashSet<String>) -> (Vec<PathBuf>, Vec<&'static str>) {
    let (mut dirs, mut busy) = (Vec::new(), Vec::new());
    let Some(local) = env_path("LOCALAPPDATA") else { return (dirs, busy) };
    for (exe, name, rel) in [("chrome.exe", "Chrome", r"Google\Chrome\User Data"), ("msedge.exe", "Edge", r"Microsoft\Edge\User Data")] {
        let base = local.join(rel);
        let Ok(profiles) = std::fs::read_dir(&base) else { continue };
        if running.contains(exe) {
            busy.push(name);
            continue;
        }
        for pr in profiles.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())) {
            dirs.extend([r"Cache\Cache_Data", "Code Cache", "GPUCache"].iter().map(|s| pr.path().join(s)).filter(|p| p.is_dir()));
        }
    }
    (dirs, busy)
}

fn thumb_dir() -> Option<PathBuf> {
    env_path("LOCALAPPDATA").map(|l| l.join(r"Microsoft\Windows\Explorer"))
}

/// Browser caches (closed browsers only) + thumbnail cache (locked files are skipped).
fn caches(delete: bool) -> (u64, Vec<&'static str>) {
    let (dirs, busy) = cache_dirs(&running());
    let mut n: u64 = dirs.iter().map(|d| sweep(d, &dirs, 16, &|_, _| false, delete)).sum();
    if let Some(t) = thumb_dir() {
        let roots = [t.clone()];
        let thumb = |p: &Path| p.file_name().map(|f| f.to_string_lossy().to_lowercase()).is_some_and(|f| f.starts_with("thumbcache_") && f.ends_with(".db"));
        n += sweep(&t, &roots, 0, &|p, m| m.is_dir() || !thumb(p), delete);
    }
    (n, busy)
}

fn downloads() -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, HANDLE::default()).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s.map(PathBuf::from)
    }
}

/// Old installers directly in Downloads: (path, bytes).
fn installers() -> Vec<(PathBuf, u64)> {
    let Some(d) = downloads() else { return Vec::new() };
    let Ok(rd) = std::fs::read_dir(&d) else { return Vec::new() };
    rd.flatten()
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            (m.is_file() && !reparse(&m) && old_installer(&e.file_name().to_string_lossy(), age_days(&m))).then(|| (e.path(), m.len()))
        })
        .collect()
}

/// Send old installers to the Recycle Bin (undoable). Returns how many were moved.
fn recycle_installers() -> usize {
    let Some(d) = downloads() else { return 0 };
    let roots = [d];
    let files: Vec<PathBuf> = installers().into_iter().map(|f| f.0).filter(|p| inside(p, &roots)).collect();
    recycle(&files)
}

/// Send `files` to the Recycle Bin (undoable, never a permanent delete: what the bin can't take
/// stays). Returns how many are gone.
pub(crate) fn recycle(files: &[PathBuf]) -> usize {
    files.iter().filter(|p| super::files::ops::to_bin(&p.to_string_lossy())).count()
}

fn bin_size() -> u64 {
    let mut q = SHQUERYRBINFO { cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32, ..Default::default() };
    unsafe { SHQueryRecycleBinW(PCWSTR::null(), &mut q).map_or(0, |_| q.i64Size.max(0) as u64) }
}

/// Trim the working sets of background processes: not the app in front (`fg`), not apps
/// playing sound or using the mic, not LumiBar, not system processes. Returns how many.
fn trim_ram(fg: &str) -> usize {
    let busy: HashSet<String> = drain::session_pids(false).union(&drain::session_pids(true)).map(|&pid| drain::file_name(&shell::process_path(pid))).collect();
    let me = std::process::id();
    let mut n = 0;
    for (pid, _, name) in drain::snapshot() {
        if pid <= 4 || pid == me || name == fg || busy.contains(&name) || drain::denied(&name, &shell::process_path(pid).to_lowercase()) {
            continue;
        }
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_SET_QUOTA | PROCESS_QUERY_INFORMATION, false, pid) {
                n += K32EmptyWorkingSet(h).as_bool() as usize;
                let _ = CloseHandle(h);
            }
        }
    }
    n
}

/// What each category would free right now (read-only).
#[derive(Clone, Debug, Default)]
struct Scan {
    temp: u64,
    bin: u64,
    installers: (usize, u64),
    caches: u64,
    busy: Vec<&'static str>,
}

fn scan() -> Scan {
    let inst = installers();
    let (caches, busy) = caches(false);
    Scan { temp: temp(false), bin: bin_size(), installers: (inst.len(), inst.iter().map(|f| f.1).sum()), caches, busy }
}

struct Done {
    picked: [bool; 5],
    freed: u64,
    ram_gain: i64,
    moved: usize,
}

/// Run the picked categories (worker thread). The bin is emptied before installers go into it.
fn clean(picked: [bool; 5], fg: String) -> Done {
    let (free0, _) = disk_space();
    let on = |c: Cat| picked[c as usize];
    if on(Cat::Bin) {
        unsafe {
            let _ = SHEmptyRecycleBinW(None, PCWSTR::null(), SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND);
        }
    }
    if on(Cat::Temp) {
        temp(true);
    }
    if on(Cat::Caches) {
        caches(true);
    }
    let moved = if on(Cat::Installers) { recycle_installers() } else { 0 };
    let (free1, _) = disk_space();
    let mut ram_gain = 0;
    if on(Cat::Ram) {
        let before = avail_ram();
        trim_ram(&fg);
        std::thread::sleep(Duration::from_millis(1500)); // let trimmed pages settle into standby
        ram_gain = avail_ram() as i64 - before as i64;
    }
    Done { picked, freed: free1.saturating_sub(free0), ram_gain, moved }
}

/// The board's junk estimate (worker thread; walks folders): what the board's clean frees.
pub(crate) fn junk_bytes() -> u64 {
    com_init();
    let sc = scan();
    sc.temp + sc.bin + sc.caches
}

/// The board's "Hold to clean" (worker thread): temp files, Recycle Bin and closed browsers'
/// caches â€” the same categories `junk_bytes` counts. Returns the disk space freed.
pub(crate) fn clean_junk() -> u64 {
    com_init();
    let mut picked = [false; 5];
    for c in [Cat::Temp, Cat::Bin, Cat::Caches] {
        picked[c as usize] = true;
    }
    clean(picked, String::new()).freed
}

// â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€ the sheet â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

const CATS: [Cat; 5] = [Cat::Temp, Cat::Bin, Cat::Installers, Cat::Caches, Cat::Ram];

struct Line {
    cat: Cat,
    on: bool,
    check: Button,
    detail: Label,
    size: Label,
    _title: Label,
}

struct CleanSheet {
    root: ContainerVisual,
    _labels: Vec<Label>,
    lines: Vec<Line>,
    heavy: Button,
    go: Button,
    foot: Label,
    scan: Option<Scan>,
    busy: bool,
    done: bool,
    w: f32,
    h: f32,
}

fn paint_check(b: &mut Button, on: bool) {
    b.active = on;
    set_button_text(b, if on { "\u{E73E}" } else { "" });
    b.theme_changed();
}

fn title_of(c: Cat) -> &'static str {
    match c {
        Cat::Temp => "Temporary files",
        Cat::Bin => "Recycle Bin",
        Cat::Installers => "Old installers in Downloads",
        Cat::Caches => "Browser & app caches",
        Cat::Ram => "Memory (RAM)",
    }
}

impl CleanSheet {
    fn new() -> CleanSheet {
        let p = palette();
        let root = container();
        let (w, pad) = (s(500.0), s(18.0));
        let mut labels = Vec::new();
        let mut y = pad;
        let title = Label::new("Clean up", Font::semibold(15.0), p.text, s(200.0));
        title.pos(pad, y);
        add(&root, &title.visual);
        let (free, total) = disk_space();
        let disk = Label::new(&format!("C: {} free of {}", fmt_mem(free), fmt_mem(total)), Font::text(12.5), p.subtext, s(260.0));
        disk.pos(w - pad - disk.w, y + s(3.0));
        add(&root, &disk.visual);
        labels.extend([title, disk]);
        y += s(36.0);
        let text_x = pad + s(34.0);
        let mut lines = Vec::new();
        let mut heavy = Button::text(HEAVY, Font::semibold(12.0));
        for cat in CATS {
            let on = matches!(cat, Cat::Temp | Cat::Caches | Cat::Ram);
            let mut check = Button::glyph("\u{E73E}", 11.0);
            check.solid = true;
            let d = s(22.0);
            check.set_rect(Rect::new(pad as f64, (y + s(1.0)) as f64, d as f64, d as f64), s(7.0));
            paint_check(&mut check, on);
            add(&root, &check.root);
            let t = Label::new(title_of(cat), Font::semibold(13.0), p.text, s(300.0));
            t.pos(text_x, y + s(2.0));
            add(&root, &t.visual);
            let detail = Label::new("", Font::text(12.0), p.subtext, w - text_x - pad);
            detail.pos(text_x, y + s(22.0));
            add(&root, &detail.visual);
            let size = Label::new("Scanning\u{2026}", Font::text(12.5), p.subtext, s(140.0));
            add(&root, &size.visual);
            let mut line = Line { cat, on, check, detail, size, _title: t };
            line.size.pos(w - pad - line.size.w, y + s(3.0));
            if cat == Cat::Ram {
                let (total, load) = drain::memory();
                line.size.set_text(&format!("{} of {} in use", fmt_mem((total as f64 * load) as u64), fmt_mem(total)));
                line.size.pos(w - pad - line.size.w, y + s(3.0));
                line.detail.set_text("Trims apps you aren't using. They may take some back later.");
                let bw = measure(HEAVY, &Font::semibold(12.0), 400.0).0 + s(20.0);
                heavy.set_rect(Rect::new((text_x - s(8.0)) as f64, (y + s(42.0)) as f64, bw as f64, s(24.0) as f64), s(12.0));
                add(&root, &heavy.root);
                y += s(28.0);
            }
            lines.push(line);
            y += s(52.0);
        }
        y += s(6.0);
        let mut go = Button::text("Scanning\u{2026}", Font::semibold(14.0));
        go.solid = true;
        go.enabled = false;
        go.set_rect(Rect::new(pad as f64, y as f64, (w - pad * 2.0) as f64, s(40.0) as f64), s(20.0));
        go.theme_changed();
        add(&root, &go.root);
        y += s(52.0);
        let foot = Label::new("Temp files and caches are deleted for good. Installers can be restored from the Recycle Bin.", Font::text(11.5), p.subtext, w - pad * 2.0);
        foot.pos(pad, y);
        add(&root, &foot.visual);
        y += foot.h + pad;
        heavy.theme_changed();
        CleanSheet { root, _labels: labels, lines, heavy, go, foot, scan: None, busy: false, done: false, w, h: y }
    }

    fn picked(&self) -> [bool; 5] {
        let mut p = [false; 5];
        for l in &self.lines {
            p[l.cat as usize] = l.on;
        }
        p
    }

    /// Bytes the picked categories free on disk (installers only move to the bin).
    fn total(&self) -> u64 {
        let Some(sc) = &self.scan else { return 0 };
        let p = self.picked();
        [(Cat::Temp, sc.temp), (Cat::Bin, sc.bin), (Cat::Caches, sc.caches)].iter().filter(|(c, _)| p[*c as usize]).map(|x| x.1).sum()
    }

    fn update_go(&mut self) {
        if self.busy || self.done || self.scan.is_none() {
            return;
        }
        let any = self.picked().iter().any(|&b| b);
        let total = self.total();
        let t = if !any { "Nothing selected".to_string() } else if total >= MB { format!("Clean {}", fmt_mem(total)) } else { "Clean up".to_string() };
        set_button_text(&mut self.go, &t);
        self.go.enabled = any;
        self.go.active = any;
        self.go.theme_changed();
    }

    /// The worker's scan arrived: fill in sizes and descriptions.
    fn filled(&mut self, sc: Scan) {
        let w = self.w;
        let pad = s(18.0);
        for l in &mut self.lines {
            let (size, detail) = match l.cat {
                Cat::Temp => (sc.temp, "Leftover app files. Anything in use or from today is kept.".to_string()),
                Cat::Bin => (sc.bin, if sc.bin == 0 { "Already empty.".into() } else { "Permanently deletes what's in the Recycle Bin.".into() }),
                Cat::Installers => (
                    sc.installers.1,
                    match sc.installers.0 {
                        0 => "No setup files older than 30 days.".into(),
                        n => format!("{n} setup file{} older than 30 days \u{2192} Recycle Bin (undoable).", if n == 1 { "" } else { "s" }),
                    },
                ),
                Cat::Caches if !sc.busy.is_empty() => (sc.caches, format!("Close {} to clean {} cache. Thumbnails still get cleaned.", sc.busy.join(" and "), if sc.busy.len() == 1 { "its" } else { "their" })),
                Cat::Caches => (sc.caches, "Chrome, Edge and thumbnail caches. They rebuild as needed.".into()),
                Cat::Ram => continue,
            };
            l.size.set_text(&fmt_mem(size));
            let y = l.check.rect.y as f32 - s(1.0);
            l.size.pos(w - pad - l.size.w, y + s(3.0));
            l.detail.set_text(&detail);
        }
        self.scan = Some(sc);
        self.update_go();
    }

    fn start(&mut self) {
        self.busy = true;
        set_button_text(&mut self.go, "Cleaning\u{2026}");
        self.go.enabled = false;
        self.go.theme_changed();
        let picked = self.picked();
        let fg = drain::file_name(&shell::process_path(drain::fg_pid()));
        std::thread::spawn(move || {
            com_init();
            let d = clean(picked, fg);
            let sc = scan();
            event::run_on_ui(move || {
                with_sheet(|s| {
                    s.busy = false;
                    s.done = true;
                    let disk = d.picked[Cat::Temp as usize] || d.picked[Cat::Bin as usize] || d.picked[Cat::Caches as usize];
                    set_button_text(&mut s.go, &result_text(disk, d.freed, d.picked[Cat::Ram as usize], d.ram_gain, d.moved));
                    s.go.active = false;
                    s.go.theme_changed();
                    s.foot.set_text("Done. Some memory may fill up again as apps need it.");
                    s.filled(sc);
                })
            });
        });
    }
}

impl View for CleanSheet {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let up = matches!(ev.kind, MouseKind::Up(Btn::Left));
        let mut changed = false;
        for l in &mut self.lines {
            if l.check.mouse(ev) && up && !self.busy {
                l.on = !l.on;
                paint_check(&mut l.check, l.on);
                changed = true;
            }
        }
        if changed {
            self.update_go();
        }
        if self.heavy.mouse(ev) && up {
            drain::open_heavy();
        }
        if self.go.mouse(ev) && up && !self.busy && !self.done && self.scan.is_some() {
            self.start();
        }
        motion::request_frame();
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        let m = self.lines.iter_mut().fold(false, |m, l| l.check.tick(dt) | m);
        self.go.tick(dt) | self.heavy.tick(dt) | m
    }
    fn theme_changed(&mut self) {
        for l in &mut self.lines {
            l.check.theme_changed();
        }
        self.go.theme_changed();
        self.heavy.theme_changed();
    }
}

thread_local! {
    static OPEN: RefCell<Weak<RefCell<CleanSheet>>> = RefCell::new(Weak::new());
}

fn with_sheet(f: impl FnOnce(&mut CleanSheet)) {
    if let Some(v) = OPEN.with(|o| o.borrow().upgrade()) {
        f(&mut v.borrow_mut());
        motion::request_frame();
    }
}

/// Open (or close) the Clean up sheet; sizes fill in once the worker has scanned.
pub fn open() {
    if sheet::is_open(SHEET_KEY) {
        sheet::close(Some(SHEET_KEY));
        return;
    }
    let v = Rc::new(RefCell::new(CleanSheet::new()));
    OPEN.with(|o| *o.borrow_mut() = Rc::downgrade(&v));
    let view: ViewRc = v;
    sheet::open(SHEET_KEY, view, Anchor::Island, false);
    std::thread::spawn(|| {
        com_init();
        let sc = scan();
        event::run_on_ui(move || with_sheet(|s| s.filled(sc)));
    });
}

// â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€ nudges + plugin â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

fn nudge(title: &str, sub: &str) {
    let view = toast(Icon::Glyph("\u{E74D}", palette().accent), title, sub);
    island::show(Activity { key: "cleanup".into(), priority: 60, view, expanded: None, duration: Some(12.0), on_click: Some(Rc::new(open)) });
}

/// "Low disk space Â· Clean up 3 GB" (scanned off the UI thread).
fn nudge_disk() {
    std::thread::spawn(|| {
        com_init();
        let sc = scan();
        let can = sc.temp + sc.caches + sc.bin;
        let (free, _) = disk_space();
        event::run_on_ui(move || nudge("Low disk space", &if can >= 500 * MB { format!("Clean up {}", fmt_mem(can)) } else { format!("{} free \u{00B7} Clean up", fmt_mem(free)) }));
    });
}

struct Cleanup {
    t0: Instant,
    watch: Watch,
    /// When the restart reminder last asked.
    asked: Option<Instant>,
}

// ───────────────────────────── restart reminder ─────────────────────────────

const TIMER_UPTIME: usize = 0xC1ED;
/// Show the restart reminder now (preview; `LumiBar.exe --restart-nudge`).
pub const TIMER_PREVIEW_RESTART: usize = 0xC1EE;

/// Ask now? Up `days` (Settings, default a week), you're at the keyboard (input in the last 2 min), not busy (focus,
/// fullscreen), and not asked in the last 24 h.
fn restart_due(up_days: f64, days: f64, busy: bool, idle_s: f64, hours_since_asked: Option<f64>) -> bool {
    up_days >= days && !busy && idle_s < 120.0 && hours_since_asked.is_none_or(|h| h >= 24.0)
}

fn restart_check(asked: &mut Option<Instant>) {
    use windows::Win32::System::SystemInformation::{GetTickCount, GetTickCount64};
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    if !settings().restart_nudge {
        return;
    }
    let up_days = unsafe { GetTickCount64() } as f64 / 86_400_000.0;
    let mut li = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    let idle_s = if unsafe { GetLastInputInfo(&mut li) }.as_bool() { unsafe { GetTickCount() }.wrapping_sub(li.dwTime) as f64 / 1000.0 } else { f64::MAX };
    let busy = super::focus::focus_running() || shell::foreground_fullscreen();
    if !restart_due(up_days, settings().restart_days.max(1) as f64, busy, idle_s, asked.map(|t| t.elapsed().as_secs_f64() / 3600.0)) {
        return;
    }
    *asked = Some(Instant::now());
    restart_ask();
}

/// "Up N days · a restart keeps it quick  [Restart] [Later]".
fn restart_ask() {
    use windows::Win32::System::SystemInformation::GetTickCount64;
    let up_days = unsafe { GetTickCount64() } as f64 / 86_400_000.0;
    let restart: Rc<dyn Fn()> = Rc::new(|| {
        use std::os::windows::process::CommandExt;
        // No /f: apps with unsaved work still get to ask first.
        let _ = std::process::Command::new("shutdown.exe").args(["/r", "/t", "0"]).creation_flags(0x0800_0000).spawn();
    });
    let title = format!("Up {} days \u{00B7} a restart keeps it quick", up_days as u32);
    super::notify::ask("restart", 60, 30.0, &title, vec![("\u{E777}", "Restart", true, restart), ("\u{E823}", "Later", false, Rc::new(|| {}))]);
}

impl Plugin for Cleanup {
    fn name(&self) -> &'static str {
        "cleanup"
    }

    fn init(&mut self) {
        win::set_timer(TIMER_WATCH, WATCH_MS);
        win::set_timer(TIMER_UPTIME, 2 * 60_000); // first look soon after start, then every 30 min
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Timer(TIMER_WATCH) if settings().cleanup_alerts => {
                let (free, total) = disk_space();
                let (disk, ram) = self.watch.step(self.t0.elapsed().as_secs_f64(), total > 0 && disk_low(free, total), drain::memory().1);
                if disk {
                    nudge_disk();
                } else if ram {
                    nudge("Memory almost full", "Free up");
                }
            }
            Event::Timer(TIMER_UPTIME) => {
                win::set_timer(TIMER_UPTIME, 30 * 60_000);
                restart_check(&mut self.asked);
            }
            Event::Timer(TIMER_PREVIEW_RESTART) => restart_ask(),
            Event::Timer(TIMER_PREVIEW) => open(),
            Event::Timer(TIMER_PREVIEW_NUDGE) => nudge_disk(),
            _ => {}
        }
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Cleanup { t0: Instant::now(), watch: Watch::default(), asked: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_reminder_waits_for_a_quiet_week() {
        assert!(restart_due(7.5, 7.0, false, 10.0, None));
        assert!(!restart_due(6.9, 7.0, false, 10.0, None)); // not a week yet
        assert!(restart_due(3.5, 3.0, false, 10.0, None)); // set to 3 days
        assert!(!restart_due(9.0, 7.0, true, 10.0, None)); // focus or fullscreen
        assert!(!restart_due(9.0, 7.0, false, 600.0, None)); // away from the keyboard
        assert!(!restart_due(9.0, 7.0, false, 10.0, Some(5.0))); // asked 5 h ago
        assert!(restart_due(9.0, 7.0, false, 10.0, Some(25.0)));
    }

    #[test]
    fn path_guard_refuses_outside_roots() {
        let roots = [PathBuf::from(r"C:\Users\u\AppData\Local\Temp")];
        assert!(inside(Path::new(r"C:\Users\u\AppData\Local\Temp\a\b.tmp"), &roots));
        assert!(inside(Path::new(r"c:\users\U\appdata\local\temp\x.log"), &roots)); // case-insensitive
        assert!(!inside(Path::new(r"C:\Users\u\AppData\Local\Temp"), &roots)); // the root itself
        assert!(!inside(Path::new(r"C:\Users\u\AppData\Local\Temp2\x"), &roots)); // sibling prefix
        assert!(!inside(Path::new(r"C:\Users\u\AppData\Local\Temp\..\..\Documents\x"), &roots));
        assert!(!inside(Path::new(r"C:\Users\u\Documents\x.docx"), &roots));
        assert!(!inside(Path::new(r"Temp\x"), &roots)); // relative
        assert!(!inside(Path::new(r"C:\x"), &[PathBuf::from(r"C:\")])); // a drive is never a root
        assert!(temp_root_ok(Path::new(r"C:\Users\u\AppData\Local\Temp")));
        assert!(temp_root_ok(Path::new(r"C:\Windows\Temp")));
        assert!(!temp_root_ok(Path::new(r"C:\")));
        assert!(!temp_root_ok(Path::new(r"C:\Users\u")));
    }

    #[test]
    fn installer_filter() {
        assert!(old_installer("ChromeSetup.exe", 45.0));
        assert!(old_installer("tool.MSI", 30.0));
        assert!(old_installer("app.msixbundle", 90.0));
        assert!(old_installer("drivers.zip", 31.0));
        assert!(!old_installer("ChromeSetup.exe", 3.0)); // recent
        assert!(!old_installer("report.pdf", 400.0)); // not an installer
        assert!(!old_installer("exe", 400.0)); // no extension
    }

    #[test]
    fn sizes_and_result() {
        assert_eq!(fmt_mem(3 * GB + GB * 4 / 10), "3.4 GB");
        assert_eq!(fmt_mem(300 * MB), "300 MB");
        assert_eq!(result_text(true, 3 * GB + GB * 4 / 10, true, (GB + GB / 5) as i64, 0), "Freed 3.4 GB \u{00B7} RAM +1.2 GB");
        assert_eq!(result_text(true, 0, false, 0, 4), "No disk space freed \u{00B7} 4 to Recycle Bin");
        assert_eq!(result_text(false, 0, true, -20 * MB as i64, 0), "RAM unchanged");
        assert!(disk_low(14 * GB, 203 * GB) && disk_low(40 * GB, 500 * GB) && !disk_low(47 * GB, 203 * GB));
    }

    #[test]
    fn nudges_are_rate_limited() {
        let mut w = Watch::default();
        assert_eq!(w.step(0.0, true, 0.5), (true, false));
        assert_eq!(w.step(60.0, true, 0.9), (false, false)); // disk: once a day
        assert_eq!(w.step(120.0, false, 0.9), (false, false));
        assert_eq!(w.step(180.0, false, 0.9), (false, true)); // RAM high for 2 min
        assert_eq!(w.step(240.0, false, 0.9), (false, false)); // once an hour
        assert_eq!(w.step(300.0, false, 0.5), (false, false)); // dropped: counter resets
        assert_eq!(w.step(DAY_S + 1.0, true, 0.9), (true, false));
    }

    /// Read-only: prints what each category would free. `cargo test dry_run -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn dry_run() {
        com_init();
        for (name, f) in [("temp", (|| temp(false)) as fn() -> u64), ("bin", bin_size), ("installers", || installers().len() as u64), ("caches", || caches(false).0)] {
            let t = Instant::now();
            let n = f();
            println!("{name}: {n} in {:.1}s", t.elapsed().as_secs_f64());
        }
        let t = Instant::now();
        let sc = scan();
        let (free, total) = disk_space();
        let (rt, load) = drain::memory();
        println!("temp roots: {:?}", temp_roots());
        println!("Temp {} | Bin {} | Installers {} files, {} | Caches {} (busy: {:?})", fmt_mem(sc.temp), fmt_mem(sc.bin), sc.installers.0, fmt_mem(sc.installers.1), fmt_mem(sc.caches), sc.busy);
        println!("C: {} free of {} (low: {}) | RAM {:.0}% of {} | scan {:.1}s", fmt_mem(free), fmt_mem(total), disk_low(free, total), load * 100.0, fmt_mem(rt), t.elapsed().as_secs_f64());
    }
}
