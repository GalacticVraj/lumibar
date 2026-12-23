//! Demo spotlight: Ctrl+Shift+Space dims the screen except a soft glowing circle that follows the
//! cursor, so people watching a screen share see exactly what you point at. The overlay is
//! click-through (the app under it keeps working) and visible in shares on purpose. Esc or the
//! hotkey again turns it off. Zooming in is left to Windows Magnifier (Win+Plus / Win+Esc).

use std::sync::atomic::Ordering;

use windows::core::Interface;
use windows::Foundation::TimeSpan;
use windows::Win32::Foundation::{COLORREF, HWND, POINT};
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowLongPtrW, SetLayeredWindowAttributes, SetWindowLongPtrW, GWL_EXSTYLE, LWA_ALPHA, WS_EX_LAYERED, WS_EX_TRANSPARENT};
use windows::UI::Composition::{CompositionMappingMode, CompositionRadialGradientBrush, ContainerVisual, Desktop::DesktopWindowTarget, SpriteVisual};

use super::Plugin;
use crate::event::{Event, Hotkey};
use crate::gfx::*;
use crate::motion::Rect;
use crate::theme::palette;
use crate::win;

// ponytail: one fixed circle size and dim level; add wheel-to-resize if it's ever asked for.
const RADIUS: f64 = 170.0;
const DIM: f64 = 0.62;
/// Fraction of the remaining distance to the cursor covered per frame (smooth, not laggy).
const FOLLOW: f32 = 0.45;

/// Eases the circle toward the cursor; snaps when within half a pixel.
fn ease(from: (f32, f32), to: (f32, f32)) -> (f32, f32) {
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    if dx.abs() < 0.5 && dy.abs() < 0.5 {
        to
    } else {
        (from.0 + dx * FOLLOW, from.1 + dy * FOLLOW)
    }
}

struct Spot {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    shade: SpriteVisual,
    brush: CompositionRadialGradientBrush,
    mon: Rect,
    pos: (f32, f32),
}

impl Spot {
    fn new() -> windows::core::Result<Spot> {
        let hwnd = win::create(win::WinCfg { id: win::new_id(), ..Default::default() }, "LumiBar Spotlight")?;
        unsafe {
            // Click-through: every click and key goes to the app being demoed.
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize);
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        }
        let interop: ICompositorDesktopInterop = comp().cast()?;
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root = container();
        target.SetRoot(&root)?;
        let brush = comp().CreateRadialGradientBrush()?;
        brush.SetMappingMode(CompositionMappingMode::Absolute)?;
        let r = s(RADIUS);
        brush.SetEllipseRadius(v2(r, r))?;
        let ring = vivid(palette().accent);
        let black = rgba(0, 0, 0, 255);
        let stops = brush.ColorStops()?;
        // Clear centre, a soft accent rim, then the dim (clamped beyond the radius).
        for (o, c) in [(0.0, with_alpha(black, 0.0)), (0.78, with_alpha(black, 0.0)), (0.88, with_alpha(ring, 0.28)), (1.0, with_alpha(black, DIM))] {
            stops.Append(&comp().CreateColorGradientStopWithOffsetAndColor(o, c)?)?;
        }
        let shade = sprite();
        shade.SetBrush(&brush)?;
        add(&root, &shade);
        Ok(Spot { hwnd, _target: target, root, shade, brush, mon: Rect::default(), pos: (0.0, 0.0) })
    }

    fn cursor() -> (i32, i32) {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        (p.x, p.y)
    }

    /// Cover the monitor the cursor is on.
    fn cover(&mut self, x: i32, y: i32) {
        self.mon = win::monitor_at(x, y).rect;
        let m = self.mon;
        win::place(self.hwnd, m.x as i32, m.y as i32, m.w as i32, m.h as i32);
        self.shade.size(m.w as f32, m.h as f32);
    }

    fn show(&mut self) {
        let (x, y) = Spot::cursor();
        self.cover(x, y);
        self.pos = ((x as f64 - self.mon.x) as f32, (y as f64 - self.mon.y) as f32);
        let _ = self.brush.SetEllipseCenter(v2(self.pos.0, self.pos.1));
        if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
            let _ = a.InsertKeyFrame(0.0, 0.0);
            let _ = a.InsertKeyFrame(1.0, 1.0);
            let _ = a.SetDuration(TimeSpan { Duration: 2_500_000 });
            let _ = self.root.vis().StartAnimation(&"Opacity".into(), &a);
        }
        win::show(self.hwnd, true);
    }

    fn hide(&self) {
        win::show(self.hwnd, false);
    }

    /// One frame: follow the cursor (and hop monitors with it).
    fn follow(&mut self) {
        let (x, y) = Spot::cursor();
        if !self.mon.contains(x as f64, y as f64) {
            self.cover(x, y);
        }
        let to = ((x as f64 - self.mon.x) as f32, (y as f64 - self.mon.y) as f32);
        self.pos = ease(self.pos, to);
        let _ = self.brush.SetEllipseCenter(v2(self.pos.0, self.pos.1));
    }
}

#[derive(Default)]
struct Spotlight {
    spot: Option<Spot>,
    on: bool,
}

impl Spotlight {
    fn set(&mut self, on: bool) {
        self.on = on;
        crate::input::SPOTLIGHT.store(on, Ordering::Relaxed);
        if on {
            if self.spot.is_none() {
                self.spot = Spot::new().ok();
            }
            if let Some(s) = &mut self.spot {
                s.show();
            }
            crate::motion::request_frame();
        } else if let Some(s) = &self.spot {
            s.hide();
        }
    }
}

impl Plugin for Spotlight {
    fn name(&self) -> &'static str {
        "spotlight"
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Hotkey(Hotkey::Spotlight) => self.set(!self.on),
            _ => {}
        }
    }

    fn tick(&mut self, _dt: f64) -> bool {
        if let (true, Some(s)) = (self.on, &mut self.spot) {
            s.follow();
        }
        self.on
    }

    fn shutdown(&mut self) {
        if self.on {
            self.set(false);
        }
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Spotlight::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn circle_glides_to_the_cursor() {
        let mut p = (0.0, 0.0);
        for _ in 0..30 {
            p = ease(p, (400.0, 300.0));
        }
        assert_eq!(p, (400.0, 300.0)); // arrives exactly, doesn't creep forever
        let q = ease((0.0, 0.0), (100.0, 0.0));
        assert!(q.0 > 30.0 && q.0 < 100.0); // moves most of the way at once, not a jump
    }
}
