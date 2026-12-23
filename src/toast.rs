//! A glass card that drops in at the top-center of the screen: its own small topmost window,
//! so it shows over maximized apps and fullscreen video (where the dock and island are hidden).
//! Used by eye-care breaks and the battery and background-app guards. Clicks arrive as
//! Event::Mouse for `id()`; pass them to `mouse()` for content with buttons (and `tick()` it).

use windows::core::Interface;
use windows::Foundation::TimeSpan;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::UI::Composition::{ContainerVisual, Desktop::DesktopWindowTarget, Visual};

use crate::event::MouseEv;
use crate::gfx::*;
use crate::motion::Rect;
use crate::ui::{Glass, View};
use crate::win;

pub struct Toast {
    id: u32,
    hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    glass: Glass,
    content: Option<Box<dyn View>>,
    /// Where the content sits in the window (px).
    offset: (f32, f32),
    /// A mouse button was down at the last `clicked_outside` poll.
    was_down: bool,
}

impl Toast {
    pub fn new() -> windows::core::Result<Toast> {
        let id = win::new_id();
        let hwnd = win::create(win::WinCfg { id, ..Default::default() }, "LumiBar Toast")?;
        let interop: ICompositorDesktopInterop = comp().cast()?;
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root = container();
        target.SetRoot(&root)?;
        let glass = Glass::new(true, s(24.0));
        add(&root, &glass.root);
        Ok(Toast { id, hwnd, _target: target, root, glass, content: None, offset: (0.0, 0.0), was_down: false })
    }

    /// Poll (a few times a second while shown): a mouse button just went down somewhere
    /// outside the card. Cards that should close on an outside click call this from a timer.
    pub fn clicked_outside(&mut self) -> bool {
        use windows::Win32::Foundation::{POINT, RECT};
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
        use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowRect};
        let down = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 || GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0 };
        let fresh = down && !self.was_down;
        self.was_down = down;
        if !fresh || !self.visible() {
            return false;
        }
        let (mut p, mut r) = (POINT::default(), RECT::default());
        unsafe {
            if GetCursorPos(&mut p).is_err() || GetWindowRect(self.hwnd, &mut r).is_err() {
                return false;
            }
        }
        // The window has a shadow margin around the glass: count it as inside.
        !(p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom)
    }

    /// The window id clicks are reported with.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// The card's own window (e.g. to keep it out of screen captures).
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn visible(&self) -> bool {
        self.content.is_some()
    }

    /// Forward a window mouse event to the content (content-local coordinates).
    pub fn mouse(&mut self, ev: MouseEv) -> bool {
        let (ox, oy) = self.offset;
        self.content.as_mut().is_some_and(|c| c.mouse(ev.local(ox, oy)))
    }

    /// Forward a key / typed character to the content (when the card has keyboard focus).
    pub fn key(&mut self, vk: u32, down: bool) -> bool {
        self.content.as_mut().is_some_and(|c| c.key(vk, down))
    }
    pub fn char(&mut self, ch: char) -> bool {
        self.content.as_mut().is_some_and(|c| c.char(ch))
    }

    /// Advance the content's animations (button hover/press springs).
    pub fn tick(&mut self, dt: f64) -> bool {
        self.content.as_mut().is_some_and(|c| c.tick(dt))
    }

    pub fn show(&mut self, n: Box<dyn View>) {
        self.show_with_radius(n, None);
    }

    /// `show` with a fixed corner radius (px) instead of a pill — for tall cards.
    pub fn show_with_radius(&mut self, n: Box<dyn View>, radius: Option<f32>) {
        let (cw, ch) = n.size();
        let (padx, pady, m) = (s(18.0), s(12.0), s(28.0)); // m: room for the shadow
        let (w, h) = (cw + padx * 2.0, ch + pady * 2.0);
        if let Some(old) = self.content.take() {
            remove(&self.root, &old.root());
        }
        let v = n.root();
        let _ = v.SetOffset(v3(m + padx, m + pady));
        self.offset = (m + padx, m + pady);
        add(&self.root, &v);
        self.glass.apply_theme();
        self.glass.set(Rect::new(m as f64, m as f64, w as f64, h as f64), radius.unwrap_or(h / 2.0) as f64);
        self.content = Some(n);
        let fg = win::hwnd_of(crate::shell::foreground());
        let mon = win::monitor_of(fg).rect;
        let (ww, wh) = (w + m * 2.0, h + m * 2.0);
        win::place(self.hwnd, (mon.x + (mon.w - ww as f64) / 2.0) as i32, (mon.y + sd(14.0) - m as f64) as i32, ww as i32, wh as i32);
        // Drop in: slide down a little and fade (compositor only).
        let v: Visual = self.root.vis();
        if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
            let _ = a.InsertKeyFrame(0.0, 0.0);
            let _ = a.InsertKeyFrame(1.0, 1.0);
            let _ = a.SetDuration(TimeSpan { Duration: 4_500_000 });
            let _ = v.StartAnimation(&"Opacity".into(), &a);
        }
        if let Ok(a) = comp().CreateVector3KeyFrameAnimation() {
            let _ = a.InsertKeyFrame(0.0, v3(0.0, -s(14.0)));
            let _ = a.InsertKeyFrame(1.0, v3(0.0, 0.0));
            let _ = a.SetDuration(TimeSpan { Duration: 5_000_000 });
            let _ = v.StartAnimation(&"Offset".into(), &a);
        }
        win::show(self.hwnd, true);
    }

    pub fn hide(&mut self) {
        win::show(self.hwnd, false);
        if let Some(old) = self.content.take() {
            remove(&self.root, &old.root());
        }
    }
}
