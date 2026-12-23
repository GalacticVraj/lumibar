//! Hot corners + meeting mode.
//!
//! Hot corners: push the pointer into a screen corner and hold it there a beat (`corners_delay_ms`, so a
//! fling past the corner never fires): top-left opens Task View, top-right shows the desktop,
//! bottom-left starts a focus session. A soft accent glow blooms from the corner as it fires.
//! Off while a mouse button is held (dragging a window) and, unless `corners_skip_fullscreen` is
//! off, while a fullscreen app/game runs.
//!
//! Meeting mode: every 3 s, cheaply ask Windows whether you're presenting / running something
//! fullscreen, and whether an app is using the microphone. Either one quiets the island's
//! transient toasts. While the mic is live the island shows a red pulsing dot,
//! "Mic on · Zoom", and clicking it mutes / unmutes the default microphone.

use std::rc::Rc;
use std::sync::atomic::Ordering;

use windows::core::Interface;
use windows::Foundation::TimeSpan;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::Input::KeyboardAndMouse::{keybd_event, GetAsyncKeyState, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VK_LBUTTON, VK_LWIN, VK_RBUTTON};
use windows::Win32::UI::Shell::SHQueryUserNotificationState;
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows::UI::Composition::{ContainerVisual, Desktop::DesktopWindowTarget, SpriteVisual, Visual};

use super::Plugin;
use crate::event::{self, Event, Hotkey};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion::Rect;
use crate::theme::{palette, settings};
use crate::ui::{self, Fill, Label, View};
use crate::win;

const TIMER_DWELL: usize = 0xC0E1;
const TIMER_MEETING: usize = 0xC0E2;
const TIMER_GLOW: usize = 0xC0E3;
const TIMER_DUCK: usize = 0xC0E4;
const GLOW_MS: i64 = 650;

// SHQueryUserNotificationState values.
const QUNS_D3D: i32 = 3; // fullscreen game
const QUNS_PRESENTING: i32 = 4;
const QUNS_APP: i32 = 7; // fullscreen Store app

/// Which corner (0 TL, 1 TR, 2 BL, 3 BR) of monitor `m` the point is in, within 2 px.
fn corner_of(x: f64, y: f64, m: Rect) -> Option<u8> {
    let (l, t) = (x <= m.x + 1.0, y <= m.y + 1.0);
    let (r, b) = (x >= m.x + m.w - 2.0, y >= m.y + m.h - 2.0);
    match (l, t, r, b) {
        (true, true, _, _) => Some(0),
        (_, true, true, _) => Some(1),
        (true, _, _, true) => Some(2),
        (_, _, true, true) => Some(3),
        _ => None,
    }
}

/// Fullscreen apps/games own the corners.
fn corners_blocked(quns: i32) -> bool {
    matches!(quns, QUNS_D3D | QUNS_APP)
}

/// Quiet the island while presenting, running fullscreen, or on a call (mic live).
fn meeting_quiet(quns: i32, mic_live: bool) -> bool {
    mic_live || matches!(quns, QUNS_D3D | QUNS_PRESENTING | QUNS_APP)
}

fn quns() -> i32 {
    unsafe { SHQueryUserNotificationState().map(|s| s.0).unwrap_or(1) }
}

fn press(vk: u8, up: bool) {
    unsafe { keybd_event(vk, 0, if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) }, crate::input::NEXUS_TAG) };
}

fn fire(action: &str) {
    match action {
        "task_view" => event::post(Event::Hotkey(Hotkey::WinTab)),
        "desktop" => {
            let win = VK_LWIN.0 as u8;
            press(win, false);
            press(b'D', false);
            press(b'D', true);
            press(win, true);
        }
        "focus" if !super::focus::focus_running() => super::focus::command(Some(super::focus::default_minutes())),
        "lock" => {
            let _ = std::process::Command::new("rundll32.exe").arg("user32.dll,LockWorkStation").spawn();
        }
        "search" => event::post(Event::Hotkey(Hotkey::WinSpace)),
        "clipboard" => event::post(Event::Hotkey(Hotkey::ClipboardHistory)),
        _ => {}
    }
}

/// The app recording from a microphone right now, read from the live audio sessions of every
/// capture device (instant and exact — Windows' privacy "last used" log can lag or stop).
fn capture_app() -> Option<(String, String)> {
    use windows::core::Interface;
    use windows::Win32::Foundation::S_OK;
    use windows::Win32::Media::Audio::{eCapture, AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE};
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let devices = en.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE).ok()?;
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
                let pid = s2.GetProcessId().unwrap_or(0);
                if pid == 0 || pid == std::process::id() {
                    continue;
                }
                let path = crate::shell::process_path(pid);
                let stem = std::path::Path::new(&path).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();                let name = if stem.is_empty() { "an app".to_string() } else { super::notify::friendly(&stem) };
                return Some((name, family(&path)));
            }
        }
        None
    }
}

fn mic_muted() -> Option<bool> {
    super::tray::audio::Endpoint::open(true).map(|e| e.muted())
}

// ───────────────────────────── corner glow ─────────────────────────────

/// A small click-ignoring window at the corner; the bloom is a compositor keyframe animation.
// ponytail: the window can swallow a click near the corner for the ~0.7 s it's up; make it
// layered+transparent if that ever bites.
struct Glow {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    _root: ContainerVisual,
    spot: SpriteVisual,
    size: f32,
}

impl Glow {
    fn new() -> windows::core::Result<Glow> {
        let hwnd = win::create(win::WinCfg { id: win::new_id(), ..Default::default() }, "LumiBar Corner")?;
        let interop: ICompositorDesktopInterop = comp().cast()?;
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root = container();
        target.SetRoot(&root)?;
        let size = s(130.0);
        let brush = comp().CreateRadialGradientBrush()?;
        let accent = vivid(palette().accent);
        let stops = brush.ColorStops()?;
        for (o, a) in [(0.0, 0.85), (0.35, 0.35), (1.0, 0.0)] {
            stops.Append(&comp().CreateColorGradientStopWithOffsetAndColor(o, with_alpha(accent, a))?)?;
        }
        let spot = sprite();
        spot.SetBrush(&brush)?;
        spot.size(size * 2.0, size * 2.0);
        add(&root, &spot);
        Ok(Glow { hwnd, _target: target, _root: root, spot, size })
    }

    fn bloom(&self, corner: u8, mon: Rect) {
        let g = self.size as f64;
        let (right, bottom) = (corner & 1 == 1, corner >= 2);
        let x = if right { mon.x + mon.w - g } else { mon.x };
        let y = if bottom { mon.y + mon.h - g } else { mon.y };
        // The gradient's center sits exactly on the corner point.
        let (cx, cy) = (if right { self.size } else { 0.0 }, if bottom { self.size } else { 0.0 });
        self.spot.pos(cx - self.size, cy - self.size);
        let v: Visual = self.spot.vis();
        let _ = v.SetCenterPoint(v3(self.size, self.size));
        let dur = TimeSpan { Duration: GLOW_MS * 10_000 };
        if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
            let _ = a.InsertKeyFrame(0.0, 0.0);
            let _ = a.InsertKeyFrame(0.3, 1.0);
            let _ = a.InsertKeyFrame(1.0, 0.0);
            let _ = a.SetDuration(dur);
            let _ = v.StartAnimation(&"Opacity".into(), &a);
        }
        if let Ok(a) = comp().CreateVector3KeyFrameAnimation() {
            let _ = a.InsertKeyFrame(0.0, v3(0.4, 0.4));
            let _ = a.InsertKeyFrame(1.0, v3(1.0, 1.0));
            let _ = a.SetDuration(dur);
            let _ = v.StartAnimation(&"Scale".into(), &a);
        }
        win::place(self.hwnd, x as i32, y as i32, g as i32, g as i32);
        win::show(self.hwnd, true);
        win::set_timer(TIMER_GLOW, GLOW_MS as u32 + 60);
    }
}

// ───────────────────────────── mic activity ─────────────────────────────

const RED: windows::UI::Color = rgba(255, 69, 58, 255);

/// "● Mic on · Zoom   🎙" — the dot pulses (compositor only) while the mic is live.
struct MicView {
    root: ContainerVisual,
    label: Label,
    w: f32,
}

impl MicView {
    fn new(app: &str, muted: bool) -> MicView {
        let p = palette();
        let root = container();
        let h = island::content_height();
        let d = s(8.0);
        let dot = Fill::new(if muted { with_alpha(p.text, 0.45) } else { RED });
        dot.frame(s(2.0), ((h - d) / 2.0).round(), d, d, d / 2.0);
        if !muted {
            if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
                let _ = a.InsertKeyFrame(0.0, 1.0);
                let _ = a.InsertKeyFrame(0.5, 0.3);
                let _ = a.InsertKeyFrame(1.0, 1.0);
                let _ = a.SetDuration(TimeSpan { Duration: 14_000_000 });
                let _ = a.SetIterationBehavior(windows::UI::Composition::AnimationIterationBehavior::Forever);
                let _ = dot.visual.StartAnimation(&"Opacity".into(), &a);
            }
        }
        let text = format!("{} \u{00B7} {app}", if muted { "Muted" } else { "Mic on" });
        let label = Label::new(&text, Font::semibold(13.0), p.text, s(220.0));
        let lx = s(2.0) + d + s(8.0);
        label.pos(lx, ((h - label.h) / 2.0).round());
        let icon = Label::new(if muted { "\u{EC54}" } else { "\u{E720}" }, Font::icon(13.0), if muted { RED } else { p.text }, 40.0);
        let ix = lx + label.w + s(12.0);
        icon.pos(ix, ((h - icon.h) / 2.0).round());
        for v in [&dot.visual, &label.visual, &icon.visual] {
            add(&root, v);
        }
        MicView { root, label, w: ix + icon.w + s(2.0) }
    }
}

impl View for MicView {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, island::content_height())
    }
    fn theme_changed(&mut self) {
        self.label.set_color(palette().text);
    }
    fn tip(&self) -> Option<(String, f32)> {
        Some(("Click or Shift Shift: mute \u{00B7} Right Alt Right Alt: notes \u{00B7} Ctrl+Shift+Space: spotlight".into(), self.w / 2.0))
    }
}

fn show_mic(app: &str, muted: bool) {
    let name = app.to_string();
    island::show(Activity {
        key: "meeting".into(),
        priority: 45,
        view: ui::view(MicView::new(app, muted)),
        expanded: None,
        duration: None,
        on_click: Some(Rc::new(move || {
            if let Some(e) = super::tray::audio::Endpoint::open(true) {
                let m = !e.muted();
                e.set_mute(m);
                show_mic(&name, m);
            }
        })),
    });
}

// ───────────────────────────── auto-duck ─────────────────────────────

/// Ducked level (`duck_level` %), as a fraction of each app's own volume.
fn duck_frac() -> f32 {
    settings().duck_level.min(100) as f32 / 100.0
}
const RAMP_S: f64 = 0.35;
/// The mic must stay off this long before music comes back (no pumping between dictation bursts).
const UNDUCK_AFTER_S: f64 = 1.5;

/// An app and its helper processes are one family: "...\wispr flow helper.exe" -> "wispr flow".
pub(super) fn family(path: &str) -> String {
    let stem = std::path::Path::new(path).file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
    stem.strip_suffix(" helper").unwrap_or(&stem).to_string()
}

/// Level at ramp progress `t` (0 to 1), eased so it starts and lands softly.
fn ramp_level(from: f32, to: f32, t: f64) -> f32 {
    if t >= 1.0 {
        return to; // land exactly on the target (restores the original volume bit-for-bit)
    }
    let t = t.max(0.0);
    let e = t * t * (3.0 - 2.0 * t);
    from + (to - from) * e as f32
}

/// Only give a session its volume back if it is still where we left it: if the user moved
/// it meanwhile, their choice wins.
fn untouched(current: f32, last_set: f32) -> bool {
    (current - last_set).abs() < 0.01
}

type Vol = windows::Win32::Media::Audio::ISimpleAudioVolume;

struct Ducked {
    family: String,
    vol: Vol,
    original: f32,
    /// What we last wrote, and where the current ramp started.
    set: f32,
    from: f32,
}

#[derive(Default)]
struct Duck {
    sessions: Vec<Ducked>,
    /// (ramp started, ducking down?)
    ramp: Option<(std::time::Instant, bool)>,
    mic_off_since: Option<std::time::Instant>,
}

fn duck_file() -> std::path::PathBuf {
    crate::install::data_root("APPDATA").map(std::path::PathBuf::from).unwrap_or_default().join(crate::DATA_DIR).join("ducked.json")
}

/// Playing render sessions on the default output, except `skip`'s family: (family, volume, level).
fn render_sessions(skip: Option<&str>) -> Vec<(String, Vol, f32)> {
    use windows::core::Interface;
    use windows::Win32::Foundation::S_OK;
    use windows::Win32::Media::Audio::{eConsole, eRender, AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator};
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
    let mut out = Vec::new();
    unsafe {
        let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return out };
        let Ok(dev) = en.GetDefaultAudioEndpoint(eRender, eConsole) else { return out };
        let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { return out };
        let Ok(list) = mgr.GetSessionEnumerator() else { return out };
        for j in 0..list.GetCount().unwrap_or(0) {
            let Ok(s) = list.GetSession(j) else { continue };
            if s.GetState().ok() != Some(AudioSessionStateActive) {
                continue;
            }
            let Ok(s2) = s.cast::<IAudioSessionControl2>() else { continue };
            if s2.IsSystemSoundsSession() == S_OK {
                continue;
            }
            let pid = s2.GetProcessId().unwrap_or(0);
            if pid == 0 || pid == std::process::id() {
                continue;
            }
            let fam = family(&crate::shell::process_path(pid));
            if fam.is_empty() || Some(fam.as_str()) == skip {
                continue;
            }
            let Ok(vol) = s.cast::<Vol>() else { continue };
            let muted = vol.GetMute().map(|b| b.as_bool()).unwrap_or(false);
            let level = vol.GetMasterVolume().unwrap_or(0.0);
            if !muted && level > 0.01 {
                out.push((fam, vol, level));
            }
        }
    }
    out
}

fn set_level(v: &Vol, level: f32) {
    unsafe {
        let _ = v.SetMasterVolume(level.clamp(0.0, 1.0), std::ptr::null());
    }
}

thread_local! {
    /// For the shutdown / panic path: (volume, original, last set) of everything ducked.
    static DUCKED: std::cell::RefCell<Vec<(Vol, f32, f32)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Give every ducked app its volume back right now (shutdown / crash).
pub fn restore_ducked() {
    let list = DUCKED.with(|d| std::mem::take(&mut *d.borrow_mut()));
    for (v, original, set) in list {
        if unsafe { v.GetMasterVolume() }.is_ok_and(|c| untouched(c, set)) {
            set_level(&v, original);
        }
    }
    let _ = std::fs::remove_file(duck_file());
}

/// A previous run died while ducking (killed, power loss): put those apps back on start.
fn recover_ducked() {
    let Ok(text) = std::fs::read_to_string(duck_file()) else { return };
    let mut saved: Vec<(String, f32)> = serde_json::from_str(&text).unwrap_or_default();
    let mut found = Vec::new();
    for (fam, vol, level) in render_sessions(None) {
        if let Some((_, original)) = saved.iter().find(|(f, _)| *f == fam) {
            if level < *original {
                set_level(&vol, *original);
            }
            found.push(fam);
        }
    }
    // An app that isn't playing yet gets its volume back at a later start.
    saved.retain(|(f, _)| !found.contains(f));
    let _ = match serde_json::to_string(&saved) {
        Ok(j) if !saved.is_empty() => std::fs::write(duck_file(), j),
        _ => std::fs::remove_file(duck_file()),
    };
}

impl Duck {
    fn sync_registry(&self) {
        DUCKED.with(|d| *d.borrow_mut() = self.sessions.iter().map(|s| (s.vol.clone(), s.original, s.set)).collect());
    }

    fn start_ramp(&mut self, down: bool) {
        for s in &mut self.sessions {
            s.from = s.set;
        }
        self.ramp = Some((std::time::Instant::now(), down));
        win::set_timer(TIMER_DUCK, 16);
    }

    fn step(&mut self) {
        let Some((t0, down)) = self.ramp else {
            win::kill_timer(TIMER_DUCK);
            return;
        };
        let t = t0.elapsed().as_secs_f64() / RAMP_S;
        let duck = duck_frac();
        // The user grabbed a volume meanwhile: that app is theirs again.
        self.sessions.retain(|s| unsafe { s.vol.GetMasterVolume() }.is_ok_and(|c| untouched(c, s.set)));
        for s in &mut self.sessions {
            let to = if down { s.original * duck } else { s.original };
            s.set = ramp_level(s.from, to, t);
            set_level(&s.vol, s.set);
        }
        if t >= 1.0 {
            self.ramp = None;
            win::kill_timer(TIMER_DUCK);
            if !down {
                self.sessions.clear();
                let _ = std::fs::remove_file(duck_file());
            }
        }
        self.sync_registry();
    }

    /// From the 1 s poll: `talking` = the family of the app recording an unmuted mic.
    fn update(&mut self, talking: Option<&str>) {
        let ramping_up = self.ramp.is_some_and(|(_, down)| !down);
        match talking {
            Some(fam) => {
                self.mic_off_since = None;
                if self.sessions.is_empty() {
                    self.sessions = render_sessions(Some(fam)).into_iter().map(|(family, vol, level)| Ducked { family, vol, original: level, set: level, from: level }).collect();
                    if self.sessions.is_empty() {
                        return;
                    }
                    let saved: Vec<(&str, f32)> = self.sessions.iter().map(|s| (s.family.as_str(), s.original)).collect();
                    let _ = std::fs::create_dir_all(duck_file().parent().unwrap());
                    let _ = std::fs::write(duck_file(), serde_json::to_string(&saved).unwrap_or_default());
                    self.start_ramp(true);
                } else if ramping_up {
                    self.start_ramp(true);
                }
            }
            None if !self.sessions.is_empty() && !ramping_up => {
                let since = *self.mic_off_since.get_or_insert_with(std::time::Instant::now);
                if since.elapsed().as_secs_f64() >= UNDUCK_AFTER_S {
                    self.mic_off_since = None;
                    self.start_ramp(false);
                }
            }
            None => {}
        }
    }
}

// ───────────────────────────── plugin ─────────────────────────────

/// Privacy dot: while the mic is live and something is fullscreen (the dock, its handle and
/// the island are hidden then) a small red dot pulses in the screen's top-right corner, like a
/// phone's mic indicator. Click-through; the pulse is a compositor loop; hidden otherwise.
struct PrivacyDot {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    _root: ContainerVisual,
    shown: bool,
}

impl PrivacyDot {
    fn new() -> windows::core::Result<PrivacyDot> {
        use windows::Win32::Foundation::COLORREF;
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, SetLayeredWindowAttributes, SetWindowLongPtrW, GWL_EXSTYLE, LWA_ALPHA, WS_EX_LAYERED, WS_EX_TRANSPARENT};
        let hwnd = win::create(win::WinCfg { id: win::new_id(), ..Default::default() }, "LumiBar Mic Dot")?;
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize);
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        }
        let interop: ICompositorDesktopInterop = comp().cast()?;
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root = container();
        target.SetRoot(&root)?;
        let (size, d) = (s(28.0), s(10.0));
        let pulse = container();
        add(&root, &pulse);
        let brush = comp().CreateRadialGradientBrush()?;
        let stops = brush.ColorStops()?;
        for (o, a) in [(0.0, 0.55), (0.45, 0.25), (1.0, 0.0)] {
            stops.Append(&comp().CreateColorGradientStopWithOffsetAndColor(o, with_alpha(RED, a))?)?;
        }
        let halo = sprite();
        halo.SetBrush(&brush)?;
        halo.size(size, size);
        add(&pulse, &halo);
        let dot = Fill::new(RED);
        dot.frame((size - d) / 2.0, (size - d) / 2.0, d, d, d / 2.0);
        add(&pulse, &dot.visual);
        if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
            let _ = a.InsertKeyFrame(0.0, 1.0);
            let _ = a.InsertKeyFrame(0.5, 0.45);
            let _ = a.InsertKeyFrame(1.0, 1.0);
            let _ = a.SetDuration(TimeSpan { Duration: 16_000_000 });
            let _ = a.SetIterationBehavior(windows::UI::Composition::AnimationIterationBehavior::Forever);
            let _ = pulse.vis().StartAnimation(&"Opacity".into(), &a);
        }
        Ok(PrivacyDot { hwnd, _target: target, _root: root, shown: false })
    }

    fn set(&mut self, on: bool) {
        if on == self.shown {
            return;
        }
        self.shown = on;
        if on {
            let fg = win::hwnd_of(crate::shell::foreground());
            let m = win::monitor_of(fg).rect;
            let size = sd(28.0);
            win::place(self.hwnd, (m.x + m.w - size - sd(10.0)) as i32, (m.y + sd(10.0)) as i32, size as i32, size as i32);
        }
        win::show(self.hwnd, on);
    }
}

// ───────────────────────────── battery before a call ─────────────────────────────

/// Below this (and not charging) a Meet page or call gets a "plug in" heads-up.
const CALL_BATTERY_LOW: u8 = 30;
const CALL_BATTERY_EVERY: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// A Google Meet tab in front: "Meet - abc-defg-hij - Google Chrome", "Meet: Weekly sync - …".
fn is_meet(title: &str) -> bool {
    title.starts_with("Meet - ") || title.starts_with("Meet: ") || title.starts_with("Meet \u{2013} ") || title.contains("Google Meet")
}

fn low_for_call(power: Option<(bool, u8)>) -> Option<u8> {
    power.filter(|&(ac, pct)| !ac && pct < CALL_BATTERY_LOW).map(|(_, pct)| pct)
}

fn battery_heads_up(pct: u8) {
    island::show(Activity {
        key: "call-battery".into(),
        priority: 80,
        view: ui::view(super::namecall::CallView::new("Battery", rgba(255, 159, 10, 255), &format!("{pct}% left, plug in before the call"), "Video calls drain the battery fast")),
        expanded: None,
        duration: Some(10.0),
        on_click: Some(Rc::new(|| island::hide("call-battery"))),
    });
}

#[derive(Default)]
struct Corners {
    pending: Option<u8>,
    glow: Option<Glow>,
    quiet: bool,
    /// (app using the mic, muted) as last shown.
    mic: Option<(String, bool)>,
    duck: Duck,
    dot: Option<PrivacyDot>,
    name_call: super::namecall::NameCall,
    talk: super::talktime::TalkTime,
    share: super::sharesafe::ShareSafe,
    battery_warned: Option<std::time::Instant>,
}

impl Corners {
    fn apply_settings(&self) {
        crate::input::CORNERS.store(settings().hot_corners, Ordering::Relaxed);
    }

    fn dwell_done(&mut self) {
        win::kill_timer(TIMER_DWELL);
        let Some(n) = self.pending.take() else { return };
        let mut p = POINT::default();
        let held = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 || GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0 };
        let skip_full = settings().corners_skip_fullscreen && (corners_blocked(quns()) || crate::shell::foreground_fullscreen());
        if held || unsafe { GetCursorPos(&mut p) }.is_err() || skip_full {
            return;
        }
        let mon = win::monitor_at(p.x, p.y).rect;
        if corner_of(p.x as f64, p.y as f64, mon) != Some(n) {
            return;
        }
        let action = settings().corners[n as usize].clone();
        if action == "none" {
            return;
        }
        if self.glow.is_none() {
            self.glow = Glow::new().ok();
        }
        if let Some(g) = &self.glow {
            g.bloom(n, mon);
        }
        fire(&action);
    }

    fn meeting_poll(&mut self) {
        let cap = capture_app();
        let app = cap.as_ref().map(|(name, _)| name.clone());
        let quiet = meeting_quiet(quns(), app.is_some()) || crate::shell::foreground_fullscreen();
        if quiet != self.quiet {
            self.quiet = quiet;
            island::set_quiet_for("meeting", quiet);
        }
        let now = app.map(|a| {
            let m = mic_muted().unwrap_or(false);
            (a, m)
        });
        let unmuted = now.as_ref().is_some_and(|(_, muted)| !muted);
        let talking = cap.as_ref().filter(|_| unmuted && settings().auto_duck).map(|(_, fam)| fam.as_str());
        self.duck.update(talking);
        // A call (not dictation) holds the mic, muted or not: listen for your name, time the talking.
        let call = cap.as_ref().map(|(_, fam)| fam.as_str()).filter(|f| *f != "wispr flow");
        // Muted / mic-off joins hold no mic: an open Meet tab is a call too.
        let in_call = call.is_some() || super::sharesafe::meet_window_open();
        self.name_call.tick(in_call);
        self.talk.tick(call);
        self.share.tick(in_call);
        let meet = in_call || is_meet(&crate::shell::window_title(win::hwnd_of(crate::shell::foreground())));
        if meet && settings().call_battery && self.battery_warned.is_none_or(|t| t.elapsed() >= CALL_BATTERY_EVERY) {
            if let Some(pct) = low_for_call(super::charge::power()) {
                self.battery_warned = Some(std::time::Instant::now());
                battery_heads_up(pct);
            }
        }
        let want_dot = unmuted && crate::shell::foreground_fullscreen();
        if want_dot && self.dot.is_none() {
            self.dot = PrivacyDot::new().ok();
        }
        if let Some(d) = &mut self.dot {
            d.set(want_dot);
        }
        if now != self.mic {
            crate::dlog(&format!("mic: {now:?}"));
            crate::dock::set_mic_live(now.as_ref().is_some_and(|(_, muted)| !muted));
            match &now {
                Some((a, m)) => show_mic(a, *m),
                None => island::hide("meeting"),
            }
            self.mic = now;
        }
    }
}

impl Plugin for Corners {
    fn name(&self) -> &'static str {
        "corners"
    }

    fn init(&mut self) {
        self.apply_settings();
        recover_ducked();
        win::set_timer(TIMER_MEETING, 1000);
        self.meeting_poll();
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Hotkey(Hotkey::Corner(n)) if settings().hot_corners && *n < 4 => {
                self.pending = Some(*n);
                win::set_timer(TIMER_DWELL, settings().corners_delay_ms.clamp(50, 2000));
            }
            Event::Hotkey(Hotkey::MicMute) => {
                // The same toggle as clicking the "Mic on" pill, from anywhere (Meet in another tab).
                if let Some(e) = super::tray::audio::Endpoint::open(true) {
                    let m = !e.muted();
                    e.set_mute(m);
                    match self.mic.as_ref().map(|(a, _)| a.clone()) {
                        Some(app) => show_mic(&app, m), // the call's pill updates in place
                        None => island::show(Activity {
                            key: "mic-mute".into(),
                            priority: 80,
                            view: ui::view(super::namecall::CallView::new("Mic", if m { RED } else { rgba(48, 209, 88, 255) }, if m { "muted" } else { "on" }, "Win+Shift+K")),
                            expanded: None,
                            duration: Some(3.0),
                            on_click: None,
                        }),
                    }
                }
            }
            Event::Timer(TIMER_DWELL) => self.dwell_done(),
            Event::Timer(TIMER_MEETING) => self.meeting_poll(),
            Event::Timer(TIMER_DUCK) => self.duck.step(),
            Event::Timer(TIMER_GLOW) => {
                win::kill_timer(TIMER_GLOW);
                if let Some(g) = &self.glow {
                    win::show(g.hwnd, false);
                }
            }
            Event::ThemeChanged => {
                self.apply_settings();
                self.glow = None; // rebuilt with the new accent on next use
            }
            _ => {}
        }
    }

    fn shutdown(&mut self) {
        self.name_call.stop(true);
        self.talk.finish(false);
        self.share.leave();
        self.duck.sync_registry();
        restore_ducked();
        island::set_quiet_for("meeting", false);
        island::hide("meeting");
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Corners::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duck_ramp_and_restore_rule() {
        assert_eq!(ramp_level(0.8, 0.2, 0.0), 0.8);
        assert_eq!(ramp_level(0.8, 0.2, 1.0), 0.2);
        assert_eq!(ramp_level(0.8, 0.2, 7.0), 0.2); // clamped past the end
        let mid = ramp_level(0.8, 0.2, 0.5);
        assert!((mid - 0.5).abs() < 1e-6);
        // Eased: slow start.
        assert!(ramp_level(0.0, 1.0, 0.1) < 0.1);
        // Restore only what the user didn't touch.
        assert!(untouched(0.2, 0.2005));
        assert!(!untouched(0.6, 0.2));
        assert_eq!(family(r"c:\users\me\appdata\local\wisprflow\wispr flow helper.exe"), "wispr flow");
        assert_eq!(family(r"c:\program files\google\chrome\application\chrome.exe"), "chrome");
    }

    #[test]
    fn corners_on_each_monitor() {
        let m = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        assert_eq!(corner_of(0.0, 0.0, m), Some(0));
        assert_eq!(corner_of(1919.0, 0.0, m), Some(1));
        assert_eq!(corner_of(1.0, 1079.0, m), Some(2));
        assert_eq!(corner_of(1919.0, 1078.0, m), Some(3));
        assert_eq!(corner_of(0.0, 500.0, m), None); // edge, not corner
        assert_eq!(corner_of(5.0, 0.0, m), None);
        // A second monitor to the left (negative coordinates).
        let left = Rect::new(-1280.0, 0.0, 1280.0, 1024.0);
        assert_eq!(corner_of(-1.0, 0.0, left), Some(1));
        assert_eq!(corner_of(-1280.0, 1023.0, left), Some(2));
    }

    #[test]
    fn battery_before_meet() {
        assert!(is_meet("Meet - abc-defg-hij - Google Chrome"));
        assert!(is_meet("Meet: Acme ERP Evaluation - Google Chrome"));
        assert!(!is_meet("Meeting notes.docx - Word"));
        assert!(!is_meet("YouTube - Google Chrome"));
        assert_eq!(low_for_call(Some((false, 18))), Some(18));
        assert_eq!(low_for_call(Some((true, 18))), None); // charging: fine
        assert_eq!(low_for_call(Some((false, 64))), None);
        assert_eq!(low_for_call(None), None); // desktop PC, no battery
    }

    #[test]
    fn meeting_decision() {
        assert!(!meeting_quiet(5, false)); // QUNS_ACCEPTS_NOTIFICATIONS
        assert!(meeting_quiet(5, true)); // on a call
        assert!(meeting_quiet(QUNS_PRESENTING, false));
        assert!(!meeting_quiet(2, false)); // QUNS_BUSY is unreliable: ignored
        assert!(corners_blocked(QUNS_D3D));
        assert!(!corners_blocked(QUNS_PRESENTING)); // corners still work while presenting
        assert!(!corners_blocked(5));
    }
}
