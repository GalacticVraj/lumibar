//! Talk-time meter: on a call, who is talking, you or them? Your voice is the mic's level; theirs
//! is the call app's own sound (its audio sessions only, not music in other apps). When both are
//! loud it counts as them (their voice leaking from the speakers into your mic).
//!
//! After 5 minutes, if you've talked more than 65% the island nudges you to ask a question (at
//! most every 10 min). When the call ends: "Call 34 min · You 58% · Them 42%".
//! Driven by `corners` (it knows which app holds the mic); levels are sampled on their own thread.

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{eCapture, eConsole, eRender, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED};

use super::namecall::CallView;
use crate::gfx::rgba;
use crate::island::{self, Activity};
use crate::theme::settings;
use crate::ui;

const STEP_MS: u64 = 100;
// ponytail: fixed peak thresholds (the calibration knobs). Measured live on one laptop's mic
// array (endpoint meter, 100 ms peaks): the user talking normally p50 0.007 / p75 0.011, a quiet
// room 3% of windows above 0.008. A louder mic or room raises the bar by its own noise (`me_level`).
const ME_LEVEL: f32 = 0.008;
/// Your voice is this much louder than the noise floor: the quietest tenth of the last 30 s.
const OVER_NOISE: f32 = 2.5;
const NOISE_SAMPLES: usize = 300;
const THEM_LEVEL: f32 = 0.02;
const NUDGE_AFTER: Duration = Duration::from_secs(5 * 60);
const NUDGE_SHARE: f64 = 0.65;
const NUDGE_EVERY: Duration = Duration::from_secs(10 * 60);
const SUMMARY_AFTER: Duration = Duration::from_secs(3 * 60);
const GRACE: Duration = Duration::from_secs(20);
const AMBER: windows::UI::Color = rgba(255, 176, 92, 255);

// ───────────────────────────── pure ─────────────────────────────

/// Milliseconds of talk: (you, them).
#[derive(Default)]
struct Counts {
    me: AtomicU64,
    them: AtomicU64,
}

impl Counts {
    fn get(&self) -> (u64, u64) {
        (self.me.load(Ordering::Relaxed), self.them.load(Ordering::Relaxed))
    }
}

/// One 100 ms sample: whose voice it was. Both loud = them (echo of their voice in your mic).
fn speaker(mic: f32, call: f32, me_level: f32) -> Option<bool> {
    if call > THEM_LEVEL {
        Some(false)
    } else if mic > me_level {
        Some(true)
    } else {
        None
    }
}

/// The mic level that counts as you talking, from the last samples (needs 5 s of them).
fn me_level(recent: &[f32]) -> f32 {
    if recent.len() < 50 {
        return ME_LEVEL;
    }
    let mut v = recent.to_vec();
    v.sort_by(f32::total_cmp);
    (v[v.len() / 10] * OVER_NOISE).max(ME_LEVEL)
}

/// Your share of the talking, once at least a minute of talk was heard.
fn my_share(me: u64, them: u64) -> Option<f64> {
    let t = me + them;
    (t >= 60_000).then(|| me as f64 / t as f64)
}

fn pct(x: f64) -> u32 {
    (x * 100.0).round() as u32
}

fn summary(call: Duration, me: u64, them: u64) -> Option<String> {
    let s = my_share(me, them)?;
    Some(format!("Call {} min \u{00B7} You {}% \u{00B7} Them {}%", (call.as_secs() + 30) / 60, pct(s), 100 - pct(s)))
}

// ───────────────────────────── level sampler thread ─────────────────────────────

/// Peak meters of the call app's own audio sessions on the default speakers.
unsafe fn call_meters(en: &IMMDeviceEnumerator, family: &str) -> Vec<IAudioMeterInformation> {
    let mut out = Vec::new();
    let Ok(dev) = en.GetDefaultAudioEndpoint(eRender, eConsole) else { return out };
    let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { return out };
    let Ok(list) = mgr.GetSessionEnumerator() else { return out };
    for j in 0..list.GetCount().unwrap_or(0) {
        let Ok(s) = list.GetSession(j) else { continue };
        let Ok(s2) = s.cast::<IAudioSessionControl2>() else { continue };
        let pid = s2.GetProcessId().unwrap_or(0);
        if pid != 0 && super::corners::family(&crate::shell::process_path(pid)) == family {
            if let Ok(m) = s.cast::<IAudioMeterInformation>() {
                out.push(m);
            }
        }
    }
    out
}

unsafe fn run(family: String, counts: Arc<Counts>, stop: Arc<AtomicBool>) {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return };
    let (mut mic, mut theirs, mut fresh) = (None, Vec::new(), None::<Instant>);
    let mut recent: Vec<f32> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        // Devices and sessions come and go (headset plugged in, a tab rejoins): refresh every 2 s.
        if fresh.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
            mic = en.GetDefaultAudioEndpoint(eCapture, eConsole).ok().and_then(|d| d.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None).ok());
            theirs = call_meters(&en, &family);
            fresh = Some(Instant::now());
        }
        let peak = |m: &IAudioMeterInformation| m.GetPeakValue().unwrap_or(0.0);
        let call = theirs.iter().map(peak).fold(0.0, f32::max);
        let me = mic.as_ref().map(peak).unwrap_or(0.0);
        // Muted (0) or their voice leaking in says nothing about the noise.
        if me > 0.0 && call <= THEM_LEVEL {
            if recent.len() >= NOISE_SAMPLES {
                recent.remove(0);
            }
            recent.push(me);
        }
        match speaker(me, call, me_level(&recent)) {
            Some(true) => counts.me.fetch_add(STEP_MS, Ordering::Relaxed),
            Some(false) => counts.them.fetch_add(STEP_MS, Ordering::Relaxed),
            None => 0,
        };
        std::thread::sleep(Duration::from_millis(STEP_MS));
    }
}

// ───────────────────────────── driver ─────────────────────────────

fn pill(text: &str, duration: f64, priority: i32) {
    island::show(Activity {
        key: "talk-time".into(),
        priority,
        view: ui::view(CallView::new("Talk time", AMBER, text, "Click to dismiss")),
        expanded: None,
        duration: Some(duration),
        on_click: Some(Rc::new(|| island::hide("talk-time"))),
    });
}

/// Owned by `corners`; fed its 1 s meeting poll.
#[derive(Default)]
pub struct TalkTime {
    since: Option<Instant>,
    last_on: Option<Instant>,
    nudged: Option<Instant>,
    worker: Option<(Arc<AtomicBool>, Arc<Counts>)>,
}

impl TalkTime {
    /// `call`: the family of the app holding the mic for a call ("chrome" for Meet), if any.
    pub fn tick(&mut self, call: Option<&str>) {
        let now = Instant::now();
        if !settings().talk_meter {
            self.finish(false);
            return;
        }
        if let Some(fam) = call {
            self.last_on = Some(now);
            let since = *self.since.get_or_insert(now);
            let counts = &self.worker.get_or_insert_with(|| {
                let (stop, counts) = (Arc::new(AtomicBool::new(false)), Arc::new(Counts::default()));
                let (s, c, f) = (stop.clone(), counts.clone(), fam.to_string());
                std::thread::spawn(move || unsafe { run(f, c, s) });
                crate::dlog(&format!("talk-time: listening to {fam}"));
                (stop, counts)
            }).1;
            let (me, them) = counts.get();
            if let Some(share) = my_share(me, them) {
                if now - since >= NUDGE_AFTER && share > NUDGE_SHARE && self.nudged.is_none_or(|t| now - t >= NUDGE_EVERY) {
                    self.nudged = Some(now);
                    pill(&format!("you've talked {}%, ask them a question", pct(share)), 10.0, 80);
                }
            }
        } else if self.last_on.is_none_or(|t| now - t > GRACE) {
            self.finish(true);
        }
    }

    /// The call is over: stop sampling and (if it was a real call) show how the talking split.
    pub fn finish(&mut self, report: bool) {
        let Some((stop, counts)) = self.worker.take() else { return };
        stop.store(true, Ordering::Relaxed);
        let (me, them) = counts.get();
        let length = match (self.since, self.last_on) {
            (Some(a), Some(b)) => b - a,
            _ => Duration::ZERO,
        };
        crate::dlog(&format!("talk-time: call over, {}s, me {me} ms, them {them} ms", length.as_secs()));
        if report && length >= SUMMARY_AFTER {
            if let Some(line) = summary(length, me, them) {
                pill(&line, 15.0, 50);
            }
        }
        *self = TalkTime::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_is_talking() {
        assert_eq!(speaker(0.3, 0.0, ME_LEVEL), Some(true)); // you
        assert_eq!(speaker(0.3, 0.2, ME_LEVEL), Some(false)); // them, leaking into your mic
        assert_eq!(speaker(0.0, 0.2, ME_LEVEL), Some(false));
        assert_eq!(speaker(0.004, 0.005, ME_LEVEL), None); // quiet room (measured median ~0.004)
        assert_eq!(speaker(0.011, 0.0, ME_LEVEL), Some(true)); // you, talking normally (measured p75)
    }

    #[test]
    fn a_noisy_mic_is_not_you_talking() {
        assert_eq!(me_level(&[0.3; 10]), ME_LEVEL); // too early to tell
        assert_eq!(me_level(&[0.003; 300]), ME_LEVEL); // a quiet mic keeps the measured level
        let mut noisy = vec![0.03; 200];
        noisy.extend([0.4; 100]); // you, a third of the time
        let bar = me_level(&noisy);
        assert_eq!(speaker(0.035, 0.0, bar), None);
        assert_eq!(speaker(0.4, 0.0, bar), Some(true));
    }

    #[test]
    fn shares_and_summary() {
        assert_eq!(my_share(30_000, 20_000), None); // under a minute of talk: no verdict yet
        assert_eq!(my_share(42_000, 18_000), Some(0.7));
        assert_eq!(summary(Duration::from_secs(34 * 60 + 10), 58_000, 42_000).as_deref(), Some("Call 34 min \u{00B7} You 58% \u{00B7} Them 42%"));
        assert_eq!(summary(Duration::from_secs(600), 1_000, 1_000), None);
    }
}
