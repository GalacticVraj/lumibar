#![windows_subsystem = "windows"]
//! LumiBar — "The Windows experience Microsoft would ship in 2035."

mod custom;
mod app;
mod apps;
mod dnd;
mod dock;
mod event;
mod gfx;
mod ghost;
mod input;
mod install;
mod island;
mod motion;
mod plugins;
mod preview;
mod sheet;
mod shell;
mod system;
mod theme;
mod toast;
mod ui;
mod win;

use std::sync::atomic::{AtomicBool, Ordering};

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::DataExchange::AddClipboardFormatListener;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::System::WinRT::{CreateDispatcherQueueController, DispatcherQueueOptions, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT};
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Folder under %APPDATA% holding settings and caches.
pub const DATA_DIR: &str = "LumiBar";

static TICK: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// The app, for running its events from inside a modal loop (see `modal`).
    static APP: std::cell::Cell<*mut app::App> = const { std::cell::Cell::new(std::ptr::null_mut()) };
    /// The main loop is handling events: no nested pumping (the app is borrowed).
    static BUSY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static MODAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn process(app: &mut app::App) {
    BUSY.with(|b| b.set(true));
    app.resume_clock();
    while let Some(e) = event::pop() {
        stats::count(&e);
        app.handle(e);
    }
    if TICK.swap(false, Ordering::AcqRel) {
        app.tick();
    }
    BUSY.with(|b| b.set(false));
}

/// Run a modal loop of Windows' (a file drag) that LumiBar started from a message callback, and
/// keep LumiBar alive meanwhile: the dock rises, the island splits, animations run. Without this
/// its events would wait until the drop.
pub fn modal<R>(f: impl FnOnce() -> R) -> R {
    let was = MODAL.with(|m| m.replace(true));
    let r = f();
    MODAL.with(|m| m.set(was));
    r
}

thread_local! {
    static LATER: std::cell::RefCell<Vec<Box<dyn FnOnce()>>> = std::cell::RefCell::new(Vec::new());
}

/// Run `f` as soon as the event being handled is done, outside event handling. For modal loops
/// (a file drag): started from inside an event they'd stall LumiBar until the drop; started from
/// here, LumiBar keeps handling its events inside them (see `modal`).
pub fn later(f: impl FnOnce() + 'static) {
    LATER.with(|l| l.borrow_mut().push(Box::new(f)));
    event::wake();
}

fn run_later() {
    loop {
        let next = LATER.with(|l| {
            let mut l = l.borrow_mut();
            (!l.is_empty()).then(|| l.remove(0))
        });
        match next {
            Some(f) => f(),
            None => break,
        }
    }
}

/// The wake window got a wake-up: inside a modal loop, handle the events now.
pub fn pump_nested() {
    if !MODAL.with(|m| m.get()) {
        return;
    }
    if BUSY.with(|b| b.get()) {
        dlog("pump: drag inside event handling, events wait");
        return;
    }
    let p = APP.with(|a| a.get());
    if !p.is_null() {
        // SAFETY: the main loop holds no borrow of the app while it dispatches messages (BUSY is
        // false), and the app lives on this thread until run() returns.
        process(unsafe { &mut *p });
        run_later();
    }
}

fn on_frame() {
    TICK.store(true, Ordering::Release);
    event::wake();
}

/// Opt-in diagnostics: set LUMIBAR_DEBUG=1 to append to %APPDATA%\LumiBar\debug.log.
pub fn dlog(s: &str) {
    use std::io::Write;
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // Or a file %APPDATA%\LumiBar\debug.on (survives restarts by the watchdog).
    if !*ON.get_or_init(|| {
        let on = std::env::var_os("LUMIBAR_DEBUG").is_some() || log_path().with_file_name("debug.on").exists();
        // Kept small: past 2 MB it starts over (the last one stays as debug.old.log).
        let p = log_path().with_file_name("debug.log");
        if on && std::fs::metadata(&p).is_ok_and(|m| m.len() > 2_000_000) {
            let _ = std::fs::rename(&p, p.with_file_name("debug.old.log"));
        }
        on
    }) {
        return;
    }
    let p = log_path().with_file_name("debug.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        let ms = T0.get_or_init(std::time::Instant::now).elapsed().as_millis();
        let _ = writeln!(f, "{ms:>8} {s}");
    }
}

fn log_path() -> std::path::PathBuf {
    crate::install::data_root("APPDATA").map(std::path::PathBuf::from).unwrap_or_default().join(crate::DATA_DIR).join("lumibar.log")
}

/// Exit code asking the supervisor to relaunch immediately (e.g. after a GPU device reset).
pub const EXIT_RESTART: i32 = 75;

/// `LumiBar --watch`: a tiny supervisor (no windows) that runs LumiBar and brings it back if it
/// crashes. A deliberate quit (exit 0) ends it too; repeated crashes make it give up.
fn watch() {
    // Already running (e.g. started again from the Start menu): show Settings instead.
    if win::signal(win::WM_SETTINGS_NEXUS) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let mut crashes: Vec<std::time::Instant> = Vec::new();
    loop {
        let status = std::process::Command::new(&exe).env("LUMIBAR_WATCHED", "1").spawn().and_then(|mut c| c.wait());
        match status.ok().and_then(|s| s.code()) {
            Some(0) => return,                     // quit on purpose (or another instance runs)
            Some(EXIT_RESTART) => continue,        // asked to relaunch right away
            _ => {}                                // crashed
        }
        crashes.retain(|t| t.elapsed().as_secs() < 120);
        crashes.push(std::time::Instant::now());
        if crashes.len() >= 5 {
            system::clean_up_after_crash();
            unsafe { MessageBoxW(None, w!("LumiBar keeps stopping, so it isn't running now. Open it from the Start menu to try again."), w!("LumiBar"), MB_ICONERROR) };
            return; // something is persistently wrong: don't loop forever
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

fn main() {
    // Claude Code hook bridge: forward and exit (no GUI, no single-instance mutex, no output).
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--claude") {
        plugins::claude::bridge(args.get(i + 1).map(String::as_str));
        return;
    }
    // Elevated Tune-up helper: whitelisted registry writes only, then exit.
    if let Some(i) = args.iter().position(|a| a == "--tune-admin") {
        std::process::exit(plugins::tune::admin_main(&args[i + 1..]));
    }
    if args.iter().any(|a| a == "--install") && !install::store() {
        if let Err(e) = install::install() {
            unsafe { MessageBoxW(None, &windows::core::HSTRING::from(format!("LumiBar could not be installed:\n{e}")), w!("LumiBar"), MB_ICONERROR) };
            std::process::exit(1);
        }
        return;
    }
    if args.iter().any(|a| a == "--uninstall") {
        install::uninstall();
        return;
    }
    if args.len() == 1 && !install::store() && install::offer() {
        return;
    }
    // The Store starts us without arguments: supervise ourselves (the child is marked WATCHED).
    let store_start = args.len() == 1 && install::store() && std::env::var_os("LUMIBAR_WATCHED").is_none();
    if store_start || args.iter().any(|a| a == "--watch") {
        watch();
        return;
    }
    // `--settings [page [views scrolled]]`, e.g. `--settings tune 1`.
    if let Some(i) = args.iter().position(|a| a == "--settings") {
        match args.get(i + 1).and_then(|p| plugins::settings_ui::page_index(p)) {
            Some(k) => {
                let n = args.get(i + 2).and_then(|n| n.parse::<usize>().ok()).unwrap_or(0).min(15);
                win::poke(plugins::settings_ui::TIMER_PAGE + k * 16 + n);
            }
            None => {
                win::signal(win::WM_SETTINGS_NEXUS);
            }
        }
        return;
    }
    // `--files ["<path>"]`: open Lumi Files (at the path) in the running LumiBar; with none
    // running (it crashed and left folders pointing here), Explorer opens it instead.
    if let Some(path) = plugins::files::takeover::files_arg(&args) {
        match win::instance() {
            Some(h) => {
                win::copy_data(h, plugins::files::takeover::COPYDATA_ID, path.unwrap_or_default().as_bytes(), 2000);
            }
            None => plugins::files::takeover::fallback(path.as_deref()),
        }
        return;
    }
    // `--restart-nudge`: show the restart reminder now in the running LumiBar.
    if args.iter().any(|a| a == "--restart-nudge") {
        win::poke(plugins::cleanup::TIMER_PREVIEW_RESTART);
        return;
    }
    // `--long-cue`: show the two-hours-in cue now in the running LumiBar.
    if args.iter().any(|a| a == "--long-cue") {
        win::poke(plugins::eyecare::TIMER_PREVIEW_LONG);
        return;
    }
    // `--water`: show the water reminder now in the running LumiBar.
    if args.iter().any(|a| a == "--water") {
        win::poke(plugins::eyecare::TIMER_PREVIEW_WATER);
        return;
    }
    // `--eye-break`: start an eye break now in the running LumiBar.
    if args.iter().any(|a| a == "--eye-break") {
        win::poke(plugins::eyecare::TIMER_PREVIEW);
        return;
    }
    // `--fun <name>`: play a fun effect now in the running LumiBar (party, snow, quake, …).
    if let Some(i) = args.iter().position(|a| a == "--fun") {
        let name = args.get(i + 1).map(String::as_str).unwrap_or("wake");
        match plugins::fun::DEMOS.iter().position(|d| *d == name) {
            Some(k) => {
                win::poke(plugins::fun::TIMER_DEMO + k);
            }
            None => eprintln!("--fun: one of {}", plugins::fun::DEMOS.join(", ")),
        }
        return;
    }
    if std::env::args().any(|a| a == "--quit") {
        win::signal_quit();
        return;
    }
    std::panic::set_hook(Box::new(|info| {
        // Only a UI-thread panic ends LumiBar; a worker panic must not hand the taskbar back
        // while the dock keeps running.
        if std::thread::current().name() == Some("main") {
            system::restore_all();
        }
        let _ = std::fs::create_dir_all(log_path().parent().unwrap());
        let _ = std::fs::write(log_path(), format!("panic: {info}\n{}", std::backtrace::Backtrace::force_capture()));
    }));
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // --restart: the previous instance is shutting down; wait (≤5s) for it to let go.
        let restarting = std::env::args().any(|a| a == "--restart");
        let mut tries = 0;
        let _mutex = loop {
            let m = CreateMutexW(None, true, w!("Local\\LumiBar.Singleton"));
            if GetLastError() != ERROR_ALREADY_EXISTS {
                break m;
            }
            if let Ok(h) = m {
                let _ = CloseHandle(h);
            }
            tries += 1;
            if !restarting || tries > 50 {
                // Launched again by hand while running: show Settings instead.
                if args.len() == 1 && std::env::var_os("LUMIBAR_WATCHED").is_none() {
                    win::signal(win::WM_SETTINGS_NEXUS);
                }
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        };
        if !install::store() {
            install::migrate();
        }
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let _dq = CreateDispatcherQueueController(DispatcherQueueOptions {
            dwSize: std::mem::size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_STA,
        })
        .expect("dispatcher queue");
        if let Err(e) = run() {
            system::restore_all();
            let _ = std::fs::create_dir_all(log_path().parent().unwrap());
            let _ = std::fs::write(log_path(), format!("startup failed: {e:?}"));
            // Under the supervisor (at sign-in, before the graphics are up): it tries again.
            if std::env::var_os("LUMIBAR_WATCHED").is_some() {
                std::process::exit(1);
            }
            MessageBoxW(None, &windows::core::HSTRING::from(format!("LumiBar could not start:\n{e}")), w!("LumiBar"), MB_ICONERROR);
        }
    }
}

fn run() -> windows::core::Result<()> {
    gfx::init()?;
    let msg_win = win::create_message_window()?;
    event::set_wake_window(msg_win);
    unsafe {
        let _ = AddClipboardFormatListener(msg_win);
    }
    theme::init();
    install::store_consent();
    motion::start_clock(on_frame);
    let mut app = app::App::new()?;
    APP.with(|a| a.set(&mut app as *mut app::App));

    let mut msg = MSG::default();
    'outer: loop {
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break 'outer;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        process(&mut app);
        run_later();
        if app.quit {
            break;
        }
        unsafe {
            let _ = WaitMessage();
        }
    }
    APP.with(|a| a.set(std::ptr::null_mut()));
    app.shutdown();
    if app.exit_code != 0 {
        std::process::exit(app.exit_code);
    }
    Ok(())
}

/// LUMIBAR_DEBUG: every 10 s, log how many events of each kind arrived (finds busy sources).
mod stats {
    use crate::event::{Event, ShellEv};
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::time::Instant;

    thread_local!(static S: RefCell<(Option<Instant>, BTreeMap<String, u32>)> = RefCell::new((None, BTreeMap::new())));
    thread_local!(static T: RefCell<BTreeMap<&'static str, f64>> = RefCell::new(BTreeMap::new()));

    /// Accumulate time spent in a component (ms), logged with the event counts.
    pub fn time(name: &'static str, t0: Instant) {
        if std::env::var_os("LUMIBAR_DEBUG").is_none() {
            return;
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        T.with(|t| *t.borrow_mut().entry(name).or_insert(0.0) += ms);
    }

    pub fn count(e: &Event) {
        if std::env::var_os("LUMIBAR_DEBUG").is_none() {
            return;
        }
        let k = match e {
            Event::Mouse { .. } => "mouse".to_string(),
            Event::Key { .. } | Event::Char { .. } => "key".into(),
            Event::Timer(id) => format!("timer {id:#x}"),
            Event::Shell(s) => format!("shell {}", match s { ShellEv::Foreground(_) => "fg", ShellEv::MinimizeStart(_) | ShellEv::MinimizeEnd(_) => "min", ShellEv::Shown(_) => "shown", ShellEv::Gone(_) => "gone", ShellEv::Title(_) => "title", ShellEv::Refresh => "refresh", ShellEv::Location(_) => "location" }),
            Event::GlobalClick { .. } => "click".into(),
            Event::Run(_) => "run".into(),
            Event::Clipboard => "clipboard".into(),
            Event::Display => "display".into(),
            Event::Hotkey(_) => "hotkey".into(),
            _ => "other".into(),
        };
        S.with(|s| {
            let mut s = s.borrow_mut();
            let t0 = *s.0.get_or_insert_with(Instant::now);
            *s.1.entry(k).or_insert(0) += 1;
            if t0.elapsed().as_secs() >= 10 {
                let times = T.with(|t| std::mem::take(&mut *t.borrow_mut()));
                let times: Vec<String> = times.iter().filter(|(_, v)| **v > 1.0).map(|(k, v)| format!("{k}={v:.0}ms")).collect();
                let hooks = crate::shell::HOOK_CALLS.swap(0, std::sync::atomic::Ordering::Relaxed);
                let locs = crate::shell::LOC_CALLS.swap(0, std::sync::atomic::Ordering::Relaxed);
                crate::dlog(&format!("events/10s: {:?}  cost: {}  hooks={hooks} loc-hooks={locs}", s.1, times.join(" ")));
                s.1.clear();
                s.0 = Some(Instant::now());
            }
        });
    }
}
#[cfg(test)]
mod later_tests {
    #[test]
    fn deferred_work_runs_in_order_once() {
        use std::cell::RefCell;
        use std::rc::Rc;
        let log = Rc::new(RefCell::new(Vec::new()));
        for i in 0..3 {
            let l = log.clone();
            super::later(move || l.borrow_mut().push(i));
        }
        let l = log.clone();
        super::later(move || {
            let l2 = l.clone();
            super::later(move || l2.borrow_mut().push(9)); // queued while running: still runs
        });
        super::run_later();
        super::run_later();
        assert_eq!(*log.borrow(), vec![0, 1, 2, 9]);
    }
}
