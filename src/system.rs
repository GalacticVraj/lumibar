//! System integration that must always be undone on exit: hiding the stock taskbar,
//! reserving the dock's space in the work area, and disabling the native min/max
//! animation (LumiBar plays its own). State is restored on quit, panic and logoff.

use std::sync::Mutex;

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::UI::Shell::{SHAppBarMessage, ABE_BOTTOM, ABM_GETSTATE, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, ABM_SETSTATE, APPBARDATA};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::motion::Rect;

#[derive(Default)]
struct Saved {
    taskbar_state: Option<u32>,
    min_animate: Option<i32>,
}

static SAVED: Mutex<Saved> = Mutex::new(Saved { taskbar_state: None, min_animate: None });

fn tray_windows() -> Vec<HWND> {
    let mut v = Vec::new();
    unsafe {
        if let Ok(h) = FindWindowW(w!("Shell_TrayWnd"), None) {
            v.push(h);
        }
        let mut after = HWND::default();
        while let Ok(h) = FindWindowExW(None, after, w!("Shell_SecondaryTrayWnd"), None) {
            if h.is_invalid() {
                break;
            }
            v.push(h);
            after = h;
        }
    }
    v
}

fn appbar_state(set: Option<u32>) -> u32 {
    unsafe {
        let mut d = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, ..Default::default() };
        if let Some(h) = tray_windows().first() {
            d.hWnd = *h;
        }
        match set {
            Some(s) => {
                d.lParam = LPARAM(s as isize);
                SHAppBarMessage(ABM_SETSTATE, &mut d) as u32
            }
            None => SHAppBarMessage(ABM_GETSTATE, &mut d) as u32,
        }
    }
}

const ABS_AUTOHIDE: u32 = 1;

/// The user's own taskbar state, on disk while ours is applied: a run that was killed must not
/// make the next one take our auto-hide for the user's.
fn state_file() -> std::path::PathBuf {
    crate::install::data_root("APPDATA").map(std::path::PathBuf::from).unwrap_or_default().join(crate::DATA_DIR).join("taskbar.state")
}
fn saved_state() -> Option<u32> {
    std::fs::read_to_string(state_file()).ok()?.trim().parse().ok()
}

/// Hide the stock taskbar (auto-hide so it frees its space, then hide its windows).
pub fn hide_taskbar() {
    let mut s = SAVED.lock().unwrap();
    let cur = appbar_state(None);
    if s.taskbar_state.is_none() {
        let original = saved_state().unwrap_or(cur);
        s.taskbar_state = Some(original);
        let _ = std::fs::create_dir_all(state_file().parent().unwrap());
        let _ = std::fs::write(state_file(), original.to_string());
    }
    if cur & ABS_AUTOHIDE == 0 {
        appbar_state(Some(ABS_AUTOHIDE));
    }
    for h in tray_windows() {
        unsafe {
            let _ = ShowWindowAsync(h, SW_HIDE);
        }
    }
}

/// Explorer sometimes re-shows the taskbar (e.g. after Start); re-hide cheaply.
pub fn keep_taskbar_hidden() {
    if SAVED.lock().unwrap().taskbar_state.is_none() {
        return; // nothing to restore later → we don't own the taskbar right now
    }
    for h in tray_windows() {
        unsafe {
            if IsWindowVisible(h).as_bool() {
                let _ = ShowWindowAsync(h, SW_HIDE);
            }
        }
    }
}

pub fn restore_taskbar() {
    let mut s = SAVED.lock().unwrap();
    if let Some(st) = s.taskbar_state.take() {
        appbar_state(Some(st));
        let _ = std::fs::remove_file(state_file());
        for h in tray_windows() {
            unsafe {
                let _ = ShowWindowAsync(h, SW_SHOWNA);
            }
        }
    }
}

/// Reserve height px at the bottom of monitor so maximized windows stop above the dock.
/// Done the way Explorer itself honors: register a hidden AppBar docked to the bottom edge
/// (writing the work area directly gets reset by Explorer whenever the taskbar changes).
pub fn reserve_bottom(monitor: Rect, height: f64) {
    let rc = RECT { left: monitor.x as i32, top: (monitor.bottom() - height) as i32, right: monitor.right() as i32, bottom: monitor.bottom() as i32 };
    let mut st = APPBAR.lock().unwrap();
    if st.1 == Some(rc) {
        return; // idempotent
    }
    unsafe {
        if st.0 == 0 {
            let Ok(h) = crate::win::create(crate::win::WinCfg { id: 0, ..Default::default() }, "LumiBar Reserve") else { return };
            // Own callback id: WM_APP+1..4 are LumiBar commands (WM_APP+3 opens Settings), and
            // appbar notifications (fullscreen app, taskbar changes) must not trigger them.
            let mut d = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: h, uCallbackMessage: WM_APP + 0x40, ..Default::default() };
            if SHAppBarMessage(ABM_NEW, &mut d) == 0 {
                return;
            }
            st.0 = h.0 as isize;
        }
        let h = HWND(st.0 as *mut _);
        let mut d = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: h, uEdge: ABE_BOTTOM, rc, ..Default::default() };
        SHAppBarMessage(ABM_QUERYPOS, &mut d);
        d.rc.top = d.rc.bottom - (rc.bottom - rc.top);
        SHAppBarMessage(ABM_SETPOS, &mut d);
        let _ = SetWindowPos(h, None, d.rc.left, d.rc.top, d.rc.right - d.rc.left, d.rc.bottom - d.rc.top, SWP_NOACTIVATE | SWP_NOZORDER);
        st.1 = Some(rc);
    }
}

/// (appbar hwnd, last reserved rect)
static APPBAR: Mutex<(isize, Option<RECT>)> = Mutex::new((0, None));

/// A new Explorer forgot our AppBar: register the same window again so the next
/// `reserve_bottom` re-reserves the dock's space.
pub fn explorer_restarted() {
    let mut st = APPBAR.lock().unwrap();
    if st.0 != 0 {
        unsafe {
            let mut d = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: HWND(st.0 as *mut _), uCallbackMessage: WM_APP + 0x40, ..Default::default() };
            SHAppBarMessage(ABM_NEW, &mut d);
        }
        st.1 = None;
    }
}

/// Release the reserved space (the work area returns to normal immediately).
pub fn restore_work_area() {
    let mut st = APPBAR.lock().unwrap();
    if st.0 != 0 {
        unsafe {
            let mut d = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: HWND(st.0 as *mut _), ..Default::default() };
            SHAppBarMessage(ABM_REMOVE, &mut d);
        }
        *st = (0, None);
    }
}

/// Turn the native minimize/maximize animation off (LumiBar animates instead).
pub fn disable_native_animations() {
    unsafe {
        let mut s = SAVED.lock().unwrap();
        let mut ai = ANIMATIONINFO { cbSize: std::mem::size_of::<ANIMATIONINFO>() as u32, iMinAnimate: 0 };
        if s.min_animate.is_none() && SystemParametersInfoW(SPI_GETANIMATION, ai.cbSize, Some(&mut ai as *mut _ as _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)).is_ok() {
            s.min_animate = Some(ai.iMinAnimate);
        }
        ai.iMinAnimate = 0;
        let _ = SystemParametersInfoW(SPI_SETANIMATION, ai.cbSize, Some(&mut ai as *mut _ as _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
    }
}

pub fn restore_native_animations() {
    unsafe {
        let mut s = SAVED.lock().unwrap();
        if let Some(v) = s.min_animate.take() {
            let mut ai = ANIMATIONINFO { cbSize: std::mem::size_of::<ANIMATIONINFO>() as u32, iMinAnimate: v };
            let _ = SystemParametersInfoW(SPI_SETANIMATION, ai.cbSize, Some(&mut ai as *mut _ as _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
        }
    }
}

/// Undo everything. Safe to call more than once and from any thread.
pub fn restore_all() {
    crate::plugins::corners::restore_ducked();
    restore_work_area();
    restore_taskbar();
    restore_native_animations();
}

/// LumiBar's own startup entry, as Tune-up names it.
const STARTUP: &str = "u:LumiBar";

/// Start the installed LumiBar at sign-in or stop it. A copy run "just this once" from Downloads
/// or a zip never adds itself. `starting`: LumiBar just opened (not a switch flipped in Settings).
pub fn set_autostart(on: bool, starting: bool) {
    if crate::install::store() {
        std::thread::spawn(move || {
            // Turned off in Windows' own Startup list: only the user can turn it on again there.
            if startup_task(on).is_ok_and(|now| on && !now) {
                crate::event::run_on_ui(|| crate::theme::update(|s| s.start_with_windows = false));
            }
        });
        return;
    }
    let exe = std::env::current_exe().ok().filter(|_| crate::install::installed());
    match (on, exe) {
        // Windows keeps its own switch for the entry (Settings > Apps > Startup, Task Manager).
        // Off there: our switch shows it, and turning ours on turns that one on too.
        (true, Some(_)) if starting && !crate::plugins::tune::startup_on(STARTUP) => {
            crate::event::run_on_ui(|| crate::theme::update(|s| s.start_with_windows = false));
        }
        (true, Some(exe)) => {
            set_run_key(Some(&exe));
            if !crate::plugins::tune::startup_on(STARTUP) {
                crate::plugins::tune::set_startup(STARTUP, true);
            }
        }
        (true, None) => {}
        (false, _) => set_run_key(None),
    }
}

/// The Store package's startup task (store/AppxManifest.xml). Returns whether it is on now.
fn startup_task(on: bool) -> windows::core::Result<bool> {
    use windows::ApplicationModel::{StartupTask, StartupTaskState};
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
    let t = StartupTask::GetAsync(&windows::core::HSTRING::from("LumiBarStart"))?.get()?;
    let state = if on {
        t.RequestEnableAsync()?.get()?
    } else {
        t.Disable()?;
        t.State()?
    };
    Ok(state == StartupTaskState::Enabled || state == StartupTaskState::EnabledByPolicy)
}

/// Point the per-user Run entry at `exe` (started under the `--watch` supervisor so a crash is
/// recovered automatically), or remove it. Always drops the entry left by the old name.
pub fn set_run_key(exe: Option<&std::path::Path>) {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::*;
    const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    unsafe {
        let mut hk = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, &HSTRING::from(KEY), 0, KEY_SET_VALUE, &mut hk).is_err() {
            return;
        }
        let _ = RegDeleteValueW(hk, &HSTRING::from("NexusOS"));
        let name = HSTRING::from("LumiBar");
        match exe {
            Some(exe) => {
                let cmd: Vec<u16> = format!("\"{}\" --watch", exe.display()).encode_utf16().chain(Some(0)).collect();
                let bytes = std::slice::from_raw_parts(cmd.as_ptr() as *const u8, cmd.len() * 2);
                let _ = RegSetValueExW(hk, &name, 0, REG_SZ, Some(bytes));
            }
            None => {
                let _ = RegDeleteValueW(hk, &name);
            }
        }
        let _ = RegCloseKey(hk);
    }
}

/// After a LumiBar that was killed or keeps crashing: the taskbar and folders are Windows' again.
pub fn clean_up_after_crash() {
    show_taskbar_if_hidden();
    crate::plugins::files::takeover::undo();
}

/// Bring the stock taskbar back if a copy of us was ended without restoring it (uninstall).
pub fn show_taskbar_if_hidden() {
    let hidden: Vec<HWND> = tray_windows().into_iter().filter(|h| unsafe { !IsWindowVisible(*h).as_bool() }).collect();
    let saved = saved_state();
    if hidden.is_empty() && saved.is_none() {
        return;
    }
    appbar_state(Some(saved.unwrap_or(0)));
    let _ = std::fs::remove_file(state_file());
    for h in hidden {
        unsafe {
            let _ = ShowWindowAsync(h, SW_SHOWNA);
        }
    }
}