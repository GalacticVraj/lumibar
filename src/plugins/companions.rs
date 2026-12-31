//! Orbit (Alt+Q: a ring of actions for the selected files) and Obsidot (the desktop clock) come
//! with LumiBar as programs of their own: started and stopped by their switches in Settings, and
//! with LumiBar itself. The Store package carries them as files in `companions\`; the ordinary
//! exe carries them inside and writes them there. A copy you installed yourself is used instead.

use std::path::{Path, PathBuf};
use std::time::Duration;

use windows::Win32::Foundation::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::event::Event;
use crate::theme::Settings;

struct Companion {
    exe: &'static str,
    /// The folder its own installer uses, under %LOCALAPPDATA%\Programs.
    own: &'static str,
    args: &'static [&'static str],
    on: fn(&Settings) -> bool,
    bytes: Option<&'static [u8]>,
}

/// build.rs sets `companions` when both programs are in `companions\` (build.ps1 companions).
#[cfg(companions)]
const BYTES: [Option<&[u8]>; 2] = [Some(include_bytes!("../../companions/orbit.exe")), Some(include_bytes!("../../companions/Obsidot.exe"))];
#[cfg(not(companions))]
const BYTES: [Option<&[u8]>; 2] = [None, None];

static ORBIT: Companion = Companion { exe: "orbit.exe", own: "Orbit", args: &["--portable"], on: |s| s.orbit, bytes: BYTES[0] };
static OBSIDOT: Companion = Companion { exe: "Obsidot.exe", own: "Obsidot", args: &[], on: |s| s.obsidot, bytes: BYTES[1] };

impl Companion {
    fn own_copy(&self) -> PathBuf {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default().join("Programs").join(self.own).join(self.exe)
    }
    fn bundled(&self) -> Option<PathBuf> {
        Some(folder()?.join(self.exe))
    }
    /// Your own copy, else ours if it's switched on.
    fn target(&self) -> Option<PathBuf> {
        let own = self.own_copy();
        if own.exists() {
            return Some(own);
        }
        ((self.on)(&crate::theme::settings()) && (self.bytes.is_some() || self.bundled().is_some_and(|b| b.exists()))).then(|| self.bundled()).flatten()
    }
}

fn folder() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.join("companions"))
}

/// Write `bytes` to `path` unless that's what is there already.
fn unpack(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if std::fs::read(path).is_ok_and(|b| b == bytes) {
        return Ok(());
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(path, bytes)
}

/// Start it, on a thread of its own. One that's still closing (LumiBar restarted, or was just
/// updated) gets a few seconds to go first; one that is simply running is left alone.
fn start(c: &'static Companion) {
    let _ = std::thread::Builder::new().name("companion".into()).spawn(move || {
        for _ in 0..5 {
            let Some(exe) = c.target() else { return };
            if crate::install::named(c.exe).is_empty() {
                if !c.own_copy().exists() && !crate::install::store() {
                    if let Some(Err(e)) = c.bytes.map(|b| unpack(&exe, b)) {
                        crate::dlog(&format!("companions: {} not written: {e}", c.exe));
                    }
                }
                match std::process::Command::new(&exe).args(c.args).spawn() {
                    Ok(_) => return,
                    Err(e) => crate::dlog(&format!("companions: {} didn't start: {e}", c.exe)),
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

unsafe extern "system" fn close_window(h: HWND, pids: LPARAM) -> BOOL {
    let mut pid = 0u32;
    GetWindowThreadProcessId(h, Some(&mut pid));
    if (*(pids.0 as *const Vec<u32>)).contains(&pid) {
        let _ = PostMessageW(h, WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    TRUE
}

/// Ask the program at `exe` to close (it saves its state first).
fn close(exe: &Path) {
    let name = exe.file_name().unwrap_or_default().to_string_lossy().to_string();
    let pids: Vec<u32> = crate::install::named(&name).into_iter().filter(|p| crate::install::exe_of(*p).is_some_and(|e| e == exe)).collect();
    if !pids.is_empty() {
        unsafe {
            let _ = EnumWindows(Some(close_window), LPARAM(&pids as *const _ as isize));
        }
    }
}

/// Close the ones that came with LumiBar (never your own copies).
pub fn stop_bundled() {
    [&ORBIT, &OBSIDOT].into_iter().filter_map(|c| c.bundled()).for_each(|p| close(&p));
}

/// Obsidot, if you have it or it's switched on here.
pub fn obsidot() -> Option<PathBuf> {
    OBSIDOT.target()
}

/// Can Orbit's ring be opened from Lumi Files' menu?
pub fn has_orbit() -> bool {
    ORBIT.target().is_some()
}

/// Orbit's ring for these files, at the pointer.
pub fn ring(paths: &[String]) {
    if let Some(exe) = ORBIT.target() {
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
        }
        let _ = std::process::Command::new(exe).arg("--ring").args(paths).spawn();
    }
}

/// Your own Obsidot is running: its switch shows on.
pub fn notice() {
    if !crate::theme::settings().obsidot && OBSIDOT.own_copy().exists() && super::focus::obsidot_running() {
        crate::theme::update(|s| s.obsidot = true);
    }
}

// ── Obsidot's own settings (%APPDATA%\Obsidot\obsidot.ini): it reads them at start and takes
//    changes through focus.cmd while it runs. All of these are on until switched off.

thread_local! {
    /// What was just asked for, until Obsidot has written it down.
    static ASKED: std::cell::RefCell<Vec<(&'static str, bool, std::time::Instant)>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn ini_get(ini: &str, key: &str) -> Option<bool> {
    ini.lines().find_map(|l| l.split_once('=').filter(|(k, _)| *k == key)).map(|(_, v)| v.trim() == "1")
}

fn ini_set(ini: &str, key: &str, on: bool) -> String {
    let mut lines: Vec<String> = ini.lines().filter(|l| l.split_once('=').map(|(k, _)| k) != Some(key)).map(String::from).collect();
    lines.push(format!("{key}={}", on as u8));
    lines.join("\n") + "\n"
}

pub fn pref(key: &'static str) -> bool {
    let asked = ASKED.with(|a| a.borrow().iter().rev().find(|(k, _, t)| *k == key && t.elapsed() < Duration::from_secs(4)).map(|x| x.1));
    asked.or_else(|| ini_get(&std::fs::read_to_string(super::focus::obs_dir().join("obsidot.ini")).ok()?, key)).unwrap_or(true)
}

pub fn set_pref(key: &'static str, on: bool) {
    ASKED.with(|a| {
        a.borrow_mut().retain(|x| x.0 != key);
        a.borrow_mut().push((key, on, std::time::Instant::now()));
    });
    if super::focus::obsidot_running() {
        tell(&format!("set {key} {}", on as u8));
    } else {
        let f = super::focus::obs_dir().join("obsidot.ini");
        let _ = std::fs::create_dir_all(super::focus::obs_dir());
        let _ = crate::theme::write_atomic(&f, ini_set(&std::fs::read_to_string(&f).unwrap_or_default(), key, on).as_bytes());
    }
}

pub fn pet_panel() {
    tell("pet");
}

/// One more line for Obsidot to pick up (it looks once a second).
fn tell(line: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(super::focus::obs_dir().join("focus.cmd")) {
        let _ = writeln!(f, "{line}");
    }
}

struct Companions {
    was: [bool; 2],
}

fn wanted() -> [bool; 2] {
    let s = crate::theme::settings();
    [s.orbit, s.obsidot]
}

impl super::Plugin for Companions {
    fn name(&self) -> &'static str {
        "companions"
    }
    fn init(&mut self) {
        notice();
        self.was = wanted();
        for (c, on) in [&ORBIT, &OBSIDOT].into_iter().zip(self.was) {
            // Your own copy starts by itself, or not, as you set it up.
            if on && !c.own_copy().exists() {
                start(c);
            }
        }
    }
    fn event(&mut self, ev: &Event) {
        if !matches!(ev, Event::ThemeChanged) {
            return;
        }
        let now = wanted();
        for (i, c) in [&ORBIT, &OBSIDOT].into_iter().enumerate() {
            if now[i] != self.was[i] {
                if now[i] {
                    start(c);
                } else {
                    [Some(c.own_copy()), c.bundled()].into_iter().flatten().for_each(|p| close(&p));
                }
            }
        }
        self.was = now;
    }
    fn shutdown(&mut self) {
        stop_bundled();
    }
}

pub fn create() -> Box<dyn super::Plugin> {
    Box::new(Companions { was: [false; 2] })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpacks_once_and_updates() {
        let f = std::env::temp_dir().join(format!("lumibar-companion-{}", std::process::id())).join("a.exe");
        unpack(&f, b"one").unwrap();
        let t = std::fs::metadata(&f).unwrap().modified().unwrap();
        unpack(&f, b"one").unwrap();
        assert_eq!(std::fs::metadata(&f).unwrap().modified().unwrap(), t, "left alone when it's the same");
        unpack(&f, b"two").unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"two");
        let _ = std::fs::remove_dir_all(f.parent().unwrap());
    }

    #[test]
    fn changes_one_obsidot_setting() {
        let ini = "x=1.5\nsound=1\nname=Priya\n";
        let off = ini_set(ini, "sound", false);
        assert_eq!(off, "x=1.5\nname=Priya\nsound=0\n");
        assert_eq!((ini_get(ini, "sound"), ini_get(&off, "sound"), ini_get(&off, "guard")), (Some(true), Some(false), None));
    }

    #[test]
    fn the_clock_waits_to_be_asked() {
        let s = Settings::default();
        assert!(s.orbit && !s.obsidot);
    }
}
