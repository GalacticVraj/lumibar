//! The orchestrator: owns the dock, the motion overlay and the plugins; routes events and
//! drives frames. Single-threaded by design — every mutation happens here.

use std::time::Instant;

use windows::Win32::UI::WindowsAndMessaging::{ShowWindowAsync, SW_MINIMIZE};

use crate::event::{Action, Event, Hotkey, ShellEv};
use crate::plugins::{self, Plugin};
use crate::{apps, dock::Dock, ghost::Ghosts, input, island, motion, shell, system, theme, win};

pub const TIMER_TASKBAR: usize = 0x7A5B;
pub const TIMER_DISPLAY: usize = 0xD15B;
pub const TIMER_LOCATION: usize = 0x10CA;
/// Every 5 min, when nothing moves: give back memory kept only for reuse.
const TIMER_TRIM: usize = 0xE7B2;
/// Explorer restarted (TaskbarCreated): take the new taskbar over again.
pub const TIMER_EXPLORER: usize = 0xE7B1;

pub struct App {
    dock: Dock,
    ghosts: Ghosts,
    plugins: Vec<Box<dyn Plugin>>,
    last: Instant,
    pub quit: bool,
    /// Process exit code: 0 = quit on purpose, EXIT_RESTART = please relaunch me.
    pub exit_code: i32,
    /// Behavior settings + dock height last pushed to the system (skip redundant re-applies).
    applied: Option<(bool, bool, bool, bool, bool, i64, bool)>,
    frames: u64,
    ghosts_moving: bool,
}

impl App {
    pub fn new() -> windows::core::Result<App> {
        let first_run = !theme::settings().first_run_done;
        // The tour opens (it ends at Set up) on a new install and once for each new version (1.4, 1.5; not 1.4.1).
        let version = concat!(env!("CARGO_PKG_VERSION_MAJOR"), ".", env!("CARGO_PKG_VERSION_MINOR"));
        let set_up = theme::settings().seen_version != version;
        if set_up {
            theme::update(|s| s.seen_version = version.into());
        }
        if first_run {
            let pins = apps::taskbar_pins();
            theme::update(move |s| {
                s.pinned = pins;
                s.first_run_done = true;
            });
        }
        shell::install_hooks();
        let mut dock = Dock::new()?;
        dock.sync();
        dock.foreground_changed(shell::foreground());
        let ghosts = Ghosts::new()?;
        let mut app = App { dock, ghosts, plugins: plugins::all(), last: Instant::now(), quit: false, exit_code: 0, applied: None, frames: 0, ghosts_moving: false };
        app.apply_system();
        for p in &mut app.plugins {
            crate::dlog(&format!("plugin init: {}", p.name()));
            p.init();
        }
        if set_up {
            win::set_timer(plugins::fun::TIMER_TOUR_START, if first_run { 1500 } else { 8000 }); // an update: after the greeting
        }
        input::start();
        win::set_timer(TIMER_TASKBAR, 3000);
        win::set_timer(TIMER_TRIM, 5 * 60_000);
        motion::request_frame();
        Ok(app)
    }

    fn apply_system(&mut self) {
        let st = theme::settings();
        let key = (st.hide_taskbar, st.reserve_space, st.window_animations, st.replace_alt_tab, st.replace_task_view, self.dock.reserved_height().round() as i64, st.start_with_windows);
        if self.applied == Some(key) {
            return;
        }
        let starting = self.applied.replace(key).is_none();
        input::apply_settings(&st);
        system::set_autostart(st.start_with_windows, starting);
        if st.hide_taskbar {
            system::hide_taskbar();
            if st.reserve_space {
                system::reserve_bottom(self.dock.mon.rect, self.dock.reserved_height());
            } else {
                system::restore_work_area();
            }
        } else {
            system::restore_work_area();
            system::restore_taskbar();
        }
        if st.window_animations {
            system::disable_native_animations();
        } else {
            system::restore_native_animations();
        }
    }

    pub fn handle(&mut self, ev: Event) {
        let anim = theme::settings().window_animations;
        match &ev {
            Event::Mouse { win, ev: m } if *win == self.dock.id => self.dock.mouse(*m),
            Event::Mouse { win, ev: m } if self.dock.alert_id() == Some(*win) => {
                match m.kind {
                    crate::event::MouseKind::Up(crate::event::Btn::Left) => self.dock.alert_click(),
                    crate::event::MouseKind::Up(_) => self.dock.end_peek(),
                    _ => {}
                }
            }
            Event::Key { win, vk, down } if *win == self.dock.id => self.dock.key(*vk, *down),
            Event::Char { win, ch } if *win == self.dock.id => self.dock.char(*ch),
            Event::Activate { win, active: false } if *win == self.dock.id => self.dock.deactivated(),
            Event::Timer(id) => match *id {
                shell::TIMER_REFRESH => {
                    shell::refresh();
                    if shell::take_changed() {
                        self.dock.sync();
                    }
                    // A just-opened window may only now be a real app window (it got its title):
                    // let the dock decide again whether to tuck away.
                    self.dock.foreground_changed(shell::foreground());
                }
                island::TIMER_CLOCK | island::TIMER_EXPIRE => self.dock.island.on_timer(*id),
                crate::dock::TIMER_PREVIEW => self.dock.preview_timer(),
                crate::dock::TIMER_PEEK => self.dock.end_peek(),
                TIMER_TASKBAR => {
                    let st = theme::settings();
                    if st.hide_taskbar {
                        system::keep_taskbar_hidden();
                    }
                }
                TIMER_EXPLORER => {
                    win::kill_timer(TIMER_EXPLORER);
                    system::explorer_restarted();
                    self.applied = None;
                    self.apply_system();
                }
                // Something is moving: try again shortly.
                TIMER_TRIM if motion::frames_running() => win::set_timer(TIMER_TRIM, 10_000),
                TIMER_TRIM => {
                    win::set_timer(TIMER_TRIM, 5 * 60_000);
                    self.ghosts.expire();
                    let before = plugins::files::api::memory().0;
                    if !crate::sheet::is_open("search") {
                        plugins::search::drop_icons();
                    }
                    crate::gfx::trim();
                    crate::dlog(&format!("trim: {before} -> {} MB", plugins::files::api::memory().0));
                }
                TIMER_LOCATION => {
                    win::kill_timer(TIMER_LOCATION);
                    self.dock.foreground_changed(shell::foreground());
                }
                TIMER_DISPLAY => {
                    win::kill_timer(TIMER_DISPLAY);
                    let before = self.dock.mon;
                    self.dock.reposition();
                    self.ghosts.reposition();
                    if self.dock.mon.rect != before.rect || self.dock.mon.scale != before.scale {
                        self.applied = None;
                        self.apply_system();
                    }
                    if self.dock.mon.scale != before.scale {
                        // Every surface, label and metric was rasterized for the old DPI (one
                        // global scale): come back fresh at the new one rather than half-scaled.
                        self.action(Action::Restart, anim);
                    }
                    if theme::refresh_wallpaper() {
                        self.dock.theme_changed();
                    }
                }
                _ => {}
            },
            // Display/work-area/wallpaper notifications arrive in bursts (and our own work-area
            // reservation triggers them), so debounce and never re-apply system state here.
            Event::Display => win::set_timer(TIMER_DISPLAY, 250),
            Event::Shell(se) => {
                shell::handle(se);
                match *se {
                    ShellEv::Foreground(h) => self.dock.foreground_changed(h),
                    // Apps can report geometry changes very often: evaluate once per burst.
                    ShellEv::Location(_) => win::set_timer(TIMER_LOCATION, 60),
                    ShellEv::Title(h) if h == shell::foreground() => win::set_timer(TIMER_LOCATION, 60),
                    ShellEv::MinimizeStart(h) => {
                        // The window the dock slid away for may be the one leaving: re-evaluate
                        // (focus may land on the taskbar, which sends no useful foreground event).
                        win::set_timer(TIMER_LOCATION, 60);
                        if anim {
                            self.ghosts.minimize(h, self.dock.hwnd);
                        }
                    }
                    ShellEv::Shown(h) if anim => self.ghosts.window_shown(h),
                    ShellEv::Gone(h) if anim => self.ghosts.window_gone(h, self.dock.hwnd),
                    _ => {}
                }
            }
            Event::Hotkey(Hotkey::WinNumber(n)) => self.dock.open_index(*n),
            Event::Hotkey(Hotkey::Peek(on)) => self.dock.peek(*on),
            Event::Hotkey(Hotkey::AltF4(h)) => {
                if anim {
                    self.ghosts.snapshot(*h);
                    self.ghosts.hold(*h);
                }
                shell::close_window(win::hwnd_of(*h));
            }
            Event::GlobalClick { x, y, right } => {
                if !right && anim {
                    self.ghosts.maybe_snapshot_close(*x, *y);
                }
                self.dock.global_click(*x, *y);
            }
            Event::GlobalUp { x, y } => {
                if anim {
                    self.ghosts.release(*x, *y);
                }
                self.dock.global_up();
            }
            Event::EdgeDrag { x } => self.dock.edge_drag(*x),
            Event::Typing => self.dock.typing(),
            Event::Drag { phase, x, y } => self.dock.drag(*phase, *x, *y),
            Event::Action(a) => self.action(a.clone(), anim),
            Event::ThemeChanged => {
                self.apply_system();
                self.dock.theme_changed();
                self.dock.sync();
            }
            _ => {}
        }
        for p in &mut self.plugins {
            let t0 = std::time::Instant::now();
            p.event(&ev);
            crate::stats::time(p.name(), t0);
        }
        // Timers are mostly bookkeeping; anything they change visually requests its own frame.
        let wants_frame = !matches!(ev, Event::Timer(_) | Event::Clipboard | Event::Shell(ShellEv::Location(_)));
        if let Event::Run(f) = ev {
            f();
        }
        if wants_frame {
            motion::request_frame();
        }
    }

    fn action(&mut self, a: Action, anim: bool) {
        match a {
            Action::Activate(h) => {
                let hw = win::hwnd_of(h);
                if unsafe { windows::Win32::UI::WindowsAndMessaging::IsIconic(hw).as_bool() } {
                    return self.action(Action::Restore(h), anim);
                }
                win::force_foreground(hw);
            }
            Action::Minimize(h) => {
                if anim {
                    self.ghosts.note_minimize(h);
                }
                unsafe {
                    let _ = ShowWindowAsync(win::hwnd_of(h), SW_MINIMIZE);
                }
            }
            Action::Restore(h) => match self.dock.icon_rect_for_window(h).filter(|_| anim) {
                Some(icon) => self.ghosts.restore(h, icon, self.dock.hwnd),
                None => {
                    win::unminimize(win::hwnd_of(h));
                    win::force_foreground(win::hwnd_of(h));
                }
            },
            Action::Close(h) => {
                if anim {
                    self.ghosts.snapshot(h);
                    self.ghosts.hold(h);
                }
                shell::close_window(win::hwnd_of(h));
            }
            Action::Launch { target, from } => {
                let from = from.map(|(x, y, w, h)| motion::Rect::new(x, y, w, h)).or_else(|| self.dock.icon_rect_for_target(&target));
                // The dock icon bounces until the app's window shows up, which then zooms up out
                // of the icon (ghost.rs).
                crate::dlog(&format!("anim: launch {target} from icon: {}", from.is_some()));
                if let Some(r) = from {
                    self.dock.pulse_target(&target);
                    if anim {
                        self.ghosts.launch_open(r, self.dock.hwnd);
                    }
                }
                apps::launch(&target);
            }
            Action::OpenSettings | Action::RestoreWorkspace(_) => {} // handled by plugins
            Action::Quit => self.quit = true,
            Action::Restart => {
                // Under the --watch supervisor, exiting with EXIT_RESTART relaunches us; otherwise
                // spawn a successor that waits for our single-instance mutex.
                if std::env::var_os("LUMIBAR_WATCHED").is_some() {
                    self.exit_code = crate::EXIT_RESTART;
                } else if let Ok(exe) = std::env::current_exe() {
                    let _ = std::process::Command::new(exe).arg("--restart").spawn();
                }
                self.quit = true;
            }
        }
    }

    /// One animation frame.
    pub fn tick(&mut self) {
        let now = Instant::now();
        let dt = (now - self.last).as_secs_f64().min(0.05) * motion::speed();
        self.last = now;
        let t0 = Instant::now();
        let mut moving = self.dock.tick(dt);
        crate::stats::time("dock-tick", t0);
        self.ghosts_moving = self.ghosts.tick(dt);
        moving |= self.ghosts_moving;
        let mut busy: Vec<&'static str> = Vec::new();
        for p in &mut self.plugins {
            let t0 = std::time::Instant::now();
            let busy_p = p.tick(dt);
            crate::stats::time(p.name(), t0);
            if busy_p {
                moving = true;
                busy.push(p.name());
            }
        }
        // LUMIBAR_DEBUG: every ~2s of continuous frames, say who keeps them alive.
        self.frames += 1;
        if moving && self.frames % 240 == 0 {
            crate::dlog(&format!("busy frames: dock={} island={} ({:?}) ghosts={} plugins={busy:?}", self.dock.last_moving, self.dock.island.last_moving, self.dock.island.current, self.ghosts_moving));
        }
        if !moving {
            motion::idle();
        }
        if crate::gfx::device_lost() && !self.quit {
            // Relaunch on a fresh GPU device: the supervisor does it when present, otherwise we
            // spawn a successor that waits for our mutex.
            if std::env::var_os("LUMIBAR_WATCHED").is_some() {
                self.exit_code = crate::EXIT_RESTART;
            } else if let Ok(exe) = std::env::current_exe() {
                let _ = std::process::Command::new(exe).arg("--restart").spawn();
            }
            self.quit = true;
        }
    }

    /// Frames resume after idling: don't let the first dt include the idle gap.
    pub fn resume_clock(&mut self) {
        if !motion::frames_running() {
            self.last = Instant::now();
        }
    }

    pub fn shutdown(&mut self) {
        for p in &mut self.plugins {
            p.shutdown();
        }
        self.ghosts.shutdown();
        system::restore_all();
    }
}
