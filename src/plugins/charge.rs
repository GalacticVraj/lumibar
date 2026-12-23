//! Plug-in shock: the moment the charger goes in, an electric flash at the bottom centre of
//! the screen bursts into shock rings that race out along the edge and fade. One shot
//! (~1.3 s), animated entirely by the compositor in a click-through window that is hidden
//! the rest of the time — nothing runs while you work.

use windows::core::Interface;
use windows::Foundation::TimeSpan;
use windows::Win32::Foundation::{COLORREF, HWND};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::Shell::SHQueryUserNotificationState;
use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, SetLayeredWindowAttributes, SetWindowLongPtrW, GWL_EXSTYLE, LWA_ALPHA, WS_EX_LAYERED, WS_EX_TRANSPARENT};
use windows::UI::Composition::{CompositionEasingFunction, ContainerVisual, Desktop::DesktopWindowTarget, Visual};
use windows::UI::Color;

use super::Plugin;
use crate::event::Event;
use crate::gfx::*;
use crate::win;

/// Posted by the window procedure on WM_POWERBROADCAST / PBT_APMPOWERSTATUSCHANGE.
pub const TIMER_POWER: usize = 0xC4A7;
/// Same message with lParam "NX": play the shock now (for trying it out).
pub const TIMER_PREVIEW: usize = 0xC4A8;
const TIMER_HIDE: usize = 0xC4A6;
/// Backstop for the broadcast (it doesn't reach every window on every PC): check each second.
const TIMER_POLL: usize = 0xC4A9;
const MS: i64 = 1700;

struct Charge {
    on_ac: Option<bool>,
    fx: Option<Shock>,
}

struct Shock {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
}

/// (on AC, battery %) — None on a PC without a battery.
pub(super) fn power() -> Option<(bool, u8)> {
    let mut s = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut s).ok()? };
    if s.BatteryFlag & 128 != 0 || s.ACLineStatus == 255 {
        return None;
    }
    Some((s.ACLineStatus == 1, s.BatteryLifePercent.min(100)))
}

/// A game, video or presentation owns the screen: stay out of it. (Not QUNS_BUSY — Windows
/// leaves that on with nothing fullscreen.)
fn busy() -> bool {
    crate::shell::foreground_fullscreen() || matches!(unsafe { SHQueryUserNotificationState() }, Ok(q) if q.0 == 3 || q.0 == 4)
}

fn ms(v: i64) -> TimeSpan {
    TimeSpan { Duration: v * 10_000 }
}

fn ease_out() -> Option<CompositionEasingFunction> {
    comp().CreateCubicBezierEasingFunction(v2(0.12, 0.9), v2(0.25, 1.0)).ok().and_then(|e| e.cast().ok())
}

fn opacity_keys(v: &Visual, keys: &[(f32, f32)], dur: i64, delay: i64) {
    if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
        for &(t, o) in keys {
            let _ = a.InsertKeyFrame(t, o);
        }
        let _ = a.SetDuration(ms(dur));
        let _ = a.SetDelayTime(ms(delay));
        let _ = v.StartAnimation(&"Opacity".into(), &a);
    }
}

/// Grow from `from` (x, y scale) to full size about the visual's centre point.
fn grow(v: &Visual, from: (f32, f32), dur: i64, delay: i64) {
    if let Ok(a) = comp().CreateVector3KeyFrameAnimation() {
        let _ = a.InsertKeyFrame(0.0, v3(from.0, from.1));
        match ease_out() {
            Some(e) => {
                let _ = a.InsertKeyFrameWithEasingFunction(1.0, v3(1.0, 1.0), &e);
            }
            None => {
                let _ = a.InsertKeyFrame(1.0, v3(1.0, 1.0));
            }
        }
        let _ = a.SetDuration(ms(dur));
        let _ = a.SetDelayTime(ms(delay));
        let _ = v.StartAnimation(&"Scale".into(), &a);
    }
}

pub(super) fn radial(stops: &[(f32, Color)]) -> Option<windows::UI::Composition::CompositionRadialGradientBrush> {
    let b = comp().CreateRadialGradientBrush().ok()?;
    let s = b.ColorStops().ok()?;
    for &(o, c) in stops {
        let _ = s.Append(&comp().CreateColorGradientStopWithOffsetAndColor(o, c).ok()?);
    }
    Some(b)
}

fn linear(stops: &[(f32, Color)], vertical: bool) -> Option<windows::UI::Composition::CompositionLinearGradientBrush> {
    let b = comp().CreateLinearGradientBrush().ok()?;
    if vertical {
        let _ = b.SetStartPoint(v2(0.0, 1.0));
        let _ = b.SetEndPoint(v2(0.0, 0.0));
    }
    let s = b.ColorStops().ok()?;
    for &(o, c) in stops {
        let _ = s.Append(&comp().CreateColorGradientStopWithOffsetAndColor(o, c).ok()?);
    }
    Some(b)
}

impl Shock {
    fn new() -> windows::core::Result<Shock> {
        let hwnd = win::create(win::WinCfg { id: win::new_id(), ..Default::default() }, "LumiBar Charge")?;
        unsafe {
            // Clicks fall straight through to whatever is underneath.
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize);
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        }
        let interop: ICompositorDesktopInterop = comp().cast()?;
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root = container();
        target.SetRoot(&root)?;
        Ok(Shock { hwnd, _target: target, root })
    }

    fn play(&self, percent: u8) {
        let mon = win::primary_monitor();
        let (w, h) = (mon.rect.w as f32, s(340.0));
        if let Ok(c) = self.root.Children() {
            let _ = c.RemoveAll();
        }
        let white = rgba(255, 255, 255, 255);
        // Electric cyan → blue → green; warm amber when the battery was low.
        let cols = if percent < 20 { [rgba(255, 184, 0, 255), rgba(255, 122, 40, 255), rgba(255, 220, 110, 255)] } else { [rgba(0, 229, 255, 255), rgba(70, 140, 255, 255), rgba(60, 240, 150, 255)] };
        let (ox, oy) = (w / 2.0, h);

        // Shock rings: flattened ellipses centred on the bottom edge, racing outwards.
        // Two waves of three rings: the first burst, then a softer echo.
        for k in 0..6 {
            let (i, echo) = (k % 3, k >= 3);
            let c = cols[i];
            let a = if echo { 0.55 } else { 0.85 };
            let Some(b) = radial(&[(0.0, with_alpha(c, 0.0)), (0.8, with_alpha(c, 0.0)), (0.9, with_alpha(c, a * 0.7)), (0.95, with_alpha(if i == 0 { white } else { c }, a)), (1.0, with_alpha(c, 0.0))]) else { continue };
            let (rw, rh) = (w * (1.3 - i as f32 * 0.1), h * (1.5 - i as f32 * 0.2));
            let r = sprite();
            let _ = r.SetBrush(&b);
            r.frame(ox - rw / 2.0, oy - rh / 2.0, rw, rh);
            r.opacity(0.0);
            let v: Visual = r.vis();
            let _ = v.SetCenterPoint(v3(rw / 2.0, rh / 2.0));
            let delay = i as i64 * 120 + if echo { 520 } else { 0 };
            grow(&v, (0.02, 0.02), 1150, delay);
            opacity_keys(&v, &[(0.0, 0.0), (0.05, 1.0), (0.5, 0.75), (1.0, 0.0)], 1150, delay);
            add(&self.root, &r);
        }

        // Edge: a soft bloom and a bright line sweep from the centre to both corners.
        for (bh, a) in [(s(90.0), 0.6), (s(3.5), 1.0)] {
            let c = cols[0];
            let l = sprite();
            if bh > s(10.0) {
                // Bloom: an oval centred on the bottom edge, soft on every side.
                let Some(brush) = radial(&[(0.0, with_alpha(c, a)), (0.6, with_alpha(c, a * 0.35)), (1.0, with_alpha(c, 0.0))]) else { continue };
                let _ = l.SetBrush(&brush);
                l.frame(0.0, h - bh, w, bh * 2.0);
            } else {
                let Some(brush) = linear(&[(0.0, with_alpha(c, 0.0)), (0.3, with_alpha(c, a)), (0.5, white), (0.7, with_alpha(c, a)), (1.0, with_alpha(c, 0.0))], false) else { continue };
                let _ = l.SetBrush(&brush);
                l.frame(0.0, h - bh, w, bh);
            }
            l.opacity(0.0);
            let v: Visual = l.vis();
            let _ = v.SetCenterPoint(v3(w / 2.0, bh));
            grow(&v, (0.0, 1.0), 650, 40);
            opacity_keys(&v, &[(0.0, 0.0), (0.08, 1.0), (0.6, 0.8), (1.0, 0.0)], MS - 80, 40);
            add(&self.root, &l);
        }

        // The spark: a white-hot flash that flickers like an arc, then blooms out.
        if let Some(b) = radial(&[(0.0, white), (0.22, with_alpha(cols[0], 0.95)), (0.55, with_alpha(cols[1], 0.35)), (1.0, with_alpha(cols[1], 0.0))]) {
            let (fw, fh) = (s(760.0), s(420.0));
            let f = sprite();
            let _ = f.SetBrush(&b);
            f.frame(ox - fw / 2.0, oy - fh / 2.0, fw, fh);
            f.opacity(0.0);
            let v: Visual = f.vis();
            let _ = v.SetCenterPoint(v3(fw / 2.0, fh / 2.0));
            grow(&v, (0.25, 0.25), 520, 0);
            opacity_keys(&v, &[(0.0, 0.0), (0.04, 1.0), (0.08, 0.25), (0.13, 1.0), (0.18, 0.4), (0.24, 1.0), (0.45, 0.85), (1.0, 0.0)], 1000, 0);
            add(&self.root, &f);
        }

        win::place(self.hwnd, mon.rect.x as i32, (mon.rect.y + mon.rect.h - h as f64) as i32, w as i32, h as i32);
        win::show(self.hwnd, true);
        win::set_timer(TIMER_HIDE, (MS + 150) as u32);
    }

    fn hide(&self) {
        win::show(self.hwnd, false);
        if let Ok(c) = self.root.Children() {
            let _ = c.RemoveAll();
        }
    }
}

impl Plugin for Charge {
    fn name(&self) -> &'static str {
        "charge"
    }

    fn init(&mut self) {
        self.on_ac = power().map(|(ac, _)| ac);
        if self.on_ac.is_some() {
            win::set_timer(TIMER_POLL, 1000);
        }
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Timer(TIMER_POWER | TIMER_POLL) => {
                let Some((ac, pct)) = power() else { return };
                let plugged = self.on_ac == Some(false) && ac;
                self.on_ac = Some(ac);
                if plugged && !busy() {
                    self.play(pct);
                }
            }
            Event::Timer(TIMER_PREVIEW) => {
                let pct = power().map_or(80, |(_, p)| p);
                self.play(pct);
            }
            Event::Timer(TIMER_HIDE) => {
                win::kill_timer(TIMER_HIDE);
                if let Some(fx) = &self.fx {
                    fx.hide();
                }
            }
            _ => {}
        }
    }
}

impl Charge {
    fn play(&mut self, pct: u8) {
        if self.fx.is_none() {
            self.fx = Shock::new().ok();
        }
        if let Some(fx) = &self.fx {
            fx.play(pct);
        }
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Charge { on_ac: None, fx: None })
}
