//! Fun: little moments that make the laptop feel alive.
//!
//! - Waking up (lid opened → unlocked, or the screen comes back on after a while): one of four
//!   moments, never the same twice in a row — the island yawns awake, knocks ("Who's there?"),
//!   the screen shatters and rebuilds itself, or the desktop icons rain down into place.
//! - Magic words, typed anywhere and finished with space / Enter / punctuation: `party`
//!   (confetti cannons), `snow`, `melt` (the screen drips down and back), `rain` (drops on the
//!   glass), `matrix` (green code rain), `blackhole` (the screen is swallowed at the pointer and
//!   spat back), `gravity` (the desktop icons fall into a pile you can toss around — shake the
//!   mouse to tidy them back), `lumitrap` (friend trap: for 10 minutes the close button dodges
//!   the pointer) and `lumicrash` (a fake crash screen that melts away: "Just kidding").
//! - Startup moment: when LumiBar starts with Windows, the logo glows in over a dark screen with
//!   a chime, a big greeting writes itself by hand and fills with colour ("Good Morning, Priya" /
//!   your own greeting), the date and a quote fade up, then it lifts into the desktop.
//! - Special days: balloons on your birthday (Settings.birthday), a good-luck wish on mornings
//!   with an exam in your calendar.
//! - `LumiBar --fun <name>` plays any of them on demand (see `DEMOS`).
//!
//! Everything draws on LumiBar's own windows: real windows and real desktop icons are never
//! moved (the icon list is only hidden while its stand-ins are on screen).

mod tour;

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use windows::core::{w, Interface};
use windows::Foundation::Numerics::Vector3;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Color;
use windows::UI::Composition::{ContainerVisual, Desktop::DesktopWindowTarget, SpriteVisual, Visual};

use super::Plugin;
use crate::event::{Btn, Event, Hotkey, MouseKind};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion::{self, Rect, Spring};
use crate::theme::palette;
use crate::ui::{self, Label, View};
use crate::win;

pub const TIMER_LOCK: usize = 0xFA00;
pub const TIMER_UNLOCK: usize = 0xFA01;
pub const TIMER_DISPLAY_OFF: usize = 0xFA02;
pub const TIMER_DISPLAY_ON: usize = 0xFA03;
const TIMER_WAKE: usize = 0xFA04;
const TIMER_FX_END: usize = 0xFA05;
const TIMER_TRAP: usize = 0xFA06;
const TIMER_SHAKE: usize = 0xFA07;
const TIMER_CRASH: usize = 0xFA08;
/// Every few minutes: is today a special day?
const TIMER_DAY: usize = 0xFA09;
const TIMER_INTRO: usize = 0xFA0A;
const TIMER_INTRO_END: usize = 0xFA0B;
/// Start the tour (app.rs, search, Set up).
pub const TIMER_TOUR_START: usize = 0xFA0D;
/// `TIMER_DEMO + i` plays `DEMOS[i]` (LumiBar --fun <name>).
pub const TIMER_DEMO: usize = 0xFA10;

/// The input hook matches magic words only while this is on.
pub static MAGIC: AtomicBool = AtomicBool::new(true);
pub const MAGIC_WORDS: [&str; 9] = ["party", "snow", "melt", "rain", "matrix", "blackhole", "gravity", "lumitrap", "lumicrash"];
pub const DEMOS: [&str; 18] = ["wake", "yawn", "knock", "shatter", "avalanche", "party", "snow", "melt", "rain", "matrix", "blackhole", "gravity", "lumitrap", "lumicrash", "birthday", "exam", "startup", "tour"];

/// The magic word the typed text now ends with (a whole word), if any.
pub fn magic_word(t: &crate::plugins::snippets::Typed) -> Option<usize> {
    MAGIC_WORDS.iter().position(|w| t.ends_with_word(w))
}

/// Wake-up moments play at most this often (s).
const WAKE_COOLDOWN: f64 = 600.0;
const TRAP_SECS: u64 = 600;

// ───────────────────────────── small helpers ─────────────────────────────

thread_local! {
    static SEED: Cell<u64> = Cell::new(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(7) | 1);
}

/// xorshift: plenty for confetti.
fn rnd() -> f64 {
    SEED.with(|s| {
        let mut x = s.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        s.set(x);
        (x >> 11) as f64 / (1u64 << 53) as f64
    })
}
fn range(a: f64, b: f64) -> f64 {
    a + (b - a) * rnd()
}
fn sign() -> f64 {
    if rnd() < 0.5 {
        -1.0
    } else {
        1.0
    }
}

fn ts(secs: f64) -> windows::Foundation::TimeSpan {
    windows::Foundation::TimeSpan { Duration: (secs * 10_000_000.0) as i64 }
}

fn v3z(x: f64, y: f64, z: f64) -> Vector3 {
    Vector3 { X: x as f32, Y: y as f32, Z: z as f32 }
}

/// Compositor keyframes on a Vector3 property (`keys`: progress 0..1 → value), eased out.
fn anim3(v: &Visual, prop: &str, keys: &[(f32, Vector3)], secs: f64, delay: f64) {
    let Ok(a) = comp().CreateVector3KeyFrameAnimation() else { return };
    let ease = comp().CreateCubicBezierEasingFunction(v2(0.25, 0.8), v2(0.35, 1.0)).ok();
    for (t, k) in keys {
        match &ease {
            Some(e) if *t > 0.0 => {
                let _ = a.InsertKeyFrameWithEasingFunction(*t, *k, e);
            }
            _ => {
                let _ = a.InsertKeyFrame(*t, *k);
            }
        }
    }
    start(v, prop, &a.cast().unwrap(), secs, delay);
}

/// Compositor keyframes on a scalar property, linear between keys.
fn anim1(v: &Visual, prop: &str, keys: &[(f32, f32)], secs: f64, delay: f64) {
    let Ok(a) = comp().CreateScalarKeyFrameAnimation() else { return };
    for (t, k) in keys {
        let _ = a.InsertKeyFrame(*t, *k);
    }
    start(v, prop, &a.cast().unwrap(), secs, delay);
}

fn start(v: &Visual, prop: &str, a: &windows::UI::Composition::KeyFrameAnimation, secs: f64, delay: f64) {
    let _ = a.SetDuration(ts(secs.max(0.01)));
    let _ = a.SetDelayTime(ts(delay));
    let _ = a.SetDelayBehavior(windows::UI::Composition::AnimationDelayBehavior::SetInitialValueBeforeDelay);
    let _ = v.StartAnimation(&prop.into(), a);
}

/// A composition window over the whole virtual screen, hidden until used.
struct Layer {
    id: u32,
    hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    /// Virtual-screen origin (window px 0,0 in screen px).
    origin: (f64, f64),
}

impl Layer {
    /// `click_through`: every click falls through (effects); otherwise clicks land on whatever
    /// the region shows (the gravity toy).
    fn new(click_through: bool) -> windows::core::Result<Layer> {
        let id = win::new_id();
        let hwnd = win::create(win::WinCfg { id, ..Default::default() }, "LumiBar Fun")?;
        if click_through {
            unsafe {
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize);
                let _ = windows::Win32::UI::WindowsAndMessaging::SetLayeredWindowAttributes(hwnd, windows::Win32::Foundation::COLORREF(0), 255, LWA_ALPHA);
            }
        }
        let interop: ICompositorDesktopInterop = comp().cast()?;
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root = container();
        target.SetRoot(&root)?;
        Ok(Layer { id, hwnd, _target: target, root, origin: (0.0, 0.0) })
    }

    /// Empty it, cover the virtual screen and show it.
    fn begin(&mut self) {
        self.clear();
        let v = win::virtual_screen();
        self.origin = (v.x, v.y);
        win::place(self.hwnd, v.x as i32, v.y as i32, v.w as i32, v.h as i32);
        win::show(self.hwnd, true);
    }

    fn clear(&self) {
        if let Ok(c) = self.root.Children() {
            let _ = c.RemoveAll();
        }
    }

    fn end(&self) {
        win::show(self.hwnd, false);
        win::set_region(self.hwnd, None);
        self.clear();
    }

    /// Screen rect → layer px.
    fn local(&self, r: Rect) -> Rect {
        r.offset(-self.origin.0, -self.origin.1)
    }
}

// ───────────────────────────── sounds ─────────────────────────────

/// 16-bit mono PCM → an in-memory WAV.
fn wav(samples: impl Iterator<Item = f32>) -> Vec<u8> {
    let pcm: Vec<i16> = samples.map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16).collect();
    let rate = 44_100u32;
    let data = (pcm.len() * 2) as u32;
    let mut b = Vec::with_capacity(44 + data as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    for v in [16u32.to_le_bytes().as_slice(), &1u16.to_le_bytes(), &1u16.to_le_bytes(), &rate.to_le_bytes(), &(rate * 2).to_le_bytes(), &2u16.to_le_bytes(), &16u16.to_le_bytes()] {
        b.extend_from_slice(v);
    }
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data.to_le_bytes());
    for s in pcm {
        b.extend_from_slice(&s.to_le_bytes());
    }
    b
}

/// Deterministic noise in -1..1.
fn noise(i: usize) -> f32 {
    let x = (i as u32).wrapping_mul(2_654_435_761) ^ 0x9E37_79B9;
    let x = x ^ (x >> 15);
    (x.wrapping_mul(0x2C1B_3C6D) >> 8) as f32 / (1u32 << 23) as f32 - 1.0
}

/// One soft hit: a low body plus a click of noise, starting at `t0` (s).
fn thump(t: f32, i: usize, t0: f32, f: f32, gain: f32) -> f32 {
    let t = t - t0;
    if t < 0.0 {
        return 0.0;
    }
    let tau = std::f32::consts::TAU;
    let body = ((tau * f * t).sin() + 0.5 * (tau * f * 1.7 * t).sin()) * (-t * 28.0).exp();
    let click = noise(i) * (-t * 260.0).exp();
    (body * 0.8 + click * 0.35) * gain
}

#[derive(Clone, Copy)]
enum Sound {
    Knock,
    Pop,
    Rain,
    Chime,
}

fn play(s: Sound) {
    use std::sync::OnceLock;
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    static KNOCK: OnceLock<Vec<u8>> = OnceLock::new();
    static POP: OnceLock<Vec<u8>> = OnceLock::new();
    static RAIN: OnceLock<Vec<u8>> = OnceLock::new();
    static CHIME: OnceLock<Vec<u8>> = OnceLock::new();
    let r = 44_100.0;
    let buf = match s {
        Sound::Knock => KNOCK.get_or_init(|| wav((0..(r * 0.6) as usize).map(|i| {
            let t = i as f32 / r;
            thump(t, i, 0.0, 120.0, 0.55) + thump(t, i, 0.2, 112.0, 0.5)
        }))),
        Sound::Pop => POP.get_or_init(|| wav((0..(r * 0.5) as usize).map(|i| {
            let t = i as f32 / r;
            let burst = |t0: f32| if t >= t0 { noise(i) * (-(t - t0) * 40.0).exp() } else { 0.0 };
            (burst(0.0) + burst(0.12)) * 0.35
        }))),
        // A rising bell arpeggio (C E G C), each note ringing out.
        Sound::Chime => CHIME.get_or_init(|| wav((0..(r * 2.4) as usize).map(|i| {
            let t = i as f32 / r;
            let tau = std::f32::consts::TAU;
            [(0.0, 523.25), (0.11, 659.25), (0.22, 783.99), (0.36, 1046.5)]
                .iter()
                .map(|&(t0, f): &(f32, f32)| {
                    let d = t - t0;
                    if d < 0.0 {
                        return 0.0;
                    }
                    let env = (d / 0.006).min(1.0) * (-d * 2.6).exp();
                    ((tau * f * d).sin() + 0.35 * (tau * f * 2.0 * d).sin() + 0.12 * (tau * f * 3.01 * d).sin()) * env
                })
                .sum::<f32>()
                * 0.14
        }))),
        Sound::Rain => RAIN.get_or_init(|| {
            // Soft hiss (low-passed noise) with drops ticking on the glass, fading in and out.
            let n = (r * 9.0) as usize;
            let (mut lp, mut drop, mut v) = (0.0f32, 0.0f32, Vec::with_capacity(n));
            for i in 0..n {
                let t = i as f32 / r;
                lp += 0.06 * (noise(i) - lp);
                if noise(i.wrapping_mul(7) + 3) > 0.9993 {
                    drop = 0.5 + 0.5 * noise(i + 11).abs();
                }
                drop *= 0.992;
                let env = (t / 0.6).min(1.0) * ((9.0 - t) / 1.2).clamp(0.0, 1.0);
                v.push((lp * 0.9 + noise(i + 5) * drop * 0.5) * env * 0.4);
            }
            wav(v.into_iter())
        }),
    };
    unsafe {
        let _ = PlaySoundW(windows::core::PCWSTR(buf.as_ptr() as *const u16), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT);
    }
}

// ───────────────────────────── screen effects ─────────────────────────────

/// A picture of the monitor under the pointer, over a black backdrop on `fx` (pieces that move
/// away show black). Returns its rect in layer px and the picture's brush.
fn screen_picture(fx: &mut Layer, keep: &mut Vec<Surface>) -> Option<(Rect, windows::UI::Composition::CompositionSurfaceBrush)> {
    let mon = win::monitor_under_cursor().rect;
    let src = crate::ghost::capture_screen(mon)?;
    let (w, h) = (mon.w as f32, mon.h as f32);
    let mut surf = Surface::new(w, h).ok()?;
    surf.draw(w, h, |dc| draw_bitmap(dc, &src, 0.0, 0.0, w, h)).ok()?;
    fx.begin();
    let r = fx.local(mon);
    let back = sprite();
    let _ = back.SetBrush(&color_brush(rgba(0, 0, 0, 255)));
    back.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32);
    add(&fx.root, &back);
    let brush = surf.brush.clone();
    keep.push(surf);
    Some((r, brush))
}

/// The screen bursts into pieces and snaps back together. Returns its length (s).
fn shatter(fx: &mut Layer, keep: &mut Vec<Surface>) -> f64 {
    let Some((r, brush)) = screen_picture(fx, keep) else { return 0.0 };
    let (cols, rows) = (9usize, 6usize);
    // Uneven cuts look like broken glass rather than a grid.
    let cuts = |n: usize, len: f64| -> Vec<f64> {
        let step = len / n as f64;
        (0..=n).map(|i| if i == 0 || i == n { i as f64 * step } else { (i as f64 + range(-0.3, 0.3)) * step }).collect()
    };
    let xs = cuts(cols, r.w);
    let (cx, cy) = (r.w / 2.0, r.h / 2.0);
    let secs = 1.7;
    for c in 0..cols {
        let ys = cuts(rows, r.h);
        for row in 0..rows {
            let tile = Rect::new(xs[c], ys[row], xs[c + 1] - xs[c], ys[row + 1] - ys[row]);
            let s = sprite();
            let _ = s.SetBrush(&brush);
            s.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32);
            RoundClip::attach(&s).set(tile.x as f32, tile.y as f32, (tile.w + 0.5) as f32, (tile.h + 0.5) as f32, 0.0);
            let _ = s.SetCenterPoint(v3(tile.cx() as f32, tile.cy() as f32));
            add(&fx.root, &s);
            let (dx, dy) = (tile.cx() - cx, tile.cy() - cy);
            let d = (dx * dx + dy * dy).sqrt().max(1.0);
            let push = range(0.18, 0.45) * r.w.min(r.h);
            let out = v3z(r.x + dx / d * push + range(-40.0, 40.0), r.y + dy / d * push + range(-40.0, 40.0), 0.0);
            let home = v3z(r.x, r.y, 0.0);
            let delay = range(0.0, 0.12);
            let v: Visual = s.vis();
            anim3(&v, "Offset", &[(0.0, home), (0.3, out), (0.4, out), (1.0, home)], secs, delay);
            let rot = (sign() * range(25.0, 80.0)) as f32;
            anim1(&v, "RotationAngleInDegrees", &[(0.0, 0.0), (0.3, rot), (0.45, rot * 0.9), (0.9, 0.0), (1.0, 0.0)], secs, delay);
            let k = range(0.55, 0.85) as f32;
            anim3(&v, "Scale", &[(0.0, v3z(1.0, 1.0, 1.0)), (0.3, Vector3 { X: k, Y: k, Z: 1.0 }), (1.0, v3z(1.0, 1.0, 1.0))], secs, delay);
        }
    }
    secs + 0.25
}

const CONFETTI: [Color; 7] = [
    rgba(0xFF, 0x5A, 0x5F, 255),
    rgba(0xFF, 0xB4, 0x00, 255),
    rgba(0x3E, 0xC3, 0x00, 255),
    rgba(0x00, 0xA6, 0xED, 255),
    rgba(0x7B, 0x61, 0xFF, 255),
    rgba(0xFF, 0x7A, 0xC6, 255),
    rgba(0xFF, 0xE1, 0x4D, 255),
];

/// Two party cannons fire confetti from the bottom corners. Returns its length (s).
fn party(fx: &mut Layer, per_side: usize) -> f64 {
    fx.begin();
    let mon = fx.local(win::monitor_under_cursor().rect);
    let g = sd(2400.0);
    let lift = (2.0 * g * mon.h * range(0.75, 0.9)).sqrt();
    let secs = 4.2;
    // One brush per colour, shared; linear keys so the paths are smooth (eased segments made
    // every piece lurch a few times a second).
    let brushes: Vec<_> = CONFETTI.iter().map(|c| color_brush(*c)).collect();
    let lin = comp().CreateLinearEasingFunction().ok();
    for side in [-1.0f64, 1.0] {
        let x0 = if side < 0.0 { mon.x + mon.w * 0.04 } else { mon.right() - mon.w * 0.04 };
        for _ in 0..per_side {
            let s = sprite();
            let _ = s.SetBrush(&brushes[(rnd() * brushes.len() as f64) as usize % brushes.len()]);
            let (w, h) = (sd(range(7.0, 11.0)), sd(range(11.0, 18.0)));
            s.size(w as f32, h as f32);
            let _ = s.SetCenterPoint(v3((w / 2.0) as f32, (h / 2.0) as f32));
            add(&fx.root, &s);
            // Fired up and inward, then fluttering down (drag caps the fall speed).
            let (mut px, mut py) = (x0, mon.bottom() + sd(10.0));
            let (mut vx, mut vy) = (-side * range(sd(150.0), sd(1000.0)), -lift * range(0.7, 1.05));
            let dt = 1.0 / 30.0;
            let steps = (secs / dt) as usize;
            let mut keys = Vec::new();
            for i in 0..=steps {
                if i % 3 == 0 || i == steps {
                    keys.push(((i as f64 / steps as f64) as f32, v3z(px - w / 2.0, py - h / 2.0, 0.0)));
                }
                vy += g * dt;
                vx *= 1.0 - 1.2 * dt;
                if vy > 0.0 {
                    vy = vy.min(sd(230.0));
                    vx += range(-1.0, 1.0) * sd(400.0) * dt;
                }
                px += vx * dt;
                py += vy * dt;
            }
            let delay = range(0.0, 0.25);
            let v: Visual = s.vis();
            let Ok(a) = comp().CreateVector3KeyFrameAnimation() else { continue };
            for (t, k) in &keys {
                match &lin {
                    Some(e) => {
                        let _ = a.InsertKeyFrameWithEasingFunction(*t, *k, e);
                    }
                    None => {
                        let _ = a.InsertKeyFrame(*t, *k);
                    }
                }
            }
            start(&v, "Offset", &a.cast().unwrap(), secs, delay);
            let spin = (sign() * range(540.0, 1300.0)) as f32;
            anim1(&v, "RotationAngleInDegrees", &[(0.0, 0.0), (1.0, spin)], secs, delay);
            anim1(&v, "Opacity", &[(0.0, 1.0), (0.8, 1.0), (1.0, 0.0)], secs, delay);
        }
    }
    play(Sound::Pop);
    secs + 0.3
}

/// Soft snow drifting down the screen. Returns its length (s).
fn snow(fx: &mut Layer, keep: &mut Vec<Surface>) -> f64 {
    fx.begin();
    let mon = fx.local(win::monitor_under_cursor().rect);
    let px = s(32.0);
    let Ok(mut flake) = Surface::new(px, px) else { return 0.0 };
    let _ = flake.draw(px, px, |dc| {
        use windows::Win32::Graphics::Direct2D::Common::D2D_POINT_2F;
        use windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE;
        let c = px / 2.0;
        for (r, a) in [(c, 0.18), (c * 0.75, 0.45), (c * 0.5, 1.0)] {
            let b = brush(dc, rgba(255, 255, 255, (a * 255.0) as u8));
            unsafe { dc.FillEllipse(&D2D1_ELLIPSE { point: D2D_POINT_2F { x: c, y: c }, radiusX: r, radiusY: r }, &b) };
        }
    });
    let secs_max = 13.0;
    for _ in 0..170 {
        let d = sd(range(6.0, 18.0));
        let s = sprite();
        let _ = s.SetBrush(&flake.brush);
        s.size(d as f32, d as f32);
        add(&fx.root, &s);
        let fall = range(6.0, 10.0);
        let delay = range(0.0, secs_max - fall - 0.2);
        let x0 = mon.x + rnd() * mon.w;
        let sway = sd(range(20.0, 60.0));
        let phase = rnd() * 6.28;
        let keys: Vec<(f32, Vector3)> = (0..=8)
            .map(|i| {
                let t = i as f64 / 8.0;
                ((t) as f32, v3z(x0 + sway * (phase + t * 6.0).sin(), mon.y - d + (mon.h + 2.0 * d) * t, 0.0))
            })
            .collect();
        let v: Visual = s.vis();
        // Linear fall: snow doesn't ease.
        let Ok(a) = comp().CreateVector3KeyFrameAnimation() else { continue };
        let lin = comp().CreateLinearEasingFunction().ok();
        for (t, k) in &keys {
            match &lin {
                Some(e) => {
                    let _ = a.InsertKeyFrameWithEasingFunction(*t, *k, e);
                }
                None => {
                    let _ = a.InsertKeyFrame(*t, *k);
                }
            }
        }
        start(&v, "Offset", &a.cast().unwrap(), fall, delay);
        anim1(&v, "Opacity", &[(0.0, 0.0), (0.08, 0.95), (0.85, 0.95), (1.0, 0.0)], fall, delay);
    }
    keep.push(flake);
    secs_max
}

#[derive(Clone, Copy)]
enum Ease {
    Lin,
    In,
    Out,
    /// Fast start, long gentle settle (words rising into place).
    Expo,
    /// A small overshoot past the target, then back (a glass bubble swelling up).
    Back,
}

fn easing(e: Ease) -> Option<windows::UI::Composition::CompositionEasingFunction> {
    let c = comp();
    match e {
        Ease::Lin => c.CreateLinearEasingFunction().ok().and_then(|f| f.cast().ok()),
        Ease::In => c.CreateCubicBezierEasingFunction(v2(0.55, 0.0), v2(0.9, 0.5)).ok().and_then(|f| f.cast().ok()),
        Ease::Out => c.CreateCubicBezierEasingFunction(v2(0.2, 0.7), v2(0.3, 1.0)).ok().and_then(|f| f.cast().ok()),
        Ease::Expo => c.CreateCubicBezierEasingFunction(v2(0.16, 1.0), v2(0.3, 1.0)).ok().and_then(|f| f.cast().ok()),
        Ease::Back => c.CreateCubicBezierEasingFunction(v2(0.34, 1.45), v2(0.64, 1.0)).ok().and_then(|f| f.cast().ok()),
    }
}

/// Vector3 keyframes, each with the easing of the segment that ends at it.
fn keys3(v: &Visual, prop: &str, keys: &[(f32, Vector3, Ease)], secs: f64, delay: f64) {
    let Ok(a) = comp().CreateVector3KeyFrameAnimation() else { return };
    for (t, k, e) in keys {
        match easing(*e) {
            Some(f) if *t > 0.0 => {
                let _ = a.InsertKeyFrameWithEasingFunction(*t, *k, &f);
            }
            _ => {
                let _ = a.InsertKeyFrame(*t, *k);
            }
        }
    }
    start(v, prop, &a.cast().unwrap(), secs, delay);
}

/// `brush` (a picture of `r`) cut into vertical strips that drip down one after another like
/// wet paint; `back`: then slide back up. Returns its length (s).
fn melt_strips(fx: &Layer, brush: &windows::UI::Composition::CompositionSurfaceBrush, r: Rect, back: bool) -> f64 {
    let n = ((r.w / sd(36.0)) as usize).clamp(24, 80);
    let w = r.w / n as f64;
    let secs = if back { 2.8 } else { 1.5 };
    let mut d = range(0.0, 0.15);
    let home = v3z(r.x, r.y, 0.0);
    let down = v3z(r.x, r.y + r.h * 1.02, 0.0);
    for i in 0..n {
        // Neighbouring strips go at nearly the same time: a ragged edge, not noise.
        d = (d + range(-0.04, 0.04)).clamp(0.0, 0.3);
        let s = sprite();
        let _ = s.SetBrush(brush);
        s.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32);
        RoundClip::attach(&s).set((i as f64 * w) as f32, 0.0, (w + 0.6) as f32, r.h as f32, 0.0);
        add(&fx.root, &s);
        let v: Visual = s.vis();
        if back {
            keys3(&v, "Offset", &[(0.0, home, Ease::Lin), (0.45, down, Ease::In), (0.6, down, Ease::Lin), (1.0, home, Ease::Out)], secs, d);
        } else {
            keys3(&v, "Offset", &[(0.0, home, Ease::Lin), (1.0, down, Ease::In)], secs, d);
        }
    }
    secs + 0.35
}

/// The screen drips down like wet paint, then slides back up. Returns its length (s).
fn melt(fx: &mut Layer, keep: &mut Vec<Surface>) -> f64 {
    let Some((r, brush)) = screen_picture(fx, keep) else { return 0.0 };
    melt_strips(fx, &brush, r, true)
}

/// A black hole opens at the pointer, swallows the screen piece by piece and spits it back.
fn blackhole(fx: &mut Layer, keep: &mut Vec<Surface>) -> f64 {
    let Some((r, brush)) = screen_picture(fx, keep) else { return 0.0 };
    let (px, py) = win::cursor_pos();
    let hole = (px as f64 - fx.origin.0, py as f64 - fx.origin.1);
    let (cols, rows) = (16usize, 10usize);
    let (tw, th) = (r.w / cols as f64, r.h / rows as f64);
    let far = (r.w * r.w + r.h * r.h).sqrt();
    let secs = 2.6;
    let one = v3z(1.0, 1.0, 1.0);
    let tiny = v3z(0.03, 0.03, 1.0);
    for c in 0..cols {
        for row in 0..rows {
            let tile = Rect::new(c as f64 * tw, row as f64 * th, tw, th);
            let s = sprite();
            let _ = s.SetBrush(&brush);
            s.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32);
            RoundClip::attach(&s).set(tile.x as f32, tile.y as f32, (tile.w + 0.5) as f32, (tile.h + 0.5) as f32, 0.0);
            let _ = s.SetCenterPoint(v3(tile.cx() as f32, tile.cy() as f32));
            add(&fx.root, &s);
            let (dx, dy) = (hole.0 - (r.x + tile.cx()), hole.1 - (r.y + tile.cy()));
            // The nearest pieces go first.
            let delay = (dx * dx + dy * dy).sqrt() / far * 0.45;
            let (home, inn) = (v3z(r.x, r.y, 0.0), v3z(r.x + dx, r.y + dy, 0.0));
            let v: Visual = s.vis();
            keys3(&v, "Offset", &[(0.0, home, Ease::Lin), (0.42, inn, Ease::In), (0.58, inn, Ease::Lin), (1.0, home, Ease::Out)], secs, delay);
            keys3(&v, "Scale", &[(0.0, one, Ease::Lin), (0.42, tiny, Ease::In), (0.58, tiny, Ease::Lin), (1.0, one, Ease::Out)], secs, delay);
            let spin = (sign() * range(300.0, 600.0)) as f32;
            anim1(&v, "RotationAngleInDegrees", &[(0.0, 0.0), (0.42, spin), (0.58, spin), (1.0, 0.0)], secs, delay);
        }
    }
    // The hole: a black core in a ring of glowing dust, spinning.
    let d = s(280.0);
    let Ok(mut disk) = Surface::new(d, d) else { return secs + 0.5 };
    let _ = disk.draw(d, d, |dc| {
        use windows::Win32::Graphics::Direct2D::Common::D2D_POINT_2F;
        use windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE;
        let c = d / 2.0;
        let dot = |dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext, x: f32, y: f32, rad: f32, col: Color| {
            let b = crate::gfx::brush(dc, col);
            unsafe { dc.FillEllipse(&D2D1_ELLIPSE { point: D2D_POINT_2F { x, y }, radiusX: rad, radiusY: rad }, &b) };
        };
        for _ in 0..260 {
            let a = rnd() * std::f64::consts::TAU;
            let rr = c as f64 * range(0.34, 0.98).powf(1.6).max(0.34);
            let warm = rnd() < 0.5;
            let col = if warm { rgba(255, 190, 120, (range(60.0, 230.0)) as u8) } else { rgba(190, 160, 255, (range(60.0, 230.0)) as u8) };
            dot(dc, c + (a.cos() * rr) as f32, c + (a.sin() * rr * 0.92) as f32, s(range(0.8, 2.4)), col);
        }
        for (k, al) in [(0.40, 90u8), (0.37, 170), (0.345, 255)] {
            dot(dc, c, c, c * k, rgba(0, 0, 0, al));
        }
    });
    let sp = disk.sprite();
    let _ = sp.SetCenterPoint(v3(d / 2.0, d / 2.0));
    sp.pos((hole.0 - d as f64 / 2.0) as f32, (hole.1 - d as f64 / 2.0) as f32);
    add(&fx.root, &sp);
    let v: Visual = sp.vis();
    let total = secs + 0.5;
    keys3(&v, "Scale", &[(0.0, v3z(0.0, 0.0, 1.0), Ease::Lin), (0.12, one, Ease::Out), (0.6, one, Ease::Lin), (0.74, v3z(0.0, 0.0, 1.0), Ease::In), (1.0, v3z(0.0, 0.0, 1.0), Ease::Lin)], total, 0.0);
    anim1(&v, "RotationAngleInDegrees", &[(0.0, 0.0), (1.0, -900.0)], total, 0.0);
    keep.push(disk);
    total
}

/// Green code rains down a darkened screen. Returns its length (s).
fn matrix(fx: &mut Layer, keep: &mut Vec<Surface>) -> f64 {
    fx.begin();
    let mon = fx.local(win::monitor_under_cursor().rect);
    let total = 7.0;
    let back = sprite();
    let _ = back.SetBrush(&color_brush(rgba(0, 0, 0, 255)));
    back.frame(mon.x as f32, mon.y as f32, mon.w as f32, mon.h as f32);
    add(&fx.root, &back);
    anim1(&back.vis(), "Opacity", &[(0.0, 0.0), (0.08, 0.82), (0.86, 0.82), (1.0, 0.0)], total, 0.0);
    let glyphs: Vec<char> = "ｱｲｳｴｵｶｷｸｹｺｻｼｽｾｿﾀﾁﾂﾃﾄﾅﾆﾇﾈﾉﾊﾋﾌﾍﾎﾏﾐﾑﾒﾓﾔﾕﾖﾗﾘﾙﾚﾛﾜ0123456789Z=+*<>:".chars().collect();
    let font = Font::semibold(15.0);
    let (gw, gh) = (sd(17.0), sd(19.0));
    let n = 26;
    // A few pre-drawn columns (bright head at the bottom, fading tail above), reused by all.
    let mut cols = Vec::new();
    for _ in 0..10 {
        let Ok(mut surf) = Surface::new(gw as f32, (gh * n as f64) as f32) else { return 0.0 };
        let _ = surf.draw(gw as f32, (gh * n as f64) as f32, |dc| {
            for i in 0..n {
                let t = (i + 1) as f64 / n as f64;
                let col = if i == n - 1 { rgba(215, 255, 220, 255) } else { rgba(40, 255, 90, (t.powf(1.5) * 235.0) as u8) };
                let ch = glyphs[(rnd() * glyphs.len() as f64) as usize % glyphs.len()];
                draw_text(dc, &ch.to_string(), &font, 0.0, (i as f64 * gh) as f32, gw as f32, gh as f32, col);
            }
        });
        cols.push(surf);
    }
    for c in 0..(mon.w / gw) as usize {
        for _ in 0..2 {
            if rnd() < 0.3 {
                continue;
            }
            let surf = &cols[(rnd() * cols.len() as f64) as usize % cols.len()];
            let sp = surf.sprite();
            add(&fx.root, &sp);
            let x = mon.x + c as f64 * gw;
            let fall = range(1.6, 3.4);
            let delay = range(0.2, (total - fall - 0.6).max(0.3));
            let v: Visual = sp.vis();
            keys3(&v, "Offset", &[(0.0, v3z(x, mon.y - surf.h as f64, 0.0), Ease::Lin), (1.0, v3z(x, mon.bottom(), 0.0), Ease::Lin)], fall, delay);
        }
    }
    keep.extend(cols);
    total
}

/// Raindrops land on the screen as if it were a window; many slide down. Returns its length (s).
fn rain(fx: &mut Layer, keep: &mut Vec<Surface>) -> f64 {
    fx.begin();
    let mon = fx.local(win::monitor_under_cursor().rect);
    let total = 9.0;
    let px = s(40.0);
    let Ok(mut drop) = Surface::new(px, px) else { return 0.0 };
    let _ = drop.draw(px, px, |dc| {
        use windows::Win32::Graphics::Direct2D::Common::D2D_POINT_2F;
        use windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE;
        let c = px / 2.0;
        let (rx, ry) = (px * 0.36, px * 0.44);
        for (x, y, a, b, col) in [
            (c, c, rx, ry, rgba(0, 0, 0, 50)),
            (c, c, rx * 0.86, ry * 0.86, rgba(255, 255, 255, 70)),
            (c - rx * 0.35, c - ry * 0.4, rx * 0.22, ry * 0.18, rgba(255, 255, 255, 220)),
        ] {
            let br = brush(dc, col);
            unsafe { dc.FillEllipse(&D2D1_ELLIPSE { point: D2D_POINT_2F { x, y }, radiusX: a, radiusY: b }, &br) };
        }
    });
    for _ in 0..150 {
        let d = sd(range(8.0, 26.0));
        let s = sprite();
        let _ = s.SetBrush(&drop.brush);
        s.size(d as f32, d as f32);
        let _ = s.SetCenterPoint(v3((d / 2.0) as f32, (d / 2.0) as f32));
        let (x, y) = (mon.x + rnd() * (mon.w - d), mon.y + rnd() * mon.h * 0.85);
        s.pos(x as f32, y as f32);
        add(&fx.root, &s);
        let appear = range(0.0, total - 2.5);
        let v: Visual = s.vis();
        let k = (appear / total) as f32;
        anim1(&v, "Opacity", &[(0.0, 0.0), (k, 0.0), (k + 0.01, 0.95), (0.9, 0.95), (1.0, 0.0)], total, 0.0);
        keys3(&v, "Scale", &[(0.0, v3z(0.2, 0.2, 1.0), Ease::Lin), (1.0, v3z(1.0, 1.0, 1.0), Ease::Out)], 0.25, appear);
        // Bigger drops get heavy and run down the glass, wandering a little.
        if d > sd(13.0) && rnd() < 0.6 {
            let slide = range(1.2, 2.6);
            let wob = sd(6.0);
            let keys: Vec<(f32, Vector3, Ease)> = (0..=5).map(|i| {
                let t = i as f64 / 5.0;
                (t as f32, v3z(x + if i == 0 { 0.0 } else { range(-wob, wob) }, y + (mon.bottom() + d - y) * t * t, 0.0), Ease::Lin)
            }).collect();
            keys3(&v, "Offset", &keys, slide, appear + range(0.4, 1.6));
        }
    }
    keep.push(drop);
    play(Sound::Rain);
    total
}

/// Balloons float up the screen, swaying. Returns its length (s).
fn balloons(fx: &mut Layer, keep: &mut Vec<Surface>) -> f64 {
    fx.begin();
    let mon = fx.local(win::monitor_under_cursor().rect);
    let (bw, bh) = (s(58.0), s(120.0));
    let mut skins = Vec::new();
    for col in CONFETTI {
        let Ok(mut surf) = Surface::new(bw, bh) else { return 0.0 };
        let _ = surf.draw(bw, bh, |dc| {
            use windows::Win32::Graphics::Direct2D::Common::D2D_POINT_2F;
            use windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE;
            let (cx, cy, rx, ry) = (bw / 2.0, bw * 0.62, bw * 0.45, bw * 0.58);
            let line = brush(dc, rgba(90, 90, 100, 170));
            unsafe {
                dc.DrawLine(D2D_POINT_2F { x: cx, y: cy + ry }, D2D_POINT_2F { x: cx + bw * 0.08, y: bh }, &line, s(1.5), None);
                dc.FillEllipse(&D2D1_ELLIPSE { point: D2D_POINT_2F { x: cx, y: cy + ry }, radiusX: bw * 0.07, radiusY: bw * 0.05 }, &brush(dc, col));
                dc.FillEllipse(&D2D1_ELLIPSE { point: D2D_POINT_2F { x: cx, y: cy }, radiusX: rx, radiusY: ry }, &brush(dc, col));
                dc.FillEllipse(&D2D1_ELLIPSE { point: D2D_POINT_2F { x: cx - rx * 0.4, y: cy - ry * 0.45 }, radiusX: rx * 0.18, radiusY: ry * 0.24 }, &brush(dc, rgba(255, 255, 255, 140)));
            }
        });
        skins.push(surf);
    }
    let mut total: f64 = 0.0;
    for _ in 0..32 {
        let skin = &skins[(rnd() * skins.len() as f64) as usize % skins.len()];
        let sp = skin.sprite();
        let _ = sp.SetCenterPoint(v3(bw / 2.0, bw * 0.62));
        add(&fx.root, &sp);
        let x = mon.x + rnd() * (mon.w - bw as f64);
        let rise = range(5.0, 8.0);
        let delay = range(0.0, 2.5);
        total = total.max(rise + delay);
        let sway = sd(range(15.0, 40.0));
        let ph = rnd() * 6.28;
        let keys: Vec<(f32, Vector3, Ease)> = (0..=8).map(|i| {
            let t = i as f64 / 8.0;
            (t as f32, v3z(x + sway * (ph + t * 9.0).sin(), mon.bottom() + sd(10.0) - (mon.h + bh as f64 + sd(30.0)) * t, 0.0), Ease::Lin)
        }).collect();
        let v: Visual = sp.vis();
        keys3(&v, "Offset", &keys, rise, delay);
        anim1(&v, "RotationAngleInDegrees", &[(0.0, -6.0), (0.25, 6.0), (0.5, -6.0), (0.75, 6.0), (1.0, -6.0)], rise, delay);
    }
    keep.extend(skins);
    total + 0.2
}

/// A fake crash screen, redrawn as its percentage counts up.
struct Crash {
    surf: Surface,
    sprite: SpriteVisual,
    r: Rect,
    pct: u32,
}

fn draw_crash(surf: &mut Surface, pct: u32) {
    let (w, h) = (surf.w, surf.h);
    let _ = surf.draw(w, h, |dc| {
        unsafe { dc.FillRectangle(&rectf(0.0, 0.0, w, h), &brush(dc, rgba(0x00, 0x78, 0xD7, 255))) };
        let white = rgba(255, 255, 255, 255);
        let x = w * 0.1;
        let mut y = h * 0.2;
        draw_text(dc, ":(", &Font::text(120.0), x, y, w * 0.8, s(170.0), white);
        y += s(190.0);
        draw_text(dc, "Your PC ran into a problem and needs to restart. We're just collecting some error info, and then we'll restart for you.", &Font::text(26.0).wrapped(), x, y, w * 0.6, s(120.0), white);
        y += s(140.0);
        draw_text(dc, &format!("{pct}% complete"), &Font::text(26.0), x, y, w * 0.6, s(40.0), white);
    });
}

// ───────────────────────────── handwriting ─────────────────────────────

/// Text → its letter outlines as one Direct2D geometry (shaped by DirectWrite, so a script font
/// keeps its joins), plus the bounds. The compositor then traces it like a pen.
mod outline {
    use std::cell::RefCell;
    use windows::core::{implement, Interface, Result, HSTRING};
    use windows::Foundation::Numerics::Matrix3x2;
    use windows::Win32::Foundation::{BOOL, E_NOTIMPL};
    use windows::Win32::Graphics::Direct2D::Common::*;
    use windows::Win32::Graphics::Direct2D::*;
    use windows::Win32::Graphics::DirectWrite::*;
    use windows::Win32::System::WinRT::Graphics::Direct2D::{IGeometrySource2DInterop, IGeometrySource2DInterop_Impl};

    thread_local! {
        static FACTORY: Option<ID2D1Factory> = unsafe { D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_MULTI_THREADED, None).ok() };
        static RUNS: RefCell<Vec<ID2D1Geometry>> = const { RefCell::new(Vec::new()) };
    }

    /// Catches each glyph run DirectWrite lays out and keeps its outline.
    #[implement(IDWriteTextRenderer)]
    struct Collect;

    impl IDWritePixelSnapping_Impl for Collect_Impl {
        fn IsPixelSnappingDisabled(&self, _: *const core::ffi::c_void) -> Result<BOOL> {
            Ok(BOOL(1))
        }
        fn GetCurrentTransform(&self, _: *const core::ffi::c_void, t: *mut DWRITE_MATRIX) -> Result<()> {
            unsafe { *t = DWRITE_MATRIX { m11: 1.0, m12: 0.0, m21: 0.0, m22: 1.0, dx: 0.0, dy: 0.0 } };
            Ok(())
        }
        fn GetPixelsPerDip(&self, _: *const core::ffi::c_void) -> Result<f32> {
            Ok(1.0)
        }
    }

    impl IDWriteTextRenderer_Impl for Collect_Impl {
        fn DrawGlyphRun(&self, _: *const core::ffi::c_void, x: f32, y: f32, _: DWRITE_MEASURING_MODE, run: *const DWRITE_GLYPH_RUN, _: *const DWRITE_GLYPH_RUN_DESCRIPTION, _: Option<&windows::core::IUnknown>) -> Result<()> {
            let Some(f) = FACTORY.with(|f| f.clone()) else { return Ok(()) };
            unsafe {
                let run = &*run;
                let Some(face) = run.fontFace.as_ref() else { return Ok(()) };
                let path = f.CreatePathGeometry()?;
                let sink = path.Open()?;
                let offsets = (!run.glyphOffsets.is_null()).then_some(run.glyphOffsets);
                let advances = (!run.glyphAdvances.is_null()).then_some(run.glyphAdvances);
                face.GetGlyphRunOutline(run.fontEmSize, run.glyphIndices, advances, offsets, run.glyphCount, run.isSideways, BOOL((run.bidiLevel & 1) as i32), &sink)?;
                sink.Close()?;
                let g = f.CreateTransformedGeometry(&path, &Matrix3x2::translation(x, y))?;
                RUNS.with(|r| r.borrow_mut().push(g.cast().unwrap()));
            }
            Ok(())
        }
        fn DrawUnderline(&self, _: *const core::ffi::c_void, _: f32, _: f32, _: *const DWRITE_UNDERLINE, _: Option<&windows::core::IUnknown>) -> Result<()> {
            Ok(())
        }
        fn DrawStrikethrough(&self, _: *const core::ffi::c_void, _: f32, _: f32, _: *const DWRITE_STRIKETHROUGH, _: Option<&windows::core::IUnknown>) -> Result<()> {
            Ok(())
        }
        fn DrawInlineObject(&self, _: *const core::ffi::c_void, _: f32, _: f32, _: Option<&IDWriteInlineObject>, _: BOOL, _: BOOL, _: Option<&windows::core::IUnknown>) -> Result<()> {
            Ok(())
        }
    }

    /// Hands a Direct2D geometry to Windows.UI.Composition (CompositionPath::Create).
    #[implement(windows::Graphics::IGeometrySource2D, IGeometrySource2DInterop)]
    struct Source(ID2D1Geometry);
    impl windows::Graphics::IGeometrySource2D_Impl for Source_Impl {}
    impl IGeometrySource2DInterop_Impl for Source_Impl {
        fn GetGeometry(&self) -> Result<ID2D1Geometry> {
            Ok(self.0.clone())
        }
        fn TryGetGeometryUsingFactory(&self, _: Option<&ID2D1Factory>) -> Result<ID2D1Geometry> {
            Err(E_NOTIMPL.into())
        }
    }

    fn path(points: impl FnOnce(&ID2D1GeometrySink)) -> Option<windows::UI::Composition::CompositionPath> {
        unsafe {
            let g = FACTORY.with(|f| f.clone())?.CreatePathGeometry().ok()?;
            let sink = g.Open().ok()?;
            points(&sink);
            sink.Close().ok()?;
            let src: windows::Graphics::IGeometrySource2D = Source(g.cast().ok()?).into();
            windows::UI::Composition::CompositionPath::Create(&src).ok()
        }
    }
    fn pt(p: (f64, f64)) -> D2D_POINT_2F {
        D2D_POINT_2F { x: p.0 as f32, y: p.1 as f32 }
    }

    /// An open curve from `a` to `b`, pulled towards `by`.
    pub fn curve(a: (f64, f64), by: (f64, f64), b: (f64, f64)) -> Option<windows::UI::Composition::CompositionPath> {
        path(|k| unsafe {
            k.BeginFigure(pt(a), D2D1_FIGURE_BEGIN_HOLLOW);
            k.AddQuadraticBezier(&D2D1_QUADRATIC_BEZIER_SEGMENT { point1: pt(by), point2: pt(b) });
            k.EndFigure(D2D1_FIGURE_END_OPEN);
        })
    }

    pub fn line(p: &[(f64, f64)]) -> Option<windows::UI::Composition::CompositionPath> {
        path(|k| unsafe {
            k.BeginFigure(pt(p[0]), D2D1_FIGURE_BEGIN_HOLLOW);
            p[1..].iter().for_each(|q| k.AddLine(pt(*q)));
            k.EndFigure(D2D1_FIGURE_END_OPEN);
        })
    }

    /// The text's outlines at `px` (layout px, origin at the layout's top-left) and their bounds.
    pub fn text(text: &str, family: &str, px: f32, weight: i32) -> Option<(windows::UI::Composition::CompositionPath, D2D_RECT_F)> {
        unsafe {
            let dw = &crate::gfx::gfx().dwrite;
            let fmt = dw.CreateTextFormat(&HSTRING::from(family), None, DWRITE_FONT_WEIGHT(weight), DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, px, windows::core::w!("en-us")).ok()?;
            let wide: Vec<u16> = text.encode_utf16().collect();
            let layout = dw.CreateTextLayout(&wide, &fmt, 100_000.0, 10_000.0).ok()?;
            RUNS.with(|r| r.borrow_mut().clear());
            let r: IDWriteTextRenderer = Collect.into();
            layout.Draw(None, &r, 0.0, 0.0).ok()?;
            let runs: Vec<Option<ID2D1Geometry>> = RUNS.with(|r| r.borrow_mut().drain(..).map(Some).collect());
            if runs.is_empty() {
                return None;
            }
            let group = FACTORY.with(|f| f.clone())?.CreateGeometryGroup(D2D1_FILL_MODE_WINDING, &runs).ok()?;
            let bounds = group.GetBounds(None).ok()?;
            let src: windows::Graphics::IGeometrySource2D = Source(group.cast().ok()?).into();
            Some((windows::UI::Composition::CompositionPath::Create(&src).ok()?, bounds))
        }
    }
}

/// Fonts for the handwritten greeting, most elegant first (all ship with Windows / Office).
const SCRIPT_FONTS: [&str; 3] = ["Edwardian Script ITC", "Segoe Script", "Gabriola"];

/// Quotes for the startup moment: (text, who).
const QUOTES: [(&str, &str); 32] = [
    ("You have a right to your actions, but never to their fruits.", "Bhagavad Gita 2.47"),
    ("Yoga is skill in action.", "Bhagavad Gita 2.50"),
    ("Better is one's own duty, though imperfect, than the duty of another well performed.", "Bhagavad Gita 3.35"),
    ("The mind is restless and hard to restrain, but it is subdued by practice.", "Bhagavad Gita 6.35"),
    ("A person is made by their faith. As one believes, so one becomes.", "Bhagavad Gita 17.3"),
    ("Arise, awake, and stop not till the goal is reached.", "Swami Vivekananda"),
    ("Take up one idea. Make that one idea your life.", "Swami Vivekananda"),
    ("You cannot believe in God until you believe in yourself.", "Swami Vivekananda"),
    ("Dream, dream, dream. Dreams transform into thoughts, and thoughts result in action.", "A. P. J. Abdul Kalam"),
    ("If you want to shine like a sun, first burn like a sun.", "A. P. J. Abdul Kalam"),
    ("Excellence is a continuous process and not an accident.", "A. P. J. Abdul Kalam"),
    ("Well done is better than well said.", "Benjamin Franklin"),
    ("Energy and persistence conquer all things.", "Benjamin Franklin"),
    ("The best way out is always through.", "Robert Frost"),
    ("Stay hungry, stay foolish.", "Steve Jobs"),
    ("The only way to do great work is to love what you do.", "Steve Jobs"),
    ("Talk is cheap. Show me the code.", "Linus Torvalds"),
    ("Premature optimization is the root of all evil.", "Donald Knuth"),
    ("Simplicity is prerequisite for reliability.", "Edsger W. Dijkstra"),
    ("Make it work, make it right, make it fast.", "Kent Beck"),
    ("The journey of a thousand miles begins with a single step.", "Lao Tzu"),
    ("Knowing is not enough; we must apply. Willing is not enough; we must do.", "Johann Wolfgang von Goethe"),
    ("We are what we repeatedly do.", "Will Durant"),
    ("Do what you can, with what you have, where you are.", "Theodore Roosevelt"),
    ("Discipline is the bridge between goals and accomplishment.", "Jim Rohn"),
    ("Motivation is what gets you started. Habit is what keeps you going.", "Jim Rohn"),
    ("Small deeds done are better than great deeds planned.", "Peter Marshall"),
    ("Nothing will work unless you do.", "Maya Angelou"),
    ("You miss 100% of the shots you don't take.", "Wayne Gretzky"),
    ("Hard work beats talent when talent doesn't work hard.", "Tim Notke"),
    ("Whatever you do will be insignificant, but it is very important that you do it.", "Mahatma Gandhi"),
    ("An ounce of practice is worth more than tons of preaching.", "Mahatma Gandhi"),
];

/// "Sunday, 22 November 2026".
fn date_line() -> String {
    const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{}, {} {} {}", DAYS[st.wDayOfWeek as usize % 7], st.wDay, MONTHS[(st.wMonth as usize).clamp(1, 12) - 1], st.wYear)
}

/// The two handwritten lines: a greeting (time of day, or `own` half the time) and your name.
fn greeting_lines(name: &str, own: &str) -> (String, String) {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let time = match st.wHour {
        5..=11 => "Good Morning",
        12..=16 => "Good Afternoon",
        17..=21 => "Good Evening",
        _ => "Hello, night owl",
    };
    let first = if !own.trim().is_empty() && rnd() < 0.5 { own.trim() } else { time };
    match name.trim() {
        "" => (String::new(), first.to_string()),
        n => (format!("{first},"), n.to_string()),
    }
}

fn gradient(cols: &[Color]) -> Option<windows::UI::Composition::CompositionLinearGradientBrush> {
    let c = comp();
    let b = c.CreateLinearGradientBrush().ok()?;
    let stops = b.ColorStops().ok()?;
    for (i, col) in cols.iter().enumerate() {
        let st = c.CreateColorGradientStopWithOffsetAndColor(i as f32 / (cols.len() - 1).max(1) as f32, *col).ok()?;
        stops.Append(&st).ok()?;
    }
    Some(b)
}

/// Linear scalar keyframes on any composition object (a geometry's TrimEnd: a steady pen).
fn anim_obj(o: &windows::UI::Composition::CompositionObject, prop: &str, keys: &[(f32, f32)], secs: f64, delay: f64) {
    let Ok(a) = comp().CreateScalarKeyFrameAnimation() else { return };
    for (t, k) in keys {
        let _ = a.InsertKeyFrame(*t, *k);
    }
    let _ = a.SetDuration(ts(secs));
    let _ = a.SetDelayTime(ts(delay));
    let _ = a.SetDelayBehavior(windows::UI::Composition::AnimationDelayBehavior::SetInitialValueBeforeDelay);
    let _ = o.StartAnimation(&prop.into(), &a);
}

/// The name written by hand: a fine pen traces the script outlines, then the letters fill in
/// solid and the pen line fades. `path`/`b` from outline::text, scaled by `k`, top-left at `at`.
fn write_name(root: &ContainerVisual, path: &windows::UI::Composition::CompositionPath, b: &windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F, k: f64, at: (f64, f64), col: Color, start: f64, secs: f64) -> Option<()> {
    use windows::UI::Composition::{CompositionStrokeCap, CompositionStrokeLineJoin};
    let c = comp();
    // Its own small area, not the whole screen: this is redrawn every frame while it's written.
    let pad = sd(8.0);
    let off = v2((pad - b.left as f64 * k) as f32, (pad - b.top as f64 * k) as f32);
    let size = v2(((b.right - b.left) as f64 * k + 2.0 * pad) as f32, ((b.bottom - b.top) as f64 * k + 2.0 * pad) as f32);
    let shape = |g: &windows::UI::Composition::CompositionPathGeometry| -> Option<windows::UI::Composition::CompositionSpriteShape> {
        let sh = c.CreateSpriteShapeWithGeometry(g).ok()?;
        let _ = sh.SetOffset(off);
        let _ = sh.SetScale(v2(k as f32, k as f32));
        Some(sh)
    };
    let layer = |sh: &windows::UI::Composition::CompositionSpriteShape| -> Option<windows::UI::Composition::ShapeVisual> {
        let v = c.CreateShapeVisual().ok()?;
        let _ = v.SetSize(size);
        let _ = v.SetOffset(v3((at.0 - pad) as f32, (at.1 - pad) as f32));
        v.Shapes().ok()?.Append(sh).ok()?;
        add(root, &v);
        Some(v)
    };
    let fill = shape(&c.CreatePathGeometryWithPath(path).ok()?)?;
    let _ = fill.SetFillBrush(&color_brush(col));
    let fill_v = layer(&fill)?;
    anim1(&fill_v.vis(), "Opacity", &[(0.0, 0.0), (1.0, 1.0)], 0.6, start + secs * 0.7);
    let g = c.CreatePathGeometryWithPath(path).ok()?;
    let _ = g.SetTrimEnd(0.0);
    let pen = shape(&g)?;
    let _ = pen.SetStrokeBrush(&color_brush(col));
    let _ = pen.SetStrokeThickness(s(1.4) / k as f32);
    let _ = pen.SetStrokeLineJoin(CompositionStrokeLineJoin::Round);
    let _ = pen.SetStrokeStartCap(CompositionStrokeCap::Round);
    let _ = pen.SetStrokeEndCap(CompositionStrokeCap::Round);
    let pen_v = layer(&pen)?;
    anim_obj(&g.cast().ok()?, "TrimEnd", &[(0.0, 0.0), (1.0, 1.0)], secs, start);
    anim1(&pen_v.vis(), "Opacity", &[(0.0, 1.0), (1.0, 0.0)], 0.5, start + secs + 0.2);
    Some(())
}

/// A text sprite (top-left at `at`) that fades up into place at `delay`. Returns its height.
fn fade_text(root: &ContainerVisual, keep: &mut Vec<Surface>, text: &str, font: Font, color: Color, max_w: f32, at: (f64, f64), delay: f64) -> f64 {
    let (tw, th) = measure(text, &font, max_w);
    let (w, h) = (tw + s(4.0), th + s(4.0));
    let Ok(mut surf) = Surface::new(w, h) else { return 0.0 };
    let _ = surf.draw(w, h, |dc| draw_text(dc, text, &font, 0.0, 0.0, w, h, color));
    let v = surf.sprite();
    add(root, &v);
    let vis: Visual = v.vis();
    keys3(&vis, "Offset", &[(0.0, v3z(at.0, at.1 + sd(12.0), 0.0), Ease::Lin), (1.0, v3z(at.0, at.1, 0.0), Ease::Expo)], 0.8, delay);
    anim1(&vis, "Opacity", &[(0.0, 0.0), (1.0, 1.0)], 0.6, delay);
    keep.push(surf);
    h as f64
}

/// Words that rise one after another out of an invisible slot (top-left at `at`). Returns the
/// line's height.
fn rise_words(root: &ContainerVisual, keep: &mut Vec<Surface>, text: &str, font: Font, color: Color, at: (f64, f64), delay: f64) -> f64 {
    let h = measure(text, &font, 10_000.0).1 as f64 + sd(6.0);
    let space = (measure("a a", &font, 1000.0).0 - 2.0 * measure("a", &font, 1000.0).0) as f64;
    let slot = container();
    slot.pos(at.0 as f32, at.1 as f32);
    RoundClip::attach(&slot).set(-sd(20.0) as f32, 0.0, 100_000.0, h as f32, 0.0);
    add(root, &slot);
    let mut x = 0.0;
    for (i, word) in text.split(' ').filter(|w| !w.is_empty()).enumerate() {
        let (ww, _) = measure(word, &font, 10_000.0);
        let w = ww + s(4.0);
        let Ok(mut surf) = Surface::new(w, h as f32) else { continue };
        let _ = surf.draw(w, h as f32, |dc| draw_text(dc, word, &font, 0.0, 0.0, w, h as f32, color));
        let v = surf.sprite();
        add(&slot, &v);
        let vis: Visual = v.vis();
        let d = delay + i as f64 * 0.09;
        keys3(&vis, "Offset", &[(0.0, v3z(x, h, 0.0), Ease::Lin), (1.0, v3z(x, 0.0, 0.0), Ease::Expo)], 0.75, d);
        anim1(&vis, "Opacity", &[(0.0, 0.0), (1.0, 1.0)], 0.4, d);
        keep.push(surf);
        x += ww as f64 + space;
    }
    h
}

/// A Gaussian-blurred picture of the screen rect `r` (screen px), and whether the screen is
/// bright. Drawn ourselves on the GPU (Direct2D), so the frosted look works even with Windows'
/// transparency effects off.
fn blurred_screen(r: Rect, sigma: f32) -> Option<(Surface, bool)> {
    blur_image(&crate::ghost::capture_screen(r)?, sigma)
}

/// The desktop wallpaper, cropped to fill `r` at half resolution and blurred: what the greeting
/// stands on. Ready in advance (it's made when the PC locks), so unlocking shows it at once.
pub(super) fn blurred_wallpaper(r: Rect, sigma: f32) -> Option<(Surface, bool)> {
    use windows::Win32::Graphics::Imaging::*;
    let mut buf = [0u16; 520];
    unsafe {
        let _ = SystemParametersInfoW(SPI_GETDESKWALLPAPER, buf.len() as u32, Some(buf.as_mut_ptr() as _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
    }
    let set = std::path::PathBuf::from(String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)]));
    let copy = std::env::var_os("APPDATA").map(|a| std::path::PathBuf::from(a).join(r"Microsoft\Windows\Themes\TranscodedWallpaper"));
    let img = [Some(set).filter(|p| p.is_file()), copy].into_iter().flatten().find_map(|p| std::fs::read(p).ok().and_then(|b| decode_image(&b)))?;
    // Cover: scale to fill, crop the middle.
    let (w, h) = ((r.w / 2.0) as u32, (r.h / 2.0) as u32);
    let (iw, ih) = image_size(&img);
    let k = (w as f64 / iw.max(1) as f64).max(h as f64 / ih.max(1) as f64);
    let (sw, sh) = (((iw as f64 * k).ceil() as u32).max(w), ((ih as f64 * k).ceil() as u32).max(h));
    unsafe {
        let wic = &gfx().wic;
        let scaler = wic.CreateBitmapScaler().ok()?;
        scaler.Initialize(&img, sw, sh, WICBitmapInterpolationModeFant).ok()?;
        let clip = wic.CreateBitmapClipper().ok()?;
        clip.Initialize(&scaler, &WICRect { X: ((sw - w) / 2) as i32, Y: ((sh - h) / 2) as i32, Width: w as i32, Height: h as i32 }).ok()?;
        blur_image(&clip.cast().ok()?, sigma / 2.0)
    }
}

/// `src` Gaussian-blurred into a surface of its size, and whether it's bright overall.
fn blur_image(src: &windows::Win32::Graphics::Imaging::IWICBitmapSource, sigma: f32) -> Option<(Surface, bool)> {
    use windows::Win32::Graphics::Direct2D::Common::D2D1_COMPOSITE_MODE_SOURCE_OVER;
    use windows::Win32::Graphics::Direct2D::*;
    use windows::Win32::Graphics::Imaging::*;
    let bright = average_color(src).is_some_and(|c| 0.2126 * c.R as f64 + 0.7152 * c.G as f64 + 0.0722 * c.B as f64 > 140.0);
    let (iw, ih) = image_size(src);
    let (w, h) = (iw as f32, ih as f32);
    let mut surf = Surface::new(w, h).ok()?;
    surf.draw(w, h, |dc| unsafe {
        let Ok(conv) = gfx().wic.CreateFormatConverter() else { return };
        if conv.Initialize(src, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut).is_err() {
            return;
        }
        let (Ok(bmp), Ok(blur)) = (dc.CreateBitmapFromWicBitmap(&conv, None), dc.CreateEffect(&CLSID_D2D1GaussianBlur)) else { return };
        blur.SetInput(0, &bmp, true);
        let _ = blur.SetValue(D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32, D2D1_PROPERTY_TYPE_FLOAT, &sigma.to_le_bytes());
        // Hard borders: the edges stay solid instead of fading to transparent.
        let _ = blur.SetValue(D2D1_GAUSSIANBLUR_PROP_BORDER_MODE.0 as u32, D2D1_PROPERTY_TYPE_ENUM, &1u32.to_le_bytes());
        if let Ok(out) = blur.GetOutput() {
            let _ = dc.DrawImage(&out, None, None, D2D1_INTERPOLATION_MODE_LINEAR, D2D1_COMPOSITE_MODE_SOURCE_OVER);
        }
    })
    .ok()?;
    Some((surf, bright))
}

/// The startup moment, in liquid glass: the desktop blurs and dims, a frosted glass sheet swells
/// up, a light sweeps across it, the greeting rises word by word ("Good Morning," /
/// your own greeting), your name writes itself by hand in script, the date and a quote
/// fade up, and the sheet squashes and drops away like a drop of liquid. Returns its length (s).
fn intro(fx: &mut Layer, keep: &mut Vec<Surface>, ready: Option<(Surface, bool)>) -> f64 {
    fx.begin();
    let mon = fx.local(win::primary_monitor().rect);
    let total = 6.2;
    let out_at = 4.9;
    let t = |sec: f64| (sec / total) as f32;
    // The desktop, blurred (our own blur: see blurred_screen) and dimmed.
    let rect = win::primary_monitor().rect;
    let (frost, bright) = match ready.or_else(|| blurred_wallpaper(rect, s(26.0))).or_else(|| blurred_screen(rect, s(26.0))) {
        Some((f, b)) => (Some(f), b),
        None => (None, false),
    };
    // Ink that reads on the glass: dark on a bright screen (a white page behind), white on a dark one.
    let (ink, subink) = if bright { (rgba(22, 24, 30, 255), rgba(78, 84, 98, 255)) } else { (rgba(255, 255, 255, 255), rgba(200, 206, 222, 255)) };
    let back = container();
    back.pos(mon.x as f32, mon.y as f32);
    back.size(mon.w as f32, mon.h as f32);
    let blur = sprite();
    match &frost {
        Some(f) => {
            let _ = blur.SetBrush(&f.brush);
        }
        None => {
            let _ = blur.SetBrush(&color_brush(rgba(14, 16, 22, 255)));
        }
    }
    blur.size(mon.w as f32, mon.h as f32);
    add(&back, &blur);
    let dim = sprite();
    let _ = dim.SetBrush(&color_brush(if bright { rgba(0, 0, 0, 46) } else { rgba(0, 0, 0, 110) }));
    dim.size(mon.w as f32, mon.h as f32);
    add(&back, &dim);
    add(&fx.root, &back);
    anim1(&back.vis(), "Opacity", &[(0.0, 0.0), (t(0.3), 1.0), (t(out_at + 0.15), 1.0), (t(out_at + 1.0), 0.0), (1.0, 0.0)], total, 0.0);
    // What goes on the sheet, measured first so the glass fits it.
    let (l1, l2) = greeting_lines(&crate::theme::settings().your_name, &crate::theme::settings().greeting);
    let pad = sd(52.0);
    let gfont = Font::display(40.0, 600);
    let dfont = Font::display(14.0, 600);
    let qfont = Font { family: FONT_DISPLAY, size: 19.0, weight: 400, center: false, wrap: true };
    let afont = Font::display(14.0, 400);
    let max_inner = (mon.w * 0.8 - 2.0 * pad).min(sd(860.0));
    let script = SCRIPT_FONTS.iter().find_map(|f| outline::text(&l2, f, s(124.0), 400));
    let (nw, nh, k) = match &script {
        Some((_, b)) => {
            let (bw, bh) = ((b.right - b.left) as f64, (b.bottom - b.top) as f64);
            let k = (max_inner / bw.max(1.0)).min(1.0);
            (bw * k, bh * k, k)
        }
        None => {
            let (w, h) = measure(&l2, &Font::display(64.0, 600), max_inner as f32);
            (w as f64, h as f64, 1.0)
        }
    };
    let gw = if l1.is_empty() { 0.0 } else { measure(&l1, &gfont, 10_000.0).0 as f64 };
    let inner = gw.max(nw).max(sd(560.0)).min(max_inner);
    let date = date_line().to_uppercase();
    let (q, who) = QUOTES[(rnd() * QUOTES.len() as f64) as usize % QUOTES.len()];
    let quote = format!("\u{201C}{q}\u{201D}");
    let gh = if l1.is_empty() { 0.0 } else { measure(&l1, &gfont, 10_000.0).1 as f64 + sd(6.0) };
    let dh = measure(&date, &dfont, inner as f32).1 as f64 + s(4.0) as f64;
    let qh = measure(&quote, &qfont, inner as f32).1 as f64 + s(4.0) as f64;
    let ah = measure(who, &afont, inner as f32).1 as f64 + s(4.0) as f64;
    let (w, h) = (inner + 2.0 * pad, pad + gh + nh + sd(26.0) + dh + sd(12.0) + qh + sd(6.0) + ah + pad);
    let (sx, sy) = (mon.x + (mon.w - w) / 2.0, mon.y + (mon.h - h) / 2.0 - sd(16.0));
    let radius = sd(34.0);
    // The glass sheet: a soft shadow, the blurred desktop seen through frosted glass (lighter
    // than around it), and a fine bright rim that catches the light at the top.
    let sheet = container();
    sheet.size(w as f32, h as f32);
    let _ = sheet.vis().SetCenterPoint(v3((w / 2.0) as f32, h as f32));
    if let Ok(sh) = Shadow::new(radius as f32, s(40.0), s(14.0), 0.28) {
        let m = sh.margin();
        let sv = sprite();
        let _ = sv.SetBrush(&sh.brush);
        sv.frame(-m, -m, w as f32 + 2.0 * m, h as f32 + 2.0 * m);
        add(&sheet, &sv);
    }
    let pane = container();
    pane.size(w as f32, h as f32);
    RoundClip::attach(&pane).set(0.0, 0.0, w as f32, h as f32, radius as f32);
    if let Some(f) = &frost {
        let seen = sprite();
        let _ = seen.SetBrush(&f.brush);
        seen.frame((mon.x - sx) as f32, (mon.y - sy) as f32, mon.w as f32, mon.h as f32);
        add(&pane, &seen);
    }
    let tint = sprite();
    let _ = tint.SetBrush(&color_brush(if bright { rgba(255, 255, 255, 120) } else { rgba(255, 255, 255, 26) }));
    tint.size(w as f32, h as f32);
    add(&pane, &tint);
    add(&sheet, &pane);
    if let (Ok(rim), Ok(geo)) = (comp().CreateShapeVisual(), comp().CreateRoundedRectangleGeometry()) {
        let half = s(0.5);
        let _ = geo.SetOffset(v2(half, half));
        let _ = geo.SetSize(v2(w as f32 - 2.0 * half, h as f32 - 2.0 * half));
        let _ = geo.SetCornerRadius(v2(radius as f32, radius as f32));
        if let (Ok(shape), Some(rb)) = (comp().CreateSpriteShapeWithGeometry(&geo), gradient(&[rgba(255, 255, 255, 150), rgba(255, 255, 255, 20), rgba(255, 255, 255, 60)])) {
            let _ = rb.SetStartPoint(v2(0.0, 0.0));
            let _ = rb.SetEndPoint(v2(0.0, 1.0));
            let _ = shape.SetStrokeBrush(&rb);
            let _ = shape.SetStrokeThickness(s(1.0));
            if let Ok(list) = rim.Shapes() {
                let _ = list.Append(&shape);
            }
            rim.size(w as f32, h as f32);
            add(&sheet, &rim);
        }
    }
    // A band of light sweeping across the glass.
    let sweep = container();
    sweep.size(w as f32, h as f32);
    RoundClip::attach(&sweep).set(0.0, 0.0, w as f32, h as f32, radius as f32);
    let band = sprite();
    let bw = sd(240.0);
    if let Some(gb) = gradient(&[rgba(255, 255, 255, 0), rgba(255, 255, 255, if bright { 150 } else { 46 }), rgba(255, 255, 255, 0)]) {
        let _ = band.SetBrush(&gb);
    }
    band.size(bw as f32, (h * 2.0) as f32);
    let _ = band.SetCenterPoint(v3((bw / 2.0) as f32, h as f32));
    let _ = band.SetRotationAngleInDegrees(18.0);
    add(&sweep, &band);
    keys3(&band.vis(), "Offset", &[(0.0, v3z(-bw * 1.6, -h / 2.0, 0.0), Ease::Lin), (1.0, v3z(w + bw, -h / 2.0, 0.0), Ease::Out)], 1.2, 0.45);
    add(&sheet, &sweep);
    // The words.
    let mut y = pad;
    if !l1.is_empty() {
        y += rise_words(&sheet, keep, &l1, gfont, ink, (pad, y), 0.4);
    }
    match &script {
        Some((path, b)) => {
            write_name(&sheet, path, b, k, (pad, y), ink, 0.8, 1.05);
        }
        None => {
            fade_text(&sheet, keep, &l2, Font::display(64.0, 600), ink, max_inner as f32, (pad, y), 0.8);
        }
    }
    y += nh + sd(26.0);
    y += fade_text(&sheet, keep, &date, dfont, subink, inner as f32, (pad, y), 1.9) + sd(12.0);
    y += fade_text(&sheet, keep, &quote, qfont, ink, inner as f32, (pad, y), 2.1) + sd(6.0);
    fade_text(&sheet, keep, who, afont, subink, inner as f32, (pad, y), 2.3);
    add(&fx.root, &sheet);
    // In: swells up from below with a soft overshoot, like a glass bubble.
    // Out: squashes a little, then drops away and thins out, like a drop of liquid.
    let (home, low) = (v3z(sx, sy, 0.0), v3z(sx, sy + sd(70.0), 0.0));
    let sv: Visual = sheet.vis();
    keys3(&sv, "Offset", &[(0.0, v3z(sx, sy + sd(44.0), 0.0), Ease::Lin), (t(0.65), home, Ease::Back), (t(out_at + 0.18), home, Ease::Lin), (t(out_at + 0.85), low, Ease::In), (1.0, low, Ease::Lin)], total, 0.0);
    keys3(&sv, "Scale", &[(0.0, v3z(0.9, 0.9, 1.0), Ease::Lin), (t(0.65), v3z(1.0, 1.0, 1.0), Ease::Back), (t(out_at), v3z(1.0, 1.0, 1.0), Ease::Lin), (t(out_at + 0.18), v3z(1.04, 0.93, 1.0), Ease::Out), (t(out_at + 0.85), v3z(0.86, 0.8, 1.0), Ease::In), (1.0, v3z(0.86, 0.8, 1.0), Ease::Lin)], total, 0.0);
    anim1(&sv, "Opacity", &[(0.0, 0.0), (t(0.3), 1.0), (t(out_at + 0.3), 1.0), (t(out_at + 0.85), 0.0), (1.0, 0.0)], total, 0.0);
    keep.extend(frost);
    play(Sound::Chime);
    total + 0.1
}

/// When you signed in to this Windows session (unix seconds).
fn logon_time() -> Option<u64> {
    use windows::Win32::System::RemoteDesktop::*;
    unsafe {
        let mut buf = windows::core::PWSTR::null();
        let mut n = 0u32;
        WTSQuerySessionInformationW(WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTSSessionInfo, &mut buf, &mut n).ok()?;
        let ft = (n as usize >= std::mem::size_of::<WTSINFOW>()).then(|| (*(buf.0 as *const WTSINFOW)).LogonTime);
        WTSFreeMemory(buf.0 as _);
        // FILETIME: 100 ns ticks since 1601.
        ft.filter(|t| *t > 0).map(|t| (t as u64 / 10_000_000).saturating_sub(11_644_473_600))
    }
}

// ───────────────────────────── special days ─────────────────────────────

fn today() -> (u16, u16, u16, u16) {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    (st.wYear, st.wMonth, st.wDay, st.wHour)
}

/// "2006-07-21" or "07-21" → (birth year if given, month, day).
pub(super) fn parse_birthday(s: &str) -> Option<(Option<u16>, u16, u16)> {
    let p: Vec<u16> = s.trim().split('-').map(|x| x.parse().ok()).collect::<Option<_>>()?;
    let (y, m, d) = match p[..] {
        [y, m, d] => (Some(y), m, d),
        [m, d] => (None, m, d),
        _ => return None,
    };
    ((1..=12).contains(&m) && (1..=31).contains(&d)).then_some((y, m, d))
}

fn ordinal(n: u16) -> String {
    let suf = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suf}")
}

/// An exam-ish word in a calendar title.
fn is_exam(title: &str) -> bool {
    title.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(|w| matches!(w, "exam" | "exams" | "test" | "quiz" | "viva" | "midsem" | "endsem" | "midterm" | "midterms" | "finals"))
}

fn exam_today() -> bool {
    use super::calendar as cal;
    let day = 86_400;
    let today0 = cal::local_to_utc(cal::utc_to_local(cal::now()).div_euclid(day) * day);
    cal::all().iter().any(|a| a.start < today0 + day && a.end.max(a.start + 1) > today0 && is_exam(&a.title))
}

/// What has already been celebrated (so a restart doesn't celebrate twice).
fn state_path() -> Option<std::path::PathBuf> {
    crate::install::data_root("APPDATA").map(|a| std::path::PathBuf::from(a).join(crate::DATA_DIR).join("fun.json"))
}
fn load_state() -> serde_json::Value {
    state_path().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| serde_json::json!({}))
}
fn save_state(v: &serde_json::Value) {
    if let Some(p) = state_path() {
        let _ = std::fs::write(p, v.to_string());
    }
}

// ───────────────────────────── island moments ─────────────────────────────

fn greeting() -> &'static str {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    match st.wHour {
        5..=11 => "Good morning",
        12..=16 => "Good afternoon",
        17..=21 => "Good evening",
        _ => "Up late, huh?",
    }
}

/// Sleepy eyes that open, stretch, blink and look around, with a line beside them.
struct Yawn {
    root: ContainerVisual,
    eyes: Surface,
    label: Label,
    t: f64,
}

impl Yawn {
    fn new() -> Yawn {
        let root = container();
        let h = island::content_height();
        let eyes = Surface::new(h * 1.6, h).expect("surface");
        add(&root, &eyes.sprite());
        let label = Label::new("zzz", Font::semibold(13.0), palette().text, 260.0);
        add(&root, &label.visual);
        let mut y = Yawn { root, eyes, label, t: 0.0 };
        y.draw();
        y
    }

    /// (how open 0..1, look −1..1, bob px)
    fn pose(&self) -> (f32, f32, f32) {
        let t = self.t as f32;
        let h = island::content_height();
        match t {
            t if t < 0.9 => (0.08, 0.0, (t * 5.0).sin() * h * 0.03),
            t if t < 1.8 => (0.3 + 0.08 * (t * 18.0).sin(), 0.0, -h * 0.06),
            t if t < 2.1 => (0.3 + 0.75 * ((t - 1.8) / 0.3), 0.0, 0.0),
            t if t < 2.3 => (1.0, 0.0, 0.0),
            t if t < 2.42 => (0.1, 0.0, 0.0),
            t if t < 2.7 => (1.0, 0.0, 0.0),
            t if t < 3.1 => (1.0, -1.0, 0.0),
            t if t < 3.5 => (1.0, 1.0, 0.0),
            _ => (1.0, 0.0, 0.0),
        }
    }

    fn draw(&mut self) {
        use windows::Win32::Graphics::Direct2D::Common::D2D_POINT_2F;
        use windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE;
        let (open, look, bob) = self.pose();
        let h = island::content_height();
        let w = h * 1.6;
        let col = palette().text;
        let _ = self.eyes.draw(w, h, |dc| {
            let b = brush(dc, col);
            let (rx, ry) = (h * 0.16, (h * 0.26 * open).max(h * 0.035));
            for ex in [w * 0.3, w * 0.7] {
                let p = D2D_POINT_2F { x: ex + look * h * 0.12, y: h / 2.0 + bob };
                unsafe { dc.FillEllipse(&D2D1_ELLIPSE { point: p, radiusX: rx, radiusY: ry }, &b) };
            }
        });
        let text = match self.t {
            t if t < 0.9 => "zzz",
            t if t < 1.9 => "*yaaawn*",
            _ => greeting(),
        };
        self.label.set_text(text);
        self.label.pos(w + s(6.0), (h - self.label.h) / 2.0);
    }
}

impl View for Yawn {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        let h = island::content_height();
        (h * 1.6 + s(6.0) + self.label.w, h)
    }
    fn tick(&mut self, dt: f64) -> bool {
        self.t += dt;
        self.draw();
        self.t < 4.0
    }
}

/// Short enough for the island.
const PUNCHLINES: [&str; 6] = ["Me! Welcome back", "Boo. Don't cry!", "Lettuce. Let us in!", "Claude. Missed you!", "Nobody. Just knocking", "Oh. It's you again."];

/// "Knock knock" (two knocks shake it) → "Who's there?" → a punchline.
struct Knock {
    root: ContainerVisual,
    label: Label,
    punch: &'static str,
    t: f64,
}

impl Knock {
    fn new() -> Knock {
        let root = container();
        let label = Label::new("Knock knock", Font::semibold(13.0), palette().text, 320.0);
        add(&root, &label.visual);
        let punch = PUNCHLINES[(rnd() * PUNCHLINES.len() as f64) as usize % PUNCHLINES.len()];
        play(Sound::Knock);
        let mut k = Knock { root, label, punch, t: 0.0 };
        k.layout();
        k
    }
    fn layout(&mut self) {
        let text = match self.t {
            t if t < 1.5 => "Knock knock",
            t if t < 3.0 => "Who's there?",
            _ => self.punch,
        };
        self.label.set_text(text);
        // Each knock jolts the text sideways for a moment.
        let jolt = [0.0, 0.2].iter().map(|k| (self.t - k).max(0.0)).map(|d| if d < 0.16 { (d * 90.0).sin() * (1.0 - d / 0.16) } else { 0.0 }).sum::<f64>();
        self.label.pos(s(3.0) + (jolt * sd(3.0)) as f32, (island::content_height() - self.label.h) / 2.0);
    }
}

impl View for Knock {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.label.w + s(6.0), island::content_height())
    }
    fn tick(&mut self, dt: f64) -> bool {
        self.t += dt;
        self.layout();
        self.t < 3.2
    }
}

struct Note {
    root: ContainerVisual,
    label: Label,
}
impl Note {
    fn new(text: &str) -> Note {
        let root = container();
        let label = Label::new(text, Font::semibold(13.0), palette().text, 360.0);
        add(&root, &label.visual);
        label.pos(0.0, (island::content_height() - label.h) / 2.0);
        Note { root, label }
    }
}
impl View for Note {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.label.w, island::content_height())
    }
}

fn say(text: &str, secs: f64) {
    island::show(Activity { key: "fun".into(), priority: 85, view: ui::view(Note::new(text)), expanded: None, duration: Some(secs), on_click: None });
}

// ───────────────────────────── desktop icons ─────────────────────────────

/// The desktop's icon list (Explorer's SysListView32).
fn desktop_listview() -> Option<HWND> {
    unsafe {
        let mut dv = FindWindowExW(FindWindowW(w!("Progman"), None).ok()?, None, w!("SHELLDLL_DefView"), None).ok();
        let mut wk = HWND::default();
        while dv.is_none() {
            wk = FindWindowExW(None, wk, w!("WorkerW"), None).ok()?;
            dv = FindWindowExW(wk, None, w!("SHELLDLL_DefView"), None).ok();
        }
        FindWindowExW(dv?, None, w!("SysListView32"), None).ok()
    }
}

/// "Show desktop icons" is off in the desktop's View menu.
pub(super) fn icons_hidden_by_user() -> bool {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let mut v = 0u32;
    let mut n = 4u32;
    unsafe {
        RegGetValueW(HKEY_CURRENT_USER, w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced"), w!("HideIcons"), RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as _), Some(&mut n)).is_ok() && v == 1
    }
}

pub(super) fn show_desktop_icons(on: bool) {
    if let Some(lv) = desktop_listview() {
        unsafe {
            let _ = ShowWindow(lv, if on { SW_SHOWNA } else { SW_HIDE });
        }
    }
}

/// Every desktop icon: its centre (screen px) and picture (HBITMAP), read through the desktop's
/// shell view. Slow (tens of ms per icon): worker thread only.
fn read_desktop_icons(px: i32) -> Vec<((f64, f64), isize)> {
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::System::Com::*;
    use windows::core::VARIANT;
    use windows::Win32::UI::Shell::*;
    let mut out = Vec::new();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let mut run = || -> windows::core::Result<()> {
            let sw: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)?;
            let loc = VARIANT::from(CSIDL_DESKTOP as i32);
            let root = VARIANT::default();
            let mut hwnd = 0i32;
            let disp = sw.FindWindowSW(&loc, &root, SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH)?;
            let sp: IServiceProvider = disp.cast()?;
            let browser: IShellBrowser = sp.QueryService(&SID_STopLevelBrowser)?;
            let view = browser.QueryActiveShellView()?;
            let fv: IFolderView = view.cast()?;
            let folder: IShellFolder = fv.GetFolder()?;
            let lv = desktop_listview().ok_or_else(windows::core::Error::empty)?;
            let mut org = POINT::default();
            let _ = ClientToScreen(lv, &mut org);
            let mut cell = POINT::default();
            let _ = fv.GetSpacing(&mut cell);
            for i in 0..fv.ItemCount(SVGIO_ALLVIEW)? {
                let Ok(pidl) = fv.Item(i) else { continue };
                let pos = fv.GetItemPosition(pidl);
                // By parsing name (a path, or "::{GUID}" for This PC and friends): the same way
                // the dock loads icons.
                let mut sr = windows::Win32::UI::Shell::Common::STRRET::default();
                let mut name = windows::core::PWSTR::null();
                let path = folder.GetDisplayNameOf(pidl, SHGDN_FORPARSING, &mut sr).and_then(|_| StrRetToStrW(&mut sr, Some(pidl), &mut name)).map(|_| {
                    let p = name.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(name.0 as _));
                    p
                });
                CoTaskMemFree(Some(pidl as _));
                if let (Ok(p), Ok(path)) = (pos, path) {
                    if let Some(hbm) = crate::apps::icon_hbitmap(&path, px, true) {
                        let c = ((org.x + p.x) as f64 + cell.x as f64 / 2.0, (org.y + p.y) as f64 + 3.0 + px as f64 / 2.0);
                        out.push((c, hbm));
                    }
                }
            }
            Ok(())
        };
        if let Err(e) = run() {
            crate::dlog(&format!("fun: desktop icons: {e}"));
        }
        CoUninitialize();
    }
    out
}

struct Icon {
    sprite: SpriteVisual,
    _surf: Surface,
    home: (f64, f64),
    p: (f64, f64),
    v: (f64, f64),
    /// Angle and spin (degrees, degrees/s).
    a: f64,
    w: f64,
    /// Tidy springs (x, y, angle).
    tidy: Option<(Spring, Spring, Spring)>,
    landed: bool,
}

#[derive(PartialEq, Clone, Copy)]
enum Mode {
    /// Icons rain down into their places (wake-up), then hand over to the real ones.
    Avalanche,
    /// Icons fall into a pile you can grab and toss.
    Gravity,
    /// Back to their places, then hand over to the real ones.
    Tidy,
}

struct Desk {
    icons: Vec<Icon>,
    mode: Mode,
    size: f64,
    /// Bottom-of-work-area floor and walls (layer px).
    floor: f64,
    walls: (f64, f64),
    /// Grabbed icon, grab offset, recent pointer samples (for the throw).
    grab: Option<(usize, (f64, f64), Vec<(Instant, f64, f64)>)>,
    settled: Option<Instant>,
    region_at: Instant,
    /// Pointer x samples for the shake-to-tidy gesture.
    shake: Vec<(Instant, i32)>,
}

impl Desk {
    fn build(layer: &Layer, mode: Mode, icons: Vec<((f64, f64), isize)>, px: f64) -> Option<Desk> {
        let mut list = Vec::new();
        for ((x, y), hbm) in icons {
            let Some(src) = crate::apps::icon_from_hbitmap(hbm) else { continue };
            let Ok(mut surf) = Surface::new(px as f32, px as f32) else { continue };
            if surf.draw(px as f32, px as f32, |dc| draw_bitmap(dc, &src, 0.0, 0.0, px as f32, px as f32)).is_err() {
                continue;
            }
            let sp = surf.sprite();
            let _ = sp.SetCenterPoint(v3((px / 2.0) as f32, (px / 2.0) as f32));
            add(&layer.root, &sp);
            let home = (x - layer.origin.0, y - layer.origin.1);
            let (p, v) = match mode {
                Mode::Avalanche => ((home.0, -px - range(0.0, sd(500.0))), (0.0, 0.0)),
                _ => (home, (range(-1.0, 1.0) * sd(120.0), -range(0.0, sd(200.0)))),
            };
            list.push(Icon { sprite: sp, _surf: surf, home, p, v, a: 0.0, w: if mode == Mode::Gravity { range(-90.0, 90.0) } else { 0.0 }, tidy: None, landed: false });
        }
        if list.is_empty() {
            return None;
        }
        let work = layer.local(win::primary_monitor().work);
        Some(Desk { icons: list, mode, size: px, floor: work.bottom(), walls: (work.x, work.right()), grab: None, settled: None, region_at: Instant::now(), shake: Vec::new() })
    }

    fn tidy(&mut self) {
        self.mode = Mode::Tidy;
        self.grab = None;
        for (i, ic) in self.icons.iter_mut().enumerate() {
            let spec = motion::SpringSpec { response: 0.5 + 0.02 * (i % 10) as f64, damping: 0.75 };
            let a = ((ic.a + 180.0).rem_euclid(360.0)) - 180.0;
            let mut sx = Spring::new(ic.p.0, spec);
            let mut sy = Spring::new(ic.p.1, spec);
            let mut sa = Spring::new(a, spec);
            sx.set(ic.home.0);
            sy.set(ic.home.1);
            sa.set(0.0);
            ic.tidy = Some((sx, sy, sa));
        }
        self.settled = None;
    }

    /// Advance one frame. Returns false once it should hand over to the real icons.
    fn step(&mut self, dt: f64) -> bool {
        let g = sd(2600.0);
        let r = self.size * 0.42;
        match self.mode {
            Mode::Avalanche => {
                let mut all = true;
                for ic in &mut self.icons {
                    if ic.landed {
                        continue;
                    }
                    all = false;
                    ic.v.1 += g * dt;
                    ic.p.1 += ic.v.1 * dt;
                    if ic.p.1 >= ic.home.1 {
                        ic.p.1 = ic.home.1;
                        ic.v.1 = -ic.v.1 * 0.38;
                        if ic.v.1.abs() < sd(90.0) {
                            ic.landed = true;
                        }
                    }
                }
                if all && self.settled.is_none() {
                    self.settled = Some(Instant::now());
                }
            }
            Mode::Tidy => {
                let mut moving = false;
                for ic in &mut self.icons {
                    if let Some((sx, sy, sa)) = &mut ic.tidy {
                        moving |= sx.step(dt) | sy.step(dt) | sa.step(dt);
                        ic.p = (sx.value, sy.value);
                        ic.a = sa.value;
                    }
                }
                if !moving && self.settled.is_none() {
                    self.settled = Some(Instant::now());
                }
            }
            Mode::Gravity => {
                let grabbed = self.grab.as_ref().map(|g| g.0);
                let n = 3;
                let h = dt / n as f64;
                for _ in 0..n {
                    for (i, ic) in self.icons.iter_mut().enumerate() {
                        if Some(i) == grabbed {
                            continue;
                        }
                        ic.v.1 += g * h;
                        ic.v.0 *= 1.0 - 0.3 * h;
                        ic.p.0 += ic.v.0 * h;
                        ic.p.1 += ic.v.1 * h;
                        let on_floor = ic.p.1 >= self.floor - r;
                        if on_floor {
                            ic.p.1 = self.floor - r;
                            if ic.v.1 > 0.0 {
                                ic.v.1 = -ic.v.1 * 0.3;
                            }
                            ic.v.0 *= 1.0 - 4.0 * h;
                            // Rolls along the floor.
                            ic.w = ic.v.0 / r * 57.3;
                        } else {
                            ic.w *= 1.0 - 0.5 * h;
                        }
                        if ic.p.0 < self.walls.0 + r {
                            ic.p.0 = self.walls.0 + r;
                            ic.v.0 = ic.v.0.abs() * 0.4;
                        }
                        if ic.p.0 > self.walls.1 - r {
                            ic.p.0 = self.walls.1 - r;
                            ic.v.0 = -ic.v.0.abs() * 0.4;
                        }
                        ic.a += ic.w * h;
                    }
                    // ponytail: O(n²) circle collisions; fine for a desktop's worth of icons.
                    let m = self.icons.len();
                    for i in 0..m {
                        for j in (i + 1)..m {
                            let (a, b) = (self.icons[i].p, self.icons[j].p);
                            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
                            let d = (dx * dx + dy * dy).sqrt();
                            let min = 2.0 * r;
                            if d >= min || d < 1e-6 {
                                continue;
                            }
                            let (nx, ny) = (dx / d, dy / d);
                            let push = min - d;
                            let (fi, fj) = match (Some(i) == grabbed, Some(j) == grabbed) {
                                (true, _) => (0.0, 1.0),
                                (_, true) => (1.0, 0.0),
                                _ => (0.5, 0.5),
                            };
                            self.icons[i].p.0 -= nx * push * fi;
                            self.icons[i].p.1 -= ny * push * fi;
                            self.icons[j].p.0 += nx * push * fj;
                            self.icons[j].p.1 += ny * push * fj;
                            let (va, vb) = (self.icons[i].v, self.icons[j].v);
                            let vn = (vb.0 - va.0) * nx + (vb.1 - va.1) * ny;
                            if vn < 0.0 {
                                let k = -(1.2) * vn;
                                self.icons[i].v.0 -= nx * k * fi;
                                self.icons[i].v.1 -= ny * k * fi;
                                self.icons[j].v.0 += nx * k * fj;
                                self.icons[j].v.1 += ny * k * fj;
                            }
                        }
                    }
                }
            }
        }
        for ic in &self.icons {
            ic.sprite.pos((ic.p.0 - self.size / 2.0) as f32, (ic.p.1 - self.size / 2.0) as f32);
            let _ = ic.sprite.SetRotationAngleInDegrees(ic.a as f32);
        }
        !self.settled.is_some_and(|t| t.elapsed().as_secs_f64() > 0.35)
    }

    /// Whether anything still moves (frames can stop while a pile just sits there).
    fn moving(&self) -> bool {
        self.mode != Mode::Gravity || self.grab.is_some() || self.icons.iter().any(|ic| ic.v.0.abs() + ic.v.1.abs() > sd(25.0) || ic.w.abs() > 5.0)
    }

    fn region(&self) -> Vec<(Rect, f64)> {
        self.icons.iter().map(|ic| (Rect::centered(ic.p.0, ic.p.1, self.size, self.size).inflate(sd(6.0), sd(6.0)), 0.0)).collect()
    }

    fn hit(&self, x: f64, y: f64) -> Option<usize> {
        let r = self.size * 0.5;
        self.icons.iter().rposition(|ic| (ic.p.0 - x).abs() < r && (ic.p.1 - y).abs() < r)
    }

    /// Shake = the pointer reversing direction 5+ times within a second.
    fn shaken(&mut self) -> bool {
        let (x, _) = win::cursor_pos();
        let now = Instant::now();
        self.shake.push((now, x));
        self.shake.retain(|(t, _)| now.duration_since(*t).as_secs_f64() < 1.0);
        let mut turns = 0;
        let (mut dir, mut anchor) = (0i32, self.shake[0].1);
        for &(_, x) in &self.shake {
            let d = x - anchor;
            if d.abs() as f64 >= sd(30.0) {
                let s = d.signum();
                if dir != 0 && s != dir {
                    turns += 1;
                }
                dir = s;
                anchor = x;
            }
        }
        turns >= 5
    }
}

// ───────────────────────────── friend trap ─────────────────────────────

struct Trap {
    until: Instant,
    dodges: HashMap<isize, u8>,
}

/// The foreground window's close button (screen px), roughly: Windows 11 caption buttons are
/// 46×32 at 100 %.
fn close_button(h: HWND) -> Option<Rect> {
    if !crate::shell::is_app_window(h) {
        return None;
    }
    let f = win::frame_bounds(h);
    let k = win::monitor_of(h).scale;
    Some(Rect::new(f.right() - 46.0 * k, f.y, 46.0 * k, 32.0 * k))
}

// ───────────────────────────── plugin ─────────────────────────────

#[derive(Clone, Copy, PartialEq, Debug)]
enum Fx {
    Yawn,
    Knock,
    Shatter,
    Avalanche,
    Party,
    Snow,
    Melt,
    Rain,
    Matrix,
    Blackhole,
    Gravity,
    Trap,
    Crash,
    Birthday,
    Exam,
    Startup,
}

/// The effect a DEMOS / MAGIC_WORDS name plays ("wake" picks at random, so it isn't one).
fn fx_of(name: &str) -> Option<Fx> {
    Some(match name {
        "yawn" => Fx::Yawn,
        "knock" => Fx::Knock,
        "shatter" => Fx::Shatter,
        "avalanche" => Fx::Avalanche,
        "party" => Fx::Party,
        "snow" => Fx::Snow,
        "melt" => Fx::Melt,
        "rain" => Fx::Rain,
        "matrix" => Fx::Matrix,
        "blackhole" => Fx::Blackhole,
        "gravity" => Fx::Gravity,
        "lumitrap" => Fx::Trap,
        "lumicrash" => Fx::Crash,
        "birthday" => Fx::Birthday,
        "exam" => Fx::Exam,
        "startup" => Fx::Startup,
        _ => return None,
    })
}

const WAKE_FX: [Fx; 4] = [Fx::Yawn, Fx::Knock, Fx::Shatter, Fx::Avalanche];

struct Fun {
    fx: Option<Layer>,
    keep: Vec<Surface>,
    desk_layer: Option<Layer>,
    desk: Option<Desk>,
    /// Icons being read for this mode.
    loading: bool,
    locked: bool,
    locked_at: Option<Instant>,
    off_at: Option<Instant>,
    last_wake: Option<Instant>,
    last_pick: Option<Fx>,
    trap: Option<Trap>,
    crash: Option<Crash>,
    intro_layer: Option<Layer>,
    intro_keep: Vec<Surface>,
    /// The pending wake-up came from getting past the lock screen.
    wake_unlock: bool,
    /// The greeting's blurred backdrop, made while the PC is locked.
    ready: Option<(Surface, bool)>,
    tour: Option<tour::Tour>,
}

impl Fun {
    /// Not over a call or something full screen: it tries again in a minute.
    fn start_tour(&mut self, asked: bool) {
        if self.tour.is_some() {
            return;
        }
        let front = unsafe { GetForegroundWindow() };
        if !asked && (self.locked || crate::dock::mic_live() || crate::shell::is_fullscreen(front)) {
            win::set_timer(TIMER_TOUR_START, 60_000);
            return;
        }
        crate::dlog("fun: tour");
        crate::dock::showcase(true);
        self.tour = tour::Tour::new(win::virtual_screen(), win::primary_monitor().rect, crate::dock::spots());
        match &self.tour {
            Some(t) => t.show(),
            None => crate::dock::showcase(false),
        }
        win::set_timer(tour::TIMER_TOUR, 50);
        motion::request_frame();
    }

    fn after_tour(&mut self, a: tour::After) {
        match a {
            tour::After::Stay => {}
            tour::After::Party => self.play(Fx::Party),
            tour::After::Done { set_up } => {
                win::kill_timer(tour::TIMER_TOUR);
                if let Some(t) = self.tour.take() {
                    t.close();
                }
                crate::dock::showcase(false);
                if set_up {
                    crate::event::post(Event::Timer(super::settings_ui::TIMER_SETUP));
                }
            }
        }
    }

    fn layer(slot: &mut Option<Layer>, click_through: bool) -> Option<&mut Layer> {
        if slot.is_none() {
            *slot = Layer::new(click_through).ok();
        }
        slot.as_mut()
    }

    fn play(&mut self, fx: Fx) {
        crate::dlog(&format!("fun: {fx:?}"));
        match fx {
            Fx::Yawn => island::show(Activity { key: "fun".into(), priority: 85, view: ui::view(Yawn::new()), expanded: None, duration: Some(4.6), on_click: None }),
            Fx::Knock => island::show(Activity { key: "fun".into(), priority: 85, view: ui::view(Knock::new()), expanded: None, duration: Some(6.5), on_click: None }),
            Fx::Shatter | Fx::Party | Fx::Snow | Fx::Melt | Fx::Rain | Fx::Matrix | Fx::Blackhole | Fx::Birthday | Fx::Exam | Fx::Crash => {
                // A new effect replaces whatever was on the layer (a crash mid-count included).
                if self.crash.take().is_some() {
                    win::kill_timer(TIMER_CRASH);
                }
                win::kill_timer(TIMER_FX_END);
                let mut keep = std::mem::take(&mut self.keep);
                let Some(layer) = Self::layer(&mut self.fx, true) else { return };
                keep.clear();
                let secs = match fx {
                    Fx::Shatter => shatter(layer, &mut keep),
                    Fx::Party => party(layer, 80),
                    Fx::Snow => snow(layer, &mut keep),
                    Fx::Melt => melt(layer, &mut keep),
                    Fx::Rain => rain(layer, &mut keep),
                    Fx::Matrix => matrix(layer, &mut keep),
                    Fx::Blackhole => blackhole(layer, &mut keep),
                    Fx::Birthday => {
                        let age = parse_birthday(&crate::theme::settings().birthday).and_then(|b| b.0).map(|y| today().0.saturating_sub(y)).filter(|a| *a > 0);
                        say(&match age {
                            Some(a) => format!("Happy {} birthday!", ordinal(a)),
                            None => "Happy birthday!".into(),
                        }, 6.0);
                        balloons(layer, &mut keep)
                    }
                    Fx::Exam => {
                        say("Exam day \u{00B7} you've got this", 5.0);
                        party(layer, 30)
                    }
                    _ => {
                        layer.begin();
                        let r = layer.local(win::monitor_under_cursor().rect);
                        let Ok(mut surf) = Surface::new(r.w as f32, r.h as f32) else {
                            layer.end();
                            return;
                        };
                        draw_crash(&mut surf, 0);
                        let sp = surf.sprite();
                        sp.pos(r.x as f32, r.y as f32);
                        add(&layer.root, &sp);
                        self.crash = Some(Crash { surf, sprite: sp, r, pct: 0 });
                        self.keep = keep;
                        win::set_timer(TIMER_CRASH, 450);
                        return;
                    }
                };
                self.keep = keep;
                if secs > 0.0 {
                    win::set_timer(TIMER_FX_END, (secs * 1000.0) as u32);
                } else {
                    layer.end();
                }
            }
            Fx::Startup => {
                // Its own plain window: the blur of the desktop behind (host backdrop) doesn't
                // draw in the click-through effects window.
                let Some(layer) = Self::layer(&mut self.intro_layer, false) else { return };
                let secs = intro(layer, &mut self.intro_keep, self.ready.take());
                win::set_timer(TIMER_INTRO_END, (secs * 1000.0) as u32);
            }
            Fx::Avalanche | Fx::Gravity => {
                if self.desk.as_ref().is_some_and(|d| d.mode == Mode::Gravity) {
                    if let Some(d) = &mut self.desk {
                        d.tidy();
                    }
                    motion::request_frame();
                    return;
                }
                if self.desk.is_some() || self.loading {
                    return;
                }
                if icons_hidden_by_user() {
                    if fx == Fx::Gravity {
                        say("Your desktop icons are hidden", 2.5);
                    }
                    return;
                }
                self.loading = true;
                let px = (48.0 * win::primary_monitor().scale).round() as i32;
                let mode = if fx == Fx::Gravity { Mode::Gravity } else { Mode::Avalanche };
                std::thread::spawn(move || {
                    let icons = read_desktop_icons(px);
                    crate::event::run_on_ui(move || {
                        PENDING.with(|p| *p.borrow_mut() = Some((mode, icons, px as f64)));
                        motion::request_frame();
                    });
                });
            }
            Fx::Trap => match self.trap.take() {
                Some(_) => {
                    win::kill_timer(TIMER_TRAP);
                    say("Friend trap off", 2.0);
                }
                None => {
                    self.trap = Some(Trap { until: Instant::now() + std::time::Duration::from_secs(TRAP_SECS), dodges: HashMap::new() });
                    win::set_timer(TIMER_TRAP, 50);
                    say("Trap set \u{00B7} 10 min", 2.0);
                }
            },
        }
    }

    /// Icons arrived from the worker: put up the stand-ins and hide the real ones.
    fn icons_ready(&mut self, mode: Mode, icons: Vec<((f64, f64), isize)>, px: f64) {
        self.loading = false;
        let Some(layer) = Self::layer(&mut self.desk_layer, false) else { return };
        layer.begin();
        let Some(desk) = Desk::build(layer, mode, icons, px) else {
            layer.end();
            if mode == Mode::Gravity {
                say("No desktop icons to drop", 2.5);
            }
            return;
        };
        win::set_region(layer.hwnd, Some(&desk.region()));
        show_desktop_icons(false);
        if mode == Mode::Gravity {
            say("Shake the mouse to tidy", 3.5);
            win::set_timer(TIMER_SHAKE, 40);
        }
        self.desk = Some(desk);
        motion::request_frame();
    }

    fn desk_done(&mut self) {
        self.desk = None;
        win::kill_timer(TIMER_SHAKE);
        show_desktop_icons(true);
        if let Some(l) = &self.desk_layer {
            l.end();
        }
    }

    /// The crash screen counts up, holds at 100 %, then melts away: "Just kidding".
    fn crash_tick(&mut self) {
        let Some(c) = &mut self.crash else {
            win::kill_timer(TIMER_CRASH);
            return;
        };
        if c.pct < 100 {
            c.pct = (c.pct + range(4.0, 19.0) as u32).min(100);
            draw_crash(&mut c.surf, c.pct);
            if c.pct == 100 {
                win::set_timer(TIMER_CRASH, 1100);
            }
            return;
        }
        win::kill_timer(TIMER_CRASH);
        let Some(c) = self.crash.take() else { return };
        let Some(layer) = &self.fx else { return };
        let secs = melt_strips(layer, &c.surf.brush, c.r, false);
        remove(&layer.root, &c.sprite);
        self.keep.push(c.surf);
        win::set_timer(TIMER_FX_END, (secs * 1000.0) as u32);
        say("Just kidding :)", 4.0);
    }

    /// A birthday or an exam today (each celebrated once). Returns whether one played.
    fn day_check(&mut self) -> bool {
        let st = crate::theme::settings();
        if !st.fun_days || self.locked || crate::shell::foreground_fullscreen() {
            return false;
        }
        let (y, m, d, hour) = today();
        let mut state = load_state();
        if let Some((_, bm, bd)) = parse_birthday(&st.birthday) {
            if (bm, bd) == (m, d) && state["birthday_year"].as_u64() != Some(y as u64) {
                state["birthday_year"] = y.into();
                save_state(&state);
                self.play(Fx::Birthday);
                return true;
            }
        }
        let key = format!("{y}-{m:02}-{d:02}");
        if hour < 14 && state["exam_day"].as_str() != Some(key.as_str()) && exam_today() {
            state["exam_day"] = key.into();
            save_state(&state);
            self.play(Fx::Exam);
            return true;
        }
        false
    }

    fn wake(&mut self) {
        win::kill_timer(TIMER_WAKE);
        let unlocked = std::mem::take(&mut self.wake_unlock);
        if self.day_check() {
            return;
        }
        crate::dlog(&format!("fun: wake (unlocked {unlocked}, locked {}, greeting {})", self.locked, crate::theme::settings().fun_intro));
        // Past the lock screen (fingerprint, PIN, password): the glass greeting. No fullscreen
        // check here: right after unlocking, the fading lock screen itself is the fullscreen
        // window in front.
        if unlocked && crate::theme::settings().fun_intro && !self.locked {
            self.play(Fx::Startup);
            return;
        }
        if !crate::theme::settings().fun_wake || self.locked || self.last_wake.is_some_and(|t| t.elapsed().as_secs_f64() < WAKE_COOLDOWN) || crate::shell::foreground_fullscreen() {
            return;
        }
        self.last_wake = Some(Instant::now());
        let choices: Vec<Fx> = WAKE_FX.iter().copied().filter(|f| Some(*f) != self.last_pick).collect();
        let pick = choices[(rnd() * choices.len() as f64) as usize % choices.len()];
        self.last_pick = Some(pick);
        self.play(pick);
    }

    fn trap_tick(&mut self) {
        let Some(t) = &mut self.trap else { return };
        if Instant::now() > t.until {
            self.trap = None;
            win::kill_timer(TIMER_TRAP);
            say("Friend trap over", 2.0);
            return;
        }
        let fg = unsafe { GetForegroundWindow() };
        let (x, y) = win::cursor_pos();
        if let Some(b) = close_button(fg) {
            let n = t.dodges.entry(fg.0 as isize).or_insert(0);
            if *n < 3 && b.inflate(sd(4.0), sd(4.0)).contains(x as f64, y as f64) {
                *n += 1;
                let k = win::monitor_of(fg).scale;
                unsafe {
                    let _ = SetCursorPos(x - (150.0 * k * range(0.8, 1.3)) as i32, y + (90.0 * k * range(0.7, 1.3)) as i32);
                }
                if *n == 3 {
                    say("Fine. Close it.", 2.5);
                }
            }
        }
    }
}

type IconList = Vec<((f64, f64), isize)>;

thread_local! {
    /// Desktop icons handed back from the worker thread (picked up on the next frame).
    static PENDING: std::cell::RefCell<Option<(Mode, IconList, f64)>> = const { std::cell::RefCell::new(None) };
}

impl Plugin for Fun {
    fn name(&self) -> &'static str {
        "fun"
    }

    fn init(&mut self) {
        MAGIC.store(crate::theme::settings().fun_magic, std::sync::atomic::Ordering::Relaxed);
        // A previous run that ended mid-gravity leaves the real icons hidden: bring them back.
        if !icons_hidden_by_user() {
            if let Some(lv) = desktop_listview() {
                if unsafe { !IsWindowVisible(lv).as_bool() } {
                    show_desktop_icons(true);
                }
            }
        }
        unsafe {
            use windows::Win32::Foundation::HANDLE;
            let h = win::msg_hwnd();
            let _ = windows::Win32::System::RemoteDesktop::WTSRegisterSessionNotification(h, windows::Win32::System::RemoteDesktop::NOTIFY_FOR_THIS_SESSION);
            let _ = windows::Win32::System::Power::RegisterPowerSettingNotification(HANDLE(h.0), &windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE, windows::Win32::UI::WindowsAndMessaging::REGISTER_NOTIFICATION_FLAGS(0));
        }
        win::set_timer(TIMER_DAY, 180_000);
        // Started at sign-in (within 3 minutes of it), once per sign-in: a crash-restart or a
        // manual start later on doesn't replay it. Timed from the sign-in, not from boot: with
        // Fast Startup a shut-down PC resumes its old boot, but every power-on signs in afresh.
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        if let Some(logon) = logon_time() {
            let mut state = load_state();
            if crate::theme::settings().fun_intro && now.saturating_sub(logon) < 180 && state["intro_logon"].as_u64() != Some(logon) {
                state["intro_logon"] = logon.into();
                save_state(&state);
                win::set_timer(TIMER_INTRO, 300);
            }
        }
    }

    fn event(&mut self, ev: &Event) {
        if let Some(t) = &mut self.tour {
            let a = match ev {
                Event::Timer(tour::TIMER_TOUR) => t.beat(),
                Event::Mouse { win: id, ev } if *id == t.id() => t.mouse(*ev),
                Event::Key { win: id, vk, down: true } if *id == t.id() => t.key(*vk),
                Event::Display => tour::After::Done { set_up: false },
                _ => tour::After::Stay,
            };
            self.after_tour(a);
        }
        match ev {
            Event::Timer(TIMER_TOUR_START) => {
                win::kill_timer(TIMER_TOUR_START);
                self.start_tour(false);
            }
            Event::Timer(TIMER_LOCK) => {
                crate::dlog("fun: session locked");
                self.locked = true;
                self.locked_at = Some(Instant::now());
                if crate::theme::settings().fun_intro {
                    self.ready = blurred_wallpaper(win::primary_monitor().rect, s(26.0));
                    crate::dlog(&format!("fun: backdrop ready {}", self.ready.is_some()));
                }
            }
            Event::Timer(TIMER_UNLOCK) => {
                crate::dlog(&format!("fun: session unlocked after {:?}", self.locked_at.map(|t| t.elapsed())));
                self.locked = false;
                // Every unlock, however quick (Win+L and straight back in counts).
                if self.locked_at.take().is_some() {
                    self.wake_unlock = true;
                    win::set_timer(TIMER_WAKE, 60);
                }
            }
            Event::Timer(TIMER_DISPLAY_OFF) => self.off_at = Some(Instant::now()),
            Event::Timer(TIMER_DISPLAY_ON) => {
                if !self.locked && self.off_at.take().is_some_and(|t| t.elapsed().as_secs() >= 60) {
                    self.wake_unlock = false;
                    win::set_timer(TIMER_WAKE, 1200);
                }
            }
            Event::Timer(TIMER_WAKE) => self.wake(),
            Event::ThemeChanged => MAGIC.store(crate::theme::settings().fun_magic, std::sync::atomic::Ordering::Relaxed),
            Event::Timer(TIMER_FX_END) => {
                win::kill_timer(TIMER_FX_END);
                if let Some(l) = &self.fx {
                    l.end();
                }
                self.keep.clear();
            }
            Event::Timer(TIMER_TRAP) => self.trap_tick(),
            Event::Timer(TIMER_CRASH) => self.crash_tick(),
            Event::Timer(TIMER_INTRO_END) => {
                win::kill_timer(TIMER_INTRO_END);
                if let Some(l) = &self.intro_layer {
                    l.end();
                }
                self.intro_keep.clear();
            }
            Event::Timer(TIMER_INTRO) => {
                win::kill_timer(TIMER_INTRO);
                self.play(Fx::Startup);
            }
            Event::Timer(TIMER_DAY) => {
                self.day_check();
            }
            Event::Timer(TIMER_SHAKE) => {
                if let Some(d) = &mut self.desk {
                    if d.mode == Mode::Gravity && d.grab.is_none() && d.shaken() {
                        d.tidy();
                        win::kill_timer(TIMER_SHAKE);
                        motion::request_frame();
                    }
                }
            }
            Event::Timer(t) if (TIMER_DEMO..TIMER_DEMO + DEMOS.len()).contains(t) => match t - TIMER_DEMO {
                0 => {
                    self.last_wake = None;
                    self.locked = false;
                    self.wake();
                }
                k if DEMOS[k] == "tour" => self.start_tour(true),
                k => {
                    if let Some(fx) = fx_of(DEMOS[k]) {
                        self.play(fx);
                    }
                }
            },
            Event::Hotkey(Hotkey::Magic(i)) => {
                if let Some(fx) = MAGIC_WORDS.get(*i as usize).and_then(|w| fx_of(w)) {
                    self.play(fx);
                }
            }
            Event::Mouse { win: id, ev } if self.desk_layer.as_ref().is_some_and(|l| l.id == *id) => {
                let Some(d) = &mut self.desk else { return };
                if d.mode != Mode::Gravity {
                    return;
                }
                let (x, y) = (ev.x as f64, ev.y as f64);
                match ev.kind {
                    MouseKind::Down(Btn::Left) => {
                        if let Some(i) = d.hit(x, y) {
                            let p = d.icons[i].p;
                            d.grab = Some((i, (p.0 - x, p.1 - y), vec![(Instant::now(), x, y)]));
                        }
                    }
                    MouseKind::Move => {
                        if let Some((i, off, samples)) = &mut d.grab {
                            d.icons[*i].p = (x + off.0, y + off.1);
                            samples.push((Instant::now(), x, y));
                            samples.retain(|s| s.0.elapsed().as_secs_f64() < 0.08);
                        }
                    }
                    MouseKind::Up(Btn::Left) => {
                        if let Some((i, _, samples)) = d.grab.take() {
                            let (t0, x0, y0) = samples[0];
                            let dt = t0.elapsed().as_secs_f64().max(0.016);
                            let cap = sd(4000.0);
                            d.icons[i].v = (((x - x0) / dt).clamp(-cap, cap), ((y - y0) / dt).clamp(-cap, cap));
                            d.icons[i].w = d.icons[i].v.0 * 0.4;
                        }
                    }
                    _ => {}
                }
                motion::request_frame();
            }
            _ => {}
        }
    }

    fn tick(&mut self, dt: f64) -> bool {
        if let Some((mode, icons, px)) = PENDING.with(|p| p.borrow_mut().take()) {
            self.icons_ready(mode, icons, px);
        }
        let gliding = self.tour.as_mut().is_some_and(|t| t.tick(dt));
        let Some(d) = &mut self.desk else { return gliding };
        if !d.step(dt) {
            self.desk_done();
            return gliding;
        }
        if d.region_at.elapsed().as_secs_f64() > 0.05 {
            d.region_at = Instant::now();
            if let Some(l) = &self.desk_layer {
                win::set_region(l.hwnd, Some(&d.region()));
            }
        }
        d.moving() || gliding
    }

    fn shutdown(&mut self) {
        if self.desk.is_some() {
            show_desktop_icons(true);
        }
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Fun { fx: None, keep: Vec::new(), desk_layer: None, desk: None, loading: false, locked: false, locked_at: None, off_at: None, last_wake: None, last_pick: None, trap: None, crash: None, intro_layer: None, intro_keep: Vec::new(), wake_unlock: false, ready: None, tour: None })
}

#[cfg(test)]
mod tests {
    use crate::plugins::snippets::Typed;

    #[test]
    fn magic_words_fire_only_at_a_word_start() {
        let typed = |s: &str| {
            let mut t = Typed::new();
            s.chars().for_each(|c| t.push(c));
            t
        };
        assert!(typed("let's PARTY").ends_with_word("party"));
        assert!(typed("party").ends_with_word("party"));
        assert!(!typed("thirdparty").ends_with_word("party"));
        assert!(!typed("partyy").ends_with_word("party"));
        assert_eq!(&super::DEMOS[5..14], &super::MAGIC_WORDS[..]);
        assert_eq!(super::magic_word(&typed("let it SNOW")), Some(1));
        assert_eq!(super::magic_word(&typed("snowboard")), None);
        // Every name plays something ("wake" picks one at random).
        assert!(super::DEMOS[1..].iter().all(|d| *d == "tour" || super::fx_of(d).is_some()));
    }

    #[test]
    fn logon_time_is_a_real_past_moment() {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let t = super::logon_time().expect("a signed-in session has a logon time");
        assert!(t <= now && t > 1_577_836_800, "logon {t}, now {now}");
    }

    #[test]
    fn special_days() {
        assert_eq!(super::parse_birthday("2006-07-21"), Some((Some(2006), 7, 21)));
        assert_eq!(super::parse_birthday("07-21"), Some((None, 7, 21)));
        assert_eq!(super::parse_birthday(""), None);
        assert_eq!(super::parse_birthday("2006-13-01"), None);
        assert_eq!(super::ordinal(20), "20th");
        assert_eq!(super::ordinal(21), "21st");
        assert_eq!(super::ordinal(12), "12th");
        assert_eq!(super::ordinal(23), "23rd");
        assert!(super::is_exam("DSA Exam - Room 204"));
        assert!(super::is_exam("Physics quiz"));
        assert!(!super::is_exam("Contest prep"));
        assert!(!super::is_exam("Lunch with friends"));
        // The greeting: two lines with a name, one without.
        let (a, b) = super::greeting_lines("Priya", "");
        assert!(a.ends_with(',') && b == "Priya");
        assert_eq!(super::greeting_lines(" ", "").0, "");
        assert!(super::QUOTES.iter().all(|(q, w)| !q.is_empty() && !w.is_empty()));
    }
}
