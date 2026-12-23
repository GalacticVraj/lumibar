//! Global keyboard/mouse hooks on a dedicated thread (never blocked by rendering, so they
//! add no input latency). Implements Win+Space, Win+Tab, Alt+Tab takeover and Alt+F4 capture.

use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::event::{self, Event, Hotkey};
use crate::plugins::on;

pub static ALT_TAB: AtomicBool = AtomicBool::new(true);
pub static WIN_TAB: AtomicBool = AtomicBool::new(true);
pub static WIN_SPACE: AtomicBool = AtomicBool::new(true);
/// Win+E opens Lumi Files (set by its takeover setting).
pub static WIN_E: AtomicBool = AtomicBool::new(false);
pub static ALT_F4: AtomicBool = AtomicBool::new(true);
/// Set while the dock is summoned over an app window: the first keystroke sends it back down.
pub static DOCK_PEEKING: AtomicBool = AtomicBool::new(false);
/// Set while a dock window preview is hovered: Space peeks at it instead of reaching the app.
pub static PEEK_ARMED: AtomicBool = AtomicBool::new(false);
/// The dock window (Space only peeks while the pointer is actually over it).
pub static DOCK_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
static PEEKING: AtomicBool = AtomicBool::new(false);
/// Hot corners on/off (the corners plugin decides what each does).
/// Plain Print Screen → `ms-screenclip:` (Settings › Productivity › Screenshots).
pub static PRTSC: AtomicBool = AtomicBool::new(true);
static PRTSC_HELD: AtomicBool = AtomicBool::new(false);
pub static CORNERS: AtomicBool = AtomicBool::new(true);
/// The demo spotlight is on: Esc turns it off (and still reaches the app).
pub static SPOTLIGHT: AtomicBool = AtomicBool::new(false);

/// Text-snippet triggers (lower-case) the hook watches for; empty = snippets off.
pub static SNIPPET_TRIGGERS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

thread_local! {
    /// What was just typed (hook thread only), for matching snippet triggers.
    static TYPED: std::cell::RefCell<crate::plugins::snippets::Typed> = const { std::cell::RefCell::new(crate::plugins::snippets::Typed::new()) };
}

static SWITCHING: AtomicBool = AtomicBool::new(false);
static SWALLOW_TAB_UP: AtomicBool = AtomicBool::new(false);
static SWALLOW_SPACE_UP: AtomicBool = AtomicBool::new(false);

const VK_DUMMY: u8 = 0xE8; // unassigned: cancels Start-menu / menu-bar activation

/// dwExtraInfo stamped on every key LumiBar synthesizes, so the hook skips exactly those —
/// injected input from other tools (remappers, on-screen keyboards, remote desktop) still works.
pub const NEXUS_TAG: usize = 0x4E58_5553; // "NXUS"

fn down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000 != 0 }
}

fn mask_modifier() {
    unsafe {
        keybd_event(VK_DUMMY, 0, KEYBD_EVENT_FLAGS(0), crate::input::NEXUS_TAG);
        keybd_event(VK_DUMMY, 0, KEYEVENTF_KEYUP, crate::input::NEXUS_TAG);
    }
}

unsafe extern "system" fn kb_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let k = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        let ours = k.dwExtraInfo == NEXUS_TAG;
        let msg = wp.0 as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let vk = VIRTUAL_KEY(k.vkCode as u16);
        if ours {
            // Our own synthesized keys (snippet expansion, paste, menu masking).
            TYPED.with(|t| t.borrow_mut().reset());
        } else if handle_key(vk, is_down) {
            // Swallowed keys (e.g. Space peeking at a preview) never reach the app: they are
            // not typing, so they must not send a summoned dock (and its preview) away.
            TYPED.with(|t| t.borrow_mut().reset());
            return LRESULT(1);
        } else if is_down {
            if DOCK_PEEKING.swap(false, Ordering::Relaxed) {
                event::post(Event::Typing);
            }
            snippet_key(vk, k.scanCode);
        }
    }
    CallNextHookEx(None, code, wp, lp)
}

/// Feed one key press to the snippet matcher. Only characters actually typed count: chords,
/// navigation, Enter/Tab/Esc, IME composition, dead keys and a change of window start over.
fn snippet_key(vk: VIRTUAL_KEY, scan: u32) {
    use std::sync::atomic::AtomicIsize;
    static LAST_FG: AtomicIsize = AtomicIsize::new(0);
    let magic = crate::plugins::fun::MAGIC.load(Ordering::Relaxed);
    let triggers = match SNIPPET_TRIGGERS.lock() {
        Ok(t) if !t.is_empty() || magic => t,
        _ => return,
    };
    let fg = unsafe { GetForegroundWindow() };
    if LAST_FG.swap(fg.0 as isize, Ordering::Relaxed) != fg.0 as isize {
        TYPED.with(|t| t.borrow_mut().reset());
    }
    let chord = down(VK_CONTROL) || down(VK_MENU) || down(VK_LWIN) || down(VK_RWIN);
    let hit = TYPED.with(|t| {
        let mut t = t.borrow_mut();
        if chord {
            t.reset();
            return (None, None);
        }
        // A magic word fires once it's finished (space, punctuation, Enter or Tab after it), so
        // "snowboard" or "crashed" never set anything off.
        let pending = if magic { crate::plugins::fun::magic_word(&t) } else { None };
        let mut ended = matches!(vk, VK_RETURN | VK_TAB);
        match vk {
            VK_BACK => t.back(),
            VK_SHIFT | VK_LSHIFT | VK_RSHIFT | VK_CAPITAL => {}
            VK_RETURN | VK_TAB | VK_ESCAPE | VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN | VK_HOME | VK_END | VK_PRIOR | VK_NEXT | VK_DELETE | VK_PROCESSKEY => t.reset(),
            _ => {
                let mut ks = [0u8; 256];
                if down(VK_SHIFT) {
                    ks[VK_SHIFT.0 as usize] = 0x80;
                }
                let mut buf = [0u16; 4];
                // Flag 4: don't touch the keyboard state, so dead keys still work for the app.
                let n = unsafe {
                    let tid = GetWindowThreadProcessId(fg, None);
                    ToUnicodeEx(vk.0 as u32, scan, &ks, &mut buf, 4, GetKeyboardLayout(tid))
                };
                match n {
                    1 => match char::from_u32(buf[0] as u32) {
                        Some(c) if !c.is_control() => {
                            ended = !c.is_alphanumeric();
                            t.push(c);
                        }
                        _ => t.reset(),
                    },
                    _ => t.reset(),
                }
            }
        }
        let hit = t.matched(&triggers);
        let word = pending.filter(|_| ended);
        if hit.is_some() || word.is_some() {
            t.reset();
        }
        (hit, word)
    });
    if let Some(i) = hit.0 {
        event::post(Event::Hotkey(Hotkey::Snippet(i as u16)));
    }
    if let Some(i) = hit.1 {
        event::post(Event::Hotkey(Hotkey::Magic(i as u8)));
    }
}

// ── double-tap Right Alt (notes) / double-tap Shift (mic mute) ──

/// Which modifier a key is, for double-tap purposes: 1 Right Alt, 2 Shift, 3 Ctrl (ignored),
/// 0 anything else. (Ctrl was tried first: it fired by accident too often.)
fn tap_family(vk: VIRTUAL_KEY) -> u8 {
    match vk {
        VK_RMENU => 1,
        VK_SHIFT | VK_LSHIFT | VK_RSHIFT => 2,
        // On AltGr layouts (English (India) has one, for ₹) every Right Alt press comes with a
        // synthetic Left Ctrl: Ctrl must neither break nor make a tap.
        VK_CONTROL | VK_LCONTROL | VK_RCONTROL => 3,
        _ => 0,
    }
}

/// A "tap" is the modifier pressed and released alone (no other key in between), so Shift+A
/// or Right Alt+Tab never counts. Two taps of the same one within `TAP_GAP` fire.
#[derive(Default)]
struct Taps {
    /// The modifier held now, and whether it is still a clean tap.
    holding: u8,
    clean: bool,
    /// The previous clean tap.
    last: Option<(u8, std::time::Instant)>,
}

const TAP_GAP: std::time::Duration = std::time::Duration::from_millis(350);

impl Taps {
    /// Returns the modifier double-tapped by this key event, if any.
    fn key(&mut self, vk: VIRTUAL_KEY, is_down: bool, now: std::time::Instant) -> Option<u8> {
        let fam = tap_family(vk);
        if fam == 3 {
            return None; // Ctrl: invisible to tapping (AltGr's fake Ctrl)
        }
        if is_down {
            if fam == 0 || (self.holding != 0 && self.holding != fam) {
                // Another key: neither the held modifier nor the previous tap counts any more.
                self.clean = false;
                self.last = None;
            } else if self.holding != fam {
                self.holding = fam;
                self.clean = true;
            } // else: key repeat while held
            return None;
        }
        if fam == 0 || fam != self.holding {
            return None;
        }
        self.holding = 0;
        if !self.clean {
            return None;
        }
        if self.last.is_some_and(|(f, t)| f == fam && now - t <= TAP_GAP) {
            self.last = None;
            return Some(fam);
        }
        self.last = Some((fam, now));
        None
    }
}

static TAPS: std::sync::Mutex<Option<Taps>> = std::sync::Mutex::new(None);

fn double_tap(vk: VIRTUAL_KEY, is_down: bool) {
    if vk == VK_RMENU && is_down {
        // An Alt pressed and released alone opens the app's menu bar / ribbon KeyTips: a
        // synthesized no-op key while it's held makes the release not "alone".
        mask_modifier();
    }
    let hit = TAPS.lock().ok().and_then(|mut t| t.get_or_insert_with(Taps::default).key(vk, is_down, std::time::Instant::now()));
    match hit {
        Some(1) if on("notes") => event::post(Event::Hotkey(Hotkey::Notes)),
        Some(2) => event::post(Event::Hotkey(Hotkey::MicMute)),
        _ => {}
    }
}

/// Returns true to swallow the key.
fn handle_key(vk: VIRTUAL_KEY, is_down: bool) -> bool {
    double_tap(vk, is_down);
    let alt = down(VK_MENU) || down(VK_LMENU) || down(VK_RMENU);
    let win = down(VK_LWIN) || down(VK_RWIN);
    let shift = down(VK_SHIFT);
    let switching = SWITCHING.load(Ordering::Relaxed);

    // ── Alt+Tab session ──
    // Alt released somewhere we couldn't see (secure desktop, UAC, lock): end the session
    // instead of swallowing Tab/arrows/Enter system-wide.
    if switching && !alt {
        SWITCHING.store(false, Ordering::Relaxed);
        event::post(Event::Hotkey(Hotkey::AltTabCommit));
        return false;
    }
    if switching {
        if !is_down && (vk == VK_LMENU || vk == VK_RMENU || vk == VK_MENU) {
            SWITCHING.store(false, Ordering::Relaxed);
            event::post(Event::Hotkey(Hotkey::AltTabCommit));
            return false;
        }
        if is_down {
            let step = match vk {
                VK_TAB => Some(if shift { -1 } else { 1 }),
                VK_RIGHT | VK_DOWN => Some(1),
                VK_LEFT | VK_UP => Some(-1),
                _ => None,
            };
            if let Some(s) = step {
                event::post(Event::Hotkey(Hotkey::AltTabStep(s)));
                return true;
            }
            match vk {
                VK_ESCAPE => {
                    SWITCHING.store(false, Ordering::Relaxed);
                    event::post(Event::Hotkey(Hotkey::AltTabCancel));
                    return true;
                }
                VK_RETURN => {
                    SWITCHING.store(false, Ordering::Relaxed);
                    event::post(Event::Hotkey(Hotkey::AltTabCommit));
                    return true;
                }
                VK_W | VK_DELETE | VK_Q => {
                    event::post(Event::Hotkey(Hotkey::AltTabClose));
                    return true;
                }
                _ => {}
            }
        }
        if vk == VK_TAB {
            return true;
        }
    }

    if vk == VK_TAB {
        if is_down && alt && !win && ALT_TAB.load(Ordering::Relaxed) {
            mask_modifier();
            SWITCHING.store(true, Ordering::Relaxed);
            SWALLOW_TAB_UP.store(true, Ordering::Relaxed);
            event::post(Event::Hotkey(Hotkey::AltTabStart { shift }));
            return true;
        }
        if is_down && win && !alt && WIN_TAB.load(Ordering::Relaxed) {
            mask_modifier();
            SWALLOW_TAB_UP.store(true, Ordering::Relaxed);
            event::post(Event::Hotkey(Hotkey::WinTab));
            return true;
        }
        if !is_down && SWALLOW_TAB_UP.swap(false, Ordering::Relaxed) {
            return true;
        }
    }

    // Win+E → Lumi Files instead of Explorer.
    if vk == VK_E && win && !alt && WIN_E.load(Ordering::Relaxed) {
        if is_down {
            mask_modifier();
            event::post(Event::Timer(crate::plugins::files::host::TIMER_OPEN));
        }
        return true;
    }

    if vk == VK_SPACE {
        if is_down && win && !alt && WIN_SPACE.load(Ordering::Relaxed) {
            mask_modifier();
            SWALLOW_SPACE_UP.store(true, Ordering::Relaxed);
            event::post(Event::Hotkey(Hotkey::WinSpace));
            return true;
        }
        if !is_down && SWALLOW_SPACE_UP.swap(false, Ordering::Relaxed) {
            return true;
        }
    }

    // Win + Alt + arrows → LumiBar tiling for the focused window.
    if win && alt && !switching && on("tiling") {
        let dir = match vk {
            VK_LEFT => Some(0),
            VK_RIGHT => Some(1),
            VK_UP => Some(2),
            VK_DOWN => Some(3),
            _ => None,
        };
        if let Some(d) = dir {
            if is_down {
                mask_modifier();
                event::post(Event::Hotkey(Hotkey::Tile(d)));
            }
            return true;
        }
    }

    // Space while a dock preview is hovered → peek (hold to look, release to put back).
    if vk == VK_SPACE && !win && !alt {
        if is_down && PEEK_ARMED.load(Ordering::Relaxed) && crate::win::cursor_over(crate::win::hwnd_of(DOCK_HWND.load(Ordering::Relaxed))) {
            if !PEEKING.swap(true, Ordering::Relaxed) {
                event::post(Event::Hotkey(Hotkey::Peek(true)));
            }
            return true;
        }
        if !is_down && PEEKING.swap(false, Ordering::Relaxed) {
            event::post(Event::Hotkey(Hotkey::Peek(false)));
            return true;
        }
    }

    // Plain Print Screen → open the capture overlay once, via ms-screenclip:. Pressed directly,
    // Snipping Tool often left a second overlay up after the capture (measured: about half the
    // time, with or without LumiBar), so you had to select twice. Alt/Win+PrtSc stay Windows'.
    if vk == VK_SNAPSHOT && !win && !alt && PRTSC.load(Ordering::Relaxed) {
        if !is_down {
            PRTSC_HELD.store(false, Ordering::Relaxed);
        } else if !PRTSC_HELD.swap(true, Ordering::Relaxed) {
            event::run_on_ui(|| {
                crate::apps::launch("ms-screenclip:");
            });
        }
        return true;
    }

    // Win + Shift + T → copy text from a screen region.
    // Ctrl+Shift+Space: demo spotlight; Esc while it's on turns it off (Esc still reaches the app).
    let ctrl = down(VK_CONTROL);
    if vk == VK_SPACE && ctrl && shift && !alt && !win && on("spotlight") {
        if is_down {
            event::post(Event::Hotkey(Hotkey::Spotlight));
        }
        return true;
    }
    if vk == VK_ESCAPE && is_down && SPOTLIGHT.load(Ordering::Relaxed) {
        event::post(Event::Hotkey(Hotkey::Spotlight));
    }

    // Win+Shift+N: private notes card; Win+Shift+K: mic mute from anywhere.
    if ((vk == VK_N && on("notes")) || vk == VK_K) && win && shift && !alt {
        if is_down {
            mask_modifier();
            event::post(Event::Hotkey(if vk == VK_N { Hotkey::Notes } else { Hotkey::MicMute }));
        }
        return true;
    }

    // Win+Shift+W: WhatsApp, and back.
    if vk == VK_W && win && shift && !alt {
        if is_down {
            mask_modifier();
            event::post(Event::Hotkey(Hotkey::WhatsApp));
        }
        return true;
    }

    // Win+Shift+P: Google sign-in.
    if vk == VK_P && win && shift && !alt && on("signin") {
        if is_down {
            mask_modifier();
            event::post(Event::Hotkey(Hotkey::SignIn));
        }
        return true;
    }

    if vk == VK_T && win && shift && !alt && on("ocr") {
        if is_down {
            mask_modifier();
            event::post(Event::Hotkey(Hotkey::Ocr));
        }
        return true;
    }

    // Win + Shift + V → LumiBar clipboard history (plain Win + V stays Windows').
    if vk == VK_V && win && shift && !alt && on("clipboard") {
        if is_down {
            mask_modifier();
            event::post(Event::Hotkey(Hotkey::ClipboardHistory));
        }
        return true;
    }

    // Win + 1…9 → the n-th dock app (the hidden stock taskbar would otherwise get these).
    if win && !alt && (0x31..=0x39).contains(&vk.0) {
        if is_down {
            mask_modifier();
            event::post(Event::Hotkey(Hotkey::WinNumber((vk.0 - 0x31) as usize)));
        }
        return true;
    }

    if vk == VK_F4 && is_down && alt && !win && ALT_F4.load(Ordering::Relaxed) {
        unsafe {
            let fg = GetForegroundWindow();
            if !fg.is_invalid() && crate::shell::is_app_window(fg) {
                event::post(Event::Hotkey(Hotkey::AltF4(fg.0 as isize)));
                return true;
            }
        }
    }
    false
}

/// A drag (button held, moved 20 px or more) that has come within 48 px of the monitor's bottom.
pub(crate) fn drag_near_bottom(down: (i32, i32), now: (i32, i32), bottom: i32) -> bool {
    let moved = (now.0 - down.0).abs().max((now.1 - down.1).abs()) >= 20;
    moved && now.1 >= bottom - 48
}

/// Where the left button went down (x, y), while it's held; i64::MIN when it isn't.
static LDOWN: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(i64::MIN);
static EDGE_SENT: AtomicBool = AtomicBool::new(false);

/// A held-button drag reaching the bottom edge: tell the dock (once per drag), so a slid-away
/// dock rises to take a file the way an auto-hidden taskbar does.
unsafe fn edge_drag_check(s: &MSLLHOOKSTRUCT) {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    let d = LDOWN.load(Ordering::Relaxed);
    if d == i64::MIN || EDGE_SENT.load(Ordering::Relaxed) {
        return;
    }
    let down = ((d >> 32) as i32, d as i32);
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    if !GetMonitorInfoW(MonitorFromPoint(s.pt, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() {
        return;
    }
    if drag_near_bottom(down, (s.pt.x, s.pt.y), mi.rcMonitor.bottom) {
        EDGE_SENT.store(true, Ordering::Relaxed);
        event::post(Event::EdgeDrag { x: s.pt.x });
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let m = wp.0 as u32;
        if m == WM_MOUSEMOVE {
            edge_drag_check(&*(lp.0 as *const MSLLHOOKSTRUCT));
        }
        if m == WM_LBUTTONDOWN {
            let s = &*(lp.0 as *const MSLLHOOKSTRUCT);
            LDOWN.store(((s.pt.x as i64) << 32) | (s.pt.y as u32 as i64), Ordering::Relaxed);
            EDGE_SENT.store(false, Ordering::Relaxed);
        }
        if m == WM_LBUTTONUP {
            LDOWN.store(i64::MIN, Ordering::Relaxed);
        }
        if m == WM_MOUSEMOVE && CORNERS.load(Ordering::Relaxed) {
            corner_check(&*(lp.0 as *const MSLLHOOKSTRUCT));
        }
        if m == WM_LBUTTONDOWN || m == WM_RBUTTONDOWN {
            // A click moves the caret: whatever was typed before no longer leads up to it.
            TYPED.with(|t| t.borrow_mut().reset());
            let s = &*(lp.0 as *const MSLLHOOKSTRUCT);
            event::post(Event::GlobalClick { x: s.pt.x, y: s.pt.y, right: m == WM_RBUTTONDOWN });
        }
        if m == WM_LBUTTONUP {
            let s = &*(lp.0 as *const MSLLHOOKSTRUCT);
            event::post(Event::GlobalUp { x: s.pt.x, y: s.pt.y });
        }
    }
    CallNextHookEx(None, code, wp, lp)
}

/// Post Corner(n) once when the pointer reaches a corner of the monitor it's on (re-arms
/// after leaving). Cheap: only touches monitor info when the pointer is at a screen edge.
unsafe fn corner_check(s: &MSLLHOOKSTRUCT) {
    use std::sync::atomic::AtomicI32;
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    static LAST: AtomicI32 = AtomicI32::new(-1);
    let p = s.pt;
    let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
    let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
    let (vw, vh) = (GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN));
    let near_edge = p.x <= vx + 1 || p.y <= vy + 1 || p.x >= vx + vw - 2 || p.y >= vy + vh - 2;
    let mut hit = -1;
    if near_edge {
        let hm = MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(hm, &mut mi).as_bool() {
            let r = mi.rcMonitor;
            let (l, t, rr, b) = (p.x <= r.left + 1, p.y <= r.top + 1, p.x >= r.right - 2, p.y >= r.bottom - 2);
            hit = match (l, t, rr, b) {
                (true, true, _, _) => 0,
                (_, true, true, _) => 1,
                (true, _, _, true) => 2,
                (_, _, true, true) => 3,
                _ => -1,
            };
        }
    }
    if LAST.swap(hit, Ordering::Relaxed) != hit && hit >= 0 {
        event::post(Event::Hotkey(Hotkey::Corner(hit as u8)));
    }
}

pub fn start() {
    std::thread::Builder::new()
        .name("lumibar-input".into())
        .spawn(|| unsafe {
            let _kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_proc), None, 0);
            let _ms = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .expect("input thread");
}

pub fn apply_settings(s: &crate::theme::Settings) {
    ALT_TAB.store(s.replace_alt_tab, Ordering::Relaxed);
    WIN_TAB.store(s.replace_task_view, Ordering::Relaxed);
    ALT_F4.store(s.window_animations, Ordering::Relaxed);
    PRTSC.store(s.prtsc_capture, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_drag_near_the_bottom_summons_the_dock() {
        use super::drag_near_bottom as near;
        // (pressed at, now at, monitor bottom)
        assert!(near((500, 300), (520, 1060), 1080), "dragging down to the bottom");
        assert!(!near((500, 300), (520, 900), 1080), "still far from it");
        assert!(!near((500, 1070), (505, 1072), 1080), "a click near the bottom isn't a drag");
        assert!(near((500, 1070), (560, 1075), 1080), "a drag along the bottom is");
    }

    use super::*;
    use std::time::{Duration, Instant};

    fn tap(t: &mut Taps, vk: VIRTUAL_KEY, at: Instant) -> Option<u8> {
        t.key(vk, true, at);
        t.key(vk, false, at + Duration::from_millis(60))
    }

    #[test]
    fn double_tap_right_alt_and_shift() {
        let t0 = Instant::now();
        let mut t = Taps::default();
        assert_eq!(tap(&mut t, VK_RMENU, t0), None);
        assert_eq!(tap(&mut t, VK_RMENU, t0 + Duration::from_millis(200)), Some(1));
        // AltGr layouts: Right Alt arrives wrapped in a synthetic Left Ctrl; it still counts.
        let mut t = Taps::default();
        for k in 0..2u64 {
            let at = t0 + Duration::from_millis(150 * k);
            t.key(VK_LCONTROL, true, at);
            t.key(VK_RMENU, true, at);
            t.key(VK_LCONTROL, false, at);
            let r = t.key(VK_RMENU, false, at + Duration::from_millis(40));
            assert_eq!(r, if k == 1 { Some(1) } else { None });
        }
        // Ctrl and left Alt never open notes any more.
        let mut t = Taps::default();
        tap(&mut t, VK_LCONTROL, t0);
        assert_eq!(tap(&mut t, VK_LCONTROL, t0 + Duration::from_millis(150)), None);
        tap(&mut t, VK_LMENU, t0);
        assert_eq!(tap(&mut t, VK_LMENU, t0 + Duration::from_millis(150)), None);
        let mut t = Taps::default();
        assert_eq!(tap(&mut t, VK_LSHIFT, t0), None);
        assert_eq!(tap(&mut t, VK_LSHIFT, t0 + Duration::from_millis(250)), Some(2));
    }

    #[test]
    fn typing_never_counts() {
        let t0 = Instant::now();
        let mut t = Taps::default();
        // Right Alt + a key (AltGr characters), then Right Alt: a chord is not a tap.
        t.key(VK_RMENU, true, t0);
        t.key(VK_C, true, t0);
        t.key(VK_C, false, t0);
        assert_eq!(t.key(VK_RMENU, false, t0), None);
        assert_eq!(tap(&mut t, VK_RMENU, t0 + Duration::from_millis(100)), None);
        // Shift, a letter, Shift: the letter in between cancels.
        let mut t = Taps::default();
        tap(&mut t, VK_LSHIFT, t0);
        t.key(VK_A, true, t0);
        t.key(VK_A, false, t0);
        assert_eq!(tap(&mut t, VK_LSHIFT, t0 + Duration::from_millis(150)), None);
        // Too slow.
        let mut t = Taps::default();
        tap(&mut t, VK_RMENU, t0);
        assert_eq!(tap(&mut t, VK_RMENU, t0 + Duration::from_millis(900)), None);
        // Right Alt then Shift is not a double tap of either.
        let mut t = Taps::default();
        tap(&mut t, VK_RMENU, t0);
        assert_eq!(tap(&mut t, VK_LSHIFT, t0 + Duration::from_millis(100)), None);
    }
}
