//! Eye-care breaks (20-20-20): after 20 minutes of continuous screen use (typing, reading, or
//! watching: fullscreen or anything playing sound counts) a calm glass card drops in at the
//! top of the screen, over everything including fullscreen video: "Look 20 ft away for 20 s"
//! with a 20 s bar draining on the compositor, then "Nice ✓". A real break (screen locked, PC
//! asleep, or 2 min with no input and nothing playing) resets the count. Click = snooze 10 min.
//! While the 20 s countdown runs the whole screen goes grayscale (`eye_gray`), a cue to look away.
//! One 30 s timer does all the counting; nothing runs per frame.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use windows::Foundation::TimeSpan;
use windows::Win32::System::SystemInformation::{GetLocalTime, GetTickCount};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::UI::Composition::{ContainerVisual, Visual};

use super::Plugin;
use crate::event::Event;
use crate::gfx::*;
use crate::island;
use crate::theme::{palette, settings};
use crate::ui::{Fill, Label, View};
use crate::win;

const TIMER_EYE: usize = 0xE7E1;
const TIMER_NICE: usize = 0xE7E2;
const TIMER_HIDE: usize = 0xE7E3;
/// Show the card now (preview; posted via win::WM_POKE_NEXUS).
pub const TIMER_PREVIEW: usize = 0xE7E4;
/// Preview the two-hours cue now (posted via win::WM_POKE_NEXUS).
pub const TIMER_PREVIEW_LONG: usize = 0xE7E7;
/// Preview the water reminder now.
pub const TIMER_PREVIEW_WATER: usize = 0xE7E8;
/// Wind-down check, once a minute.
const TIMER_WIND: usize = 0xE7E5;
/// The long-session dim, one step every 40 ms.
const TIMER_DIM: usize = 0xE7E6;
const DIM_STEPS: u32 = 90;
/// Minutes between breaks and break length come from `eye_interval_min` / `eye_break_secs`.
fn due_s() -> f64 {
    settings().eye_interval_min.clamp(1, 240) as f64 * 60.0
}

fn look_s() -> u32 {
    settings().eye_break_secs.clamp(5, 300)
}

#[derive(Debug, PartialEq)]
enum Step {
    Wait,
    Show,
}

/// Continuous-use counter (seconds) and snooze, all in seconds since the plugin started.
#[derive(Default)]
struct Eye {
    used: f64,
    snooze_until: f64,
    /// Continuous use, through short look-away breaks; only a real break ends it.
    session: f64,
    /// Long-session cues given this session.
    long_n: u32,
    /// Screen use since the last water reminder.
    water: f64,
}

/// An hour of screen use between water reminders; the day's goal in glasses.
const WATER_S: f64 = 60.0 * 60.0;
const WATER_GOAL: u32 = 8;

/// Every two hours of one continuous session, a bigger cue: stand up.
const LONG_S: f64 = 2.0 * 3600.0;

impl Eye {
    /// One check: `dt` since the last one, `idle` = seconds since the last input, `watching` =
    /// something fullscreen or playing sound (eyes on the screen without touching anything),
    /// `locked` = the session is locked, `due` = seconds of use before a break.
    fn step(&mut self, now: f64, dt: f64, idle: f64, watching: bool, locked: bool, due: f64) -> Step {
        // Locked, the PC slept (the timer didn't run), or away 2 min with nothing playing.
        if locked || dt > 120.0 || (idle >= 120.0 && !watching) {
            self.used = 0.0;
            self.session = 0.0;
            self.long_n = 0;
            return Step::Wait;
        }
        if idle < 60.0 || watching {
            self.used += dt;
            self.session += dt;
            self.water += dt;
        }
        if self.used < due || now < self.snooze_until {
            return Step::Wait;
        }
        self.used = 0.0;
        Step::Show
    }

    /// Two (four, six…) hours into one session: time for the bigger cue, once each.
    fn long_due(&mut self) -> bool {
        if self.session >= LONG_S * (self.long_n + 1) as f64 {
            self.long_n += 1;
            return true;
        }
        false
    }

    /// An hour of use since the last glass: time for water (once; the count starts again).
    fn water_due(&mut self) -> bool {
        if self.water >= WATER_S {
            self.water = 0.0;
            return true;
        }
        false
    }

    /// Clicked: remind again in 10 minutes.
    fn snooze(&mut self, now: f64) {
        self.used = f64::INFINITY;
        self.snooze_until = now + 600.0;
    }
}

/// The session is locked (the input desktop is not ours).
pub(crate) fn locked() -> bool {
    use windows::Win32::System::StationsAndDesktops::{CloseDesktop, OpenInputDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_SWITCHDESKTOP};
    unsafe {
        match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_SWITCHDESKTOP) {
            Ok(d) => {
                let _ = CloseDesktop(d);
                false
            }
            Err(_) => true,
        }
    }
}

fn idle_secs() -> f64 {
    let mut li = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe {
        if !GetLastInputInfo(&mut li).as_bool() {
            return 0.0;
        }
        GetTickCount().wrapping_sub(li.dwTime) as f64 / 1000.0
    }
}

/// Whole-screen grayscale on/off (Magnification API; Windows drops it if we exit).
/// While wind-down is active the screen stays gray whatever a break asks for.
fn gray(on: bool) {
    let on = on || WIND.with(|w| w.get());
    #[rustfmt::skip]
    const GRAY: [f32; 25] = [
        0.3, 0.3, 0.3, 0.0, 0.0,
        0.6, 0.6, 0.6, 0.0, 0.0,
        0.1, 0.1, 0.1, 0.0, 0.0,
        0.0, 0.0, 0.0, 1.0, 0.0,
        0.0, 0.0, 0.0, 0.0, 1.0,
    ];
    let mut m = [0.0f32; 25];
    for i in 0..5 {
        m[i * 6] = 1.0;
    }
    set_color(if on { GRAY } else { m });
}

fn set_color(transform: [f32; 25]) {
    use windows::Win32::UI::Magnification::{MagInitialize, MagSetFullscreenColorEffect, MAGCOLOREFFECT};
    thread_local! { static INIT: bool = unsafe { MagInitialize().as_bool() }; }
    if INIT.with(|i| *i) {
        unsafe {
            let _ = MagSetFullscreenColorEffect(&MAGCOLOREFFECT { transform });
        }
    }
}

/// The screen at `k` brightness (1 = normal), a touch warmer as it dims.
fn dim(k: f32) {
    let mut m = [0.0f32; 25];
    m[0] = k;
    m[6] = k * (1.0 - (1.0 - k) * 0.1);
    m[12] = k * (1.0 - (1.0 - k) * 0.5);
    m[18] = 1.0;
    m[24] = 1.0;
    set_color(m);
}

/// Brightness at step `i` of the long-session dim: down to 84% and back, on a sine.
fn dim_at(i: u32) -> f32 {
    1.0 - 0.16 * (std::f32::consts::PI * i as f32 / DIM_STEPS as f32).sin()
}

thread_local! {
    static DIM_I: Cell<u32> = const { Cell::new(0) };
    /// "In 15 min" was clicked on the water reminder.
    static WATER_LATER: Cell<bool> = const { Cell::new(false) };
}

fn water_path() -> std::path::PathBuf {
    crate::install::data_root("APPDATA").map(std::path::PathBuf::from).unwrap_or_default().join(crate::DATA_DIR).join("water.json")
}

fn today() -> String {
    let t = unsafe { GetLocalTime() };
    format!("{:04}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay)
}

/// Glasses counted on `day` in the saved count ({"day": "2026-12-08", "n": 3}); 0 on a new day.
fn glasses_on(json: &str, day: &str) -> u32 {
    let v: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
    if v["day"].as_str() == Some(day) {
        v["n"].as_u64().unwrap_or(0) as u32
    } else {
        0
    }
}

fn glasses() -> u32 {
    glasses_on(&std::fs::read_to_string(water_path()).unwrap_or_default(), &today())
}

fn add_glass() -> u32 {
    let n = glasses() + 1;
    let _ = std::fs::write(water_path(), serde_json::json!({"day": today(), "n": n}).to_string());
    n
}

thread_local! {
    static CLICKED: Cell<bool> = const { Cell::new(false) };
    /// Wind-down has the screen gray now.
    static WIND: Cell<bool> = const { Cell::new(false) };
    /// "Not tonight" was clicked; cleared when the night ends.
    static WIND_SKIP: Cell<bool> = const { Cell::new(false) };
}

/// Is `h` (local hour) between bedtime `start` (22, 23, 0, 1…) and 5 AM?
fn bedtime(h: u32, start: u32) -> bool {
    if start >= 12 {
        h >= start || h < 5
    } else {
        h >= start && h < 5
    }
}

/// Wind-down: from bedtime to 5 AM the screen stays grayscale, unless skipped for tonight.
fn wind_check() {
    let st = settings();
    let night = st.wind_down && bedtime(unsafe { GetLocalTime() }.wHour as u32, st.wind_down_hour);
    if !night {
        WIND_SKIP.with(|k| k.set(false));
        if WIND.with(|w| w.replace(false)) {
            gray(false);
        }
        return;
    }
    if WIND_SKIP.with(|k| k.get()) || WIND.with(|w| w.get()) {
        return;
    }
    WIND.with(|w| w.set(true));
    gray(true);
    let skip: Rc<dyn Fn()> = Rc::new(|| {
        WIND_SKIP.with(|k| k.set(true));
        WIND.with(|w| w.set(false));
        gray(false);
    });
    super::notify::ask("wind-down", 80, 20.0, "Bedtime \u{00B7} grey till 5 AM", vec![("\u{E708}", "Not tonight", false, skip)]);
}

/// "👁 Look 20 ft away for 20 s  ▬▬▬▬" — the bar drains over 20 s (compositor only).
struct Nudge {
    root: ContainerVisual,
    label: Label,
    w: f32,
    countdown: bool,
}

impl Nudge {
    fn new(text: &str, countdown: bool, secs: u32) -> Nudge {
        let p = palette();
        let root = container();
        let h = island::content_height();
        let glyph = Label::new(if countdown { "\u{E890}" } else { "\u{E73E}" }, Font::icon(13.0), p.accent, 40.0);
        glyph.pos(0.0, ((h - glyph.h) / 2.0).round());
        let label = Label::new(text, Font::semibold(13.0), p.text, s(260.0));
        let lx = glyph.w + s(8.0);
        label.pos(lx, ((h - label.h) / 2.0).round());
        add(&root, &glyph.visual);
        add(&root, &label.visual);
        let mut w = lx + label.w;
        if countdown {
            let (bw, bh) = (s(44.0), s(4.0));
            let (bx, by) = (w + s(12.0), ((h - bh) / 2.0).round());
            let track = Fill::new(with_alpha(p.text, 0.16));
            track.frame(bx, by, bw, bh, bh / 2.0);
            let bar = Fill::new(p.accent);
            bar.frame(bx, by, bw, bh, bh / 2.0);
            add(&root, &track.visual);
            add(&root, &bar.visual);
            let v: Visual = bar.visual.vis();
            let _ = v.SetCenterPoint(v3(bx, by));
            if let Ok(a) = comp().CreateVector3KeyFrameAnimation() {
                let _ = a.InsertKeyFrame(0.0, v3(1.0, 1.0));
                let _ = a.InsertKeyFrame(1.0, v3(0.0, 1.0));
                let _ = a.SetDuration(TimeSpan { Duration: secs as i64 * 10_000_000 });
                let _ = v.StartAnimation(&"Scale".into(), &a);
            }
            w = bx + bw;
        }
        Nudge { root, label, w: w + s(2.0), countdown }
    }
}

impl View for Nudge {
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
        self.countdown.then(|| ("Click to snooze 10 min".into(), self.w / 2.0))
    }
}

struct EyeCare {
    t0: Instant,
    last: f64,
    eye: Eye,
    on: bool,
    toast: Option<crate::toast::Toast>,
    /// The 20 s countdown card is up (a click on it snoozes; a click on "Nice" just closes).
    looking: bool,
}

impl EyeCare {
    fn now(&self) -> f64 {
        self.t0.elapsed().as_secs_f64()
    }

    fn apply_settings(&mut self) {
        let on = settings().eye_breaks;
        if on != self.on {
            self.on = on;
            self.eye = Eye::default();
            self.last = self.now();
            if on {
                win::set_timer(TIMER_EYE, 30_000);
            } else {
                win::kill_timer(TIMER_EYE);
            }
        }
    }

    fn check(&mut self) {
        let now = self.now();
        let dt = now - self.last;
        self.last = now;
        if CLICKED.with(|c| c.replace(false)) {
            self.eye.snooze(now);
        }
        let watching = crate::shell::foreground_fullscreen() || !super::drain::session_pids(false).is_empty();
        if self.eye.step(now, dt, idle_secs(), watching, locked(), due_s()) == Step::Show {
            self.look();
        }
        if self.eye.long_due() {
            self.long_cue();
        }
        if WATER_LATER.with(|w| w.replace(false)) {
            self.eye.water = WATER_S - 15.0 * 60.0;
        }
        // Water waits out a call or a fullscreen video, then asks.
        if settings().water_reminder && !crate::dock::mic_live() && !crate::shell::foreground_fullscreen() && self.eye.water_due() {
            self.water_cue();
        }
    }

    /// Time for water: the island asks, with the day's count; "Drank one" counts a glass.
    fn water_cue(&mut self) {
        let n = glasses();
        let drank: Rc<dyn Fn()> = Rc::new(|| {
            let n = add_glass();
            let msg = if n >= WATER_GOAL { format!("{n} glasses today \u{00B7} goal reached") } else { format!("{n} of {WATER_GOAL} glasses today") };
            super::notify::transient("water-done", 55, 3.0, super::notify::toast(super::notify::Icon::Glyph("\u{E73E}", super::notify::GREEN), "Nice", &msg), None);
        });
        let later: Rc<dyn Fn()> = Rc::new(|| WATER_LATER.with(|w| w.set(true)));
        let title = if n == 0 { "Time for water \u{00B7} first glass today".to_string() } else { format!("Time for water \u{00B7} {n} of {WATER_GOAL} glasses today") };
        super::notify::ask("water", 55, 30.0, &title, vec![("\u{E73E}", "Drank one", true, drank), ("\u{E916}", "In 15 min", false, later)]);
    }

    /// Two hours in: the screen dims softly and comes back, and the island says so.
    fn long_cue(&mut self) {
        let hours = self.eye.long_n * 2;
        super::notify::ask("long-session", 70, 14.0, &format!("{hours} hours in \u{00B7} stand up, stretch, sip some water"), vec![("\u{E73E}", "Will do", true, Rc::new(|| {}) as Rc<dyn Fn()>)]);
        if !self.looking && !WIND.with(|w| w.get()) {
            DIM_I.with(|d| d.set(0));
            win::set_timer(TIMER_DIM, 40);
        }
    }

    fn look(&mut self) {
        let secs = look_s();
        self.show(Nudge::new(&format!("Look 20 ft away for {secs} s"), true, secs));
        if settings().eye_gray {
            gray(true);
        }
        win::set_timer(TIMER_NICE, secs * 1000);
    }

    fn show(&mut self, n: Nudge) {
        self.looking = n.countdown;
        if self.toast.is_none() {
            self.toast = crate::toast::Toast::new().ok();
        }
        if let Some(t) = &mut self.toast {
            t.show(Box::new(n));
        }
    }

    fn hide(&mut self) {
        gray(false);
        win::kill_timer(TIMER_NICE);
        win::kill_timer(TIMER_HIDE);
        if let Some(t) = &mut self.toast {
            t.hide();
        }
    }
}

impl Plugin for EyeCare {
    fn name(&self) -> &'static str {
        "eyecare"
    }

    fn init(&mut self) {
        self.apply_settings();
        wind_check();
        win::set_timer(TIMER_WIND, 60_000);
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Timer(TIMER_EYE) => self.check(),
            Event::Timer(TIMER_NICE) => {
                win::kill_timer(TIMER_NICE);
                gray(false);
                self.show(Nudge::new("Nice \u{2713}", false, 0));
                win::set_timer(TIMER_HIDE, 3000);
            }
            Event::Timer(TIMER_HIDE) => self.hide(),
            Event::Timer(TIMER_PREVIEW) => {
                self.look();
            }
            // Click the card: snooze 10 min.
            Event::Mouse { win: id, ev } if self.toast.as_ref().is_some_and(|t| t.id() == *id) && matches!(ev.kind, crate::event::MouseKind::Down(_)) => {
                if self.looking {
                    let now = self.now();
                    self.eye.snooze(now);
                }
                self.hide();
            }
            Event::Timer(TIMER_WIND) => {
                wind_check();
                crate::theme::refresh_hour();
            }
            Event::Timer(TIMER_DIM) => {
                let i = DIM_I.with(|d| d.get() + 1);
                DIM_I.with(|d| d.set(i));
                if i >= DIM_STEPS || self.looking || WIND.with(|w| w.get()) {
                    win::kill_timer(TIMER_DIM);
                    gray(self.looking && settings().eye_gray);
                } else {
                    dim(dim_at(i));
                }
            }
            Event::Timer(TIMER_PREVIEW_LONG) => self.long_cue(),
            Event::Timer(TIMER_PREVIEW_WATER) => self.water_cue(),
            Event::ThemeChanged => {
                self.apply_settings();
                wind_check();
            }
            _ => {}
        }
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(EyeCare { t0: Instant::now(), last: 0.0, eye: Eye::default(), on: false, toast: None, looking: false })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bedtime_hours() {
        // Midnight start: 0-4 only.
        assert!(bedtime(0, 0) && bedtime(4, 0) && !bedtime(5, 0) && !bedtime(23, 0));
        // 11 PM start wraps past midnight.
        assert!(bedtime(23, 23) && bedtime(2, 23) && !bedtime(22, 23) && !bedtime(12, 23));
        // 1 AM start.
        assert!(!bedtime(0, 1) && bedtime(1, 1) && bedtime(4, 1) && !bedtime(5, 1));
    }

    const DUE: f64 = 20.0 * 60.0;

    /// Run `mins` minutes of 30 s checks; returns how many reminders fired.
    fn run(e: &mut Eye, t: &mut f64, mins: f64, idle: f64, watching: bool, locked: bool) -> usize {
        let mut shown = 0;
        for _ in 0..(mins * 2.0) as usize {
            *t += 30.0;
            if e.step(*t, 30.0, idle, watching, locked, DUE) == Step::Show {
                shown += 1;
            }
        }
        shown
    }

    #[test]
    fn reminds_after_20_min_of_use() {
        let (mut e, mut t) = (Eye::default(), 0.0);
        assert_eq!(run(&mut e, &mut t, 19.5, 5.0, false, false), 0);
        assert_eq!(run(&mut e, &mut t, 0.5, 5.0, false, false), 1);
        assert_eq!(e.used, 0.0);
    }

    #[test]
    fn watching_counts_without_input() {
        // A 20-minute lecture video: no input at all, but something is playing.
        let (mut e, mut t) = (Eye::default(), 0.0);
        assert_eq!(run(&mut e, &mut t, 20.0, 1200.0, true, false), 1);
    }

    #[test]
    fn real_breaks_reset() {
        let (mut e, mut t) = (Eye::default(), 0.0);
        run(&mut e, &mut t, 15.0, 5.0, false, false);
        run(&mut e, &mut t, 0.5, 150.0, false, false); // away 2.5 min, nothing playing
        assert_eq!(e.used, 0.0);
        run(&mut e, &mut t, 10.0, 5.0, false, false);
        run(&mut e, &mut t, 0.5, 5.0, false, true); // locked
        assert_eq!(e.used, 0.0);
        run(&mut e, &mut t, 10.0, 5.0, false, false);
        t += 3600.0; // slept
        assert_eq!(e.step(t, 3600.0, 1.0, false, false, DUE), Step::Wait);
        assert_eq!(e.used, 0.0);
    }

    #[test]
    fn reading_without_input_holds() {
        let (mut e, mut t) = (Eye::default(), 0.0);
        run(&mut e, &mut t, 10.0, 5.0, false, false);
        run(&mut e, &mut t, 1.0, 90.0, false, false); // 60-120 s idle, nothing playing: hold
        assert_eq!(e.used, 600.0);
    }

    #[test]
    fn snooze_reminds_10_min_later() {
        let (mut e, mut t) = (Eye::default(), 0.0);
        assert_eq!(run(&mut e, &mut t, 20.0, 5.0, true, false), 1); // fullscreen no longer delays it
        e.snooze(t);
        assert_eq!(run(&mut e, &mut t, 9.5, 5.0, false, false), 0);
        assert_eq!(run(&mut e, &mut t, 0.5, 5.0, false, false), 1);
    }

    #[test]
    fn interval_is_configurable() {
        let (mut e, mut t) = (Eye::default(), 0.0);
        let mut shown = 0;
        for _ in 0..20 {
            t += 30.0;
            shown += (e.step(t, 30.0, 5.0, false, false, 10.0 * 60.0) == Step::Show) as usize;
        }
        assert_eq!(shown, 1); // 10 min interval: one break in 10 min
    }

    #[test]
    fn two_hours_of_one_session_cue_once_through_the_small_breaks() {
        let (mut e, mut t) = (Eye::default(), 0.0);
        let mut cues = 0;
        for _ in 0..(120 * 2 - 1) {
            t += 30.0;
            let _ = e.step(t, 30.0, 5.0, false, false, DUE);
            cues += e.long_due() as u32;
        }
        assert_eq!(cues, 0, "the 20-minute look-aways don't end the session");
        t += 30.0;
        let _ = e.step(t, 30.0, 5.0, false, false, DUE);
        assert!(e.long_due(), "two hours");
        assert!(!e.long_due(), "once");
        run(&mut e, &mut t, 1.0, 5.0, false, true); // locked: a real break
        assert_eq!(e.session, 0.0);
        assert!(!e.long_due());
    }

    #[test]
    fn the_dim_goes_down_and_comes_back() {
        assert_eq!(dim_at(0), 1.0);
        assert!((dim_at(DIM_STEPS / 2) - 0.84).abs() < 0.01);
        assert!((dim_at(DIM_STEPS) - 1.0).abs() < 0.001);
    }

    #[test]
    fn water_every_hour_of_use_and_the_days_count() {
        let (mut e, mut t) = (Eye::default(), 0.0);
        let mut n = 0;
        for _ in 0..(180 * 2) {
            t += 30.0;
            let _ = e.step(t, 30.0, 5.0, false, false, DUE);
            n += e.water_due() as u32;
        }
        assert_eq!(n, 3, "three hours, three glasses");
        assert_eq!(glasses_on(r#"{"day":"2026-12-08","n":3}"#, "2026-12-08"), 3);
        assert_eq!(glasses_on(r#"{"day":"2026-12-07","n":5}"#, "2026-12-08"), 0, "a new day starts at 0");
        assert_eq!(glasses_on("", "2026-12-08"), 0);
    }
}
