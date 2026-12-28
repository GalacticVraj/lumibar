//! Name alert: on a call, Windows Live Captions (on-device, free) transcribes what the others
//! say. When someone says your name *to* you ("Viraj, what do you think about…?"), the island
//! pops up with that question and a soft chime, so a half-heard cold call is never lost.
//!
//! Live Captions runs hidden off-screen while the call lasts; if LumiBar opened it, it is put
//! back where it was and closed when the call ends. Driven by `corners` (it knows when a call
//! holds the mic); the caption reading runs on its own thread (UI Automation is cross-process).

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{w, BSTR, VARIANT};
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Media::Audio::{PlaySoundW, SND_ALIAS, SND_ASYNC, SND_NODEFAULT};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::UI::Accessibility::{CUIAutomation8, IUIAutomation, TreeScope_Descendants, UIA_AutomationIdPropertyId};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowRect, IsIconic, PostMessageW, SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, WM_CLOSE};
use windows::UI::Composition::{ContainerVisual, Visual};

use crate::gfx::*;
use crate::island::{self, Activity};
use crate::theme::{palette, settings};
use crate::ui::{self, Fill, Label, View};

/// A call must hold the mic this long before captions start (skips short dictation bursts).
const CALL_AFTER: Duration = Duration::from_secs(15);
/// Keep listening this long after the mic goes quiet (muting / rejoining doesn't flap it).
const CALL_GRACE: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(700);
/// The same question keeps updating in place (captions grow word by word) for this long.
const SAME_ASK: Duration = Duration::from_secs(20);
const KEY: &str = "name-call";

// ───────────────────────────── matching (pure) ─────────────────────────────

/// Consonant skeleton by sound, so mishearings still match: "Viraj", "Varaj", "Braj", "Bridge" -> "brj".
fn skeleton(word: &str) -> String {
    let w = word.to_lowercase().replace("dge", "j").replace("dg", "j").replace("ch", "j");
    let w = match w.strip_suffix("ge") {
        Some(s) => format!("{s}j"),
        None => w,
    };
    let mut out = String::new();
    for c in w.chars().filter(|c| c.is_ascii_alphabetic()) {
        let c = if matches!(c, 'v' | 'w') { 'b' } else { c };
        if !"aeiouyh".contains(c) && !out.ends_with(c) {
            out.push(c);
        }
    }
    out
}

/// Is the heard `word` your `name`? Exact anywhere; sound-alikes only when said *to* you
/// (`vocative`: start / end of a sentence or beside a comma), so "bridge the gap" stays quiet.
fn hit(word: &str, name: &str, vocative: bool) -> bool {
    let (w, n) = (word.to_lowercase(), name.to_lowercase());
    if w == n {
        // "Jo" and "Al" are also bits of other words' captions: only when said to you.
        return vocative || n.chars().count() >= 3;
    }
    if !vocative || n.len() < 3 || w.is_empty() {
        return false;
    }
    let (sw, sn) = (skeleton(&w), skeleton(&n));
    // "Aya" or a name in another script leaves nothing to compare (and "I" would match nothing).
    if sn.len() < 2 {
        return false;
    }
    // ponytail: sound skeleton + position heuristic, tuned on Live Captions (en-IN) output; a
    // colleague with a similar name addressed directly ("Raj, …") will also trigger it.
    sw == sn || (w.len() <= 4 && sn.len() >= 3 && sw == sn[1..])
}

fn mentions(sentence: &str, names: &[String]) -> bool {
    let words: Vec<&str> = sentence.split_whitespace().collect();
    let last = words.len().saturating_sub(1);
    words.iter().enumerate().any(|(i, raw)| {
        let bare = raw.trim_matches(|c: char| !c.is_alphanumeric());
        let vocative = i == 0 || i == last || raw.ends_with(',') || (i > 0 && words[i - 1].ends_with(','));
        names.iter().any(|n| hit(bare, n, vocative))
    })
}

fn sentences(text: &str) -> Vec<String> {
    let (mut out, mut cur) = (Vec::new(), String::new());
    let mut push = |cur: &mut String| {
        let t = cur.trim();
        if !t.is_empty() {
            out.push(t.to_string());
        }
        cur.clear();
    };
    for c in text.chars() {
        if c == '\n' {
            push(&mut cur);
            continue;
        }
        cur.push(c);
        if matches!(c, '.' | '?' | '!') {
            push(&mut cur);
        }
    }
    push(&mut cur);
    out
}

/// The latest thing said to you in the captions: that sentence, joined with its neighbour when
/// it is only a few words ("Viraj?" + the question that follows).
pub fn called(text: &str, names: &[String]) -> Option<String> {
    let s = sentences(text);
    let i = (0..s.len()).rev().find(|&i| mentions(&s[i], names))?;
    let mut out = s[i].clone();
    if out.split_whitespace().count() < 5 {
        if let Some(next) = s.get(i + 1) {
            out = format!("{out} {next}");
        } else if i > 0 {
            out = format!("{} {out}", s[i - 1]);
        }
    }
    Some(out.chars().take(220).collect())
}

/// First three words: the same question growing word by word keeps its key.
fn ask_key(q: &str) -> String {
    q.split_whitespace().take(3).map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()).collect::<Vec<_>>().join(" ")
}

/// Names to listen for: the first word of "What should LumiBar call you" (2+ letters: "Om"), and
/// the others with 3+ ("de", "J." are no names on their own).
fn names_in(your_name: &str) -> Vec<String> {
    let words = your_name.split_whitespace().enumerate();
    words.filter(|(i, w)| w.chars().count() >= if *i == 0 { 2 } else { 3 }).map(|(_, w)| w.to_string()).collect()
}
fn names() -> Vec<String> {
    names_in(&settings().your_name)
}

// ───────────────────────────── island ─────────────────────────────

const RED: windows::UI::Color = rgba(255, 69, 58, 255);

/// "● Viraj · what do you think about the pricing…?" (also the talk-time pill: "● Talk time · …").
pub(super) struct CallView {
    root: ContainerVisual,
    text: Label,
    w: f32,
    tip: &'static str,
}

impl CallView {
    pub(super) fn new(tag: &str, color: windows::UI::Color, q: &str, tip: &'static str) -> CallView {
        let p = palette();
        let root = container();
        let h = island::content_height();
        let d = s(8.0);
        let dot = Fill::new(color);
        dot.frame(s(2.0), ((h - d) / 2.0).round(), d, d, d / 2.0);
        let who = Label::new(&format!("{tag} \u{00B7}"), Font::semibold(13.0), color, s(160.0));
        let wx = s(2.0) + d + s(8.0);
        who.pos(wx, ((h - who.h) / 2.0).round());
        let text = Label::new(q, Font::semibold(13.0), p.text, s(560.0));
        let tx = wx + who.w + s(6.0);
        text.pos(tx, ((h - text.h) / 2.0).round());
        for v in [&dot.visual, &who.visual, &text.visual] {
            add(&root, v);
        }
        CallView { root, w: tx + text.w + s(2.0), text, tip }
    }
}

impl View for CallView {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, island::content_height())
    }
    fn theme_changed(&mut self) {
        self.text.set_color(palette().text);
    }
    fn tip(&self) -> Option<(String, f32)> {
        Some((self.tip.into(), self.w / 2.0))
    }
}

/// UI thread. `fresh`: a new question (chime), not the same one growing.
fn show(q: &str, fresh: bool) {
    let name = names().into_iter().next().unwrap_or_default();
    crate::dlog(&format!("name-call: {q}"));
    island::show(Activity {
        key: KEY.into(),
        priority: 90, // an alert: shows through meeting quiet and peeks the dock
        view: ui::view(CallView::new(&name, RED, q, "Someone said your name. Click to dismiss")),
        expanded: None,
        duration: Some(30.0),
        on_click: Some(Rc::new(|| island::hide(KEY))),
    });
    if fresh {
        unsafe {
            let _ = PlaySoundW(w!("Notification.Default"), None, SND_ALIAS | SND_ASYNC | SND_NODEFAULT);
        }
    }
}

// ───────────────────────────── caption reader thread ─────────────────────────────

unsafe fn caption(ua: &IUIAutomation, h: HWND) -> Option<String> {
    let root = ua.ElementFromHandle(h).ok()?;
    let cond = ua.CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from(BSTR::from("CaptionsTextBlock"))).ok()?;
    root.FindFirst(TreeScope_Descendants, &cond).ok()?.CurrentName().ok().map(|b| b.to_string())
}

/// No Live Captions on this PC (Windows 10): say so once, instead of listening for nothing.
fn unavailable() {
    static TOLD: AtomicBool = AtomicBool::new(false);
    if TOLD.swap(true, Ordering::Relaxed) {
        return;
    }
    island::show(Activity {
        key: KEY.into(),
        priority: 50,
        view: ui::view(CallView::new("Name alert", RED, "needs Live Captions, which this Windows doesn't have", "Click to dismiss")),
        expanded: None,
        duration: Some(8.0),
        on_click: Some(Rc::new(|| island::hide(KEY))),
    });
}

/// Where `place` hides the window (a minimized one is parked out there by Windows, too).
fn hidden(left: i32, minimized: bool) -> bool {
    left <= -10_000 && !minimized
}

unsafe fn place(h: HWND, x: i32, y: i32) {
    let _ = SetWindowPos(h, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
}

unsafe fn run(names: Vec<String>, stop: Arc<AtomicBool>) {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let Ok(ua) = CoCreateInstance::<_, IUIAutomation>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) else { return };
    // Opened by us: hidden off-screen, then put back and closed. Already open: left as the user has it.
    let mut launched = false;
    let mut lc = HWND::default();
    let mut home: Option<RECT> = None;
    let mut last: Option<(String, String, Instant)> = None; // key, text, first seen
    while !stop.load(Ordering::Relaxed) {
        let h = FindWindowW(w!("LiveCaptionsDesktopWindow"), None).unwrap_or_default();
        if h.is_invalid() {
            if !launched {
                let exe = std::path::Path::new(&std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into())).join(r"System32\LiveCaptions.exe");
                launched = std::process::Command::new(exe).spawn().is_ok();
                crate::dlog(&format!("name-call: started Live Captions ({launched})"));
                if !launched {
                    crate::event::run_on_ui(unavailable);
                    return;
                }
            }
            std::thread::sleep(POLL);
            continue;
        }
        lc = h;
        let heard = caption(&ua, h);
        let mut r = RECT::default();
        if GetWindowRect(h, &mut r).is_ok() {
            if hidden(r.left, IsIconic(h).as_bool()) {
                launched = true; // ours: hidden by us, or by a LumiBar that died during a call
            } else if launched && heard.is_some() {
                // Every poll: Live Captions puts itself back on screen after starting up. Until it
                // has captions to show it may be asking for its first-time setup: leave that visible.
                home = Some(r);
                place(h, -32_000, -32_000);
            }
        }
        if let Some(q) = heard.and_then(|t| called(&t, &names)) {
            let key = ask_key(&q);
            let same = last.as_ref().is_some_and(|(k, _, at)| *k == key && at.elapsed() < SAME_ASK);
            let changed = last.as_ref().is_none_or(|(_, t, _)| *t != q);
            let fresh = last.as_ref().is_none_or(|(k, _, at)| *k != key || at.elapsed() > Duration::from_secs(60));
            if changed && (same || fresh) {
                let at = if same { last.as_ref().map(|l| l.2).unwrap_or_else(Instant::now) } else { Instant::now() };
                last = Some((key, q.clone(), at));
                crate::event::run_on_ui(move || show(&q, !same));
            }
        }
        std::thread::sleep(POLL);
    }
    if launched && !lc.is_invalid() {
        // Live Captions remembers where it closed. (No `home`: hidden by an earlier LumiBar.)
        let (x, y) = home.map_or((100, 100), |r| (r.left, r.top));
        place(lc, x, y);
        let _ = PostMessageW(lc, WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

// ───────────────────────────── driver ─────────────────────────────

/// Owned by `corners`; fed its 1 s meeting poll.
#[derive(Default)]
pub struct NameCall {
    since: Option<Instant>,
    last_on: Option<Instant>,
    worker: Option<(Arc<AtomicBool>, std::thread::JoinHandle<()>)>,
}

impl NameCall {
    /// `on_call`: an app other than dictation holds the mic.
    pub fn tick(&mut self, on_call: bool) {
        let names = names();
        if !settings().name_alert || names.is_empty() {
            self.since = None;
            self.stop(false);
            return;
        }
        let now = Instant::now();
        if on_call {
            self.last_on = Some(now);
            self.since.get_or_insert(now);
        } else if self.last_on.is_none_or(|t| now - t > CALL_GRACE) {
            self.since = None;
            self.stop(false);
            return;
        }
        if self.worker.is_none() && self.since.is_some_and(|t| now - t >= CALL_AFTER) {
            let stop = Arc::new(AtomicBool::new(false));
            let flag = stop.clone();
            crate::dlog("name-call: listening");
            self.worker = Some((stop, std::thread::spawn(move || unsafe { run(names, flag) })));
        }
    }

    /// `wait`: block until Live Captions is put back (shutdown), else let the thread finish alone.
    pub fn stop(&mut self, wait: bool) {
        if let Some((flag, h)) = self.worker.take() {
            flag.store(true, Ordering::Relaxed);
            if wait {
                let _ = h.join();
            }
            island::hide(KEY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me() -> Vec<String> {
        vec!["Viraj".into()]
    }

    #[test]
    fn hears_name_as_live_captions_writes_it() {
        // Real Live Captions (en-IN) output for "Viraj" from three voices.
        let q = called("Ok, everyone, let's look at the inventory module\nBridge, what do you think about the pricing for the retail industry? Clients", &me());
        assert_eq!(q.as_deref(), Some("Bridge, what do you think about the pricing for the retail industry?"));
        assert!(called("What is your view on this varaj", &me()).is_some());
        assert!(called("What is your view on this varaj varaje? Share your screen", &me()).is_some());
        assert!(called("Raj, can you share your screen", &me()).is_some());
        assert!(called("What is your view on this bridge?", &me()).is_some());
        assert!(called("I met Viraj at the expo yesterday and he liked it.", &me()).is_some()); // exact: anywhere
    }

    #[test]
    fn two_letter_names_work_when_said_to_you() {
        let me = names_in("Om de Souza");
        assert_eq!(me, ["Om", "Souza"]);
        assert!(called("Om, what do you think about it?", &me).is_some());
        assert!(called("We chanted om together all morning.", &me).is_none());
        assert!(names_in("").is_empty() && names_in("J").is_empty());
    }

    #[test]
    fn ignores_ordinary_words() {
        assert!(called("We need to bridge the gap between sales and ops.", &me()).is_none());
        assert!(called("Thank you rich next slide, please.", &me()).is_none());
        assert!(called("The range of products is huge.", &me()).is_none());
        assert!(called("", &me()).is_none());
    }

    #[test]
    fn short_call_takes_the_question_after_it() {
        assert_eq!(called("Viraj? What do you think about the pricing?", &me()).as_deref(), Some("Viraj? What do you think about the pricing?"));
        assert_eq!(ask_key("Bridge, what do you"), ask_key("Bridge, what do you think about it?"));
    }

    #[test]
    fn names_without_consonants_match_exactly_only() {
        for name in ["Aya", "Yui", "Иван", "Leo"] {
            let me = vec![name.to_string()];
            assert!(called("I think so. You are right, oh well, all of you.", &me).is_none(), "{name}");
            assert!(called(&format!("{name}, what do you think about it?"), &me).is_some(), "{name}");
        }
    }

    #[test]
    fn finds_the_window_a_dead_lumibar_hid() {
        assert!(hidden(-32_000, false));
        assert!(!hidden(-32_000, true)); // minimized by the user
        assert!(!hidden(-1920, false)); // on a monitor to the left
    }

    #[test]
    fn sound_skeleton() {
        for w in ["Viraj", "varaj", "Braj", "bridge", "varaje", "Viraaj"] {
            assert_eq!(skeleton(w), "brj", "{w}");
        }
        assert_eq!(skeleton("raj"), "rj");
    }
}
