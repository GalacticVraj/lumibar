//! Heat glow: the island capsule warms to amber, then red, while the CPU runs hot, and a pill
//! names what's heating the PC ("Running hot · Phone Link · 2.1 cores"). Click it for Heavy apps.
//! Real temperatures need admin rights, so heat is judged from sustained CPU load (what spins the
//! fans), smoothed over ~30 s so a short burst never flashes the island. Processes are only
//! sampled while the pill is up or about to be.

use std::collections::HashMap;
use std::rc::Rc;
use std::time::Instant;

use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Threading::GetSystemTimes;

use super::notify::{self, Icon};
use super::Plugin;
use crate::event::Event;
use crate::island::{self, Activity};
use crate::theme::settings;
use crate::ui::ViewRc;
use crate::win;

const TIMER_POLL: usize = 0x8E50;
const POLL_MS: u32 = 4000;
/// Smoothed load where the glow starts, and where it is fully red.
const WARM: f64 = 0.35;
const HOT: f64 = 0.80;
/// The culprit pill appears above PILL_ON and leaves below PILL_OFF.
const PILL_ON: f64 = 0.60;
const PILL_OFF: f64 = 0.45;
/// Smoothing per 4 s poll (settles in about 30 s).
const EMA: f64 = 0.15;
/// A culprit must burn at least this many cores to be named.
const MIN_CORES: f64 = 0.25;

/// Glow level 0..1 for a smoothed load (smoothstep between WARM and HOT).
fn level(load: f64) -> f64 {
    let x = ((load - WARM) / (HOT - WARM)).clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// Pill with hysteresis, so it doesn't flicker around one threshold.
fn pill(load: f64, showing: bool) -> bool {
    load >= if showing { PILL_OFF } else { PILL_ON }
}

/// pid → (creation time, cpu time in 100 ns, exe).
type Procs = HashMap<u32, (u64, u64, String)>;

/// The exe that used the most CPU between two samples `secs` apart: (exe, cores).
/// Multi-process apps (Chrome) are summed; a reused pid (new creation time) doesn't count.
fn top(prev: &Procs, now: &Procs, secs: f64) -> Option<(String, f64)> {
    let mut by: HashMap<&str, u64> = HashMap::new();
    for (pid, (created, cpu, exe)) in now {
        if let Some((c0, cpu0, _)) = prev.get(pid) {
            if c0 == created {
                *by.entry(exe.as_str()).or_default() += cpu.saturating_sub(*cpu0);
            }
        }
    }
    by.into_iter().max_by_key(|e| e.1).map(|(e, t)| (e.to_string(), t as f64 / 1e7 / secs.max(0.001)))
}

fn sample() -> Procs {
    super::drain::snapshot()
        .into_iter()
        .filter(|p| p.0 != 0)
        .filter_map(|(pid, _, exe)| super::drain::probe(pid, false).map(|(created, cpu, _, _)| (pid, (created, cpu, exe))))
        .collect()
}

/// (idle, kernel + user) system times; kernel already includes idle.
fn sys_times() -> Option<(u64, u64)> {
    let (mut i, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
    unsafe { GetSystemTimes(Some(&mut i), Some(&mut k), Some(&mut u)) }.ok()?;
    let ft = |f: FILETIME| (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64;
    Some((ft(i), ft(k) + ft(u)))
}

struct Heat {
    last: Option<(u64, u64)>,
    ema: f64,
    procs: Procs,
    at: Instant,
    /// What the pill shows: (exe, cores).
    shown: Option<(String, f64)>,
}

impl Heat {
    fn poll(&mut self) {
        let on = settings().heat_glow;
        let Some(now) = sys_times() else { return };
        if let Some((i0, t0)) = self.last.replace(now) {
            if let Some(dt) = now.1.checked_sub(t0).filter(|&d| d > 0) {
                let load = (1.0 - now.0.saturating_sub(i0) as f64 / dt as f64).clamp(0.0, 1.0);
                self.ema += (load - self.ema) * EMA;
            }
        }
        island::set_heat(if on { level(self.ema) } else { 0.0 });

        if !(on && pill(self.ema, self.shown.is_some() || !self.procs.is_empty())) {
            if self.shown.take().is_some() {
                island::hide("heat");
            }
            self.procs.clear();
            return;
        }
        let snap = sample();
        let secs = self.at.elapsed().as_secs_f64();
        self.at = Instant::now();
        let found = top(&self.procs, &snap, secs);
        self.procs = snap;
        if let Some((exe, cores)) = found.filter(|f| f.1 >= MIN_CORES) {
            // Re-show only when the culprit or its number really changed (each show re-animates).
            let stale = self.shown.as_ref().is_none_or(|(e, c)| *e != exe || (c - cores).abs() >= 0.5);
            if stale {
                self.show(&exe, cores);
            }
        }
    }

    fn show(&mut self, exe: &str, cores: f64) {
        let name = super::drain::friendly(exe);
        let what = if cores >= 0.95 { format!("{name} \u{00B7} {cores:.1} cores") } else { format!("{name} \u{00B7} {:.0}% of a core", cores * 100.0) };
        let color = if level(self.ema) > 0.6 { notify::RED } else { notify::ORANGE };
        let view: ViewRc = notify::toast(Icon::Glyph("\u{E945}", color), "Running hot", &what);
        island::show(Activity { key: "heat".into(), priority: 35, view, expanded: None, duration: None, on_click: Some(Rc::new(super::drain::open_heavy)) });
        self.shown = Some((exe.to_string(), cores));
    }
}

impl Plugin for Heat {
    fn name(&self) -> &'static str {
        "heat"
    }
    fn init(&mut self) {
        win::set_timer(TIMER_POLL, POLL_MS);
    }
    fn event(&mut self, ev: &Event) {
        if let Event::Timer(TIMER_POLL) = ev {
            self.poll();
        }
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Heat { last: None, ema: 0.0, procs: HashMap::new(), at: Instant::now(), shown: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glow_ramps_from_warm_to_hot() {
        assert_eq!(level(0.10), 0.0);
        assert_eq!(level(WARM), 0.0);
        assert!(level(0.55) > 0.3 && level(0.55) < 0.7);
        assert_eq!(level(HOT), 1.0);
        assert_eq!(level(1.0), 1.0);
    }

    #[test]
    fn pill_has_hysteresis() {
        assert!(!pill(0.55, false));
        assert!(pill(0.65, false));
        assert!(pill(0.50, true)); // stays up until it really cools
        assert!(!pill(0.40, true));
    }

    #[test]
    fn top_sums_processes_and_skips_reused_pids() {
        let prev: Procs = [(1, (10, 0, "chrome.exe".into())), (2, (10, 0, "chrome.exe".into())), (3, (10, 0, "phone.exe".into())), (4, (10, 0, "old.exe".into()))].into();
        // 4 s apart: chrome 1.0 + 0.5 core, phone 1.2 cores, pid 4 reused by a new process.
        let now: Procs = [(1, (10, 40_000_000, "chrome.exe".into())), (2, (10, 20_000_000, "chrome.exe".into())), (3, (10, 48_000_000, "phone.exe".into())), (4, (99, 900_000_000, "new.exe".into()))].into();
        let (exe, cores) = top(&prev, &now, 4.0).unwrap();
        assert_eq!(exe, "chrome.exe");
        assert!((cores - 1.5).abs() < 1e-9);
    }
}
