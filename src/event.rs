//! Event bus. Window procedures, hook threads, WinRT callbacks and plugins never touch app
//! state directly: they post events, and the UI thread drains them with exclusive access.
//! This removes all re-entrancy hazards of Win32 callbacks.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Mutex;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

pub const WM_WAKE: u32 = WM_APP + 1;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Btn {
    Left,
    Right,
    Middle,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MouseKind {
    Move,
    Down(Btn),
    Up(Btn),
    /// Wheel delta in notches (positive = away from user).
    Wheel(f32),
    Leave,
}

/// Mouse event in window-client physical pixels (or view-local px once routed).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MouseEv {
    pub kind: MouseKind,
    pub x: f32,
    pub y: f32,
}
impl MouseEv {
    pub fn local(&self, ox: f32, oy: f32) -> MouseEv {
        MouseEv { kind: self.kind, x: self.x - ox, y: self.y - oy }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hotkey {
    /// Win + Space → LumiBar search.
    WinSpace,
    /// Win + Tab → LumiBar task view.
    WinTab,
    /// Alt + Tab pressed (first Tab). `shift` = Alt+Shift+Tab.
    AltTabStart { shift: bool },
    /// Further Tab / arrow presses while Alt held: +1 / -1.
    AltTabStep(i32),
    /// Alt released → switch to selection.
    AltTabCommit,
    /// Esc while switching.
    AltTabCancel,
    /// W / Delete while switching → close selected window.
    AltTabClose,
    /// Alt+F4 on a window (hwnd); the app snapshots then closes it with an animation.
    AltF4(isize),
    /// Win + 1…9: open / switch to the n-th dock app (0-based).
    WinNumber(usize),
    /// Win + Shift + V: LumiBar clipboard history.
    ClipboardHistory,
    /// Win + Shift + T: copy text from a screen region (OCR).
    Ocr,
    /// Space pressed / released while a dock preview is hovered (peek at that window).
    Peek(bool),
    /// The pointer was pushed into a screen corner: 0 top-left, 1 top-right, 2 bottom-left, 3 bottom-right.
    Corner(u8),
    /// A text-snippet trigger was just typed: index into the published trigger list.
    Snippet(u16),
    /// Win + Alt + arrow: tile the focused window. 0 left, 1 right, 2 up (maximize), 3 down (centre).
    Tile(u8),
    /// A magic word was just typed: index into `plugins::fun::MAGIC_WORDS`.
    Magic(u8),
    /// Win + Shift + N: show / hide the private notes card (hidden from screen share).
    Notes,
    /// Win + Shift + K: mute / unmute the microphone from anywhere (calls).
    MicMute,
    /// Ctrl + Shift + Space: demo spotlight on / off (Esc also turns it off).
    Spotlight,
    /// Show the meeting-keys card (a call started, or "meeting keys" in search).
    MeetKeys,
    /// Win + Shift + W: jump to WhatsApp (Web or the app), and back again.
    WhatsApp,
    /// Win + Shift + P: sign in to your Google account with a fingerprint.
    SignIn,
}

/// Three-finger touchpad swipe. Distances are fractions of the touchpad size,
/// velocities are touchpad-sizes per second. +x = right, +y = down.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gesture {
    Start,
    Move { dx: f64, dy: f64 },
    End { dx: f64, dy: f64, vx: f64, vy: f64 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ShellEv {
    Foreground(isize),
    MinimizeStart(isize),
    MinimizeEnd(isize),
    /// A top-level window was shown (may or may not be an app window).
    Shown(isize),
    /// A top-level window was destroyed or hidden.
    Gone(isize),
    Title(isize),
    /// Window list changed (debounced refresh request).
    Refresh,
    /// The focused window moved/resized (e.g. entered or left fullscreen).
    Location(isize),
}

/// Requests for window/app actions; the app executes them with lifecycle animations.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Activate(isize),
    Minimize(isize),
    Restore(isize),
    Close(isize),
    /// Launch a target (.lnk / .exe path / "shell:AppsFolder\\AUMID" / file / folder / URL).
    /// `from` = screen px rect the launch animation grows from.
    Launch { target: String, from: Option<(f64, f64, f64, f64)> },
    OpenSettings,
    /// Reopen and rearrange a saved workspace by name (handled by the focus plugin).
    RestoreWorkspace(String),
    Quit,
    /// Quit and start again (settings → Restart LumiBar).
    Restart,
}

pub enum Event {
    Mouse { win: u32, ev: MouseEv },
    Key { win: u32, vk: u32, down: bool },
    Char { win: u32, ch: char },
    Activate { win: u32, active: bool },
    /// WM_CLOSE on a normal (non-tool) window, e.g. Settings: hide it.
    Close { win: u32 },
    Timer(usize),
    /// Display / DPI / work area changed.
    Display,
    Clipboard,
    Hotkey(Hotkey),
    /// Global mouse button press anywhere on screen (screen px).
    GlobalClick { x: i32, y: i32, right: bool },
    /// Left button released anywhere on screen (screen px).
    GlobalUp { x: i32, y: i32 },
    /// A key was pressed while the dock was summoned over an app.
    Typing,
    /// A file drag over the dock (phase: dnd::ENTER / OVER / LEAVE / DROP; screen px).
    Drag { phase: u8, x: i32, y: i32 },
    /// A held-button drag came near the bottom edge of a monitor (screen px): a slid-away dock rises.
    EdgeDrag { x: i32 },
    Gesture(Gesture),
    Shell(ShellEv),
    Action(Action),
    ThemeChanged,
    /// Run a closure on the UI thread (for async completions from worker threads).
    Run(Box<dyn FnOnce() + Send>),
    /// A Claude Code hook forwarded by `LumiBar --claude` (plugins::claude wire format).
    Claude(String),
}

static QUEUE: Mutex<VecDeque<Event>> = Mutex::new(VecDeque::new());
static WAKE: AtomicIsize = AtomicIsize::new(0);

pub fn set_wake_window(h: HWND) {
    WAKE.store(h.0 as isize, Ordering::Release);
}

pub fn wake() {
    let h = WAKE.load(Ordering::Acquire);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(HWND(h as *mut _), WM_WAKE, WPARAM(0), LPARAM(0));
        }
    }
}

/// Post from any thread.
pub fn post(e: Event) {
    let was_empty = {
        let mut q = QUEUE.lock().unwrap();
        // Coalesce consecutive mouse moves: only the latest position matters.
        if let Event::Mouse { win, ev } = &e {
            if ev.kind == MouseKind::Move {
                if let Some(Event::Mouse { win: w2, ev: e2 }) = q.back_mut() {
                    if *w2 == *win && e2.kind == MouseKind::Move {
                        *e2 = *ev;
                        return;
                    }
                }
            }
        }
        let empty = q.is_empty();
        q.push_back(e);
        empty
    };
    if was_empty {
        wake();
    }
}

pub fn action(a: Action) {
    post(Event::Action(a));
}

/// Run `f` on the UI thread.
pub fn run_on_ui(f: impl FnOnce() + Send + 'static) {
    post(Event::Run(Box::new(f)));
}

pub fn pop() -> Option<Event> {
    QUEUE.lock().unwrap().pop_front()
}
