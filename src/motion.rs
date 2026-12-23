//! LumiBar Motion Engine — the single source of truth for every animation.
//!
//! Everything that moves goes through `Spring` (physical, interruptible, velocity-preserving)
//! or `Tween` (one-shot decorative effects like pulses). Springs are solved analytically,
//! so they are frame-rate independent: identical at 60, 120, 144 or 240 Hz.
//!
//! The frame clock lives on its own thread and only runs while something is moving:
//! idle CPU is zero because nothing ticks.

use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::thread::Thread;

// ───────────────────────────── motion tokens ─────────────────────────────

/// `response` = perceived duration (seconds, ~period of the undamped oscillation),
/// `damping` = damping ratio (1 = critically damped, <1 = settles with overshoot).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpringSpec {
    pub response: f64,
    pub damping: f64,
}

const fn spec(response: f64, damping: f64) -> SpringSpec {
    SpringSpec { response, damping }
}

/// Immediate tactile feedback (press compress).
pub const PRESS: SpringSpec = spec(0.10, 1.0);
/// UI feedback: hover, highlights.
pub const SNAPPY: SpringSpec = spec(0.24, 0.88);
/// Layout reflow, positions.
pub const SMOOTH: SpringSpec = spec(0.38, 1.0);
/// Settle with a hint of life (release, launch bounce).
pub const BOUNCY: SpringSpec = spec(0.44, 0.62);
/// Dock magnification tracking: fast, slightly underdamped so icons feel alive.
pub const MAGNIFY: SpringSpec = spec(0.17, 0.82);
/// Island / sheet shape morphs: compress → expand → settle.
pub const MORPH: SpringSpec = spec(0.46, 0.78);
/// Window flights (launch, minimize, restore, close).
pub const FLIGHT: SpringSpec = spec(0.40, 0.90);
/// Gesture release with momentum.
pub const FLING: SpringSpec = spec(0.34, 0.92);
/// Dims, fades, large calm movements.
pub const GENTLE: SpringSpec = spec(0.55, 1.0);

/// Decorative durations (seconds). Part of the motion token set; not every token is used yet.
#[allow(dead_code)]
pub mod dur {
    pub const FAST: f64 = 0.16;
    pub const BASE: f64 = 0.28;
    pub const SLOW: f64 = 0.42;
    pub const PULSE: f64 = 0.62;
}

// ───────────────────────────── global speed ─────────────────────────────

static SPEED: AtomicU64 = AtomicU64::new(0x3FF0_0000_0000_0000); // 1.0f64

/// Theme "animation speed" multiplier (0.5 = slower, 2 = faster).
pub fn set_speed(s: f64) {
    SPEED.store(s.clamp(0.25, 3.0).to_bits(), Ordering::Relaxed);
}
pub fn speed() -> f64 {
    f64::from_bits(SPEED.load(Ordering::Relaxed))
}

// ───────────────────────────── spring ─────────────────────────────

#[derive(Clone, Debug)]
pub struct Spring {
    pub value: f64,
    pub velocity: f64,
    pub target: f64,
    pub spec: SpringSpec,
    /// Rest threshold in value units (use ~0.001 for 0..1 values, ~0.05 for pixels).
    pub eps: f64,
}

impl Spring {
    pub fn new(value: f64, spec: SpringSpec) -> Self {
        Self { value, velocity: 0.0, target: value, spec, eps: 0.0005 }
    }
    pub fn px(value: f64, spec: SpringSpec) -> Self {
        Self { eps: 0.05, ..Self::new(value, spec) }
    }
    /// Retarget, preserving velocity (interruptible motion).
    pub fn set(&mut self, target: f64) {
        if target != self.target {
            self.target = target;
            request_frame();
        }
    }
    pub fn set_with(&mut self, target: f64, spec: SpringSpec) {
        self.spec = spec;
        self.set(target);
    }
    pub fn snap(&mut self, v: f64) {
        self.value = v;
        self.target = v;
        self.velocity = 0.0;
    }
    /// Add an impulse (units/second).
    pub fn kick(&mut self, dv: f64) {
        self.velocity += dv;
        request_frame();
    }
    pub fn moving(&self) -> bool {
        (self.value - self.target).abs() > self.eps || self.velocity.abs() > self.eps * 12.0
    }
    /// Advance by `dt` seconds. Returns true while still moving.
    pub fn step(&mut self, dt: f64) -> bool {
        if !self.moving() {
            self.value = self.target;
            self.velocity = 0.0;
            return false;
        }
        let (x, v) = solve(self.value - self.target, self.velocity, self.spec, dt);
        self.value = self.target + x;
        self.velocity = v;
        if !self.moving() {
            self.value = self.target;
            self.velocity = 0.0;
            return false;
        }
        true
    }
    pub fn get(&self) -> f64 {
        self.value
    }
    pub fn f(&self) -> f32 {
        self.value as f32
    }
}

/// Closed-form damped harmonic oscillator. x = displacement from target.
fn solve(x0: f64, v0: f64, s: SpringSpec, t: f64) -> (f64, f64) {
    let w0 = 2.0 * PI / s.response.max(0.01);
    let z = s.damping.max(0.0);
    if z < 0.999 {
        let wd = w0 * (1.0 - z * z).sqrt();
        let e = (-z * w0 * t).exp();
        let a = x0;
        let b = (v0 + z * w0 * x0) / wd;
        let (sin, cos) = (wd * t).sin_cos();
        let x = e * (a * cos + b * sin);
        let v = e * ((-z * w0 * a + b * wd) * cos + (-z * w0 * b - a * wd) * sin);
        (x, v)
    } else if z <= 1.001 {
        let e = (-w0 * t).exp();
        let b = v0 + w0 * x0;
        let x = (x0 + b * t) * e;
        let v = (b - w0 * (x0 + b * t)) * e;
        (x, v)
    } else {
        let r = (z * z - 1.0).sqrt();
        let r1 = -w0 * (z - r);
        let r2 = -w0 * (z + r);
        let c1 = (v0 - r2 * x0) / (r1 - r2);
        let c2 = x0 - c1;
        let (e1, e2) = ((r1 * t).exp(), (r2 * t).exp());
        (c1 * e1 + c2 * e2, c1 * r1 * e1 + c2 * r2 * e2)
    }
}

/// Four springs animating a rectangle (x, y, w, h).
#[derive(Clone, Debug)]
pub struct SpringRect {
    pub x: Spring,
    pub y: Spring,
    pub w: Spring,
    pub h: Spring,
}

impl SpringRect {
    pub fn new(r: Rect, spec: SpringSpec) -> Self {
        Self { x: Spring::px(r.x, spec), y: Spring::px(r.y, spec), w: Spring::px(r.w, spec), h: Spring::px(r.h, spec) }
    }
    pub fn set(&mut self, r: Rect) {
        self.x.set(r.x);
        self.y.set(r.y);
        self.w.set(r.w);
        self.h.set(r.h);
    }
    pub fn set_spec(&mut self, s: SpringSpec) {
        self.x.spec = s;
        self.y.spec = s;
        self.w.spec = s;
        self.h.spec = s;
    }
    pub fn snap(&mut self, r: Rect) {
        self.x.snap(r.x);
        self.y.snap(r.y);
        self.w.snap(r.w);
        self.h.snap(r.h);
    }
    pub fn step(&mut self, dt: f64) -> bool {
        // non-short-circuit: every axis must advance
        self.x.step(dt) | self.y.step(dt) | self.w.step(dt) | self.h.step(dt)
    }
    pub fn get(&self) -> Rect {
        Rect::new(self.x.value, self.y.value, self.w.value.max(0.0), self.h.value.max(0.0))
    }
    pub fn target(&self) -> Rect {
        Rect::new(self.x.target, self.y.target, self.w.target, self.h.target)
    }
}

// ───────────────────────────── tween + easing ─────────────────────────────

#[derive(Clone, Copy, Debug)]
pub struct Tween {
    pub t: f64,
    pub dur: f64,
    pub ease: fn(f64) -> f64,
}

impl Tween {
    pub fn new(dur: f64, ease: fn(f64) -> f64) -> Self {
        request_frame();
        Self { t: 0.0, dur, ease }
    }
    pub fn step(&mut self, dt: f64) -> bool {
        self.t = (self.t + dt).min(self.dur);
        self.t < self.dur
    }
    pub fn progress(&self) -> f64 {
        if self.dur <= 0.0 { 1.0 } else { self.t / self.dur }
    }
    pub fn value(&self) -> f64 {
        (self.ease)(self.progress())
    }
}

/// Easing curves for one-shot tweens (the token set; not every curve is used yet).
#[allow(dead_code)]
pub mod ease {
    pub fn linear(t: f64) -> f64 {
        t
    }
    pub fn out_cubic(t: f64) -> f64 {
        1.0 - (1.0 - t).powi(3)
    }
    pub fn out_quint(t: f64) -> f64 {
        1.0 - (1.0 - t).powi(5)
    }
    pub fn out_expo(t: f64) -> f64 {
        if t >= 1.0 { 1.0 } else { 1.0 - 2f64.powf(-10.0 * t) }
    }
    pub fn in_out_cubic(t: f64) -> f64 {
        if t < 0.5 { 4.0 * t * t * t } else { 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0 }
    }
    pub fn in_cubic(t: f64) -> f64 {
        t * t * t
    }
    /// Fluent/Material "emphasized decelerate"-like curve: cubic-bezier(0.05, 0.7, 0.1, 1).
    pub fn emphasized(t: f64) -> f64 {
        bezier(0.05, 0.7, 0.1, 1.0, t)
    }
    /// Standard: cubic-bezier(0.2, 0, 0, 1).
    pub fn standard(t: f64) -> f64 {
        bezier(0.2, 0.0, 0.0, 1.0, t)
    }

    /// CSS-style cubic bezier easing, solved by Newton iterations + bisection fallback.
    pub fn bezier(x1: f64, y1: f64, x2: f64, y2: f64, t: f64) -> f64 {
        let t = t.clamp(0.0, 1.0);
        let cx = 3.0 * x1;
        let bx = 3.0 * (x2 - x1) - cx;
        let ax = 1.0 - cx - bx;
        let cy = 3.0 * y1;
        let by = 3.0 * (y2 - y1) - cy;
        let ay = 1.0 - cy - by;
        let sx = |u: f64| ((ax * u + bx) * u + cx) * u;
        let dx = |u: f64| (3.0 * ax * u + 2.0 * bx) * u + cx;
        let mut u = t;
        for _ in 0..8 {
            let e = sx(u) - t;
            if e.abs() < 1e-6 {
                break;
            }
            let d = dx(u);
            if d.abs() < 1e-6 {
                break;
            }
            u -= e / d;
        }
        if !(0.0..=1.0).contains(&u) || (sx(u) - t).abs() > 1e-4 {
            let (mut lo, mut hi) = (0.0, 1.0);
            u = t;
            for _ in 0..30 {
                if sx(u) < t { lo = u } else { hi = u }
                u = (lo + hi) / 2.0;
            }
        }
        ((ay * u + by) * u + cy) * u
    }
}

// ───────────────────────────── geometry helpers ─────────────────────────────

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(&self) -> f64 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }
    pub fn cx(&self) -> f64 {
        self.x + self.w / 2.0
    }
    pub fn cy(&self) -> f64 {
        self.y + self.h / 2.0
    }
    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x && py >= self.y && px < self.right() && py < self.bottom()
    }
    pub fn inflate(&self, dx: f64, dy: f64) -> Rect {
        Rect::new(self.x - dx, self.y - dy, self.w + 2.0 * dx, self.h + 2.0 * dy)
    }
    pub fn offset(&self, dx: f64, dy: f64) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w, self.h)
    }
    pub fn centered(cx: f64, cy: f64, w: f64, h: f64) -> Rect {
        Rect::new(cx - w / 2.0, cy - h / 2.0, w, h)
    }
    pub fn lerp(a: Rect, b: Rect, t: f64) -> Rect {
        Rect::new(lerp(a.x, b.x, t), lerp(a.y, b.y, t), lerp(a.w, b.w, t), lerp(a.h, b.h, t))
    }
}

pub fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}
pub fn clamp01(t: f64) -> f64 {
    t.clamp(0.0, 1.0)
}
/// Maps `t` from [a,b] to [0,1], clamped.
pub fn remap01(t: f64, a: f64, b: f64) -> f64 {
    if b == a { 0.0 } else { clamp01((t - a) / (b - a)) }
}
/// iOS-style rubber banding for overscroll / out-of-range gesture travel.
pub fn rubberband(x: f64, limit: f64) -> f64 {
    let c = 0.55;
    let s = x.signum();
    let a = x.abs();
    s * (1.0 - 1.0 / (a * c / limit + 1.0)) * limit
}
// ───────────────────────────── frame clock ─────────────────────────────

static RUNNING: AtomicBool = AtomicBool::new(false);
static CLOCK: OnceLock<Thread> = OnceLock::new();

/// Start the vsync clock thread. `on_frame` is called from the clock thread once per
/// compositor frame while frames are requested; it must be cheap (it posts a wake-up).
pub fn start_clock(on_frame: fn()) {
    let handle = std::thread::Builder::new()
        .name("lumibar-clock".into())
        .spawn(move || loop {
            while !RUNNING.load(Ordering::Acquire) {
                std::thread::park();
            }
            crate::gfx::wait_for_vblank();
            on_frame();
        })
        .expect("clock thread");
    let _ = CLOCK.set(handle.thread().clone());
}

/// Ask for animation frames. Cheap; call whenever a target changes.
pub fn request_frame() {
    if !RUNNING.swap(true, Ordering::AcqRel) {
        if let Some(t) = CLOCK.get() {
            t.unpark();
        }
    }
}

/// Called by the app after a tick in which nothing moved.
pub fn idle() {
    RUNNING.store(false, Ordering::Release);
}

pub fn frames_running() -> bool {
    RUNNING.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn springs_settle_on_target() {
        for s in [PRESS, SNAPPY, SMOOTH, BOUNCY, MAGNIFY, MORPH, FLIGHT, FLING, GENTLE, spec(0.3, 1.6)] {
            let mut sp = Spring::new(0.0, s);
            sp.target = 1.0;
            let mut t = 0.0;
            while sp.step(1.0 / 144.0) {
                t += 1.0 / 144.0;
                assert!(t < 5.0, "spring {:?} never settled", s);
            }
            assert_eq!(sp.value, 1.0);
        }
    }

    #[test]
    fn frame_rate_independent() {
        let run = |hz: f64| {
            let mut sp = Spring::new(0.0, BOUNCY);
            sp.target = 100.0;
            let n = (0.2 * hz) as usize;
            for _ in 0..n {
                sp.step(1.0 / hz);
            }
            sp.value
        };
        assert!((run(60.0) - run(240.0)).abs() < 0.5);
    }

    #[test]
    fn bezier_endpoints() {
        assert!((ease::standard(0.0)).abs() < 1e-6);
        assert!((ease::standard(1.0) - 1.0).abs() < 1e-6);
        assert!(ease::emphasized(0.5) > 0.5);
    }
}
