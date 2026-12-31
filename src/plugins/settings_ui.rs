//! LumiBar Settings — a calm Mica window: related settings share one inset grouped card with
//! hairline dividers, every control sits on one right edge, and each page opens with its few
//! everyday settings while the expert ones wait behind a collapsed "Advanced" row. Your wallpaper
//! glows softly through the glass, a live miniature dock shows every look change, light follows the
//! pointer and a ripple answers a switch turned on. Type anywhere to search (it finds Advanced
//! rows too). Every change applies live; nothing ticks while the window sits still.

use std::rc::Rc;
use std::time::Instant;

use windows::core::{Interface, HSTRING};
use windows::Foundation::TimeSpan;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Color;
use windows::UI::Composition::{
    AnimationIterationBehavior, CompositionAnimation, CompositionClip, CompositionColorGradientStopCollection, CompositionLinearGradientBrush, CompositionMappingMode, CompositionRadialGradientBrush, ContainerVisual, Desktop::DesktopWindowTarget, SpriteVisual,
};

use super::tune;
use super::Plugin;
use crate::event::{self, Action, Btn, Event, MouseEv, MouseKind};
use crate::gfx::*;
use crate::motion::{self, lerp, Rect, Spring};
use crate::theme::{self, palette, settings, Settings};
use crate::ui::{Button, Fill, Img, Label, Slider};
use crate::win;

// ───────────────────────────── tables ─────────────────────────────

/// Each page's color in the sidebar, and what it's for.
const LOOKS: [(Color, &str); PAGES.len()] = [
    (rgba(48, 176, 96, 255), "A few minutes, and LumiBar knows you."),
    (rgba(94, 92, 230, 255), "Make it look like yours. Changes show at once."),
    (rgba(10, 122, 240, 255), "Switching, snapping and screen corners."),
    (rgba(240, 130, 20, 255), "Copying, notes, files and quick tools."),
    (rgba(230, 60, 70, 255), "Your day, reminders and calls."),
    (rgba(230, 62, 120, 255), "Eyes, water, battery and rest."),
    (rgba(20, 150, 170, 255), "Speed, space and startup apps."),
    (rgba(168, 85, 230, 255), "Small surprises. Turn off any you don't want."),
    (rgba(108, 116, 134, 255), "Starting up, Wi-Fi and LumiBar itself."),
    (rgba(150, 110, 70, 255), "Switch off whole parts you never use."),
    (rgba(38, 140, 210, 255), "The desktop clock and the pet."),
];

/// (preset, preview pill color, preview dot color)
pub(super) const PREVIEW: [(&str, Color, Color); 10] = [
    ("Vision Glass", rgba(40, 44, 58, 235), rgba(138, 180, 255, 255)),
    ("Apple Frost", rgba(246, 246, 250, 235), rgba(10, 132, 255, 255)),
    ("Fluent Pro", rgba(40, 40, 46, 240), rgba(96, 205, 255, 255)),
    ("Pure Dark", rgba(14, 14, 16, 255), rgba(230, 230, 234, 255)),
    ("Pure Light", rgba(252, 252, 253, 255), rgba(28, 28, 30, 255)),
    ("Midnight", rgba(20, 28, 66, 255), rgba(124, 156, 255, 255)),
    ("Plum", rgba(64, 32, 78, 255), rgba(224, 140, 255, 255)),
    ("Forest", rgba(20, 54, 45, 255), rgba(95, 214, 160, 255)),
    ("Rose", rgba(255, 234, 241, 255), rgba(224, 69, 123, 255)),
    ("Sand", rgba(252, 243, 226, 255), rgba(185, 115, 31, 255)),
];

const ACCENTS: [&str; 10] = ["#8AB4FF", "#0A84FF", "#5E5CE6", "#BF5AF2", "#FF375F", "#FF9F0A", "#FFD60A", "#30D158", "wallpaper", "system"];

/// Hot-corner actions (Settings.corners values), in cycling order: (value, label, glyph).
const CORNER_ACTIONS: [(&str, &str, &str); 7] = [
    ("none", "Off", "\u{E711}"),
    ("task_view", "Task View", "\u{E7C4}"),
    ("desktop", "Desktop", "\u{E80F}"),
    ("focus", "Focus", "\u{E916}"),
    ("lock", "Lock", "\u{E72E}"),
    ("search", "Search", "\u{E721}"),
    ("clipboard", "Clipboard", "\u{E77F}"),
];

/// The action after `cur` when a corner is clicked (unknown values start over).
fn next_action(cur: &str) -> &'static str {
    let i = CORNER_ACTIONS.iter().position(|a| a.0 == cur).unwrap_or(0);
    CORNER_ACTIONS[(i + 1) % CORNER_ACTIONS.len()].0
}

fn corner_label(i: usize, action: &str) -> (&'static str, &'static str) {
    let a = CORNER_ACTIONS.iter().find(|a| a.0 == action).unwrap_or(&CORNER_ACTIONS[0]);
    // The bottom-right corner sits beside the dock.
    if a.0 == "none" && i == 3 {
        ("Off \u{00B7} dock side", a.2)
    } else {
        (a.1, a.2)
    }
}

struct SliderSpec {
    min: f64,
    max: f64,
    get: fn(&Settings) -> f64,
    set: fn(&mut Settings, f64),
    fmt: fn(f64) -> String,
}

fn pct(v: f64) -> String {
    format!("{:.0}%", v * 100.0)
}
fn px(v: f64) -> String {
    format!("{v:.0} px")
}
fn times(v: f64) -> String {
    format!("{v:.2}\u{00D7}")
}

const S_BLUR: usize = 0;
const S_TRANSPARENCY: usize = 1;
const S_RADIUS: usize = 2;
const S_ICON: usize = 3;
const S_MAGNIFY: usize = 4;
const S_SPEED: usize = 5;
const S_SHADOWS: usize = 6;
const S_SPACING: usize = 7;
const SLIDERS: [SliderSpec; 11] = [
    SliderSpec { min: 0.0, max: 1.0, get: |s| s.blur, set: |s, v| s.blur = v, fmt: pct },
    SliderSpec { min: 0.0, max: 0.95, get: |s| s.transparency, set: |s, v| s.transparency = v, fmt: pct },
    SliderSpec { min: 8.0, max: 36.0, get: |s| s.radius, set: |s, v| s.radius = v.round(), fmt: px },
    SliderSpec { min: 32.0, max: 72.0, get: |s| s.icon_size, set: |s, v| s.icon_size = v.round(), fmt: px },
    SliderSpec { min: 1.0, max: 2.4, get: |s| s.magnification, set: |s, v| s.magnification = v, fmt: times },
    SliderSpec { min: 0.5, max: 2.0, get: |s| s.animation_speed, set: |s, v| s.animation_speed = v, fmt: times },
    SliderSpec { min: 0.0, max: 1.0, get: |s| s.shadows, set: |s, v| s.shadows = v, fmt: pct },
    SliderSpec { min: 2.0, max: 16.0, get: |s| s.spacing, set: |s, v| s.spacing = v.round(), fmt: px },
    SliderSpec {
        min: 0.0,
        max: 359.0,
        get: |s| theme::hue_of(theme::accent_color(&s.accent)),
        set: |s, v| {
            let c = theme::from_hue(v);
            s.accent = format!("#{:02X}{:02X}{:02X}", c.R, c.G, c.B);
        },
        fmt: hue_name,
    },
    SliderSpec { min: 0.0, max: 1.0, get: |s| s.dock_round, set: |s, v| s.dock_round = v, fmt: pct },
    SliderSpec { min: 2.0, max: 28.0, get: |s| s.dock_gap, set: |s, v| s.dock_gap = v.round(), fmt: px },
];
const S_HUE: usize = 8;
const S_ROUND: usize = 9;
const S_GAP: usize = 10;

fn hue_name(h: f64) -> String {
    const NAMES: [(f64, &str); 10] = [(15.0, "Red"), (45.0, "Orange"), (70.0, "Yellow"), (165.0, "Green"), (195.0, "Teal"), (250.0, "Blue"), (290.0, "Purple"), (345.0, "Pink"), (360.0, "Red"), (f64::MAX, "")];
    NAMES.iter().find(|n| h < n.0).map_or("", |n| n.1).into()
}

type Flag = (fn(&Settings) -> bool, fn(&mut Settings, bool));
const F_HIDE_TASKBAR: usize = 0;
const F_RESERVE: usize = 1;
const F_ALT_TAB: usize = 2;
const F_TASK_VIEW: usize = 3;
const F_GESTURES: usize = 4;
const F_WIN_ANIM: usize = 5;
const F_START: usize = 6;
const F_CORNERS: usize = 7;
const F_DUCK: usize = 8;
const F_SNIPPETS: usize = 9;
const F_SELECTION: usize = 10;
const F_DRAIN: usize = 11;
const F_EYES: usize = 12;
const F_BATTERY: usize = 13;
const F_NOTIFY: usize = 14;
const F_MEETINGS: usize = 15;
const F_CLEANUP: usize = 16;
const F_CLAUDE: usize = 17;
/// Mirrors claude_ask (kept for older settings files); its row is the claude_ask choice.
#[cfg_attr(not(test), allow(dead_code))]
const F_CLAUDE_PAUSE: usize = 18;
const F_EYE_GRAY: usize = 19;
const F_PRTSC: usize = 20;
const F_STUDY: usize = 21;
const F_WIND: usize = 22;
const F_RESTART: usize = 23;
const F_CORNERS_FS: usize = 24;
const F_MAGIC: usize = 25;
const F_WAKE: usize = 26;
const F_DAYS: usize = 27;
const F_INTRO: usize = 28;
const F_HEAT: usize = 29;
const F_PLACES: usize = 30;
const F_NEWS: usize = 31;
const F_TALK: usize = 32;
const F_SHARE: usize = 33;
const F_CALL_BATTERY: usize = 34;
const F_FILES: usize = 35;
const F_WATER: usize = 36;
const F_ORBIT: usize = 37;
const F_OBSIDOT: usize = 38;
const F_WALL_TINT: usize = 39;
const F_HOUR_TINT: usize = 40;
const FLAGS: [Flag; 41] = [
    (|s| s.hide_taskbar, |s, v| s.hide_taskbar = v),
    (|s| s.reserve_space, |s, v| s.reserve_space = v),
    (|s| s.replace_alt_tab, |s, v| s.replace_alt_tab = v),
    (|s| s.replace_task_view, |s, v| s.replace_task_view = v),
    (|s| s.gestures, |s, v| s.gestures = v),
    (|s| s.window_animations, |s, v| s.window_animations = v),
    (|s| s.start_with_windows, |s, v| s.start_with_windows = v),
    (|s| s.hot_corners, |s, v| s.hot_corners = v),
    (|s| s.auto_duck, |s, v| s.auto_duck = v),
    (|s| s.snippets, |s, v| s.snippets = v),
    (|s| s.selection_actions, |s, v| s.selection_actions = v),
    (|s| s.drain_guard, |s, v| s.drain_guard = v),
    (|s| s.eye_breaks, |s, v| s.eye_breaks = v),
    (|s| s.battery_guard, |s, v| s.battery_guard = v),
    (|s| s.mirror_notifications, |s, v| s.mirror_notifications = v),
    (|s| s.meeting_reminders, |s, v| s.meeting_reminders = v),
    (|s| s.cleanup_alerts, |s, v| s.cleanup_alerts = v),
    (|s| s.claude_status, |s, v| s.claude_status = v),
    (|s| s.claude_pause_media, |s, v| s.claude_pause_media = v),
    (|s| s.eye_gray, |s, v| s.eye_gray = v),
    (|s| s.prtsc_capture, |s, v| s.prtsc_capture = v),
    (|s| s.study_offer, |s, v| s.study_offer = v),
    (|s| s.wind_down, |s, v| s.wind_down = v),
    (|s| s.restart_nudge, |s, v| s.restart_nudge = v),
    (|s| s.corners_skip_fullscreen, |s, v| s.corners_skip_fullscreen = v),
    (|s| s.fun_magic, |s, v| s.fun_magic = v),
    (|s| s.fun_wake, |s, v| s.fun_wake = v),
    (|s| s.fun_days, |s, v| s.fun_days = v),
    (|s| s.fun_intro, |s, v| s.fun_intro = v),
    (|s| s.heat_glow, |s, v| s.heat_glow = v),
    (|s| s.places_on, |s, v| s.places_on = v),
    (|s| s.news_brief, |s, v| s.news_brief = v),
    (|s| s.talk_meter, |s, v| s.talk_meter = v),
    (|s| s.share_safe, |s, v| s.share_safe = v),
    (|s| s.call_battery, |s, v| s.call_battery = v),
    (|s| s.files_takeover, |s, v| s.files_takeover = v),
    (|s| s.water_reminder, |s, v| s.water_reminder = v),
    (|s| s.orbit, |s, v| s.orbit = v),
    (|s| s.obsidot, |s, v| s.obsidot = v),
    (|s| s.wall_tint, |s, v| s.wall_tint = v),
    (|s| s.hour_tint, |s, v| s.hour_tint = v),
];

/// A number setting picked from a few chips. `key` is its Settings field (tests check it).
struct Choice {
    #[cfg_attr(not(test), allow(dead_code))]
    key: &'static str,
    get: fn(&Settings) -> u32,
    set: fn(&mut Settings, u32),
    opts: &'static [u32],
    label: fn(u32) -> String,
}
fn mins(v: u32) -> String {
    format!("{v} min")
}
fn secs(v: u32) -> String {
    format!("{v} s")
}
fn days(v: u32) -> String {
    format!("{v} days")
}
fn percent(v: u32) -> String {
    format!("{v}%")
}
fn hour(v: u32) -> String {
    format!("{} {}", if v % 12 == 0 { 12 } else { v % 12 }, if v < 12 { "AM" } else { "PM" })
}
const C_LEAD: usize = 0;
const C_EYE_EVERY: usize = 1;
const C_EYE_LEN: usize = 2;
const C_WIND_AT: usize = 3;
const C_RESTART_DAYS: usize = 4;
const C_SHOT_MIN: usize = 5;
const C_BATTERY: usize = 6;
const C_DUCK: usize = 7;
const C_CORNER_DELAY: usize = 8;
const C_GUARD_GB: usize = 9;
const C_NOTIFY_HOLD: usize = 10;
const C_SELECTION: usize = 11;
const C_CLAUDE_ASK: usize = 12;
const C_USE: usize = 13;
const C_MARK: usize = 14;
fn ms(v: u32) -> String {
    format!("{v} ms")
}
fn gbs(v: u32) -> String {
    format!("{v} GB")
}
// Text settings shown as chips: the chip's number is the option's index.
const HOLD: [&str; 2] = ["busy", "never"];
const SELECT: [&str; 2] = ["all", "min"];
const MARK: [&str; 3] = ["dot", "line", "none"];
const ASK: [&str; 3] = ["pause", "chime", "silent"];
fn pick(opts: &[&str], v: &str) -> u32 {
    opts.iter().position(|o| *o == v).unwrap_or(0) as u32
}
static CHOICES: [Choice; 15] = [
    Choice { key: "reminder_minutes", get: |s| s.reminder_minutes, set: |s, v| s.reminder_minutes = v, opts: &[5, 10, 15], label: mins },
    Choice { key: "eye_interval_min", get: |s| s.eye_interval_min, set: |s, v| s.eye_interval_min = v, opts: &[15, 20, 30, 45], label: mins },
    Choice { key: "eye_break_secs", get: |s| s.eye_break_secs, set: |s, v| s.eye_break_secs = v, opts: &[10, 20, 30], label: secs },
    Choice { key: "wind_down_hour", get: |s| s.wind_down_hour, set: |s, v| s.wind_down_hour = v, opts: &[22, 23, 0, 1], label: hour },
    Choice { key: "restart_days", get: |s| s.restart_days, set: |s, v| s.restart_days = v, opts: &[3, 7, 14], label: days },
    Choice { key: "shot_delete_min", get: |s| s.shot_delete_min, set: |s, v| s.shot_delete_min = v, opts: &[5, 10, 30, 60], label: mins },
    Choice { key: "battery_limit", get: |s| s.battery_limit, set: |s, v| s.battery_limit = v, opts: &[75, 80, 85, 90], label: percent },
    Choice { key: "duck_level", get: |s| s.duck_level, set: |s, v| s.duck_level = v, opts: &[10, 20, 30, 50], label: percent },
    Choice { key: "corners_delay_ms", get: |s| s.corners_delay_ms, set: |s, v| s.corners_delay_ms = v, opts: &[150, 300, 600], label: ms },
    Choice { key: "guard_threshold_gb", get: |s| s.guard_threshold_gb.round() as u32, set: |s, v| s.guard_threshold_gb = v as f64, opts: &[1, 2, 4], label: gbs },
    Choice { key: "notify_hold", get: |s| pick(&HOLD, &s.notify_hold), set: |s, v| s.notify_hold = HOLD[v as usize].into(), opts: &[0, 1], label: |v| ["While busy", "Never"][v as usize].into() },
    Choice { key: "selection_mode", get: |s| pick(&SELECT, &s.selection_mode), set: |s, v| s.selection_mode = SELECT[v as usize].into(), opts: &[0, 1], label: |v| ["All", "Fewer"][v as usize].into() },
    Choice { key: "claude_ask", get: |s| pick(&ASK, &s.claude_ask), set: |s, v| s.claude_ask = ASK[v as usize].into(), opts: &[0, 1, 2], label: |v| ["Chime + pause", "Chime", "Silent"][v as usize].into() },
    Choice { key: "use_for", get: |s| s.use_for, set: use_for, opts: &[0, 1, 2, 3], label: |v| ["Everything", "Study", "Work", "Calm"][v as usize].into() },
    Choice { key: "dock_mark", get: |s| pick(&MARK, &s.dock_mark), set: |s, v| s.dock_mark = MARK[v as usize].into(), opts: &[0, 1, 2], label: |v| ["Dot", "Line", "None"][v as usize].into() },
];

/// Set up's "How do you use this PC?": these switches as they come, then what differs.
fn use_for(s: &mut Settings, v: u32) {
    let d = Settings::default();
    (s.study_offer, s.news_brief, s.talk_meter, s.selection_actions) = (d.study_offer, d.news_brief, d.talk_meter, d.selection_actions);
    (s.hot_corners, s.fun_magic, s.fun_wake, s.water_reminder) = (d.hot_corners, d.fun_magic, d.fun_wake, d.water_reminder);
    (s.drain_guard, s.restart_nudge) = (d.drain_guard, d.restart_nudge);
    s.use_for = v;
    match v {
        1 => (s.study_offer, s.news_brief, s.talk_meter) = (true, false, false),
        2 => (s.fun_magic, s.fun_wake) = (false, false),
        3 => {
            (s.news_brief, s.talk_meter, s.selection_actions, s.hot_corners) = (false, false, false, false);
            (s.fun_magic, s.fun_wake, s.water_reminder, s.drain_guard, s.restart_nudge) = (false, false, false, false, false);
        }
        _ => {}
    }
}
const NOTIFY_URL: &str = "ms-settings:privacy-notifications";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Act {
    Snippets,
    /// Add the ICS link on the clipboard to Settings.calendars.
    PasteFeed,
    /// Open Google Calendar's settings in the browser (where the secret iCal address is).
    OpenGoogle,
    /// Delete the saved Wi-Fi portal sign-in from Credential Manager.
    ForgetWifi,
    Restart,
    Quit,
    /// Tune-up: Recommended cleanse, or Undo it.
    TuneCleanse,
    /// Tune-up: put back every original value.
    TuneRestore,
    /// Tune-up: every admin tweak, one UAC prompt.
    TuneAdmin,
    TuneExplorer,
    /// Fun: play plugins::fun::DEMOS[i] now.
    Fun(usize),
    /// Save the current power mode, volume and Quiet for the connected Wi-Fi.
    RememberPlace,
    /// Your own lists (custom.json).
    Customize,
    /// Open search with this typed, to finish there ("my name ").
    Say(&'static str),
    /// Save the login of the Wi-Fi we're on / of Google.
    SaveWifi,
    SaveGoogle,
    /// Restart, for modules switched on or off.
    Apply,
    /// Put the look (theme, glass, dock size) back to how it came.
    ResetLook,
    /// Open a Windows settings page.
    Open(&'static str),
    /// The guide, in the browser.
    Guide,
    /// The animated tour.
    Tour,
    /// The Obsidot pet's own settings.
    Pet,
}

/// What sits on the right of (or under) a setting card.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Ctl {
    Flag(usize),
    /// One of Obsidot's own settings (companions::pref).
    Pref(&'static str),
    /// What's done and what's left of the setup.
    Welcome,
    /// A whole module (plugins::OPTIONAL) on or off.
    Module(&'static str),
    Slide(usize),
    Presets,
    Accents,
    Btn(&'static str, Act),
    Keys(&'static str),
    Note,
    About,
    /// The live miniature dock (no card, no title).
    Hero,
    /// Mini screen with four clickable corners.
    Corners,
    /// Apps the drain guard ignores, as removable chips.
    Ignored,
    /// Remembered Wi-Fi places, as removable chips.
    Places,
    /// Subscribed calendar links with their sync status, one removable row each.
    Feeds,
    /// A number picked from chips (CHOICES[i]).
    Choice(usize),
    /// "Open Google Calendar" button plus the three steps to copy the secret address.
    Google,
    /// A Tune-up tweak's switch (tune::TWEAKS id): shows the live system state.
    Tune(&'static str),
    /// Startup apps, one row with icon and switch each.
    Startup,
    /// The "Advanced" row: the page's rows after it stay hidden until it is clicked.
    More,
}

enum Row {
    Head(&'static str),
    Item(&'static str, &'static str, Ctl),
}
use Row::{Head, Item};

mod dot;

/// The page whose rows hold `ctl` (the hand's "Manage" / "Choose" buttons jump there).
fn page_with(ctl: Ctl) -> usize {
    PAGES.iter().skip(1).position(|pg| pg.rows.iter().any(|r| matches!(r, Item(_, _, c) if *c == ctl))).map_or(0, |k| k + 1)
}

struct Page {
    name: &'static str,
    glyph: &'static str,
    rows: &'static [Row],
}

/// Set up repeats settings from the other pages: search and links go to the real ones.
const P_SETUP: usize = 0;
const P_CALENDAR: usize = 4;
const P_WELLBEING: usize = 5;
const P_TUNE: usize = 6;
const P_SYSTEM: usize = 8;
/// Each page leads with its everyday settings; rarely used ones sit after its `Ctl::More`
/// ("Advanced") row, collapsed until it is clicked. Rows between headers share one grouped card.
const PAGES: [Page; 11] = [
    Page {
        name: "Set up",
        glyph: "\u{E73E}",
        rows: &[
            Item("Welcome to LumiBar", "", Ctl::Welcome),
            Head("About you"),
            Item("How do you use this PC?", "Switches features on or off to match. You can change each one afterwards.", Ctl::Choice(C_USE)),
            Item("Your name", "", Ctl::Btn("Change", Act::Say("my name "))),
            Item("Pick a look", "Glass and colors. More under Appearance & dock.", Ctl::Presets),
            Head("Your calendar"),
            Item("Connect Google Calendar", "Three steps, about a minute. The link stays on this PC.", Ctl::Google),
            Item("Add the link you copied", "", Ctl::Btn("Paste link", Act::PasteFeed)),
            Item("Connected calendars", "", Ctl::Feeds),
            Head("Let Windows help"),
            Item("Notifications in the island", "", Ctl::Btn("Open settings", Act::Open(NOTIFY_URL))),
            Item("Three-finger swipes", "In the page that opens, set three-finger gestures to Nothing, so LumiBar can use them.", Ctl::Btn("Open touchpad", Act::Open("ms-settings:devices-touchpad"))),
            Head("What LumiBar takes care of"),
            Item("Start with Windows", "Open LumiBar when you sign in.", Ctl::Flag(F_START)),
            Item("Replace File Explorer", "Folders, drives, This PC and Win+E open Lumi Files.", Ctl::Flag(F_FILES)),
            Item("Orbit", "Select files and press Alt + Q: compress, convert, resize, merge, rename.", Ctl::Flag(F_ORBIT)),
            Item("Obsidot", "A dot-matrix clock on your desktop, with a focus timer, notes and a pet.", Ctl::Flag(F_OBSIDOT)),
            Item("Eye-care breaks", "A calm card asks you to look away for a moment.", Ctl::Flag(F_EYES)),
            Head("New in this version"),
            Item("Previews without Office", "In Lumi Files, press Space on a PDF, Word, Excel, PowerPoint, ZIP or folder.", Ctl::Keys("Space")),
            Item("Faster Lumi Files", "Files show at once, your tabs come back, and you can redo.", Ctl::Keys("Ctrl + Y")),
            Head("Help"),
            Item("Take the tour", "The best parts, on your own screen, in a minute and a half.", Ctl::Btn("Start", Act::Tour)),
            Item("Everything LumiBar can do", "Every feature and shortcut, with step-by-step help, on one searchable page.", Ctl::Btn("Open guide", Act::Guide)),
        ],
    },
    Page {
        name: "Appearance & dock",
        glyph: "\u{E790}",
        rows: &[
            Item("", "", Ctl::Hero),
            Head("Look"),
            Item("Theme", "A complete look for glass and colors.", Ctl::Presets),
            Item("Accent color", "Highlights, switches and selections.", Ctl::Accents),
            Item("Any color", "Slide to the exact accent you like.", Ctl::Slide(S_HUE)),
            Head("Dock"),
            Item("Icon size", "Size of app icons at rest.", Ctl::Slide(S_ICON)),
            Item("Magnification", "Growth under the pointer. Try it above.", Ctl::Slide(S_MAGNIFY)),
            Item("Spacing", "Gap between icons.", Ctl::Slide(S_SPACING)),
            Item("Roundness", "From a square bar to a full capsule.", Ctl::Slide(S_ROUND)),
            Item("Advanced", "Dock position and marks, the Windows taskbar, glass, tints and speed.", Ctl::More),
            Head("Dock details"),
            Item("Distance from the edge", "How far the dock floats above the bottom of the screen.", Ctl::Slide(S_GAP)),
            Item("Open-app mark", "What shows under an app that is open.", Ctl::Choice(C_MARK)),
            Head("Taskbar"),
            Item("Hide Windows taskbar", "Use the LumiBar dock instead.", Ctl::Flag(F_HIDE_TASKBAR)),
            Item("Reserve screen space", "Maximized windows stop above the dock.", Ctl::Flag(F_RESERVE)),
            Head("Glass and motion"),
            Item("Blur", "How frosted the glass is.", Ctl::Slide(S_BLUR)),
            Item("Transparency", "How see-through panels are.", Ctl::Slide(S_TRANSPARENCY)),
            Item("Tint from the wallpaper", "The glass leans toward your wallpaper's color.", Ctl::Flag(F_WALL_TINT)),
            Item("Tint from the hour", "Gold mornings, warm evenings, indigo nights.", Ctl::Flag(F_HOUR_TINT)),
            Item("Corner radius", "Roundness of panels and sheets.", Ctl::Slide(S_RADIUS)),
            Item("Shadows", "Depth under the glass.", Ctl::Slide(S_SHADOWS)),
            Item("Animation speed", "Higher is snappier, lower is calmer.", Ctl::Slide(S_SPEED)),
            Item("Reset the look", "Theme, colors, glass and dock size, back to how they came.", Ctl::Btn("Reset", Act::ResetLook)),
        ],
    },
    Page {
        name: "Multitasking",
        glyph: "\u{E7C4}",
        rows: &[
            Head("Switching"),
            Item("Replace Alt+Tab", "The LumiBar switcher with live previews.", Ctl::Flag(F_ALT_TAB)),
            Item("Replace Task View", "Win+Tab opens LumiBar Task View.", Ctl::Flag(F_TASK_VIEW)),
            Item("Three-finger gestures", "Swipe on the touchpad to switch apps.", Ctl::Flag(F_GESTURES)),
            Item("Window animations", "Closing turns windows to dust; opening zooms them out of the dock.", Ctl::Flag(F_WIN_ANIM)),
            Head("Hot corners"),
            Item("Hot corners", "Rest the pointer in a corner to run an action.", Ctl::Flag(F_CORNERS)),
            Item("Corner actions", "Click a corner to change it.", Ctl::Corners),
            Item("Corner wait", "How long the pointer rests before a corner fires.", Ctl::Choice(C_CORNER_DELAY)),
            Item("Not in fullscreen", "Corners stay off during games, videos and slideshows.", Ctl::Flag(F_CORNERS_FS)),
        ],
    },
    Page {
        name: "Productivity",
        glyph: "\u{E8C8}",
        rows: &[
            Head("Files"),
            Item("Replace File Explorer", "Folders, drives, This PC and Win+E open Lumi Files.", Ctl::Flag(F_FILES)),
            Head("Comes with LumiBar"),
            Item("Orbit", "Select files and press Alt + Q: compress, convert, resize, merge, rename.", Ctl::Flag(F_ORBIT)),
            Head("Typing"),
            Item("Text snippets", "Type ;mail and it expands to your saved text.", Ctl::Flag(F_SNIPPETS)),
            Item("Your snippets", "Add, change or remove shortcuts.", Ctl::Btn("Edit", Act::Snippets)),
            Item("Selection actions", "Search, Define or Copy any selected text.", Ctl::Flag(F_SELECTION)),
            Item("Selection buttons", "All: Search, Define, Copy, Phone. Fewer: Search, Copy.", Ctl::Choice(C_SELECTION)),
            Head("Screenshots"),
            Item("Print Screen opens screen capture", "One press, one selection. Off: Windows handles the key.", Ctl::Flag(F_PRTSC)),
            Item("Timed delete", "When the screenshot popup's clock button deletes it.", Ctl::Choice(C_SHOT_MIN)),
            Item("Advanced", "Focus offer, Claude Code and keyboard shortcuts.", Ctl::More),
            Head("Focus"),
            Item("Offer Focus when studying", "A study tab open for 2 minutes? The island offers a Focus session.", Ctl::Flag(F_STUDY)),
            Head("Claude Code"),
            Item("Claude Code status", "The island shows progress and when Claude needs you.", Ctl::Flag(F_CLAUDE)),
            Item("When Claude needs you", "Chime and pause what's playing, just chime, or stay silent.", Ctl::Choice(C_CLAUDE_ASK)),
            Head("Keyboard shortcuts"),
            Item("Search & commands", "Apps, files, math and quick commands.", Ctl::Keys("Win + Space")),
            Item("Clipboard history", "Your last 30 copies, with pins.", Ctl::Keys("Win + Shift + V")),
            Item("Copy text from screen", "Drag over any area to copy its text.", Ctl::Keys("Win + Shift + T")),
            Item("Window tiling", "Shift-drag a window, or snap the active one.", Ctl::Keys("Win + Alt + Arrows")),
            Item("Peek", "Hold Space over a dock preview.", Ctl::Keys("Space")),
            Head("Claude Code setup"),
            Item("Hooks", "Claude Code hooks must run \u{201C}LumiBar.exe --claude <event>\u{201D}. The steps are in the LumiBar guide, under Set up.", Ctl::Note),
        ],
    },
    Page {
        name: "Calendar & calls",
        glyph: "\u{E787}",
        rows: &[
            Head("Calendars"),
            Item("Connected calendars", "", Ctl::Feeds),
            Item("Connect Google Calendar", "Three steps, about a minute. The link stays on this PC.", Ctl::Google),
            Item("Add a calendar link", "", Ctl::Btn("Paste link", Act::PasteFeed)),
            Head("Reminders"),
            Item("Meeting reminders", "A heads-up before events, with Join for calls.", Ctl::Flag(F_MEETINGS)),
            Item("Remind me", "How early the heads-up appears.", Ctl::Choice(C_LEAD)),
            Head("Messages and news"),
            Item("Notifications in the island", "Messages from other apps, held while you're busy.", Ctl::Flag(F_NOTIFY)),
            Item("Hold notifications", "While busy: kept until a call, game or focus ends. Never: always shown.", Ctl::Choice(C_NOTIFY_HOLD)),
            Item("Morning news", "Once a day after 7 AM, three headlines in the island. Choose the sources in Customize, Your lists.", Ctl::Flag(F_NEWS)),
            Head("Calls"),
            Item("Lower music while mic is on", "Music fades while you talk; the call stays loud.", Ctl::Flag(F_DUCK)),
            Item("Music during calls", "How loud music stays while you talk.", Ctl::Choice(C_DUCK)),
            Item("Advanced", "Quick add, Meet links, talk time and screen sharing.", Ctl::More),
            Head("Meetings"),
            Item("Make Meet links by typing", "\u{201C}meeting today 5pm with Raj\u{201D} in search. Needs your own free Google key: 6 steps in the guide.", Ctl::Btn("Show steps", Act::Guide)),
            Item("Quick add", "Type \u{201C}add lunch tomorrow 1pm\u{201D} in search.", Ctl::Keys("Win + Space")),
            Item("Meeting mode", "While the mic is live, the island shows a mute pill.", Ctl::Note),
            Item("Talk-time meter", "A nudge if you've talked most of a call.", Ctl::Flag(F_TALK)),
            Item("Screen-share safe mode", "While Meet shares your screen: notifications held, plain wallpaper, desktop icons hidden.", Ctl::Flag(F_SHARE)),
            Item("Battery check before calls", "Under 30% and not charging when Meet opens: a heads-up to plug in.", Ctl::Flag(F_CALL_BATTERY)),
        ],
    },
    Page {
        name: "Wellbeing",
        glyph: "\u{E95E}",
        rows: &[
            Head("Breaks"),
            Item("Eye-care breaks", "A calm card asks you to look away for a moment.", Ctl::Flag(F_EYES)),
            Item("Break every", "Minutes of screen time between breaks.", Ctl::Choice(C_EYE_EVERY)),
            Item("Look away for", "How long each break lasts.", Ctl::Choice(C_EYE_LEN)),
            Item("Gray screen during the break", "The screen turns grayscale while you look away.", Ctl::Flag(F_EYE_GRAY)),
            Item("Water reminder", "Every hour of screen time, a nudge to drink some water. Counts your glasses for the day.", Ctl::Flag(F_WATER)),
            Item("Wind down at night", "The screen stays grey from bedtime until 5 AM. You can skip a night.", Ctl::Flag(F_WIND)),
            Item("Bedtime", "When the grey screen starts.", Ctl::Choice(C_WIND_AT)),
            Item("Advanced", "Restart reminder, battery health and background apps.", Ctl::More),
            Item("Restart reminder", "One calm nudge at a quiet moment when the PC has been up a while.", Ctl::Flag(F_RESTART)),
            Item("Remind after", "Days without a restart.", Ctl::Choice(C_RESTART_DAYS)),
            Head("Battery & apps"),
            Item("Battery health guard", "Unplug reminders, for a longer-lasting battery.", Ctl::Flag(F_BATTERY)),
            Item("Unplug at", "The charge where the reminder appears.", Ctl::Choice(C_BATTERY)),
            Item("Background app guard", "Warns when an unused app hogs CPU or RAM.", Ctl::Flag(F_DRAIN)),
            Item("Warn above", "Memory an idle app may use before the guard speaks up.", Ctl::Choice(C_GUARD_GB)),
            Item("Ignored apps", "", Ctl::Ignored),
        ],
    },
    Page {
        name: "Tune-up",
        glyph: "\u{EC4A}",
        rows: &[
            Head("Cleanse"),
            Item("Recommended cleanse", "", Ctl::Btn("Cleanse", Act::TuneCleanse)),
            Item("Restore Windows defaults", "Puts back every value LumiBar changed.", Ctl::Btn("Restore", Act::TuneRestore)),
            Item("Restart Explorer", "", Ctl::Btn("Restart", Act::TuneExplorer)),
            Item("Advanced", "Each tweak on its own, startup apps and admin tweaks.", Ctl::More),
            Head("Ads & suggestions"),
            Item("Hide Start menu suggestions", "Recommended apps and promotions in Start.", Ctl::Tune("start_suggestions")),
            Item("Hide lock screen tips", "Fun facts and ads on the lock screen.", Ctl::Tune("lock_tips")),
            Item("Stop tips notifications", "Pop-ups nudging you to try features.", Ctl::Tune("tips")),
            Item("Stop \u{201C}Finish setting up\u{201D}", "The setup nag after updates.", Ctl::Tune("finish_setup")),
            Item("Hide suggestions in Settings", "Offers inside the Settings app.", Ctl::Tune("settings_suggestions")),
            Item("Block automatic app installs", "No quietly installed promoted apps.", Ctl::Tune("silent_installs")),
            Item("Hide File Explorer ads", "OneDrive and sync-provider promotions.", Ctl::Tune("sync_ads")),
            Item("Turn off advertising ID", "Apps can't use it to target ads.", Ctl::Tune("ad_id")),
            Item("Turn off tailored experiences", "No offers based on your diagnostic data.", Ctl::Tune("tailored")),
            Item("Hide search highlights", "No trending searches in Start search.", Ctl::Tune("search_highlights")),
            Head("Snappiness"),
            Item("Fastest key repeat", "Held keys repeat sooner and faster.", Ctl::Tune("key_repeat")),
            Item("Faster menus", "Submenus open after 100 ms, not 400 ms.", Ctl::Tune("menu_delay")),
            Item("No startup app delay", "Startup apps launch right away.", Ctl::Tune("startup_delay")),
            Item("Show file extensions", "See .exe, .pdf and friends in File Explorer.", Ctl::Tune("file_ext")),
            Item("Show hidden files", "Hidden files appear in File Explorer.", Ctl::Tune("hidden_files")),
            Item("Clean up junk every week", "Windows Storage Sense clears temp files and Recycle Bin items over 30 days old.", Ctl::Tune("storage_weekly")),
            Item("Stop background apps", "Store apps can't run in the background. May silence WhatsApp and Phone Link.", Ctl::Tune("background_apps")),
            Head("Startup apps"),
            Item("Startup apps", "Same switches as Task Manager.", Ctl::Startup),
            Head("Needs admin"),
            Item("Apply all admin tweaks", "", Ctl::Btn("Apply all", Act::TuneAdmin)),
            Item("Hide web results in search", "Start search shows only your apps, files and settings.", Ctl::Tune("web_search")),
            Item("Turn off Widgets", "Removes the Widgets board and its news feed.", Ctl::Tune("widgets")),
            Item("Quiet Microsoft Edge", "No first-run wizard or promo tabs. Edge will say it's managed.", Ctl::Tune("edge")),
            Item("Required diagnostic data only", "Microsoft gets only what Windows needs.", Ctl::Tune("telemetry")),
            Item("Turn off activity history", "Windows stops recording what you do.", Ctl::Tune("activity")),
        ],
    },
    Page {
        name: "Fun",
        glyph: "\u{E76E}",
        rows: &[
            Head("Magic words"),
            Item("Magic words", "Type a word in any app, then space or Enter.", Ctl::Flag(F_MAGIC)),
            Item("The words", "party \u{00B7} snow \u{00B7} melt \u{00B7} rain \u{00B7} matrix \u{00B7} blackhole \u{00B7} gravity \u{00B7} lumitrap \u{00B7} lumicrash", Ctl::Note),
            Head("Surprises"),
            Item("Greeting", "Every sign-in and unlock (Win+L too): a glass card with your name, the date and a quote.", Ctl::Flag(F_INTRO)),
            Item("Wake-up moments", "When the greeting is off, waking up plays one of four little moments.", Ctl::Flag(F_WAKE)),
            Item("Special days", "Balloons on your birthday, and good luck on exam days in your calendar.", Ctl::Flag(F_DAYS)),
            Item("Advanced", "Try every effect, and play them from a terminal.", Ctl::More),
            Head("Try a word"),
            Item("party", "Confetti cannons fire from both bottom corners.", Ctl::Btn("Try", Act::Fun(5))),
            Item("snow", "Soft snow drifts down your screen.", Ctl::Btn("Try", Act::Fun(6))),
            Item("melt", "The screen drips down like wet paint, then slides back up.", Ctl::Btn("Try", Act::Fun(7))),
            Item("rain", "Raindrops land on the glass and run down, with soft rain.", Ctl::Btn("Try", Act::Fun(8))),
            Item("matrix", "Green code rains down the screen.", Ctl::Btn("Try", Act::Fun(9))),
            Item("blackhole", "A black hole at the pointer swallows the screen, then spits it back.", Ctl::Btn("Try", Act::Fun(10))),
            Item("gravity", "Desktop icons fall into a pile you can toss. Shake the mouse to tidy.", Ctl::Btn("Try", Act::Fun(11))),
            Item("lumitrap", "Friend trap for 10 min: the close button dodges the pointer. Type it again to stop.", Ctl::Btn("Try", Act::Fun(12))),
            Item("lumicrash", "A fake crash screen counts to 100%, then melts away. Just kidding.", Ctl::Btn("Try", Act::Fun(13))),
            Head("Startup and wake-up"),
            Item("Greeting", "The glass card with your name, the date and a quote.", Ctl::Btn("Try", Act::Fun(16))),
            Item("Yawn", "Sleepy eyes in the island wake up and say hello.", Ctl::Btn("Try", Act::Fun(1))),
            Item("Knock knock", "Two knocks, \u{201C}Who's there?\u{201D}, then a punchline.", Ctl::Btn("Try", Act::Fun(2))),
            Item("Shatter", "Your screen bursts into pieces and snaps back together.", Ctl::Btn("Try", Act::Fun(3))),
            Item("Avalanche", "Desktop icons rain down into their places.", Ctl::Btn("Try", Act::Fun(4))),
            Head("Special days"),
            Item("Birthday", "Balloons float up and the island wishes you.", Ctl::Btn("Try", Act::Fun(14))),
            Item("Exam day", "A good-luck wish with a little confetti.", Ctl::Btn("Try", Act::Fun(15))),
            Head("Show friends"),
            Item("From a terminal", "LumiBar --fun party (any word above, or startup, yawn, knock, shatter, avalanche, birthday, exam).", Ctl::Note),
        ],
    },
    Page {
        name: "System",
        glyph: "\u{E770}",
        rows: &[
            Head("General"),
            Item("Start with Windows", "Open LumiBar when you sign in.", Ctl::Flag(F_START)),
            Item("Low space alerts", "A nudge when disk space or memory runs low.", Ctl::Flag(F_CLEANUP)),
            Item("Heat glow", "The island warms to amber, then red, while the PC runs hot, and names what's heating it.", Ctl::Flag(F_HEAT)),
            Item("Wi-Fi sign-in", "", Ctl::Btn("Forget", Act::ForgetWifi)),
            Head("Wi-Fi places"),
            Item("Wi-Fi places", "Joining a remembered Wi-Fi puts its power mode, volume and Quiet back.", Ctl::Flag(F_PLACES)),
            Item("Remember this Wi-Fi", "", Ctl::Btn("Remember", Act::RememberPlace)),
            Item("Remembered places", "", Ctl::Places),
            Item("Advanced", "Restart or quit LumiBar.", Ctl::More),
            Head("LumiBar"),
            Item("Restart LumiBar", "Reload everything; your windows stay open.", Ctl::Btn("Restart", Act::Restart)),
            Item("Quit LumiBar", "Brings back the normal Windows taskbar.", Ctl::Btn("Quit", Act::Quit)),
            Item("About", "", Ctl::About),
        ],
    },
    Page {
        name: "Customize",
        glyph: "\u{E70F}",
        rows: &[
            Head("You"),
            Item("Your name", "", Ctl::Btn("Change", Act::Say("my name "))),
            Item("Birthday", "", Ctl::Btn("Change", Act::Say("my birthday "))),
            Item("Greeting", "", Ctl::Btn("Change", Act::Say("my greeting "))),
            Head("Logins"),
            Item("Wi-Fi sign-in page", "", Ctl::Btn("Save login", Act::SaveWifi)),
            Item("Google by fingerprint", "Win + Shift + P fills it in on Google's sign-in page, after Windows Hello.", Ctl::Btn("Save login", Act::SaveGoogle)),
            Head("Lists"),
            Item("Your lists", "News sources, study words, distracting sites and screen-share lines. Opens in Notepad; save to apply.", Ctl::Btn("Edit", Act::Customize)),
            Item("Modules", "Turn whole features on or off.", Ctl::More),
            Head("Modules"),
            Item("Restart to apply", "", Ctl::Btn("Restart now", Act::Apply)),
            Item("Music and video", "What's playing, in the island.", Ctl::Module("media")),
            Item("Clipboard history", "Win + Shift + V, and what you copied in the island.", Ctl::Module("clipboard")),
            Item("Phone tools", "Phone Drop, presenter remote and phone remote.", Ctl::Module("phonedrop")),
            Item("News", "The morning brief and the news card.", Ctl::Module("news")),
            Item("Private notes", "Win + Shift + N, or double-tap right Alt: notes that screen sharing can't see.", Ctl::Module("notes")),
            Item("Copy text from screen", "Win + Shift + T.", Ctl::Module("ocr")),
            Item("Window tiling", "Drag a window to the zones, or Win + Alt + arrows.", Ctl::Module("tiling")),
            Item("Demo spotlight", "Ctrl + Shift + Space lights up the pointer.", Ctl::Module("spotlight")),
            Item("Meeting keys card", "The call shortcuts, when you start sharing.", Ctl::Module("meetkeys")),
            Item("Google login by fingerprint", "Win + Shift + P on Google's sign-in page.", Ctl::Module("signin")),
            Item("Charging animation", "A short glow when you plug in.", Ctl::Module("charge")),
        ],
    },
    Page {
        name: "Obsidot",
        glyph: "\u{E823}",
        rows: &[
            Head("Clock"),
            Item("Obsidot", "A dot-matrix clock on your desktop, with a focus timer, notes and a pet.", Ctl::Flag(F_OBSIDOT)),
            Item("Rest on the desktop", "Off: the clock floats above your windows.", Ctl::Pref("pin")),
            Item("Show cards by itself", "Now and then the clock opens a card. Off: only when you click it.", Ctl::Pref("auto")),
            Item("Sounds", "Ticks, chimes and the pet's voice.", Ctl::Pref("sound")),
            Head("Pet"),
            Item("Battery and download alerts", "The pet tells you when a download is done, or the battery is low or full.", Ctl::Pref("alerts")),
            Item("Break and bedtime reminders", "After 50 minutes without a break, and past 1 AM.", Ctl::Pref("remind")),
            Item("Stay with you while you focus", "The pet sits on your screen with the minutes left.", Ctl::Pref("buddy")),
            Item("Catch distracting sites", "During a focus session, the pet flies over when you open one.", Ctl::Pref("guard")),
            Item("Close them by itself", "After a short countdown.", Ctl::Pref("autoclose")),
            Item("Name and distracting sites", "The pet's own panel. Obsidot has to be on.", Ctl::Btn("Open", Act::Pet)),
        ],
    },
];

/// The search results "page" (after the real ones).
const RESULTS: usize = PAGES.len();

// ───────────────────────────── search ─────────────────────────────

/// Every word of the query appears in the setting's title, description or page name.
fn matches(q: &str, title: &str, desc: &str, page: &str) -> bool {
    if title.is_empty() || q.trim().is_empty() {
        return false;
    }
    let hay = format!("{title} {desc} {page}").to_lowercase();
    q.split_whitespace().all(|w| hay.contains(&w.to_lowercase()))
}

/// Not in the Microsoft Store edition: the Tune-up page and replacing File Explorer.
fn left_out(k: usize, r: &Row) -> bool {
    crate::install::store() && (k == P_TUNE || matches!(r, Item(_, _, Ctl::Flag(F_FILES)) | Head("Files")))
}
fn page_hidden(k: usize) -> bool {
    k == P_TUNE && crate::install::store()
}

/// (page, row) of every setting matching `q` (Advanced rows included; the toggle itself never).
fn find(q: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (k, pg) in PAGES.iter().enumerate().skip(1) {
        for (j, r) in pg.rows.iter().enumerate() {
            if let Item(t, d, c) = r {
                if *c == Ctl::More || left_out(k, r) {
                    continue;
                }
                if matches(q, t, d, pg.name) {
                    out.push((k, j));
                }
            }
        }
    }
    out
}

// ───────────────────────────── layout (dip) ─────────────────────────────

const WHITE: Color = rgba(255, 255, 255, 255);
const WIN_W: f64 = 1000.0;
const WIN_H: f64 = 660.0;
const SIDEBAR: f64 = 212.0;
/// Size (dip) of the app icon (assets/logo-256.png) at the top of the sidebar.
const LOGO_W: f64 = 40.0;
const LOGO_H: f64 = LOGO_W;
const LOGO_X: f64 = 14.0;
/// Spacing scale: 4 / 8 / 12 / 16 / 24 dip.
const MARGIN: f64 = 24.0;
const VIEW_TOP: f64 = 88.0;
/// One row of a grouped card: title + one-line description (a longer description grows it).
const CARD_H: f64 = 60.0;
/// Space above and below a row's title + description.
const VPAD: f64 = 12.0;
/// A section header: its label sits 8 dip above the card it names.
const HEAD_H: f64 = 32.0;
/// Space under a grouped card (or the preview, or the Advanced row).
const GAP: f64 = 12.0;
const PAD: f64 = 16.0;
/// Gap between a row's text and its control.
const CTL_GAP: f64 = 16.0;
const PRESETS_EXTRA: f64 = 192.0;
const ACCENTS_EXTRA: f64 = 44.0;
const CORNERS_EXTRA: f64 = 150.0;
const CHIPS_EXTRA: f64 = 40.0;
/// One connected-calendar row under the "Connected calendars" card.
const FEED_ROW: f64 = 36.0;
/// One app under the "Startup apps" card.
const START_ROW: f64 = 46.0;
/// The three numbered steps under "Connect Google Calendar".
const STEPS: [&str; 3] = [
    "In the page that opens, click your calendar under \u{201C}Settings for my calendars\u{201D}",
    "Scroll to \u{201C}Integrate calendar\u{201D} and copy \u{201C}Secret address in iCal format\u{201D}",
    "LumiBar offers to add it as soon as you copy it \u{2014} or click Paste link",
];
const STEP_H: f64 = 24.0;
const GOOGLE_URL: &str = "https://calendar.google.com/calendar/r/settings";
const HERO_H: f64 = 216.0;
const BOTTOM: f64 = 24.0;
const SEARCH_TOP: f64 = 76.0;
const NAV_TOP: f64 = 126.0;
const NAV_H: f64 = 34.0;
const NAV_GAP: f64 = 2.0;
const SPOT: f64 = 320.0;
const TIMER_SCROLLBAR: usize = 0x5E7B;
/// Preview (posted via win::WM_POKE_NEXUS): open Settings on the Calendar page.
pub const TIMER_PREVIEW_CALENDAR: usize = 0x5E7C;
/// Preview: open Settings on the cards without taking focus (screenshots); again = turn the card.
pub const TIMER_PREVIEW_HAND: usize = 0x5E7D;
/// The home's 1 s live tick (clocks, countdowns) while it shows.
const TIMER_DOT: usize = 0x5E7E;
/// A new install or a new version: open Set up (app.rs starts it).
pub const TIMER_SETUP: usize = 0x5E7F;
/// `LumiBar --settings <page> [n]` (via win::WM_POKE_NEXUS): open Settings on page k scrolled
/// n views down, as timer TIMER_PAGE + k * 16 + n. n of 8 and up opens the page's Advanced rows
/// and scrolls n - 8 views (`--settings tune 9`: Tune-up, Advanced open, one view down).
pub const TIMER_PAGE: usize = 0x5E80;

/// The page whose name starts with `name` (case-insensitive; "tune" finds Tune-up).
pub fn page_index(name: &str) -> Option<usize> {
    let n = name.to_lowercase();
    if n.is_empty() {
        return None;
    }
    PAGES.iter().position(|p| p.name.to_lowercase().starts_with(&n) || p.name.to_lowercase().split(' ').any(|w| w.starts_with(&n)))
}

/// Height (px) of a row's top band: title + description with VPAD above and below, at least CARD_H.
fn card_top(text_block: f64) -> f64 {
    (text_block + sd(VPAD) * 2.0).max(sd(CARD_H))
}

/// Width (px) of a row's text column: the card minus padding, the gap and the control.
fn text_col(cw: f64, ctl_w: f64) -> f64 {
    (cw - sd(PAD * 2.0 + CTL_GAP) - ctl_w).max(sd(80.0))
}

/// Rows that stand alone and break a grouped card: headers, the live preview, the Advanced toggle.
fn breaks(r: &Row) -> bool {
    matches!(r, Head(_) | Item(_, _, Ctl::Hero | Ctl::More))
}

/// (first, last): whether a row opens / closes its grouped card, from its neighbours.
fn edges(prev: Option<&Row>, r: &Row, next: Option<&Row>) -> (bool, bool) {
    let solo = breaks(r);
    (solo || prev.map_or(true, breaks), solo || next.map_or(true, breaks))
}

/// Space (dip) under a row: GAP closes a card, the preview or the Advanced row; rows in a card touch.
fn gap_after(r: &Row, last: bool) -> f64 {
    if last && !matches!(r, Head(_)) {
        GAP
    } else {
        0.0
    }
}

/// How many of a page's rows show: all, or up to its Advanced row while that is collapsed.
fn shown(rows: &[Row], open: bool) -> usize {
    match rows.iter().position(|r| matches!(r, Item(_, _, Ctl::More))) {
        Some(i) if !open => i + 1,
        _ => rows.len(),
    }
}

thread_local! {
    /// Pages whose Advanced row is open (bit k = page k), kept for the session.
    static OPEN: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn is_open(k: usize) -> bool {
    OPEN.with(|o| o.get() >> k & 1 == 1)
}

fn set_open(k: usize, on: bool) {
    OPEN.with(|o| o.set(if on { o.get() | 1 << k } else { o.get() & !(1 << k) }));
}

/// A row's hover highlight and ripple area: inset inside its grouped card.
fn hover_rect(r: Rect) -> Rect {
    r.inflate(-sd(4.0), -sd(4.0))
}

const BTN_FONT: Font = Font::semibold(12.5);
const KEY_FONT: Font = Font::semibold(12.0);

/// A card button's label and action.
fn btn_label(ctl: Ctl) -> (&'static str, Act) {
    match ctl {
        Ctl::Btn(_, Act::TuneCleanse) if tune::cleansed() > 0 => ("Undo", Act::TuneCleanse),
        Ctl::Btn(l, a) => (l, a),
        _ => ("Open Google Calendar", Act::OpenGoogle),
    }
}

/// Modules whose switch differs from what is running.
fn modules_waiting() -> usize {
    let off = settings().modules_off;
    crate::plugins::OPTIONAL.iter().filter(|m| crate::plugins::on(m) == off.iter().any(|x| x == *m)).count()
}

/// The look as it came; everything else stays.
fn reset_look(s: &mut Settings) {
    let d = Settings::default();
    (s.preset, s.accent) = (d.preset, d.accent);
    (s.blur, s.transparency, s.radius, s.shadows) = (d.blur, d.transparency, d.radius, d.shadows);
    (s.wall_tint, s.hour_tint, s.dock_round, s.dock_gap, s.dock_mark) = (d.wall_tint, d.hour_tint, d.dock_round, d.dock_gap, d.dock_mark);
    (s.icon_size, s.magnification, s.spacing, s.animation_speed) = (d.icon_size, d.magnification, d.spacing, d.animation_speed);
}

/// Whether a card button would do anything right now (otherwise it's drawn disabled).
fn btn_live(act: Act) -> bool {
    match act {
        Act::TuneCleanse => tune::cleansed() > 0 || tune::to_cleanse() > 0,
        Act::TuneAdmin => !tune::admin_todo().is_empty(),
        Act::ForgetWifi => super::portal::saved().is_some(),
        Act::RememberPlace | Act::SaveWifi => super::tray::wifi_ssid().is_some(),
        Act::Apply => modules_waiting() > 0,
        Act::Pet => super::focus::obsidot_running(),
        Act::ResetLook => {
            let mut s = settings();
            reset_look(&mut s);
            s != settings()
        }
        _ => true,
    }
}

/// Width (px) of one reminder-lead chip (all three share it).
fn choice_chip_w(i: usize) -> f64 {
    CHOICES[i].opts.iter().map(|v| measure(&(CHOICES[i].label)(*v), &KEY_FONT, 400.0).0 as f64 + sd(24.0)).fold(sd(56.0), f64::max)
}

/// Width (px) of the control on the right of a card (0 = none; it sits under the text).
fn ctl_width(ctl: Ctl) -> f64 {
    match ctl {
        Ctl::Flag(_) | Ctl::Tune(_) | Ctl::Module(_) | Ctl::Pref(_) => sd(42.0),
        Ctl::Slide(_) => sd(190.0 + 12.0 + 40.0), // slider, gap, value ("100%", "2.40×" ≈ 30 dip)
        Ctl::Btn(..) | Ctl::Google => measure(btn_label(ctl).0, &BTN_FONT, 600.0).0 as f64 + sd(32.0),
        Ctl::Choice(i) => choice_chip_w(i) * CHOICES[i].opts.len() as f64 + sd(6.0) * (CHOICES[i].opts.len() - 1) as f64,
        Ctl::Keys(k) => measure(k, &KEY_FONT, 400.0).0 as f64 + sd(20.0),
        Ctl::More => sd(16.0),
        _ => 0.0,
    }
}

/// Whether clicking anywhere on the card does something (only those glow on hover).
fn card_clickable(ctl: Ctl) -> bool {
    matches!(ctl, Ctl::Flag(_) | Ctl::Tune(_) | Ctl::Module(_) | Ctl::Pref(_) | Ctl::More)
}

fn row_h(r: &Row) -> f64 {
    match r {
        Head(_) => HEAD_H,
        Item(_, _, Ctl::Hero) => HERO_H,
        Item(_, _, Ctl::Presets) => CARD_H + PRESETS_EXTRA,
        Item(_, _, Ctl::Accents) => CARD_H + ACCENTS_EXTRA,
        Item(_, _, Ctl::Corners) => CARD_H + CORNERS_EXTRA,
        Item(_, _, Ctl::Ignored) if !ignored_list().is_empty() => CARD_H + CHIPS_EXTRA,
        Item(_, _, Ctl::Places) if !settings().places.is_empty() => CARD_H + CHIPS_EXTRA,
        Item(_, _, Ctl::Feeds) if !settings().calendars.is_empty() => CARD_H + FEED_ROW * settings().calendars.len() as f64 + 6.0,
        Item(_, _, Ctl::Google) => CARD_H + STEP_H * STEPS.len() as f64 + 10.0,
        Item(..) => CARD_H,
    }
}

/// Content height of a page (dip) with its Advanced rows open or not.
#[cfg(test)]
fn page_height(rows: &[Row], open: bool) -> f64 {
    let rows = &rows[..shown(rows, open)];
    (0..rows.len()).map(|j| row_h(&rows[j]) + gap_after(&rows[j], edges(j.checked_sub(1).map(|i| &rows[i]), &rows[j], rows.get(j + 1)).1)).sum::<f64>() + BOTTOM
}

/// Window width (px) on a screen with this much room (a 200 % laptop has less than WIN_W).
fn window_w(work: f64) -> f64 {
    sd(WIN_W).min(work)
}

fn clamp_scroll(v: f64, content: f64, view: f64) -> f64 {
    v.clamp(0.0, (content - view).max(0.0))
}

fn ignored_path() -> Option<std::path::PathBuf> {
    crate::install::data_root("APPDATA").map(|a| std::path::PathBuf::from(a).join(crate::DATA_DIR).join("drain-ignore.json"))
}

fn ignored_list() -> Vec<String> {
    ignored_path().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| serde_json::from_str::<Vec<String>>(&t).ok()).unwrap_or_default()
}

fn unignore(name: &str) {
    let mut list = ignored_list();
    list.retain(|n| n != name);
    let Some(p) = ignored_path() else { return };
    if list.is_empty() {
        let _ = std::fs::remove_file(p);
    } else if let Ok(json) = serde_json::to_string_pretty(&list) {
        let _ = crate::theme::write_atomic(&p, json.as_bytes());
    }
}

thread_local! {
    /// Result of the last "Paste link" (shown as that row's description).
    static FEED_NOTE: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

fn dynamic_desc(ctl: Ctl) -> Option<String> {
    match ctl {
        Ctl::Ignored => Some(if ignored_list().is_empty() { "None \u{2014} tap Ignore on a background-app card to add apps here.".into() } else { "The background app guard won't warn about these. Click \u{00D7} to remove one.".into() }),
        Ctl::Places => Some(if settings().places.is_empty() { "None yet.".into() } else { "Click \u{00D7} to forget one.".into() }),
        Ctl::Btn(_, Act::RememberPlace) => Some(match super::tray::wifi_ssid() {
            Some(ssid) => format!("{ssid} now: {}. Set things up, then click Remember.", super::places::describe(&super::places::current(ssid.clone()))),
            None => "Connect to a Wi-Fi network first.".into(),
        }),
        Ctl::Btn(_, Act::PasteFeed) => Some(FEED_NOTE.with(|n| n.get()).unwrap_or("Copy an iCal (.ics) link \u{2014} Google, Outlook, iCloud \u{2014} then click Paste link.").into()),
        Ctl::Feeds => Some(if settings().calendars.is_empty() { "None yet. Your Windows calendar and events you add in LumiBar always show.".into() } else { "They refresh every 15 minutes. Click \u{00D7} to remove one.".into() }),
        Ctl::Btn(_, Act::ForgetWifi) => Some(match super::portal::saved() {
            Some((ssid, user)) => format!("Signs in to {ssid} automatically as {}\u{2026}", user.chars().take(5).collect::<String>()),
            None => "No saved sign-in: login pages open in your browser. Save one under Customize.".into(),
        }),
        Ctl::Btn(_, Act::Say(q)) => {
            let st = settings();
            let (now, none) = match q {
                "my name " => (st.your_name, "Not set. Used in the greeting."),
                "my birthday " => (st.birthday, "Not set. Balloons on the day."),
                _ => (st.greeting, "Not set. Your own words, taking turns with \u{201C}Good Morning\u{201D}."),
            };
            Some(if now.is_empty() { none.into() } else { now })
        }
        Ctl::Btn(_, Act::SaveWifi) => Some(match super::tray::wifi_ssid() {
            Some(ssid) => format!("For networks with a sign-in page, like campus or hotel Wi-Fi. Saves the login for {ssid}."),
            None => "For networks with a sign-in page, like campus or hotel Wi-Fi. Connect to it first.".into(),
        }),
        Ctl::Btn(_, Act::Apply) => Some(match modules_waiting() {
            0 => "Everything is applied. A module that is off never starts, and its shortcuts go back to your apps.".into(),
            1 => "1 change is waiting for a restart.".into(),
            n => format!("{n} changes are waiting for a restart."),
        }),
        Ctl::Welcome => {
            let st = settings();
            let left: Vec<&str> = [(st.your_name.is_empty(), "your name"), (st.calendars.is_empty(), "your calendar"), (!super::notify::allowed(), "Windows notifications")].into_iter().filter_map(|(todo, t)| todo.then_some(t)).collect();
            Some(match left.as_slice() {
                [] => "All set. Come back any time to change something.".into(),
                l => format!("Left to do: {}. Everything here is optional and saves by itself.", l.join(", ")),
            })
        }
        Ctl::Btn(_, Act::Open(NOTIFY_URL)) => Some(if super::notify::allowed() { "Allowed: messages from your apps show in the island.".into() } else { "Not allowed yet. In the page that opens, turn on notification access for apps.".into() }),
        Ctl::About => Some(format!("LumiBar {} \u{00B7} changes save automatically.", env!("CARGO_PKG_VERSION"))),
        Ctl::Tune(id) => Some(match tune::note(id) {
            "" => static_desc(ctl).to_string(),
            n => format!("{n} {}", static_desc(ctl)),
        }),
        Ctl::Btn(_, Act::TuneCleanse) => Some(match (tune::cleansed(), tune::to_cleanse()) {
            (0, 0) => "Already clean. More tweaks are under Advanced.".into(),
            (0, n) => format!("{n} kinds of ads, tips and lag to remove. No admin needed; Undo anytime."),
            (n, _) => format!("Cleaned {n} things. Undo puts them back."),
        }),
        Ctl::Btn(_, Act::TuneAdmin) => Some(match (tune::admin_note(), tune::admin_todo().len()) {
            ("", 0) => "All applied.".into(),
            ("", n) => format!("{n} switches below need administrator rights \u{2014} one prompt for all."),
            (note, _) => note.into(),
        }),
        Ctl::Btn(_, Act::TuneExplorer) => Some(if tune::explorer_pending() { "Some changes are waiting for it. LumiBar keeps the taskbar hidden; your apps stay open." } else { "Reloads the taskbar, Start and File Explorer. Your apps stay open." }.into()),
        _ => None,
    }
}

/// The description a control's row has in PAGES.
fn static_desc(ctl: Ctl) -> &'static str {
    PAGES.iter().flat_map(|p| p.rows.iter()).find_map(|r| if let Item(_, d, c) = r { (*c == ctl).then_some(*d) } else { None }).unwrap_or("")
}

/// Whether a switch row is on: a Settings flag, or a tweak's live system state.
fn ctl_on(ctl: Ctl, st: &Settings) -> bool {
    match ctl {
        Ctl::Flag(i) => (FLAGS[i].0)(st),
        Ctl::Tune(id) => tune::is_on(id),
        Ctl::Module(m) => !st.modules_off.iter().any(|x| x == m),
        Ctl::Pref(k) => super::companions::pref(k),
        _ => false,
    }
}

// ───────────────────────────── composition helpers ─────────────────────────────

fn ts(ms: i64) -> TimeSpan {
    TimeSpan { Duration: ms * 10_000 }
}

fn fill_stops(cs: &CompositionColorGradientStopCollection, stops: &[(f32, Color)]) {
    let _ = cs.Clear();
    for &(o, c) in stops {
        if let Ok(st) = comp().CreateColorGradientStopWithOffsetAndColor(o, c) {
            let _ = cs.Append(&st);
        }
    }
}

fn radial(stops: &[(f32, Color)]) -> Option<CompositionRadialGradientBrush> {
    let b = comp().CreateRadialGradientBrush().ok()?;
    fill_stops(&b.ColorStops().ok()?, stops);
    Some(b)
}

fn linear(stops: &[(f32, Color)]) -> Option<CompositionLinearGradientBrush> {
    let b = comp().CreateLinearGradientBrush().ok()?;
    let _ = b.SetStartPoint(v2(0.0, 0.0));
    let _ = b.SetEndPoint(v2(1.0, 1.0));
    fill_stops(&b.ColorStops().ok()?, stops);
    Some(b)
}

/// A soft round glow: `c` at the center fading to clear.
fn glow(c: Color, a: f64) -> [(f32, Color); 2] {
    [(0.0, with_alpha(c, a)), (1.0, with_alpha(c, 0.0))]
}

fn kf_opacity(keys: &[(f32, f32)], ms: i64) -> Option<CompositionAnimation> {
    let a = comp().CreateScalarKeyFrameAnimation().ok()?;
    for &(t, v) in keys {
        let _ = a.InsertKeyFrame(t, v);
    }
    let _ = a.SetDuration(ts(ms));
    let _ = a.SetIterationBehavior(AnimationIterationBehavior::Forever);
    a.cast().ok()
}

// ───────────────────────────── live dock preview ─────────────────────────────

const HERO_K: f64 = 0.8;
const HERO_ICONS: [Color; 5] = [rgba(10, 132, 255, 255), rgba(255, 159, 10, 255), rgba(48, 209, 88, 255), rgba(191, 90, 242, 255), rgba(255, 55, 95, 255)];

thread_local! {
    /// The wallpaper as last drawn, by size and blur (reading a 4K picture takes a moment).
    static WALLS: std::cell::RefCell<Vec<((i32, i32, i32, Option<Color>), Rc<Surface>)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Your wallpaper filling w × h px, blurred by `sigma`.
fn wallpaper(w: f64, h: f64, sigma: f32) -> Option<Rc<Surface>> {
    let now = theme::wallpaper_color();
    let key = (w as i32, h as i32, sigma as i32, now);
    WALLS.with(|c| {
        let mut c = c.borrow_mut();
        c.retain(|(k, _)| k.3 == now);
        if let Some((_, s)) = c.iter().find(|(k, _)| *k == key) {
            return Some(s.clone());
        }
        // It draws at half size: ask for double when it has to be sharp.
        let k = if sigma > 0.0 { 1.0 } else { 2.0 };
        let s = Rc::new(super::fun::blurred_wallpaper(Rect::new(0.0, 0.0, w * k, h * k), sigma)?.0);
        c.push((key, s.clone()));
        Some(s)
    })
}

/// Fine grain over the glass, like Windows' own acrylic: without it soft light shows rings.
fn grain(w: f64, h: f64) -> Option<Surface> {
    use windows::Win32::Graphics::Direct2D::Common::*;
    use windows::Win32::Graphics::Direct2D::*;
    const N: u32 = 256;
    let mut x = 0x2545_F491u32;
    let px: Vec<u32> = (0..N * N)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            // Premultiplied: a little black or a little white.
            let a = x >> 29;
            if x & 1 == 0 { a << 24 } else { a * 0x0101_0101 }
        })
        .collect();
    let mut s = Surface::new(w as f32, h as f32).ok()?;
    s.draw(w as f32, h as f32, |dc| unsafe {
        let fmt = D2D1_BITMAP_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, dpiX: 96.0, dpiY: 96.0 };
        let rt: &ID2D1RenderTarget = dc;
        let Ok(bmp) = rt.CreateBitmap(D2D_SIZE_U { width: N, height: N }, Some(px.as_ptr() as *const _), N * 4, &fmt) else { return };
        let wrap = D2D1_BITMAP_BRUSH_PROPERTIES { extendModeX: D2D1_EXTEND_MODE_WRAP, extendModeY: D2D1_EXTEND_MODE_WRAP, interpolationMode: D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR };
        if let Ok(b) = rt.CreateBitmapBrush(&bmp, Some(&wrap), None) {
            rt.FillRectangle(&rectf(0.0, 0.0, w as f32, h as f32), &b);
        }
    })
    .ok()?;
    Some(s)
}

/// A miniature LumiBar dock on a wallpaper of your colors: it follows every look setting live,
/// and magnifies under the pointer with the dock's own spring.
struct Hero {
    rect: Rect,
    _root: ContainerVisual,
    _clip: RoundClip,
    bg: SpriteVisual,
    blobs: Vec<SpriteVisual>,
    sheet: Fill,
    sheet_frost: Fill,
    dot: Fill,
    lines: Vec<Fill>,
    shadow: SpriteVisual,
    shadow_m: f32,
    pill: Fill,
    frost: Fill,
    icons: Vec<Fill>,
    mags: Vec<Spring>,
    sep: Fill,
    marks: Vec<Fill>,
    /// Your wallpaper behind it all (else a gradient of its color).
    _wall: Option<Rc<Surface>>,
    island: Fill,
    clock: Label,
    size: Spring,
    gap: Spring,
    radius: Spring,
}

impl Hero {
    fn new(parent: &ContainerVisual, rect: Rect) -> Hero {
        let st = settings();
        let root = container();
        root.frame(rect.x as f32, rect.y as f32, rect.w as f32, rect.h as f32);
        let clip = RoundClip::attach(&root);
        clip.set(0.0, 0.0, rect.w as f32, rect.h as f32, s(14.0));
        add(parent, &root);
        let bg = sprite();
        bg.size(rect.w as f32, rect.h as f32);
        add(&root, &bg);
        let blobs = [(0.08, -0.1, 0.8), (0.58, -0.35, 1.1), (0.34, 0.4, 0.85)]
            .iter()
            .map(|&(fx, fy, fd)| {
                let b = sprite();
                let d = rect.h * fd;
                b.frame((rect.w * fx) as f32, (rect.h * fy) as f32, (d * 1.5) as f32, d as f32);
                add(&root, &b);
                b
            })
            .collect();
        let wall = wallpaper(rect.w, rect.h, 0.0);
        if let Some(w) = &wall {
            let v = w.sprite();
            v.size(rect.w as f32, rect.h as f32);
            add(&root, &v);
        }
        let mk = |c: Color| {
            let f = Fill::new(c);
            add(&root, &f.visual);
            f
        };
        let sheet = mk(Color::default());
        let sheet_frost = mk(Color::default());
        let dot = mk(Color::default());
        let lines = vec![mk(Color::default()), mk(Color::default())];
        let shadow_src = Shadow::new(s(16.0), s(12.0), s(3.0), 0.55).ok();
        let shadow = sprite();
        if let Some(sh) = &shadow_src {
            let _ = shadow.SetBrush(&sh.brush);
        }
        add(&root, &shadow);
        let pill = mk(Color::default());
        let frost = mk(Color::default());
        let icons: Vec<Fill> = HERO_ICONS.iter().map(|&c| mk(c)).collect();
        let marks: Vec<Fill> = (0..3).map(|_| mk(Color::default())).collect();
        let sep = mk(Color::default());
        let island = mk(rgba(0, 0, 0, 235));
        let clock = Label::new("9:41", Font::semibold(10.5), rgba(255, 255, 255, 255), 80.0);
        add(&root, &clock.visual);
        let mut h = Hero {
            rect,
            _root: root,
            _clip: clip,
            bg,
            blobs,
            sheet,
            sheet_frost,
            dot,
            lines,
            shadow,
            shadow_m: shadow_src.map(|s| s.margin()).unwrap_or(0.0),
            pill,
            frost,
            mags: (0..icons.len()).map(|_| Spring::new(0.0, motion::MAGNIFY)).collect(),
            icons,
            sep,
            marks,
            _wall: wall,
            island,
            clock,
            size: Spring::new(sd(st.icon_size * HERO_K), motion::SMOOTH),
            gap: Spring::new(sd(st.spacing * HERO_K), motion::SMOOTH),
            radius: Spring::new(sd(st.radius * HERO_K), motion::SMOOTH),
        };
        h.refresh(&st);
        h.place();
        h
    }

    fn refresh(&mut self, st: &Settings) {
        let p = palette();
        self.size.set(sd(st.icon_size * HERO_K));
        self.gap.set(sd(st.spacing * HERO_K));
        self.radius.set(sd(st.radius * HERO_K));
        let wall = theme::wallpaper_color().unwrap_or_else(|| mix(p.accent, rgba(12, 14, 24, 255), 0.6));
        if let Some(b) = linear(&[(0.0, mix(wall, rgba(0, 0, 0, 255), 0.2)), (1.0, mix(wall, p.accent, 0.35))]) {
            let _ = self.bg.SetBrush(&b);
        }
        for (b, (c, a)) in self.blobs.iter().zip([(p.accent, 0.55), (vivid(wall), 0.6), (rgba(255, 255, 255, 255), 0.3)]) {
            if let Some(br) = radial(&glow(c, a)) {
                let _ = b.SetBrush(&br);
            }
        }
        // Blur reads as frost: the more blur, the milkier the glass over the wallpaper.
        let frost = with_alpha(rgba(255, 255, 255, 255), (if p.dark { 0.12 } else { 0.22 }) * p.blur);
        self.pill.set_color(p.fill);
        self.frost.set_color(frost);
        self.sheet.set_color(p.fill_strong);
        self.sheet_frost.set_color(frost);
        self.dot.set_color(p.accent);
        self.lines[0].set_color(with_alpha(p.text, 0.55));
        self.lines[1].set_color(with_alpha(p.text, 0.28));
        self.sep.set_color(with_alpha(p.text, 0.18));
        self.marks.iter_mut().for_each(|m| m.set_color(p.text));
        self.shadow.opacity(p.shadow as f32);
    }

    /// Icon centers at rest (hero px) — magnification is measured from these, like the dock.
    fn rest_centers(&self) -> Vec<f64> {
        let (size, gap, pad) = (self.size.target, self.gap.target, sd(6.0));
        let n = self.icons.len() as f64;
        let pw = n * size + (n - 1.0) * gap + gap * 2.0 + 1.0 + size * 1.9 + pad * 2.0;
        let x0 = (self.rect.w - pw) / 2.0 + pad;
        (0..self.icons.len()).map(|i| x0 + i as f64 * (size + gap) + size / 2.0).collect()
    }

    /// Pointer over the preview (page px), or None.
    fn mouse(&mut self, ev: MouseEv) {
        let inside = ev.kind != MouseKind::Leave && self.rect.contains(ev.x as f64, ev.y as f64);
        let size = self.size.target.max(1.0);
        let mx = ev.x as f64 - self.rect.x;
        let centers = self.rest_centers();
        for (g, cx) in self.mags.iter_mut().zip(centers) {
            let f = if inside { (1.0 - (mx - cx).abs() / (size * 2.4)).max(0.0) } else { 0.0 };
            g.set(f * f * (3.0 - 2.0 * f));
        }
        motion::request_frame();
    }

    fn tick(&mut self, dt: f64) -> bool {
        let mut m = self.size.step(dt) | self.gap.step(dt) | self.radius.step(dt);
        for g in &mut self.mags {
            m |= g.step(dt);
        }
        if m {
            self.place();
        }
        m
    }

    fn place(&mut self) {
        let (w, h) = (self.rect.w, self.rect.h);
        let size = self.size.value.max(sd(10.0));
        let gap = self.gap.value.max(0.0);
        let pad = sd(6.0);
        let mag = settings().magnification.max(1.0);
        let widths: Vec<f64> = self.mags.iter().map(|g| size * (1.0 + (mag - 1.0) * g.value.clamp(0.0, 1.2))).collect();
        let iw = size * 1.9;
        let content = widths.iter().sum::<f64>() + gap * (widths.len() as f64 - 1.0) + gap * 2.0 + 1.0 + iw;
        let (pw, ph) = (content + pad * 2.0, size + pad * 2.0);
        let (px, pb) = ((w - pw) / 2.0, h - sd(palette().gap));
        let py = pb - ph;
        let pr = (ph / 2.0 * palette().round) as f32;
        self.pill.frame(px as f32, py as f32, pw as f32, ph as f32, pr);
        self.frost.frame(px as f32, py as f32, pw as f32, ph as f32, pr);
        let m = self.shadow_m as f64;
        self.shadow.frame((px - m) as f32, (py - m) as f32, (pw + 2.0 * m) as f32, (ph + 2.0 * m) as f32);
        let mut x = px + pad;
        for (f, &wi) in self.icons.iter().zip(&widths) {
            f.frame(x as f32, (pb - pad - wi) as f32, wi as f32, wi as f32, (wi * 0.26) as f32);
            x += wi + gap;
        }
        let mw = match palette().mark {
            theme::Mark::Dot => sd(3.5),
            theme::Mark::Line => size * 0.4,
            theme::Mark::Off => 0.0,
        };
        let mut mx = px + pad;
        for (m, &wi) in self.marks.iter().zip(&widths) {
            m.frame((mx + wi / 2.0 - mw / 2.0) as f32, (pb - sd(4.5)) as f32, mw as f32, s(3.0), s(1.5));
            mx += wi + gap;
        }
        self.sep.frame(x as f32, (py + ph * 0.25) as f32, 1.0f32.max(s(1.0)), (ph * 0.5) as f32, 0.0);
        x += 1.0 + gap;
        let ih = size * 0.62;
        self.island.frame(x as f32, (py + (ph - ih) / 2.0) as f32, iw as f32, ih as f32, (ih / 2.0) as f32);
        self.clock.pos((x + (iw - self.clock.w as f64) / 2.0) as f32, (py + (ph - self.clock.h as f64) / 2.0) as f32);
        // A small panel above the dock shows the corner radius.
        let sh = (py - sd(28.0)).clamp(sd(30.0), sd(84.0));
        let sr = Rect::new(w / 2.0 - sd(120.0), sd(14.0), sd(240.0), sh);
        let rad = self.radius.value.min(sh / 2.0) as f32;
        self.sheet.frame(sr.x as f32, sr.y as f32, sr.w as f32, sr.h as f32, rad);
        self.sheet_frost.frame(sr.x as f32, sr.y as f32, sr.w as f32, sr.h as f32, rad);
        let d = sd(18.0).min(sh - sd(16.0)).max(sd(8.0));
        self.dot.frame((sr.x + sd(12.0)) as f32, (sr.y + sd(10.0)) as f32, d as f32, d as f32, (d / 2.0) as f32);
        self.lines[0].frame((sr.x + sd(40.0)) as f32, (sr.y + sd(12.0)) as f32, sd(110.0) as f32, sd(5.0) as f32, s(2.5));
        self.lines[1].frame((sr.x + sd(40.0)) as f32, (sr.y + sd(22.0)) as f32, sd(70.0) as f32, sd(5.0) as f32, s(2.5));
    }
}

// ───────────────────────────── widgets ─────────────────────────────

/// Shared hover/press behaviour for the custom controls.
#[derive(Default)]
struct Hit {
    rect: Rect,
    inside: bool,
    down: bool,
}
impl Hit {
    /// Returns (hover changed, clicked).
    fn feed(&mut self, ev: MouseEv) -> (bool, bool) {
        let inside = ev.kind != MouseKind::Leave && self.rect.contains(ev.x as f64, ev.y as f64);
        let changed = inside != self.inside;
        self.inside = inside;
        let mut click = false;
        match ev.kind {
            MouseKind::Down(Btn::Left) if inside => self.down = true,
            MouseKind::Up(Btn::Left) => {
                click = self.down && inside;
                self.down = false;
            }
            MouseKind::Leave => self.down = false,
            _ => {}
        }
        (changed, click)
    }
}

struct Card {
    name: &'static str,
    hit: Hit,
    root: ContainerVisual,
    rim: Fill,
    bg: Fill,
    /// Kept so their brushes live as long as the preview.
    _pill: Fill,
    _dots: Vec<Fill>,
    label: Label,
    hover: Spring,
    sel: Spring,
    press: Spring,
}

struct Swatch {
    accent: &'static str,
    hit: Hit,
    ring: Fill,
    dot: Fill,
    sel: Spring,
    hover: Spring,
}

/// A clickable chip (hot-corner action, ignored app).
struct Chip {
    key: String,
    /// Corner with an action set (tinted), or the chosen option (`solid`).
    active: bool,
    /// One of several options: the chosen one is filled with the accent.
    solid: bool,
    hit: Hit,
    bg: Fill,
    glyph: Label,
    label: Label,
    hover: Spring,
}

impl Chip {
    fn paint(&mut self) {
        let active = self.active;
        let p = palette();
        if active && self.solid {
            self.bg.set_color(p.accent);
            self.label.set_color(p.on_accent);
            return;
        }
        let base = if active { with_alpha(p.accent, 0.22) } else { p.inner_hover };
        self.bg.set_color(mix(base, with_alpha(p.accent, 0.38), self.hover.get() * 0.6));
        self.glyph.set_color(if active { p.accent } else { p.subtext });
        self.label.set_color(p.text);
    }
}

/// The accent ripple that rolls across a card when its switch turns on.
struct Ripple {
    sprite: SpriteVisual,
    brush: Option<CompositionRadialGradientBrush>,
    _clip: RoundClip,
    reach: f32,
}

impl Ripple {
    fn new(root: &ContainerVisual, card: Rect, center: (f64, f64)) -> Ripple {
        let sprite = sprite();
        sprite.frame(card.x as f32, card.y as f32, card.w as f32, card.h as f32);
        let clip = RoundClip::attach(&sprite);
        clip.set(0.0, 0.0, card.w as f32, card.h as f32, s(8.0));
        let brush = radial(&Ripple::stops());
        if let Some(b) = &brush {
            let _ = b.SetMappingMode(CompositionMappingMode::Absolute);
            let _ = b.SetEllipseCenter(v2((center.0 - card.x) as f32, (center.1 - card.y) as f32));
            let _ = b.SetEllipseRadius(v2(0.0, 0.0));
            let _ = sprite.SetBrush(b);
        }
        sprite.opacity(0.0);
        add(root, &sprite);
        Ripple { sprite, brush, _clip: clip, reach: card.w as f32 * 1.1 }
    }

    fn stops() -> [(f32, Color); 3] {
        let a = palette().accent;
        [(0.0, with_alpha(a, 0.0)), (0.75, with_alpha(a, 0.22)), (1.0, with_alpha(a, 0.0))]
    }

    fn fire(&self) {
        let Some(b) = &self.brush else { return };
        if let Ok(a) = comp().CreateVector2KeyFrameAnimation() {
            let _ = a.InsertKeyFrame(0.0, v2(s(8.0), s(8.0)));
            let _ = a.InsertKeyFrame(1.0, v2(self.reach, self.reach));
            let _ = a.SetDuration(ts(1100));
            let _ = b.StartAnimation(&HSTRING::from("EllipseRadius"), &a);
        }
        if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
            let _ = a.InsertKeyFrame(0.0, 0.0);
            let _ = a.InsertKeyFrame(0.12, 1.0);
            let _ = a.InsertKeyFrame(1.0, 0.0);
            let _ = a.SetDuration(ts(1100));
            let _ = self.sprite.vis().StartAnimation(&HSTRING::from("Opacity"), &a);
        }
    }

    fn recolor(&self) {
        if let Some(cs) = self.brush.as_ref().and_then(|b| b.ColorStops().ok()) {
            fill_stops(&cs, &Ripple::stops());
        }
    }
}

/// An on/off switch; the knob stretches while pressed.
struct Switch {
    track: Fill,
    knob: Fill,
    t: Spring,
    press: Spring,
    r: Rect,
}

impl Switch {
    fn new(root: &ContainerVisual, r: Rect, on: bool) -> Switch {
        let track = Fill::new(palette().inner_hover);
        let knob = Fill::new(rgba(255, 255, 255, 255));
        add(root, &track.visual);
        add(root, &knob.visual);
        let mut sw = Switch { track, knob, t: Spring::new(if on { 1.0 } else { 0.0 }, motion::BOUNCY), press: Spring::new(0.0, motion::PRESS), r };
        sw.paint();
        sw
    }
    fn set(&mut self, on: bool) {
        self.t.set(if on { 1.0 } else { 0.0 });
    }
    /// Press feedback from a (row-local) mouse event; `inside` = over its row.
    fn press_from(&mut self, kind: MouseKind, inside: bool) {
        match kind {
            MouseKind::Down(Btn::Left) if inside => self.press.set(1.0),
            MouseKind::Up(_) | MouseKind::Leave => self.press.set(0.0),
            _ => {}
        }
    }
    fn step(&mut self, dt: f64) -> bool {
        let m = self.t.step(dt) | self.press.step(dt);
        self.paint();
        m
    }
    fn paint(&mut self) {
        let (p, r, v) = (palette(), self.r, self.t.value);
        self.track.set_color(mix(p.inner_hover, p.accent, v.clamp(0.0, 1.0)));
        self.track.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32, (r.h / 2.0) as f32);
        let inset = sd(3.0);
        let d = r.h - inset * 2.0;
        let kw = d + sd(6.0) * self.press.value;
        let kx = lerp(r.x + inset, r.right() - inset - kw, v);
        self.knob.frame(kx as f32, (r.y + inset) as f32, kw as f32, d as f32, (d / 2.0) as f32);
    }
}

/// One app under "Startup apps".
struct StartRow {
    key: String,
    _icon: Img,
    name: Label,
    sub: Label,
    sw: Switch,
    hit: Hit,
}

enum CtlW {
    None,
    /// A Settings flag or a Tune-up tweak (the row's ctl_kind says which).
    Flag(Switch),
    Startup(Vec<StartRow>),
    Slide { i: usize, slider: Slider, value: Label, right: f64, y: f64 },
    /// `notes`: the numbered steps under "Connect Google Calendar".
    Btn { act: Act, b: Button, notes: Vec<Label> },
    Keys { chip: Fill, label: Label },
    Presets(Vec<Card>),
    Accents(Vec<Swatch>, Label),
    Hero(Box<Hero>),
    Corners { screen: Fill, dock: Fill, chips: Vec<Chip> },
    Ignored(Vec<Chip>),
    /// The Advanced row's chevron.
    More(Label),
}

struct RowW {
    ctl_kind: Ctl,
    head: Option<Label>,
    /// Hover highlight (clear at rest; the grouped card behind is PageW.groups).
    bg: Option<Fill>,
    /// Hairline divider above a row that isn't first in its card.
    line: Option<Fill>,
    title: Option<Label>,
    desc: Option<Label>,
    ripple: Option<Ripple>,
    /// Search result whose title matched: drawn in the accent.
    hl: bool,
    hit: Hit,
    hover: Spring,
    ctl: CtlW,
}

struct PageW {
    root: ContainerVisual,
    /// One rounded card behind each run of grouped rows.
    groups: Vec<Fill>,
    rows: Vec<RowW>,
    h: f64,
    scroll: Spring,
}

struct Nav {
    r: Rect,
    bg: Fill,
    tile: Fill,
    glyph: Label,
    name: Label,
    hover: Spring,
    hit: Hit,
}

/// Chips laid out from (x, y), wrapping onto more lines (the card grows to fit) — returns the chips.
fn build_chips(root: &ContainerVisual, items: &[(String, &str, String)], x: f64, mut y: f64, max_w: f64) -> Vec<Chip> {
    let p = palette();
    let (h, gap) = (sd(28.0), sd(8.0));
    let mut cx = x;
    let mut out = Vec::new();
    for (key, glyph, text) in items {
        let label = Label::new(text, Font::text(12.0), p.text, s(220.0).min(max_w as f32 - s(40.0)));
        let g = Label::new(glyph, Font::icon(10.0), p.subtext, 30.0);
        let w = sd(12.0) + label.w as f64 + sd(8.0) + g.w as f64 + sd(10.0);
        if cx + w > x + max_w && cx > x {
            cx = x;
            y += h + gap;
        }
        let bg = Fill::new(p.inner_hover);
        bg.frame(cx as f32, y as f32, w as f32, h as f32, (h / 2.0) as f32);
        label.pos((cx + sd(12.0)) as f32, (y + (h - label.h as f64) / 2.0) as f32);
        g.pos((cx + w - sd(10.0) - g.w as f64) as f32, (y + (h - g.h as f64) / 2.0) as f32);
        add(root, &bg.visual);
        add(root, &label.visual);
        add(root, &g.visual);
        out.push(Chip { solid: false, key: key.clone(), active: false, hit: Hit { rect: Rect::new(cx, y, w, h), ..Default::default() }, bg, glyph: g, label, hover: Spring::new(0.0, motion::SNAPPY) });
        cx += w + gap;
    }
    out
}

/// One row per connected calendar: "host · status", × removes it (only the × is clickable).
/// Links are secrets: only the host is shown.
fn feed_rows(root: &ContainerVisual, urls: &[String], x: f64, y: f64, w: f64) -> Vec<Chip> {
    let p = palette();
    let h = sd(FEED_ROW - 6.0);
    urls.iter()
        .enumerate()
        .map(|(i, u)| {
            let ry = y + i as f64 * sd(FEED_ROW);
            let bg = Fill::new(p.inner_hover);
            bg.frame(x as f32, ry as f32, w as f32, h as f32, s(8.0));
            let text = format!("{}  \u{00B7}  {}", super::calendar::feed_label(u), super::calendar::feed_status(u));
            let label = Label::new(&text, Font::text(12.5), p.text, (w - sd(60.0)) as f32);
            label.pos((x + sd(12.0)) as f32, (ry + (h - label.h as f64) / 2.0) as f32);
            let g = Label::new("\u{E711}", Font::icon(11.0), p.subtext, 30.0);
            let xr = Rect::new(x + w - h, ry, h, h);
            g.pos((xr.cx() - g.w as f64 / 2.0) as f32, (xr.cy() - g.h as f64 / 2.0) as f32);
            add(root, &bg.visual);
            add(root, &label.visual);
            add(root, &g.visual);
            Chip { solid: false, key: i.to_string(), active: false, hit: Hit { rect: xr, ..Default::default() }, bg, glyph: g, label, hover: Spring::new(0.0, motion::SNAPPY) }
        })
        .collect()
}

/// The numbered steps under "Connect Google Calendar" (each wraps as needed) and their bottom y.
fn step_labels(root: &ContainerVisual, x: f64, y: f64, w: f64) -> (Vec<Label>, f64) {
    let p = palette();
    let mut out = Vec::new();
    let mut ly = y;
    for (i, text) in STEPS.iter().enumerate() {
        let n = Label::new(&(i + 1).to_string(), Font::semibold(12.0), p.accent, s(30.0));
        n.pos((x + sd(4.0)) as f32, ly as f32);
        let l = Label::new(text, Font::text(12.5).wrapped(), p.text, (w - sd(30.0)) as f32);
        l.pos((x + sd(22.0)) as f32, ly as f32);
        add(root, &n.visual);
        add(root, &l.visual);
        ly += sd(STEP_H).max(l.h as f64 + sd(7.0));
        out.extend([n, l]);
    }
    (out, ly)
}

/// Place a row's hover highlight for its hit rect.
fn frame_hover(w: &RowW) {
    if let Some(bg) = &w.bg {
        let r = hover_rect(w.hit.rect);
        bg.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32, s(8.0));
    }
}

/// A row whose content runs past its height grows to `need` px (hit area and highlight).
fn grow(w: &mut RowW, need: f64) {
    if need > w.hit.rect.h {
        w.hit.rect.h = need;
        frame_hover(w);
    }
}

fn corner_chips(root: &ContainerVisual, sr: Rect) -> Vec<Chip> {
    let st = settings();
    let p = palette();
    // Wide enough for the longest action name, so no corner's label is ever cut.
    let widest = CORNER_ACTIONS.iter().map(|a| a.1).chain([corner_label(3, "none").0]).map(|t| measure(t, &Font::semibold(12.0), s(400.0)).0 as f64).fold(0.0, f64::max);
    let (cw, ch, inset) = (sd(128.0).max(widest + sd(44.0)).min(sr.w / 2.0 - sd(12.0)), sd(30.0), sd(8.0));
    (0..4)
        .map(|i| {
            let (label, glyph) = corner_label(i, &st.corners[i]);
            let x = if i % 2 == 0 { sr.x + inset } else { sr.right() - inset - cw };
            let y = if i < 2 { sr.y + inset } else { sr.bottom() - inset - ch };
            let bg = Fill::new(p.inner_hover);
            bg.frame(x as f32, y as f32, cw as f32, ch as f32, s(8.0));
            let g = Label::new(glyph, Font::icon(12.0), p.accent, 30.0);
            g.pos((x + sd(10.0)) as f32, (y + (ch - g.h as f64) / 2.0) as f32);
            let l = Label::new(label, Font::semibold(12.0), p.text, (cw - sd(40.0)) as f32);
            l.pos((x + sd(32.0)) as f32, (y + (ch - l.h as f64) / 2.0) as f32);
            add(root, &bg.visual);
            add(root, &g.visual);
            add(root, &l.visual);
            let mut c = Chip { solid: false, key: i.to_string(), active: st.corners[i] != "none", hit: Hit { rect: Rect::new(x, y, cw, ch), ..Default::default() }, bg, glyph: g, label: l, hover: Spring::new(0.0, motion::SNAPPY) };
            c.paint();
            c
        })
        .collect()
}

/// One row at `y`; `first` = it opens its grouped card (no divider above it); `open` = the page shows its Advanced rows.
fn build_row(root: &ContainerVisual, row: &Row, y: f64, cw: f64, first: bool, open: bool) -> RowW {
    let p = palette();
    let st = settings();
    let x = sd(MARGIN);
    let h = sd(row_h(row));
    let rect = Rect::new(x, y, cw, h);
    let mut w = RowW { ctl_kind: Ctl::Note, head: None, bg: None, line: None, title: None, desc: None, ripple: None, hl: false, hit: Hit { rect, ..Default::default() }, hover: Spring::new(0.0, motion::SNAPPY), ctl: CtlW::None };
    let (title, desc, ctl) = match *row {
        Head(t) => {
            let l = Label::new(t, Font::semibold(12.5), p.subtext, 400.0);
            l.pos((x + sd(PAD)) as f32, (y + h - sd(8.0)) as f32 - l.h);
            add(root, &l.visual);
            w.head = Some(l);
            return w;
        }
        Item(_, _, Ctl::Hero) => {
            w.ctl_kind = Ctl::Hero;
            w.ctl = CtlW::Hero(Box::new(Hero::new(root, rect)));
            return w;
        }
        Item(t, d, c) => (t, d, c),
    };
    w.ctl_kind = ctl;
    let pad = sd(PAD);
    // Text first: the control's width sets the text column, and a description that needs more
    // lines grows the card's top band (everything under it moves down with it).
    let ctl_w = ctl_width(ctl);
    let text_w = text_col(cw, ctl_w) as f32;
    let t = Label::new(title, Font::semibold(13.5), p.text, text_w);
    let dtext = dynamic_desc(ctl).unwrap_or_else(|| desc.to_string());
    let d = Label::new(&dtext, Font::text(12.0).wrapped(), p.subtext, text_w);
    let top = card_top((t.h + s(3.0) + d.h) as f64);
    let h = h - sd(CARD_H) + top;
    let rect = Rect::new(x, y, cw, h);
    w.hit.rect = rect;
    let bg = Fill::new(Color::default());
    add(root, &bg.visual);
    w.bg = Some(bg);
    frame_hover(&w);
    if !first {
        let line = Fill::new(with_alpha(p.text, 0.08));
        line.frame((x + pad) as f32, y as f32, (cw - pad * 2.0) as f32, 1.0f32.max(s(0.5)), 0.0);
        add(root, &line.visual);
        w.line = Some(line);
    }
    let cy = y + top / 2.0;
    let right = x + cw - pad;
    let tx = x + pad;
    w.ctl = match ctl {
        Ctl::More => {
            let g = Label::new(if open { "\u{E70E}" } else { "\u{E70D}" }, Font::icon(12.0), p.subtext, 40.0);
            g.pos((right - ctl_w / 2.0 - g.w as f64 / 2.0) as f32, (cy - g.h as f64 / 2.0) as f32);
            add(root, &g.visual);
            CtlW::More(g)
        }
        Ctl::Flag(_) | Ctl::Tune(_) | Ctl::Module(_) | Ctl::Pref(_) => {
            let (tw, th) = (ctl_w, sd(24.0));
            let r = Rect::new(right - tw, cy - th / 2.0, tw, th);
            w.ripple = Some(Ripple::new(root, hover_rect(rect), (r.cx(), r.cy())));
            CtlW::Flag(Switch::new(root, r, ctl_on(ctl, &st)))
        }
        Ctl::Startup => {
            let mut ry = y + top - sd(6.0);
            let isz = sd(28.0);
            let (sw_w, sw_h) = (sd(42.0), sd(24.0));
            let tw = (text_col(cw, sw_w) - isz - sd(12.0)) as f32;
            let rows: Vec<StartRow> = tune::startup_apps()
                .into_iter()
                .map(|a| {
                    let publisher = if a.publisher.is_empty() { "Unknown publisher" } else { &a.publisher };
                    let sub = if a.machine { format!("{publisher} \u{00B7} all users, needs admin") } else { publisher.to_string() };
                    let name = Label::new(&a.name, Font::semibold(13.0), p.text, tw);
                    let sub = Label::new(&sub, Font::text(11.5).wrapped(), p.subtext, tw);
                    // A long publisher line wraps and its row grows.
                    let rh = sd(START_ROW).max((name.h + sub.h) as f64 + sd(16.0));
                    let mut icon = Img::new();
                    icon.set_image(crate::apps::icon(&a.icon).as_ref(), isz as f32, isz as f32);
                    icon.frame((x + pad) as f32, (ry + (rh - isz) / 2.0) as f32, isz as f32, isz as f32, s(6.0));
                    add(root, &icon.visual);
                    let sr = Rect::new(right - sw_w, ry + (rh - sw_h) / 2.0, sw_w, sw_h);
                    let ty = ry + (rh - (name.h + sub.h) as f64) / 2.0;
                    let ax = tx + isz + sd(12.0);
                    name.pos(ax as f32, ty as f32);
                    sub.pos(ax as f32, (ty + name.h as f64) as f32);
                    add(root, &name.visual);
                    add(root, &sub.visual);
                    let sw = Switch::new(root, sr, a.on);
                    let hit = Hit { rect: Rect::new(x, ry, cw, rh), ..Default::default() };
                    ry += rh;
                    StartRow { key: a.key, _icon: icon, name, sub, sw, hit }
                })
                .collect();
            // The card grows to hold every app.
            grow(&mut w, ry + sd(6.0) - y);
            CtlW::Startup(rows)
        }
        Ctl::Slide(i) => {
            let sp = &SLIDERS[i];
            let v = (sp.get)(&st);
            let sw = sd(190.0);
            let mut slider = Slider::new((v - sp.min) / (sp.max - sp.min), None);
            if i == S_HUE {
                let stops: Vec<(f32, Color)> = (0..=6).map(|k| (k as f32 / 6.0, theme::from_hue(k as f64 * 60.0))).collect();
                if let Some(b) = linear(&stops) {
                    let _ = b.SetEndPoint(v2(1.0, 0.0));
                    slider.strip(&b);
                }
            }
            slider.set_rect(Rect::new(right - sw, cy - sd(10.0), sw, sd(20.0)));
            let value = Label::new(&(sp.fmt)(v), Font::text(12.0), p.subtext, 200.0);
            let vr = right - sw - sd(12.0);
            value.pos((vr - value.w as f64) as f32, (cy - value.h as f64 / 2.0) as f32);
            add(root, &slider.root);
            add(root, &value.visual);
            CtlW::Slide { i, slider, value, right: vr, y: cy }
        }
        Ctl::Btn(..) | Ctl::Google => {
            let (label, act) = btn_label(ctl);
            let mut b = Button::text(label, BTN_FONT);
            b.solid = true;
            b.active = ctl == Ctl::Google;
            b.enabled = btn_live(act);
            let bw = ctl_w;
            b.set_rect(Rect::new(right - bw, cy - sd(16.0), bw, sd(32.0)), s(8.0));
            b.theme_changed();
            add(root, &b.root);
            let notes = if ctl == Ctl::Google {
                let (notes, bottom) = step_labels(root, x + pad, y + top - sd(4.0), cw - pad * 2.0);
                grow(&mut w, bottom + sd(14.0) - y);
                notes
            } else {
                Vec::new()
            };
            CtlW::Btn { act, b, notes }
        }
        Ctl::Choice(i) => {
            let c = &CHOICES[i];
            let items: Vec<(String, String)> = c.opts.iter().map(|v| (v.to_string(), (c.label)(*v))).collect();
            let cur = (c.get)(&st).to_string();
            let labels: Vec<Label> = items.iter().map(|(_, t)| Label::new(t, KEY_FONT, p.text, s(400.0))).collect();
            let (ch, gap) = (sd(28.0), sd(6.0));
            let chip_w = choice_chip_w(i);
            let total = ctl_w;
            let chips = items
                .into_iter()
                .zip(labels)
                .enumerate()
                .map(|(k, ((key, _), l))| {
                    let r = Rect::new(right - total + k as f64 * (chip_w + gap), cy - ch / 2.0, chip_w, ch);
                    let bg = Fill::new(p.inner_hover);
                    bg.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32, (ch / 2.0) as f32);
                    l.pos((r.cx() - l.w as f64 / 2.0) as f32, (r.cy() - l.h as f64 / 2.0) as f32);
                    let g = Label::new("", Font::icon(10.0), p.subtext, 10.0);
                    add(root, &bg.visual);
                    add(root, &l.visual);
                    let mut c = Chip { solid: true, active: key == cur, key, hit: Hit { rect: r, ..Default::default() }, bg, glyph: g, label: l, hover: Spring::new(0.0, motion::SNAPPY) };
                    c.paint();
                    c
                })
                .collect();
            CtlW::Ignored(chips)
        }
        Ctl::Keys(k) => {
            let label = Label::new(k, KEY_FONT, p.text, s(400.0));
            let (kw, kh) = (ctl_w, sd(26.0));
            let chip = Fill::new(p.inner_hover);
            chip.frame((right - kw) as f32, (cy - kh / 2.0) as f32, kw as f32, kh as f32, s(7.0));
            label.pos((right - kw + sd(10.0)) as f32, (cy - label.h as f64 / 2.0) as f32);
            add(root, &chip.visual);
            add(root, &label.visual);
            CtlW::Keys { chip, label }
        }
        Ctl::Presets => {
            let gap = sd(10.0);
            let (cx0, cy0) = (x + pad, y + top - sd(4.0));
            let card_w = (cw - pad * 2.0 - gap * 4.0) / 5.0;
            let card_h = (sd(PRESETS_EXTRA - 14.0) - gap) / 2.0;
            let cards = PREVIEW
                .iter()
                .enumerate()
                .map(|(k, &(name, pill_c, dot_c))| {
                    let r = Rect::new(cx0 + (k % 5) as f64 * (card_w + gap), cy0 + (k / 5) as f64 * (card_h + gap), card_w, card_h);
                    let cr = container();
                    cr.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32);
                    let rad = s(12.0);
                    let b = s(2.0);
                    let rim = Fill::new(p.accent);
                    rim.frame(-b, -b, r.w as f32 + 2.0 * b, r.h as f32 + 2.0 * b, rad + b);
                    let bg = Fill::new(p.inner_hover);
                    bg.frame(0.0, 0.0, r.w as f32, r.h as f32, rad);
                    let (pw, ph) = (r.w as f32 - s(24.0), s(22.0));
                    let pill = Fill::new(pill_c);
                    pill.frame(s(12.0), s(14.0), pw, ph, ph / 2.0);
                    let d = s(8.0);
                    let dots: Vec<Fill> = (0..3)
                        .map(|i| {
                            let f = Fill::new(with_alpha(dot_c, if i == 1 { 1.0 } else { 0.55 }));
                            let dx = s(12.0) + pw / 2.0 + (i as f32 - 1.0) * d * 1.8;
                            f.frame(dx - d / 2.0, s(14.0) + (ph - d) / 2.0, d, d, d / 2.0);
                            f
                        })
                        .collect();
                    let label = Label::new(name, Font::text(12.0), if st.preset == name { p.on_accent } else { p.text }, card_w as f32 - s(8.0));
                    label.pos((r.w as f32 - label.w) / 2.0, r.h as f32 - s(10.0) - label.h);
                    for v in [&rim.visual, &bg.visual, &pill.visual] {
                        add(&cr, v);
                    }
                    for dd in &dots {
                        add(&cr, &dd.visual);
                    }
                    add(&cr, &label.visual);
                    add(root, &cr);
                    let sel = if st.preset == name { 1.0 } else { 0.0 };
                    rim.visual.opacity(sel as f32);
                    Card { name, hit: Hit { rect: r, ..Default::default() }, root: cr, rim, bg, _pill: pill, _dots: dots, label, hover: Spring::new(0.0, motion::SNAPPY), sel: Spring::new(sel, motion::SNAPPY), press: Spring::new(1.0, motion::PRESS) }
                })
                .collect();
            CtlW::Presets(cards)
        }
        Ctl::Accents => {
            let (sw, sgap) = (sd(28.0), sd(14.0));
            let (sx0, sy0) = (x + pad + sd(4.0), y + top - sd(2.0));
            let swatches: Vec<Swatch> = ACCENTS
                .iter()
                .enumerate()
                .map(|(k, &a)| {
                    let c = theme::accent_color(a);
                    let ring = Fill::new(p.text);
                    let dot = Fill::new(c);
                    add(root, &ring.visual);
                    add(root, &dot.visual);
                    let sel = if st.accent.eq_ignore_ascii_case(a) { 1.0 } else { 0.0 };
                    Swatch { accent: a, hit: Hit { rect: Rect::new(sx0 + k as f64 * (sw + sgap), sy0, sw, sw), ..Default::default() }, ring, dot, sel: Spring::new(sel, motion::SNAPPY), hover: Spring::new(0.0, motion::SNAPPY) }
                })
                .collect();
            let sys = Label::new("The last two follow your wallpaper and Windows", Font::text(12.0), p.subtext, s(400.0));
            if let Some(last) = swatches.last() {
                sys.pos((last.hit.rect.right() + sd(10.0)) as f32, (last.hit.rect.cy() - sys.h as f64 / 2.0) as f32);
            }
            add(root, &sys.visual);
            CtlW::Accents(swatches, sys)
        }
        Ctl::Corners => {
            let sr = Rect::new(x + pad, y + top - sd(4.0), (cw - pad * 2.0).min(sd(420.0)), sd(CORNERS_EXTRA - 14.0));
            let screen = Fill::new(with_alpha(p.text, 0.05));
            screen.frame(sr.x as f32, sr.y as f32, sr.w as f32, sr.h as f32, s(12.0));
            add(root, &screen.visual);
            let dock = Fill::new(with_alpha(p.text, 0.16));
            let dw = sd(84.0);
            dock.frame((sr.cx() - dw / 2.0) as f32, (sr.bottom() - sd(14.0)) as f32, dw as f32, sd(7.0) as f32, s(3.5));
            add(root, &dock.visual);
            CtlW::Corners { screen, dock, chips: corner_chips(root, sr) }
        }
        Ctl::Ignored => {
            let items: Vec<(String, &str, String)> = ignored_list().into_iter().map(|n| (n.clone(), "\u{E711}", n)).collect();
            let chips = build_chips(root, &items, x + pad, y + top - sd(4.0), cw - pad * 2.0);
            // Chips wrapped past the first line: grow the card so every app stays removable.
            grow(&mut w, chips.last().map_or(0.0, |c| c.hit.rect.bottom() + sd(12.0) - y));
            CtlW::Ignored(chips)
        }
        Ctl::Places => {
            let items: Vec<(String, &str, String)> = st.places.iter().map(|p| (p.ssid.clone(), "\u{E711}", format!("{} \u{00B7} {}", p.ssid, super::places::describe(p)))).collect();
            let chips = build_chips(root, &items, x + pad, y + top - sd(4.0), cw - pad * 2.0);
            grow(&mut w, chips.last().map_or(0.0, |c| c.hit.rect.bottom() + sd(12.0) - y));
            CtlW::Ignored(chips)
        }
        Ctl::Feeds => CtlW::Ignored(feed_rows(root, &st.calendars, x + pad, y + top - sd(4.0), cw - pad * 2.0)),
        Ctl::Note | Ctl::About | Ctl::Welcome | Ctl::Hero => CtlW::None,
    };
    let block = t.h + s(3.0) + d.h;
    let ty = cy as f32 - block / 2.0;
    t.pos(tx as f32, ty);
    d.pos(tx as f32, ty + t.h + s(3.0));
    add(root, &t.visual);
    add(root, &d.visual);
    w.title = Some(t);
    w.desc = Some(d);
    w
}

/// Build a page of rows into `view`: (row, highlight). Each run of rows between breaks shares
/// one rounded card, laid under the rows once their built heights are known.
fn build_page(view: &ContainerVisual, rows: &[(&Row, bool)], cw: f64) -> PageW {
    let root = container();
    add(view, &root);
    let p = palette();
    // Collapsed pages end on their Advanced row.
    let open = !matches!(rows.last(), Some((Item(_, _, Ctl::More), _)));
    let mut y = 0.0;
    let mut out = Vec::new();
    let mut groups = Vec::new();
    let mut card: Option<(Fill, f64)> = None;
    for (j, &(r, hl)) in rows.iter().enumerate() {
        let (first, last) = edges(j.checked_sub(1).map(|i| rows[i].0), r, rows.get(j + 1).map(|n| n.0));
        if first && !matches!(r, Head(_) | Item(_, _, Ctl::Hero)) {
            let f = Fill::new(p.inner);
            add(&root, &f.visual);
            card = Some((f, y));
        }
        let mut rw = build_row(&root, r, y, cw, first, open);
        rw.hl = hl;
        if hl {
            if let Some(t) = &mut rw.title {
                t.set_color(p.accent);
            }
        }
        // The built height (a chip row may have grown past row_h).
        y += rw.hit.rect.h;
        if last {
            if let Some((f, y0)) = card.take() {
                f.frame(sd(MARGIN) as f32, y0 as f32, cw as f32, (y - y0) as f32, s(10.0));
                groups.push(f);
            }
        }
        y += sd(gap_after(r, last));
        out.push(rw);
    }
    root.visible(false);
    PageW { root, groups, rows: out, h: y + sd(BOTTOM), scroll: Spring::new(0.0, motion::SMOOTH) }
}

fn paint_swatches(sw: &mut [Swatch]) {
    for s in sw {
        let r = s.hit.rect;
        let grow = sd(3.0) * s.hover.value;
        let ring = sd(4.0) * s.sel.value;
        let rr = r.inflate(ring + grow, ring + grow);
        s.ring.frame(rr.x as f32, rr.y as f32, rr.w as f32, rr.h as f32, (rr.w / 2.0) as f32);
        s.ring.visual.opacity((s.sel.value * 0.9) as f32);
        let dr = r.inflate(grow, grow);
        s.dot.frame(dr.x as f32, dr.y as f32, dr.w as f32, dr.h as f32, (dr.w / 2.0) as f32);
    }
}

impl RowW {
    /// Animate; returns true while anything moves.
    fn tick(&mut self, dt: f64) -> bool {
        let p = palette();
        let mut m = self.hover.step(dt);
        if let Some(bg) = &mut self.bg {
            bg.set_color(with_alpha(p.inner_hover, self.hover.get() * 0.7 * p.inner_hover.A as f64 / 255.0));
        }
        match &mut self.ctl {
            CtlW::Flag(sw) => m |= sw.step(dt),
            CtlW::Startup(rows) => {
                for r in rows {
                    m |= r.sw.step(dt);
                }
            }
            CtlW::Slide { slider, .. } => m |= slider.tick(dt),
            CtlW::Btn { b, .. } => m |= b.tick(dt),
            CtlW::Presets(cards) => {
                for c in cards {
                    let a = c.hover.step(dt) | c.sel.step(dt) | c.press.step(dt);
                    m |= a;
                    c.bg.set_color(mix(p.inner_hover, p.inner, c.hover.get() * 0.5));
                    c.rim.visual.opacity(c.sel.f());
                    c.root.scale_about(c.press.f() * (1.0 + 0.03 * c.hover.f()), (c.hit.rect.w / 2.0) as f32, (c.hit.rect.h / 2.0) as f32);
                }
            }
            CtlW::Accents(sw, _) => {
                for s in sw.iter_mut() {
                    m |= s.sel.step(dt) | s.hover.step(dt);
                }
                paint_swatches(sw);
            }
            CtlW::Hero(h) => m |= h.tick(dt),
            CtlW::Corners { chips, .. } | CtlW::Ignored(chips) => {
                for c in chips {
                    if c.hover.step(dt) {
                        m = true;
                        c.paint();
                    }
                }
            }
            CtlW::Keys { .. } | CtlW::More(_) | CtlW::None => {}
        }
        m
    }

    /// Returns true when the description gained or lost a line (the page needs a new layout).
    fn refresh(&mut self, st: &Settings) -> bool {
        let p = palette();
        let mut relayout = false;
        if let Some(h) = &mut self.head {
            h.set_color(p.subtext);
        }
        if let Some(t) = &mut self.title {
            t.set_color(if self.hl { p.accent } else { p.text });
        }
        if let Some(d) = &mut self.desc {
            d.set_color(p.subtext);
            if let Some(text) = dynamic_desc(self.ctl_kind) {
                let before = d.h;
                d.set_text(&text);
                relayout = d.h != before;
            }
        }
        if let Some(bg) = &mut self.bg {
            bg.set_color(with_alpha(p.inner_hover, self.hover.get() * 0.7 * p.inner_hover.A as f64 / 255.0));
        }
        if let Some(l) = &mut self.line {
            l.set_color(with_alpha(p.text, 0.08));
        }
        if let Some(r) = &self.ripple {
            r.recolor();
        }
        match &mut self.ctl {
            CtlW::Flag(sw) => sw.set(ctl_on(self.ctl_kind, st)),
            CtlW::Startup(rows) => {
                for r in rows {
                    r.name.set_color(p.text);
                    r.sub.set_color(p.subtext);
                    r.sw.set(tune::startup_on(&r.key));
                }
            }
            CtlW::Slide { i, slider, value, right, y } => {
                slider.theme_changed();
                value.set_color(p.subtext);
                if !slider.dragging() {
                    let sp = &SLIDERS[*i];
                    let v = (sp.get)(st);
                    slider.set_value((v - sp.min) / (sp.max - sp.min));
                    value.set_text(&(sp.fmt)(v));
                    value.pos((*right - value.w as f64) as f32, (*y - value.h as f64 / 2.0) as f32);
                }
            }
            CtlW::Btn { act, b, notes } => {
                b.enabled = btn_live(*act);
                b.theme_changed();
                for (k, n) in notes.iter_mut().enumerate() {
                    n.set_color(if k % 2 == 0 && p.dark { p.accent } else { p.text });
                }
            }
            CtlW::Keys { chip, label } => {
                chip.set_color(p.inner_hover);
                label.set_color(p.text);
            }
            CtlW::Presets(cards) => {
                for c in cards {
                    c.sel.set(if st.preset == c.name { 1.0 } else { 0.0 });
                    c.rim.set_color(p.accent);
                    c.label.set_color(if st.preset == c.name { p.on_accent } else { p.text });
                }
            }
            CtlW::Accents(sw, sys) => {
                for s in sw.iter_mut() {
                    s.sel.set(if st.accent.eq_ignore_ascii_case(s.accent) { 1.0 } else { 0.0 });
                    s.ring.set_color(p.text);
                    s.dot.set_color(theme::accent_color(s.accent));
                }
                sys.set_color(p.subtext);
            }
            CtlW::Hero(h) => h.refresh(st),
            CtlW::Corners { screen, dock, chips } => {
                screen.set_color(with_alpha(p.text, 0.05));
                dock.set_color(with_alpha(p.text, 0.16));
                for c in chips {
                    let i: usize = c.key.parse().unwrap_or(0);
                    let (label, glyph) = corner_label(i, &st.corners[i]);
                    if c.label.text() != label {
                        c.label.set_text(label);
                        c.glyph.set_text(glyph);
                    }
                    c.active = st.corners[i] != "none";
                    c.paint();
                }
            }
            CtlW::Ignored(chips) => {
                for c in chips {
                    if let Ctl::Choice(i) = self.ctl_kind {
                        c.active = c.key == (CHOICES[i].get)(&st).to_string();
                    }
                    c.paint();
                }
            }
            CtlW::More(g) => g.set_color(p.subtext),
            CtlW::None => {}
        }
        relayout
    }
}

/// What a click on the page asked for.
enum Want {
    Module(&'static str, bool),
    Pref(&'static str, bool),
    Flag(usize, bool),
    Slider(usize, f64, bool),
    Preset(&'static str),
    Accent(&'static str),
    Act(Act),
    Corner(usize),
    Unignore(String),
    ForgetPlace(String),
    RemoveFeed(usize),
    Choice(usize, u32),
    Tune(&'static str, bool),
    Startup(String, bool),
    /// Open or close the page's Advanced rows.
    More,
}

// ───────────────────────────── window ─────────────────────────────

struct Win {
    id: u32,
    hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    tint: Fill,
    /// Your wallpaper, softly blurred, under the tint; and fine grain over both.
    back: SpriteVisual,
    noise: SpriteVisual,
    wall: Option<Rc<Surface>>,
    grain: Option<Surface>,
    divider: Fill,
    logo: Img,
    brand: Label,
    version: Label,
    title: Label,
    head_tile: Fill,
    head_glyph: Label,
    about: Label,
    close: Button,
    search_bg: Fill,
    search_glyph: Label,
    search_text: Label,
    caret: Fill,
    caret_anim: Option<CompositionAnimation>,
    query: String,
    last_page: usize,
    results: Vec<(Row, bool)>,
    nav: Vec<Nav>,
    nav_sel: Fill,
    nav_bar: Fill,
    sel_y: Spring,
    view: ContainerVisual,
    spot: SpriteVisual,
    spot_brush: Option<CompositionRadialGradientBrush>,
    spot_o: Spring,
    pages: Vec<PageW>,
    page: usize,
    prev: Option<usize>,
    trans: Spring,
    bar: Fill,
    bar_o: Spring,
    open: Spring,
    shown: bool,
    w: f64,
    h: f64,
    pending: Option<(usize, f64)>,
    last_write: Instant,
    /// calendar::status_ver() the Calendar page was built with.
    cal_ver: u64,
    /// The cards home ("Your hand"), drawn over everything while active.
    hand: dot::Home,
    /// The control Tab is on (index into `stops`), and its outline.
    focus: Option<usize>,
    ring: [Fill; 4],
}

impl Win {
    fn new() -> windows::core::Result<Win> {
        let id = win::new_id();
        let hwnd = win::create(win::WinCfg { id, topmost: false, noactivate: false, tool: false }, "LumiBar Settings")?;
        let interop: ICompositorDesktopInterop = comp().cast()?;
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root = container();
        target.SetRoot(&root)?;
        unsafe {
            let round = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as _, 4);
            let mica: i32 = 2; // DWMSBT_MAINWINDOW
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, &mica as *const _ as _, 4);
            let m = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
            let _ = DwmExtendFrameIntoClientArea(hwnd, &m);
        }
        let p = palette();
        let back = sprite();
        add(&root, &back);
        let tint = Fill::new(Color::default());
        add(&root, &tint.visual);
        let noise = sprite();
        add(&root, &noise);
        let divider = Fill::new(Color::default());
        add(&root, &divider.visual);
        let mut logo = Img::new();
        logo.set_image(decode_image(include_bytes!("../../assets/logo-256.png")).as_ref(), sd(LOGO_W) as f32, sd(LOGO_H) as f32);
        add(&root, &logo.visual);
        let brand = Label::new("LumiBar", Font::display(20.0, 600), p.text, s(SIDEBAR - LOGO_X - LOGO_W - 8.0 - 8.0));
        let version = Label::new(&format!("Settings \u{00B7} v{}", env!("CARGO_PKG_VERSION")), Font::text(12.0), p.subtext, s(SIDEBAR - LOGO_X - LOGO_W - 8.0 - 8.0));
        let title = Label::new(PAGES[0].name, Font::display(24.0, 600), p.text, 500.0);
        add(&root, &brand.visual);
        add(&root, &version.visual);
        add(&root, &title.visual);
        let head_tile = Fill::new(LOOKS[0].0);
        let head_glyph = Label::new(PAGES[0].glyph, Font::icon(20.0), WHITE, 80.0);
        let about = Label::new(LOOKS[0].1, Font::text(13.0), p.subtext, s(600.0));
        add(&root, &head_tile.visual);
        add(&root, &head_glyph.visual);
        add(&root, &about.visual);
        let search_bg = Fill::new(p.inner);
        let search_glyph = Label::new("\u{E721}", Font::icon(12.0), p.subtext, 30.0);
        let search_text = Label::new("Search settings", Font::text(13.0), p.subtext, (SIDEBAR - 70.0) as f32 * scale());
        let caret = Fill::new(p.accent);
        for v in [&search_bg.visual, &caret.visual] {
            add(&root, v);
        }
        add(&root, &search_glyph.visual);
        add(&root, &search_text.visual);
        let nav_sel = Fill::new(p.inner);
        let nav_bar = Fill::new(p.accent);
        add(&root, &nav_sel.visual);
        let nav: Vec<Nav> = PAGES
            .iter()
            .zip(LOOKS)
            .map(|(pg, (tint, _))| {
                let bg = Fill::new(Color::default());
                let tile = Fill::new(tint);
                let glyph = Label::new(pg.glyph, Font::icon(12.5), WHITE, 40.0);
                let name = Label::new(pg.name, Font::text(13.5), p.text, s(SIDEBAR - 20.0 - 44.0 - 6.0));
                add(&root, &bg.visual);
                add(&root, &tile.visual);
                add(&root, &glyph.visual);
                add(&root, &name.visual);
                Nav { r: Rect::default(), bg, tile, glyph, name, hover: Spring::new(0.0, motion::SNAPPY), hit: Hit::default() }
            })
            .collect();
        add(&root, &nav_bar.visual);
        let close = Button::glyph("\u{E8BB}", 11.0);
        add(&root, &close.root);
        let hand_layer = root.clone();
        let view = container();
        add(&root, &view);
        if let Ok(clip) = comp().CreateInsetClip() {
            if let Ok(c) = clip.cast::<CompositionClip>() {
                let _ = view.SetClip(&c);
            }
        }
        let spot = sprite();
        spot.size(sd(SPOT) as f32, sd(SPOT) as f32);
        spot.opacity(0.0);
        let bar = Fill::new(Color::default());
        let mut w = Win {
            id,
            hwnd,
            _target: target,
            root,
            tint,
            back,
            noise,
            wall: None,
            grain: None,
            divider,
            logo,
            brand,
            version,
            title,
            head_tile,
            head_glyph,
            about,
            close,
            search_bg,
            search_glyph,
            search_text,
            caret,
            caret_anim: kf_opacity(&[(0.0, 1.0), (0.45, 1.0), (0.5, 0.0), (0.95, 0.0), (1.0, 1.0)], 1100),
            query: String::new(),
            last_page: 0,
            results: Vec::new(),
            nav,
            nav_sel,
            nav_bar,
            sel_y: Spring::new(0.0, motion::SNAPPY),
            view,
            spot,
            spot_brush: None,
            spot_o: Spring::new(0.0, motion::SMOOTH),
            pages: Vec::new(),
            page: 0,
            prev: None,
            trans: Spring::new(1.0, motion::SNAPPY),
            bar,
            bar_o: Spring::new(0.0, motion::SNAPPY),
            open: Spring::new(0.0, motion::BOUNCY),
            shown: false,
            w: sd(WIN_W),
            h: sd(WIN_H),
            pending: None,
            last_write: Instant::now(),
            cal_ver: super::calendar::status_ver(),
            hand: dot::Home::new(&hand_layer),
            focus: None,
            ring: std::array::from_fn(|_| Fill::new(p.accent)),
        };
        w.build_pages();
        // Pages were added to `view`, which sits under the hand: keep the hand on top.
        remove(&w.root, &w.hand.root);
        add(&w.root, &w.hand.root);
        w.layout();
        w.refresh();
        Ok(w)
    }

    fn view_rect(&self) -> Rect {
        Rect::new(sd(SIDEBAR), sd(VIEW_TOP), self.w - sd(SIDEBAR), self.h - sd(VIEW_TOP))
    }

    fn content_w(&self) -> f64 {
        self.w - sd(SIDEBAR) - sd(MARGIN) * 2.0
    }

    fn page_rows(k: usize) -> Vec<(&'static Row, bool)> {
        let rows = PAGES[k].rows;
        rows[..shown(rows, is_open(k))].iter().filter(|r| !left_out(k, r)).map(|r| (r, false)).collect()
    }

    fn build_pages(&mut self) {
        let cw = self.content_w();
        for k in 0..PAGES.len() {
            let pg = build_page(&self.view, &Win::page_rows(k), cw);
            self.pages.push(pg);
        }
        let results = build_page(&self.view, &[], cw);
        self.pages.push(results);
        self.pages[self.page].root.visible(true);
        self.on_top();
    }

    /// Spotlight, scrollbar and keyboard outline, above the pages.
    fn on_top(&mut self) {
        add(&self.view, &self.spot);
        add(&self.view, &self.bar.visual);
        for f in &self.ring {
            add(&self.view, &f.visual);
        }
        self.place_ring();
    }

    /// What Tab stops at on the visible page, top to bottom: (page rect, slider index).
    fn stops(&self) -> Vec<(Rect, Option<usize>)> {
        let mut out = Vec::new();
        for r in &self.pages[self.page].rows {
            match &r.ctl {
                CtlW::Flag(_) | CtlW::More(_) => out.push((r.hit.rect, None)),
                CtlW::Slide { i, .. } => out.push((r.hit.rect, Some(*i))),
                CtlW::Btn { b, .. } if b.enabled => out.push((b.rect, None)),
                CtlW::Startup(rows) => out.extend(rows.iter().map(|r| (r.hit.rect, None))),
                CtlW::Presets(c) => out.extend(c.iter().map(|c| (c.hit.rect, None))),
                CtlW::Accents(c, _) => out.extend(c.iter().map(|c| (c.hit.rect, None))),
                CtlW::Corners { chips, .. } | CtlW::Ignored(chips) => out.extend(chips.iter().map(|c| (c.hit.rect, None))),
                _ => {}
            }
        }
        out
    }

    /// Outline the control the keyboard is on.
    fn place_ring(&mut self) {
        let at = self.focus.and_then(|i| self.stops().get(i).map(|s| s.0));
        let Some(r) = at else {
            for f in &self.ring {
                f.visual.opacity(0.0);
            }
            return;
        };
        let (y, t) = (r.y - self.pages[self.page].scroll.value, sd(2.0));
        let sides = [(r.x, y, r.w, t), (r.x, y + r.h - t, r.w, t), (r.x, y, t, r.h), (r.x + r.w - t, y, t, r.h)];
        for (f, (x, y, w, h)) in self.ring.iter_mut().zip(sides) {
            f.set_color(palette().text);
            f.frame(x as f32, y as f32, w as f32, h as f32, 0.0);
            f.visual.opacity(1.0);
        }
    }

    /// Tab / Shift+Tab: the next control, scrolled into view.
    fn step_focus(&mut self, back: bool) {
        let stops = self.stops();
        if stops.is_empty() {
            return;
        }
        let n = stops.len();
        let i = match (self.focus, back) {
            (Some(i), false) => (i + 1) % n,
            (Some(i), true) => (i + n - 1) % n,
            (None, false) => 0,
            (None, true) => n - 1,
        };
        self.focus = Some(i);
        let (r, vh) = (stops[i].0, self.view_rect().h);
        let pg = &mut self.pages[self.page];
        let m = sd(24.0);
        let to = pg.scroll.target.min(r.y - m).max(r.y + r.h + m - vh);
        pg.scroll.set(clamp_scroll(to, pg.h, vh));
        self.place_ring();
        motion::request_frame();
    }

    /// Space / Enter: click the control the keyboard is on.
    fn press_focus(&mut self) {
        let Some((r, None)) = self.focus.and_then(|i| self.stops().get(i).copied()) else { return };
        // The scroll may still be gliding: the click lands where the control is going.
        let vh = self.view_rect().h;
        let pg = &mut self.pages[self.page];
        let to = clamp_scroll(pg.scroll.target, pg.h, vh);
        pg.scroll.snap(to);
        let v = self.view_rect();
        let (x, y) = ((v.x + r.cx()) as f32, (v.y + r.cy() - to) as f32);
        let keep = self.focus;
        for kind in [MouseKind::Move, MouseKind::Down(Btn::Left), MouseKind::Up(Btn::Left), MouseKind::Leave] {
            self.mouse(MouseEv { kind, x, y });
        }
        self.focus = keep;
        self.place_ring();
    }

    /// Left / Right on a slider: a twentieth of its range.
    fn nudge_focus(&mut self, dir: f64) {
        let Some((_, Some(i))) = self.focus.and_then(|i| self.stops().get(i).copied()) else { return };
        let sp = &SLIDERS[i];
        let v = ((sp.get)(&settings()) + dir * (sp.max - sp.min) / 20.0).clamp(sp.min, sp.max);
        self.write_slider(i, v);
    }

    /// Rebuild one page in place (ignored apps changed, new search results).
    fn rebuild_page(&mut self, k: usize) {
        let cw = self.content_w();
        let new = if k == RESULTS {
            let rows: Vec<(&Row, bool)> = self.results.iter().map(|(r, hl)| (r, *hl)).collect();
            build_page(&self.view, &rows, cw)
        } else {
            build_page(&self.view, &Win::page_rows(k), cw)
        };
        let old = std::mem::replace(&mut self.pages[k], new);
        remove(&self.view, &old.root);
        if self.prev == Some(k) {
            self.prev = None;
        }
        // Spotlight and scrollbar stay on top of the pages.
        remove(&self.view, &self.spot);
        remove(&self.view, &self.bar.visual);
        for f in &self.ring {
            remove(&self.view, &f.visual);
        }
        self.on_top();
        let vh = self.view_rect().h;
        let pg = &mut self.pages[k];
        if k != RESULTS {
            pg.scroll.snap(clamp_scroll(old.scroll.value, pg.h, vh));
        }
        pg.root.visible(k == self.page);
        if k == self.page {
            self.place_page(k, 1.0);
        }
        self.refresh();
    }

    /// Static layout (px) for the current window size.
    fn layout(&mut self) {
        let (w, h) = (self.w, self.h);
        self.tint.frame(0.0, 0.0, w as f32, h as f32, 0.0);
        self.grain = grain(w, h);
        if let Some(g) = &self.grain {
            let _ = self.noise.SetBrush(&g.brush);
        }
        self.noise.size(w as f32, h as f32);
        self.back.size(w as f32, h as f32);
        self.divider.frame(sd(SIDEBAR) as f32, 0.0, 1.0f32.max(s(1.0)), h as f32, 0.0);
        // Logo mark, then the name and version stacked beside it, the mark centered on them.
        let block = (self.brand.h + self.version.h) as f64;
        self.logo.frame(sd(LOGO_X) as f32, (sd(20.0) + (block - sd(LOGO_H)) / 2.0) as f32, sd(LOGO_W) as f32, sd(LOGO_H) as f32, 0.0);
        self.brand.pos(sd(LOGO_X + LOGO_W + 8.0) as f32, sd(20.0) as f32);
        self.version.pos(sd(LOGO_X + LOGO_W + 8.0) as f32, (sd(20.0) + self.brand.h as f64) as f32);
        self.place_head();
        let cb = sd(32.0);
        self.close.set_rect(Rect::new(w - sd(16.0) - cb, sd(14.0), cb, cb), (cb / 2.0) as f32);
        self.hand.layout(w, h);
        let sr = self.search_rect();
        self.search_bg.frame(sr.x as f32, sr.y as f32, sr.w as f32, sr.h as f32, s(9.0));
        self.search_glyph.pos((sr.x + sd(12.0)) as f32, (sr.cy() - self.search_glyph.h as f64 / 2.0) as f32);
        self.place_search_text();
        for (i, n) in self.nav.iter_mut().enumerate() {
            if page_hidden(i) {
                for v in [&n.bg.visual, &n.tile.visual, &n.glyph.visual, &n.name.visual] {
                    v.visible(false);
                }
                continue;
            }
            let i = i - (0..i).filter(|&k| page_hidden(k)).count();
            let r = Rect::new(sd(10.0), sd(NAV_TOP) + i as f64 * sd(NAV_H + NAV_GAP), sd(SIDEBAR) - sd(20.0), sd(NAV_H));
            n.r = r;
            n.hit.rect = r;
            n.bg.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32, s(8.0));
            let t = sd(24.0);
            n.tile.frame((r.x + sd(10.0)) as f32, (r.cy() - t / 2.0) as f32, t as f32, t as f32, s(7.0));
            n.glyph.pos((r.x + sd(22.0) - n.glyph.w as f64 / 2.0) as f32, (r.cy() - n.glyph.h as f64 / 2.0) as f32);
            n.name.pos((r.x + sd(44.0)) as f32, (r.cy() - n.name.h as f64 / 2.0) as f32);
        }
        let v = self.view_rect();
        self.view.frame(v.x as f32, v.y as f32, v.w as f32, v.h as f32);
        let y = self.nav[self.page.min(PAGES.len() - 1)].r.y;
        self.sel_y.snap(y);
        self.place_nav_sel();
        for pg in &mut self.pages {
            let max = (pg.h - v.h).max(0.0);
            if pg.scroll.target > max {
                pg.scroll.snap(max);
            }
        }
        self.place_page(self.page, 1.0);
    }

    fn place_head(&mut self) {
        let (x, y, t) = (sd(SIDEBAR + MARGIN), sd(22.0), sd(46.0));
        self.head_tile.frame(x as f32, y as f32, t as f32, t as f32, s(13.0));
        self.head_glyph.pos((x + (t - self.head_glyph.w as f64) / 2.0) as f32, (y + (t - self.head_glyph.h as f64) / 2.0) as f32);
        let tx = (x + t + sd(14.0)) as f32;
        let top = y + (t - self.title.h as f64 - self.about.h as f64) / 2.0;
        self.title.pos(tx, top as f32);
        self.about.pos(tx, (top + self.title.h as f64) as f32);
    }

    fn search_rect(&self) -> Rect {
        Rect::new(sd(10.0), sd(SEARCH_TOP), sd(SIDEBAR) - sd(20.0), sd(34.0))
    }

    fn place_search_text(&mut self) {
        let sr = self.search_rect();
        let tx = sr.x + sd(34.0);
        self.search_text.pos(tx as f32, (sr.cy() - self.search_text.h as f64 / 2.0) as f32);
        let cx = if self.query.is_empty() { tx } else { tx + self.search_text.w as f64 + sd(1.0) };
        let ch = sd(16.0);
        self.caret.frame(cx.min(sr.right() - sd(8.0)) as f32, (sr.cy() - ch / 2.0) as f32, s(1.5), ch as f32, 0.0);
    }

    fn place_nav_sel(&mut self) {
        let r = self.nav[0].r;
        let y = self.sel_y.value;
        self.nav_sel.frame(r.x as f32, y as f32, r.w as f32, r.h as f32, s(8.0));
        // The indicator stretches a little while it travels, like Windows 11.
        let travel = (self.sel_y.target - y).abs().min(sd(40.0));
        let bh = sd(16.0) + travel * 0.4;
        self.nav_bar.frame((r.x + sd(3.0)) as f32, (y + r.h / 2.0 - bh / 2.0) as f32, sd(3.0) as f32, bh as f32, s(1.5));
    }

    /// Position a page for transition progress `t` (1 = fully in).
    fn place_page(&mut self, k: usize, t: f64) {
        let pg = &self.pages[k];
        let slide = (1.0 - t) * sd(12.0);
        pg.root.pos(0.0, (-pg.scroll.value + slide) as f32);
        pg.root.opacity(t as f32);
    }

    fn place_bar(&mut self) {
        let v = self.view_rect();
        let pg = &self.pages[self.page];
        if pg.h <= v.h + 1.0 {
            self.bar.visual.opacity(0.0);
            return;
        }
        let th = (v.h * v.h / pg.h).max(sd(32.0));
        let y = pg.scroll.value / (pg.h - v.h) * (v.h - th);
        self.bar.frame((v.w - sd(7.0)) as f32, y as f32, sd(3.0) as f32, th as f32, s(1.5));
        self.bar.visual.opacity((self.bar_o.value * 0.55) as f32);
    }

    /// Pull colors and values from the current theme/settings.
    fn refresh(&mut self) {
        let p = palette();
        let st = settings();
        unsafe {
            let dark = BOOL(p.dark as i32);
            let _ = DwmSetWindowAttribute(self.hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as _, 4);
        }
        // Near-opaque: Mica is not guaranteed (inactive window, some builds), and content must stay readable.
        self.tint.set_color(with_alpha(p.fill_strong, if p.dark { 0.88 } else { 0.84 }));
        self.wall = wallpaper(self.w, self.h, s(60.0));
        match &self.wall {
            Some(w) => {
                let _ = self.back.SetBrush(&w.brush);
            }
            None => {
                let _ = self.back.SetBrush(&color_brush(mix(p.fill_strong, p.accent, 0.3)));
            }
        }
        if self.spot_brush.is_none() {
            self.spot_brush = radial(&glow(p.accent, 0.10));
            if let Some(b) = &self.spot_brush {
                let _ = self.spot.SetBrush(b);
            }
        } else if let Some(cs) = self.spot_brush.as_ref().and_then(|b| b.ColorStops().ok()) {
            fill_stops(&cs, &glow(p.accent, 0.10));
        }
        self.divider.set_color(with_alpha(p.text, 0.08));
        self.brand.set_color(p.text);
        self.version.set_color(p.subtext);
        self.title.set_color(p.text);
        self.about.set_color(p.subtext);
        self.close.theme_changed();
        self.search_bg.set_color(p.inner);
        self.search_glyph.set_color(p.subtext);
        self.search_text.set_color(if self.query.is_empty() { p.subtext } else { p.text });
        self.caret.set_color(p.accent);
        // The selected page glows faintly in the accent.
        self.nav_sel.set_color(mix(p.inner_hover, with_alpha(p.accent, 0.5), 0.3));
        self.nav_bar.set_color(p.accent);
        for n in &mut self.nav {
            n.name.set_color(p.text);
        }
        self.bar.set_color(p.text);
        let mut grown = None;
        for (k, pg) in self.pages.iter_mut().enumerate() {
            for g in &mut pg.groups {
                g.set_color(p.inner);
            }
            for r in &mut pg.rows {
                if r.refresh(&st) {
                    grown.get_or_insert(k);
                }
            }
        }
        motion::request_frame();
        // A description changed its line count: lay that page out again (rebuild_page refreshes
        // once more, which picks up any other grown page).
        if let Some(k) = grown {
            self.rebuild_page(k);
        }
    }

    /// Loops that only run while the window is up.
    fn ambient(&mut self, on: bool) {
        let opacity = HSTRING::from("Opacity");
        if let Some(a) = &self.caret_anim {
            if on {
                let _ = self.caret.visual.vis().StartAnimation(&opacity, a);
            } else {
                let _ = self.caret.visual.vis().StopAnimation(&opacity);
            }
        }
    }

    /// Show the cards home (or the classic pages).
    fn set_hand(&mut self, on: bool) {
        self.hand.set_shown(on);
        if on && self.shown {
            win::set_timer(TIMER_DOT, 1000);
        } else {
            win::kill_timer(TIMER_DOT);
        }
        motion::request_frame();
    }

    /// Carry out what a click in the hand asked for.
    fn hand_out(&mut self, o: dot::Out) {
        match o {
            dot::Out::None => {}
            // Show where each action lands, so nothing happens "silently".
            dot::Out::Act(a @ Act::Snippets) => {
                self.hide();
                self.act(a);
            }
            dot::Out::Act(a @ Act::PasteFeed) => {
                self.act(a);
                self.select(P_CALENDAR);
            }
            dot::Out::Act(a @ Act::TuneCleanse) => {
                self.act(a);
                self.select(P_TUNE);
            }
            dot::Out::Act(a) => {
                self.act(a);
                self.hand.refresh();
            }
            dot::Out::Call(f) => {
                self.hide();
                f();
            }
            dot::Out::Page(k) => {
                self.set_hand(false);
                self.select(k);
            }
            dot::Out::Search(ch) => {
                self.set_hand(false);
                self.char(ch);
            }
            dot::Out::Close => self.hide(),
            dot::Out::Drag => unsafe {
                let _ = ReleaseCapture();
                SendMessageW(self.hwnd, WM_NCLBUTTONDOWN, WPARAM(HTCAPTION as usize), LPARAM(0));
            },
        }
    }

    fn select(&mut self, k: usize) {
        if self.hand.active() {
            self.set_hand(false);
        }
        if k == self.page || k > RESULTS || page_hidden(k) {
            return;
        }
        if let Some(old) = self.prev.take() {
            self.pages[old].root.visible(false);
        }
        self.prev = Some(self.page);
        self.page = k;
        self.focus = None;
        self.place_ring();
        let (name, glyph, (tint, about)) = if k == RESULTS { ("Results", "\u{E721}", (LOOKS[P_SYSTEM].0, "Settings from every page.")) } else { (PAGES[k].name, PAGES[k].glyph, LOOKS[k]) };
        self.title.set_text(name);
        self.head_glyph.set_text(glyph);
        self.head_tile.set_color(tint);
        self.about.set_text(about);
        self.place_head();
        let pg = &self.pages[k];
        pg.root.visible(true);
        self.trans.snap(0.0);
        self.trans.set(1.0);
        let on_page = k < PAGES.len();
        self.nav_sel.visual.opacity(on_page as u8 as f32);
        self.nav_bar.visual.opacity(on_page as u8 as f32);
        if on_page {
            self.sel_y.set(self.nav[k].r.y);
        }
        self.place_page(k, 0.0);
        motion::request_frame();
    }

    /// The query changed: show matching settings across every page (or go back).
    fn on_query(&mut self) {
        let p = palette();
        if self.query.is_empty() {
            self.search_text.set_text("Search settings");
            self.search_text.set_color(p.subtext);
            self.place_search_text();
            let back = self.last_page;
            self.select(back);
            return;
        }
        self.search_text.set_text(&self.query);
        self.search_text.set_color(p.text);
        self.place_search_text();
        let mut rows: Vec<(Row, bool)> = Vec::new();
        let mut last = usize::MAX;
        let words: Vec<String> = self.query.split_whitespace().map(|w| w.to_lowercase()).collect();
        for (k, j) in find(&self.query) {
            if k != last {
                rows.push((Head(PAGES[k].name), false));
                last = k;
            }
            if let Item(t, d, c) = PAGES[k].rows[j] {
                let hl = words.iter().any(|w| t.to_lowercase().contains(w.as_str()));
                rows.push((Item(t, d, c), hl));
            }
        }
        if rows.is_empty() {
            rows.push((Item("No matches", "Try another word, like blur, dock, mic or corner.", Ctl::Note), false));
        }
        self.results = rows;
        if self.page != RESULTS {
            self.last_page = self.page;
        }
        self.rebuild_page(RESULTS);
        self.select(RESULTS);
    }

    /// `focus` = false (`--settings <page>`): appear without taking the keyboard from the user.
    fn show(&mut self, focus: bool) {
        if !self.shown {
            let mon = win::primary_monitor();
            let h = sd(WIN_H).min(mon.work.h * 0.9);
            let w = window_w(mon.work.w);
            let narrower = (w - self.w).abs() > 0.5;
            if narrower || (h - self.h).abs() > 0.5 {
                (self.w, self.h) = (w, h);
                self.layout();
            }
            if narrower {
                // The cards are as wide as the window.
                for k in 0..=RESULTS {
                    self.rebuild_page(k);
                }
            }
            let x = mon.work.cx() - self.w / 2.0;
            let y = mon.work.cy() - self.h / 2.0;
            unsafe {
                let _ = SetWindowPos(self.hwnd, HWND_TOP, x as i32, y as i32, self.w as i32, self.h as i32, if focus { SWP_SHOWWINDOW } else { SWP_SHOWWINDOW | SWP_NOACTIVATE });
            }
            self.shown = true;
            self.open.snap(0.0);
            // The drain guard may have learned new ignored apps since last time; sync times moved on.
            super::companions::notice();
            self.rebuild_page(P_SETUP);
            self.rebuild_page(P_WELLBEING);
            self.rebuild_page(P_CALENDAR);
            // Tweaks and startup apps may have changed outside LumiBar.
            self.rebuild_page(P_TUNE);
            self.ambient(true);
        }
        self.open.set_with(1.0, motion::BOUNCY);
        if focus {
            win::force_foreground(self.hwnd);
        }
        self.refresh();
    }

    fn hide(&mut self) {
        self.open.set_with(0.0, motion::SNAPPY);
        self.flush();
    }

    fn write_slider(&mut self, i: usize, v: f64) {
        let set = SLIDERS[i].set;
        theme::update(move |s| set(s, v));
        self.last_write = Instant::now();
    }

    fn flush(&mut self) {
        if let Some((i, v)) = self.pending.take() {
            self.write_slider(i, v);
        }
    }

    fn scroll_by(&mut self, notches: f64) {
        let vh = self.view_rect().h;
        let pg = &mut self.pages[self.page];
        let t = clamp_scroll(pg.scroll.target - notches * sd(90.0), pg.h, vh);
        if (t - pg.scroll.target).abs() > 0.5 {
            pg.scroll.set(t);
            self.bar_o.set(1.0);
            win::set_timer(TIMER_SCROLLBAR, 900);
            motion::request_frame();
        }
    }

    /// Rebuild the visible page after its data changed (`home` = the page it lives on).
    fn rebuild_current(&mut self, home: usize) {
        if self.page == RESULTS {
            self.rebuild_page(home);
            self.on_query();
        } else {
            self.rebuild_page(home);
            for k in [P_SETUP, self.page] {
                if k != home {
                    self.rebuild_page(k);
                }
            }
        }
    }

    fn act(&mut self, a: Act) {
        match a {
            Act::Snippets => super::snippets::open_sheet(),
            Act::PasteFeed => {
                use super::calendar::Link;
                let url = super::snippets::clipboard_text().trim().to_string();
                let note = match super::calendar::classify(&url) {
                    // A share link has no events in it: open that calendar's settings, where its
                    // secret address is.
                    Link::Share(page) => {
                        crate::apps::launch(&page);
                        "That's a share link \u{2014} copy the Secret address in iCal format from the page that just opened."
                    }
                    Link::Other => "That isn't a calendar link. Copy the Secret address in iCal format (ends in .ics), then paste.",
                    Link::Feed if !super::calendar::add_feed(url) => "That calendar is already added.",
                    Link::Feed => "Added \u{2014} syncing now.",
                };
                FEED_NOTE.with(|n| n.set(Some(note)));
                self.rebuild_current(P_CALENDAR);
            }
            Act::OpenGoogle => {
                crate::apps::launch(GOOGLE_URL);
            }
            Act::ForgetWifi => {
                if let Some((ssid, _)) = super::portal::saved() {
                    super::portal::forget(&ssid);
                }
                self.rebuild_current(P_SYSTEM);
            }
            Act::RememberPlace => {
                super::places::remember();
                self.rebuild_current(P_SYSTEM);
            }
            Act::Fun(i) => {
                event::post(Event::Timer(super::fun::TIMER_DEMO + i));
            }
            Act::Customize => crate::custom::open(),
            Act::Say(q) => {
                self.hide();
                super::search::open_with(q);
            }
            Act::SaveWifi => super::signin::save_wifi(),
            Act::SaveGoogle => super::signin::change(),
            Act::ResetLook => theme::update(reset_look),
            Act::Open(url) => {
                crate::apps::launch(url);
            }
            Act::Guide => super::guide::open(),
            Act::Tour => {
                self.hide();
                event::post(Event::Timer(super::fun::TIMER_DEMO + super::fun::DEMOS.len() - 1));
            }
            Act::Pet => super::companions::pet_panel(),
            Act::Restart | Act::Apply => {
                self.flush();
                event::action(Action::Restart);
            }
            Act::Quit => {
                self.flush();
                event::action(Action::Quit);
            }
            Act::TuneCleanse => {
                if tune::cleansed() > 0 {
                    tune::undo_cleanse();
                } else {
                    tune::cleanse();
                }
                self.rebuild_current(P_TUNE);
            }
            Act::TuneRestore => {
                tune::restore_all();
                self.rebuild_current(P_TUNE);
            }
            Act::TuneAdmin => tune::admin_all(),
            Act::TuneExplorer => {
                tune::restart_explorer();
                self.rebuild_current(P_TUNE);
            }
        }
    }

    fn key(&mut self, vk: u32) {
        if self.hand.active() {
            let o = self.hand.key(vk);
            self.hand_out(o);
            return;
        }
        match vk {
            0x1B if !self.query.is_empty() => {
                self.query.clear();
                self.on_query();
            }
            0x1B => self.hide(),
            0x08 if !self.query.is_empty() => {
                self.query.pop();
                self.on_query();
            }
            0x26 if self.query.is_empty() && self.page > 0 && self.page < PAGES.len() => self.select(self.page - 1 - page_hidden(self.page - 1) as usize),
            0x28 if self.query.is_empty() && self.page + 1 < PAGES.len() => self.select(self.page + 1 + page_hidden(self.page + 1) as usize),
            0x09 => self.step_focus(unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x10) } < 0),
            0x0D => self.press_focus(),
            0x20 if self.query.is_empty() => self.press_focus(),
            0x25 => self.nudge_focus(-1.0),
            0x27 => self.nudge_focus(1.0),
            0x21 => self.scroll_by(4.0), // Page Up
            0x22 => self.scroll_by(-4.0), // Page Down
            _ => {}
        }
    }

    fn char(&mut self, ch: char) {
        if self.hand.active() {
            let o = self.hand.char(ch);
            self.hand_out(o);
            return;
        }
        if ch.is_control() || self.query.chars().count() >= 32 || (ch == ' ' && self.query.is_empty()) {
            return;
        }
        self.query.push(ch);
        self.on_query();
    }

    fn mouse(&mut self, ev: MouseEv) {
        motion::request_frame();
        if matches!(ev.kind, MouseKind::Down(_)) && self.focus.take().is_some() {
            self.place_ring();
        }
        if self.hand.active() {
            let o = self.hand.mouse(ev);
            self.hand_out(o);
            return;
        }
        if self.close.mouse(ev) && matches!(ev.kind, MouseKind::Up(Btn::Left)) {
            self.hide();
            return;
        }
        let mut over = self.close.rect.contains(ev.x as f64, ev.y as f64);
        // Sidebar.
        let mut pick = None;
        for (i, n) in self.nav.iter_mut().enumerate() {
            let (hc, click) = n.hit.feed(ev);
            if hc {
                n.hover.set(if n.hit.inside { 1.0 } else { 0.0 });
            }
            over |= n.hit.inside;
            if click {
                pick = Some(i);
            }
        }
        if let Some(i) = pick {
            if !self.query.is_empty() {
                self.query.clear();
                self.search_text.set_text("Search settings");
                self.search_text.set_color(palette().subtext);
                self.place_search_text();
            }
            self.select(i);
        }
        // Pane.
        let v = self.view_rect();
        let in_view = ev.kind != MouseKind::Leave && v.contains(ev.x as f64, ev.y as f64);
        // Light follows the pointer across the cards.
        if in_view {
            let r = sd(SPOT) / 2.0;
            self.spot.pos((ev.x as f64 - v.x - r) as f32, (ev.y as f64 - v.y - r) as f32);
        }
        self.spot_o.set(if in_view { 1.0 } else { 0.0 });
        let page = self.page;
        let dragging = self.pages[page].rows.iter().any(|r| matches!(&r.ctl, CtlW::Slide { slider, .. } if slider.dragging()));
        let scroll = self.pages[page].scroll.value;
        let mut lev = ev.local(v.x as f32, (v.y - scroll) as f32);
        if !in_view && !dragging {
            lev.kind = MouseKind::Leave;
        }
        let mut wants = Vec::new();
        let mut wheel_used = false;
        for r in &mut self.pages[page].rows {
            if let CtlW::Hero(h) = &mut r.ctl {
                h.mouse(lev);
                continue;
            }
            if r.bg.is_none() {
                continue;
            }
            let (hc, click) = r.hit.feed(lev);
            if hc {
                // Only cards that do something when clicked anywhere light up.
                r.hover.set(if r.hit.inside && card_clickable(r.ctl_kind) { 1.0 } else { 0.0 });
            }
            match &mut r.ctl {
                CtlW::Flag(sw) => {
                    over |= r.hit.inside;
                    sw.press_from(lev.kind, r.hit.inside);
                    if click {
                        let on = !ctl_on(r.ctl_kind, &settings());
                        sw.set(on);
                        if on {
                            if let Some(rp) = &r.ripple {
                                rp.fire();
                            }
                        }
                        match r.ctl_kind {
                            Ctl::Flag(i) => wants.push(Want::Flag(i, on)),
                            Ctl::Tune(id) => wants.push(Want::Tune(id, on)),
                            Ctl::Module(m) => wants.push(Want::Module(m, on)),
                            Ctl::Pref(k) => wants.push(Want::Pref(k, on)),
                            _ => {}
                        }
                    }
                }
                CtlW::Startup(rows) => {
                    for sr in rows {
                        let (_, click) = sr.hit.feed(lev);
                        over |= sr.hit.inside;
                        sr.sw.press_from(lev.kind, sr.hit.inside);
                        if click {
                            let on = !tune::startup_on(&sr.key);
                            sr.sw.set(on);
                            wants.push(Want::Startup(sr.key.clone(), on));
                        }
                    }
                }
                CtlW::Slide { i, slider, value, right, y } => {
                    if let Some(v01) = slider.mouse(lev) {
                        wheel_used |= matches!(lev.kind, MouseKind::Wheel(_));
                        let sp = &SLIDERS[*i];
                        let val = sp.min + v01 * (sp.max - sp.min);
                        value.set_text(&(sp.fmt)(val));
                        value.pos((*right - value.w as f64) as f32, (*y - value.h as f64 / 2.0) as f32);
                        wants.push(Want::Slider(*i, val, matches!(lev.kind, MouseKind::Up(_))));
                    }
                }
                CtlW::Btn { act, b, .. } => {
                    over |= b.enabled && b.rect.contains(lev.x as f64, lev.y as f64) && lev.kind != MouseKind::Leave;
                    if b.mouse(lev) && matches!(lev.kind, MouseKind::Up(Btn::Left)) {
                        wants.push(Want::Act(*act));
                    }
                }
                CtlW::Presets(cards) => {
                    for c in cards {
                        let (hc, click) = c.hit.feed(lev);
                        if hc {
                            c.hover.set(if c.hit.inside { 1.0 } else { 0.0 });
                        }
                        over |= c.hit.inside;
                        match lev.kind {
                            MouseKind::Down(Btn::Left) if c.hit.inside => c.press.set_with(0.94, motion::PRESS),
                            MouseKind::Up(_) | MouseKind::Leave => c.press.set_with(1.0, motion::BOUNCY),
                            _ => {}
                        }
                        if click {
                            wants.push(Want::Preset(c.name));
                        }
                    }
                }
                CtlW::Accents(sw, _) => {
                    for s in sw.iter_mut() {
                        let (hc, click) = s.hit.feed(lev);
                        if hc {
                            s.hover.set(if s.hit.inside { 1.0 } else { 0.0 });
                        }
                        over |= s.hit.inside;
                        if click {
                            wants.push(Want::Accent(s.accent));
                        }
                    }
                }
                CtlW::Corners { chips, .. } | CtlW::Ignored(chips) => {
                    let (corners, feeds, places, choice) = (r.ctl_kind == Ctl::Corners, r.ctl_kind == Ctl::Feeds, r.ctl_kind == Ctl::Places, if let Ctl::Choice(i) = r.ctl_kind { Some(i) } else { None });
                    for c in chips {
                        let (hc, click) = c.hit.feed(lev);
                        if hc {
                            c.hover.set(if c.hit.inside { 1.0 } else { 0.0 });
                        }
                        over |= c.hit.inside;
                        if click {
                            wants.push(if corners {
                                Want::Corner(c.key.parse().unwrap_or(0))
                            } else if feeds {
                                Want::RemoveFeed(c.key.parse().unwrap_or(usize::MAX))
                            } else if let Some(i) = choice {
                                Want::Choice(i, c.key.parse().unwrap_or(0))
                            } else if places {
                                Want::ForgetPlace(c.key.clone())
                            } else {
                                Want::Unignore(c.key.clone())
                            });
                        }
                    }
                }
                CtlW::More(_) => {
                    over |= r.hit.inside;
                    if click {
                        wants.push(Want::More);
                    }
                }
                CtlW::Hero(_) | CtlW::Keys { .. } | CtlW::None => {}
            }
        }
        for w in wants {
            match w {
                Want::Flag(i, on) => {
                    let set = FLAGS[i].1;
                    theme::update(move |s| set(s, on));
                }
                Want::Slider(i, v, release) => {
                    // Throttle live writes (~10/s); release always commits.
                    if release || self.last_write.elapsed().as_secs_f64() > 0.1 {
                        self.pending = None;
                        self.write_slider(i, v);
                    } else {
                        self.pending = Some((i, v));
                    }
                }
                Want::Preset(name) => theme::update(move |s| theme::apply_preset(s, name)),
                Want::Accent(a) => theme::update(move |st| st.accent = a.to_string()),
                Want::Act(a) => self.act(a),
                Want::Corner(i) => {
                    let next = next_action(&settings().corners[i.min(3)]);
                    theme::update(move |s| s.corners[i.min(3)] = next.to_string());
                }
                Want::Unignore(name) => {
                    unignore(&name);
                    self.rebuild_current(P_WELLBEING);
                }
                Want::ForgetPlace(ssid) => {
                    super::places::forget(&ssid);
                    self.rebuild_current(P_SYSTEM);
                }
                Want::RemoveFeed(i) => {
                    theme::update(move |s| {
                        if i < s.calendars.len() {
                            s.calendars.remove(i);
                        }
                    });
                    FEED_NOTE.with(|n| n.set(None));
                    self.rebuild_current(P_CALENDAR);
                }
                Want::Choice(i, v) => {
                    let set = CHOICES[i].set;
                    theme::update(move |s| set(s, v));
                }
                Want::Pref(k, on) => super::companions::set_pref(k, on),
                Want::Module(m, on) => theme::update(move |s| {
                    s.modules_off.retain(|x| x != m);
                    if !on {
                        s.modules_off.push(m.into());
                    }
                }),
                Want::Tune(id, on) => {
                    tune::toggle(id, on);
                    // Admin tweaks refresh when the elevated helper is done (TIMER_TUNE).
                    if !tune::find(id).is_some_and(tune::needs_admin) {
                        self.refresh();
                    }
                }
                Want::Startup(key, on) => tune::set_startup(&key, on),
                Want::More if self.page < PAGES.len() => {
                    let open = !is_open(self.page);
                    set_open(self.page, open);
                    self.rebuild_page(self.page);
                    // Opened low in the view: bring the Advanced row up so what it revealed shows.
                    let vh = self.view_rect().h;
                    let pg = &mut self.pages[self.page];
                    if let Some(y) = pg.rows.iter().find(|r| r.ctl_kind == Ctl::More).map(|r| r.hit.rect.y) {
                        if open && y > pg.scroll.target + vh * 0.5 {
                            pg.scroll.set(clamp_scroll(y - sd(GAP), pg.h, vh));
                        }
                    }
                }
                Want::More => {}
            }
        }
        if let MouseKind::Wheel(d) = ev.kind {
            if in_view && !wheel_used {
                self.scroll_by(d as f64);
            }
        }
        win::set_hand_cursor(over);
        // Drag the window by its top strip.
        if let MouseKind::Down(Btn::Left) = ev.kind {
            let strip = (ev.y as f64) < sd(VIEW_TOP) - sd(8.0) && (ev.x as f64 >= sd(SIDEBAR) || (ev.y as f64) < sd(SEARCH_TOP) - sd(6.0));
            if strip && !over {
                unsafe {
                    let _ = ReleaseCapture();
                    SendMessageW(self.hwnd, WM_NCLBUTTONDOWN, WPARAM(HTCAPTION as usize), LPARAM(0));
                }
            }
        }
    }

    fn tick(&mut self, dt: f64) -> bool {
        let p = palette();
        // A calendar finished syncing: show its new status.
        let cv = super::calendar::status_ver();
        if cv != self.cal_ver {
            self.cal_ver = cv;
            if self.shown {
                self.rebuild_current(P_CALENDAR);
            }
        }
        let mut m = self.open.step(dt);
        m |= self.hand.tick(dt);
        let o = self.open.value;
        self.root.scale_about((0.96 + 0.04 * o) as f32, (self.w / 2.0) as f32, (self.h / 2.0) as f32);
        self.root.opacity(o.clamp(0.0, 1.0) as f32);
        if self.shown && self.open.target == 0.0 && !self.open.moving() {
            self.shown = false;
            self.ambient(false);
            win::show(self.hwnd, false);
        }
        m |= self.close.tick(dt);
        for n in &mut self.nav {
            if n.hover.step(dt) {
                m = true;
            }
            n.bg.set_color(with_alpha(p.inner_hover, n.hover.get() * 0.5 * p.inner_hover.A as f64 / 255.0));
        }
        if self.sel_y.step(dt) {
            m = true;
        }
        self.place_nav_sel();
        if self.spot_o.step(dt) {
            m = true;
        }
        self.spot.opacity(self.spot_o.f());
        // Page transition.
        let moving_t = self.trans.step(dt);
        m |= moving_t;
        let t = self.trans.value.clamp(0.0, 1.0);
        if let Some(old) = self.prev {
            let pg = &self.pages[old];
            pg.root.opacity((1.0 - t * 1.4).max(0.0) as f32);
            if !moving_t {
                pg.root.visible(false);
                self.prev = None;
            }
        }
        let cur = self.page;
        m |= self.pages[cur].scroll.step(dt);
        self.place_page(cur, t);
        m |= self.bar_o.step(dt);
        self.place_bar();
        if self.focus.is_some() {
            self.place_ring();
        }
        for k in [Some(cur), self.prev].into_iter().flatten() {
            for r in &mut self.pages[k].rows {
                m |= r.tick(dt);
            }
        }
        if let Some((i, v)) = self.pending {
            if self.last_write.elapsed().as_secs_f64() > 0.1 {
                self.pending = None;
                self.write_slider(i, v);
            }
            m = true;
        }
        m
    }
}

// ───────────────────────────── plugin ─────────────────────────────

struct SettingsUi {
    win: Option<Win>,
}

impl Plugin for SettingsUi {
    fn name(&self) -> &'static str {
        "settings"
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Action(Action::OpenSettings) | Event::Timer(TIMER_PREVIEW_CALENDAR) => {
                if self.win.is_none() {
                    self.win = Win::new().ok();
                }
                if let Some(w) = &mut self.win {
                    w.show(true);
                    if matches!(ev, Event::Timer(TIMER_PREVIEW_CALENDAR)) {
                        w.select(P_CALENDAR);
                    } else {
                        // The classic pages (Appearance, Dock, …): the easy-to-scan list.
                        if !w.query.is_empty() {
                            w.query.clear();
                            w.on_query();
                        }
                        w.set_hand(false);
                    }
                }
            }
            Event::Timer(TIMER_SETUP) => {
                win::kill_timer(TIMER_SETUP);
                if self.win.is_none() {
                    self.win = Win::new().ok();
                }
                if let Some(w) = &mut self.win {
                    w.show(false);
                    w.set_hand(false);
                    w.select(P_SETUP);
                }
            }
            Event::Timer(TIMER_PREVIEW_HAND) => {
                if self.win.is_none() {
                    self.win = Win::new().ok();
                }
                if let Some(w) = &mut self.win {
                    if w.shown && w.hand.active() {
                        w.hand.preview_step();
                    } else {
                        w.show(false);
                        w.set_hand(true);
                    }
                }
            }
            &Event::Timer(t) if (TIMER_PAGE..TIMER_PAGE + PAGES.len() * 16).contains(&t) => {
                if self.win.is_none() {
                    self.win = Win::new().ok();
                }
                if let Some(w) = &mut self.win {
                    w.show(false);
                    if !w.query.is_empty() {
                        w.query.clear();
                        w.on_query();
                    }
                    let (k, n) = ((t - TIMER_PAGE) / 16, (t - TIMER_PAGE) % 16);
                    if is_open(k) != (n >= 8) {
                        set_open(k, n >= 8);
                        w.rebuild_page(k);
                    }
                    let n = n % 8;
                    w.select(k);
                    let vh = w.view_rect().h;
                    let pg = &mut w.pages[k];
                    pg.scroll.snap(clamp_scroll(n as f64 * vh, pg.h, vh));
                    w.place_page(k, 1.0);
                }
            }
            Event::ThemeChanged => {
                if let Some(w) = &mut self.win {
                    w.refresh();
                }
            }
            _ => {}
        }
        let Some(w) = &mut self.win else { return };
        match ev {
            Event::Mouse { win, ev } if *win == w.id => w.mouse(*ev),
            Event::Key { win, vk, down: true } if *win == w.id => w.key(*vk),
            Event::Char { win, ch } if *win == w.id => w.char(*ch),
            Event::Close { win } if *win == w.id => w.hide(),
            Event::Timer(tune::TIMER_TUNE) if w.shown => w.rebuild_current(P_TUNE),
            Event::Timer(TIMER_DOT) => {
                if w.shown && w.hand.active() {
                    w.hand.second(false);
                    motion::request_frame();
                } else {
                    win::kill_timer(TIMER_DOT);
                }
            }
            Event::Timer(TIMER_SCROLLBAR) => {
                win::kill_timer(TIMER_SCROLLBAR);
                w.bar_o.set(0.0);
                motion::request_frame();
            }
            _ => {}
        }
    }

    fn tick(&mut self, dt: f64) -> bool {
        self.win.as_mut().map(|w| w.tick(dt)).unwrap_or(false)
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(SettingsUi { win: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn controls() -> Vec<Ctl> {
        PAGES.iter().skip(1).flat_map(|p| p.rows.iter()).filter_map(|r| if let Item(_, _, c) = r { Some(*c) } else { None }).collect()
    }

    #[test]
    fn every_flag_and_slider_appears_exactly_once() {
        let c = controls();
        for i in (0..FLAGS.len()).filter(|i| *i != F_CLAUDE_PAUSE) {
            assert_eq!(c.iter().filter(|x| **x == Ctl::Flag(i)).count(), 1, "flag {i}");
        }
        for i in 0..SLIDERS.len() {
            assert_eq!(c.iter().filter(|x| **x == Ctl::Slide(i)).count(), 1, "slider {i}");
        }
        assert_eq!(c.iter().filter(|x| **x == Ctl::Presets).count(), 1);
        assert_eq!(c.iter().filter(|x| **x == Ctl::Accents).count(), 1);
        assert_eq!(c.iter().filter(|x| **x == Ctl::Corners).count(), 1);
        assert_eq!(c.iter().filter(|x| **x == Ctl::Ignored).count(), 1);
        assert_eq!(c.iter().filter(|x| **x == Ctl::Feeds).count(), 1);
        assert_eq!(c.iter().filter(|x| **x == Ctl::Choice(C_LEAD)).count(), 1);
        assert_eq!(c.iter().filter(|x| **x == Ctl::Google).count(), 1);
        assert_eq!(c.iter().filter(|x| **x == Ctl::Btn("Paste link", Act::PasteFeed)).count(), 1);
        // Calendar and notification settings live together on the Calendar page.
        let cal = PAGES[P_CALENDAR].rows;
        assert!(PAGES[P_CALENDAR].name == "Calendar & calls");
        for ctl in [Ctl::Feeds, Ctl::Google, Ctl::Choice(C_LEAD), Ctl::Flag(F_MEETINGS), Ctl::Flag(F_NOTIFY)] {
            assert!(cal.iter().any(|r| matches!(r, Item(_, _, c) if *c == ctl)), "{ctl:?}");
        }
        assert_eq!(PAGES[P_SYSTEM].name, "System");
        assert!(matches!(PAGES[P_WELLBEING].rows.iter().find(|r| matches!(r, Item(_, _, Ctl::Ignored))), Some(_)));
    }

    #[test]
    fn every_tune_tweak_has_one_switch() {
        let c = controls();
        for t in tune::TWEAKS.iter() {
            assert_eq!(c.iter().filter(|x| **x == Ctl::Tune(t.id)).count(), 1, "{}", t.id);
        }
        assert!(c.iter().all(|x| !matches!(x, Ctl::Tune(id) if tune::find(id).is_none())));
        assert_eq!(c.iter().filter(|x| **x == Ctl::Startup).count(), 1);
        assert_eq!(PAGES[P_TUNE].name, "Tune-up");
        // Admin tweaks (and only those) sit under "Needs admin".
        let rows = PAGES[P_TUNE].rows;
        let head = rows.iter().position(|r| matches!(r, Head("Needs admin"))).unwrap();
        for (j, r) in rows.iter().enumerate() {
            if let Item(t, _, Ctl::Tune(id)) = r {
                assert_eq!(j > head, tune::needs_admin(tune::find(id).unwrap()), "{t}");
            }
        }
        assert!(static_desc(Ctl::Tune("widgets")).contains("Widgets"));
    }

    /// Pictures of every page, taken off screen: `PREVIEW=<folder> APPDATA=<empty folder>
    /// cargo test --bin LumiBar preview_pages -- --ignored` (LIGHT=1: the light theme, SCALE=2).
    #[test]
    #[ignore = "opens a window off screen"]
    fn preview_pages() {
        let out = std::path::PathBuf::from(std::env::var("PREVIEW").expect("PREVIEW=<folder>"));
        let _dq = win::test_stage();
        let t = Instant::now();
        let mut w = Win::new().unwrap();
        println!("Win::new {:.0} ms", t.elapsed().as_secs_f64() * 1000.0);
        let (pw, ph) = (w.w as i32, w.h as i32);
        unsafe {
            let _ = SetWindowPos(w.hwnd, HWND_TOP, -20000, -20000, pw, ph, SWP_SHOWWINDOW | SWP_NOACTIVATE);
        }
        w.shown = true;
        w.set_hand(false);
        w.open.snap(1.0);
        w.open.set_with(1.0, motion::SNAPPY);
        let shot = |w: &mut Win, name: &str| {
            win::test_run(0.55, |dt| {
                w.tick(dt);
            });
            win::test_shot(w.hwnd, pw, ph, &out.join(format!("{name}.bmp")));
        };
        for k in 0..PAGES.len() {
            for open in [false, true] {
                if open && shown(PAGES[k].rows, false) == PAGES[k].rows.len() {
                    continue;
                }
                set_open(k, open);
                w.rebuild_page(k);
                w.select(k);
                let vh = w.view_rect().h;
                let views = ((w.pages[k].h / vh).ceil() as usize).max(1);
                for v in if open { 1 } else { 0 }..views {
                    let h = w.pages[k].h;
                    w.pages[k].scroll.snap(clamp_scroll(v as f64 * vh * 0.9, h, vh));
                    shot(&mut w, &format!("{k}-{}{}{v}", PAGES[k].name, if open { "-open" } else { "-" }));
                }
            }
        }
        // Keyboard: Tab reaches a switch, Space flips it, and an option can be chosen.
        w.select(5);
        w.step_focus(false);
        let before = settings().eye_breaks;
        w.press_focus();
        assert_eq!(settings().eye_breaks, !before, "Space flips the focused switch");
        w.press_focus();
        w.step_focus(false);
        w.press_focus();
        assert_eq!(settings().eye_interval_min, 15, "Space picks the focused option");
        shot(&mut w, "keyboard");
        for c in "battery".chars() {
            w.query.push(c);
        }
        w.on_query();
        shot(&mut w, "search");
    }

    #[test]
    fn set_up_repeats_only_real_settings() {
        // Every switch on Set up lives on another page too, and going back to Everything undoes a choice.
        let c = controls();
        for r in PAGES[P_SETUP].rows {
            if let Item(t, _, x @ (Ctl::Flag(_) | Ctl::Presets | Ctl::Feeds | Ctl::Google)) = r {
                assert!(c.contains(x), "{t}");
            }
        }
        for v in 1..4 {
            let mut s = Settings { your_name: "Priya".into(), ..Default::default() };
            use_for(&mut s, v);
            assert_ne!(s, Settings { your_name: "Priya".into(), use_for: v, ..Default::default() });
            use_for(&mut s, 0);
            assert_eq!(s, Settings { your_name: "Priya".into(), ..Default::default() });
        }
    }

    #[test]
    fn reset_look_leaves_everything_else() {
        let mut s = Settings { your_name: "Priya".into(), blur: 0.1, icon_size: 60.0, eye_breaks: false, ..Default::default() };
        reset_look(&mut s);
        assert_eq!(s, Settings { your_name: "Priya".into(), eye_breaks: false, ..Default::default() });
    }

    #[test]
    fn every_optional_module_has_one_switch() {
        let c = controls();
        for m in crate::plugins::OPTIONAL {
            assert_eq!(c.iter().filter(|x| **x == Ctl::Module(m)).count(), 1, "{m}");
        }
        assert_eq!(c.iter().filter(|x| matches!(x, Ctl::Module(_))).count(), crate::plugins::OPTIONAL.len());
    }

    #[test]
    fn tables_cover_every_setting() {
        // A new bool / number in Settings must get a row here (first_run_done is internal).
        // Quiet has its switch in the tray menu.
        const NOT_HERE: [&str; 1] = ["quiet"];
        let v = serde_json::to_value(Settings::default()).unwrap();
        let obj = v.as_object().unwrap();
        let old = |k: &str| !NOT_HERE.contains(&k);
        let bools = obj.iter().filter(|(k, v)| v.is_boolean() && k.as_str() != "first_run_done" && old(k)).count();
        // Chip choices (CHOICES) cover their own numbers; the rest are sliders.
        let nums = obj.iter().filter(|(k, v)| v.is_number() && !CHOICES.iter().any(|c| c.key == k.as_str()) && old(k)).count();
        assert_eq!(bools, FLAGS.len());
        assert_eq!(nums, SLIDERS.len() - 1); // S_HUE writes the accent
        // Every flag reads and writes its own field.
        for (i, (get, set)) in FLAGS.iter().enumerate() {
            let mut s = Settings::default();
            let before = get(&s);
            set(&mut s, !before);
            assert_eq!(get(&s), !before, "flag {i}");
            let changed = serde_json::to_value(&s).unwrap().as_object().unwrap().iter().filter(|(k, v)| obj[k.as_str()] != **v).count();
            assert_eq!(changed, 1, "flag {i} touches one field");
        }
        // Every choice writes the field it names, its default is one of its chips, and each
        // choice has exactly one row.
        let c = controls();
        for (i, ch) in CHOICES.iter().enumerate() {
            let mut s = Settings::default();
            assert!(ch.opts.contains(&(ch.get)(&s)), "{} default is a chip", ch.key);
            let other = *ch.opts.iter().find(|v| **v != (ch.get)(&s)).unwrap();
            (ch.set)(&mut s, other);
            assert_eq!((ch.get)(&s), other, "{}", ch.key);
            if ch.key == "use_for" {
                continue; // Set up's: changes several, on purpose
            }
            let changed: Vec<String> = serde_json::to_value(&s).unwrap().as_object().unwrap().iter().filter(|(k, v)| obj[k.as_str()] != **v).map(|(k, _)| k.clone()).collect();
            assert_eq!(changed, vec![ch.key.to_string()], "{} writes only its field", ch.key);
            assert_eq!(c.iter().filter(|x| **x == Ctl::Choice(i)).count(), 1, "{} has one row", ch.key);
        }
    }

    #[test]
    fn window_fits_a_narrow_screen() {
        assert_eq!(window_w(sd(1536.0)), sd(WIN_W));
        assert_eq!(window_w(sd(910.0)), sd(910.0));
    }

    #[test]
    fn scroll_is_clamped() {
        assert_eq!(clamp_scroll(-50.0, 900.0, 500.0), 0.0);
        assert_eq!(clamp_scroll(1000.0, 900.0, 500.0), 400.0);
        assert_eq!(clamp_scroll(200.0, 900.0, 500.0), 200.0);
        assert_eq!(clamp_scroll(200.0, 300.0, 500.0), 0.0); // fits: never scrolls
    }

    #[test]
    fn page_heights_add_up() {
        // Rows in one card touch; a gap closes each card, the preview and the Advanced row.
        let rows = [Item("", "", Ctl::Hero), Head("A"), Item("t", "d", Ctl::Note), Item("t", "d", Ctl::Presets), Item("Advanced", "d", Ctl::More), Head("B"), Item("t", "d", Ctl::Note)];
        let top = HERO_H + GAP + HEAD_H + CARD_H + CARD_H + PRESETS_EXTRA + GAP + CARD_H + GAP;
        assert_eq!(page_height(&rows, false), top + BOTTOM);
        assert_eq!(page_height(&rows, true), top + HEAD_H + CARD_H + GAP + BOTTOM);
        // Collapsed pages are calmer: every page with Advanced rows is shorter closed.
        for p in PAGES.iter() {
            assert!(page_height(p.rows, false) > 0.0);
            let has = p.rows.iter().any(|r| matches!(r, Item(_, _, Ctl::More)));
            assert_eq!(page_height(p.rows, false) < page_height(p.rows, true), has, "{}", p.name);
        }
        // The long ones still scroll when open, and the view keeps them reachable.
        let view = WIN_H - VIEW_TOP;
        assert!(PAGES.iter().any(|p| page_height(p.rows, true) > view));
        // The sidebar (search + every page) fits the shortest window, with at most 11 pages.
        assert!(PAGES.len() <= 11);
        assert!(NAV_TOP + PAGES.len() as f64 * (NAV_H + NAV_GAP) < WIN_H * 0.8);
    }

    #[test]
    fn rows_group_into_cards() {
        let (h, a, b, m, hero) = (Head("H"), Item("a", "", Ctl::Note), Item("b", "", Ctl::Note), Item("Advanced", "", Ctl::More), Item("", "", Ctl::Hero));
        assert_eq!(edges(None, &a, Some(&b)), (true, false));
        assert_eq!(edges(Some(&a), &b, Some(&a)), (false, false));
        assert_eq!(edges(Some(&a), &b, None), (false, true));
        assert_eq!(edges(Some(&h), &a, Some(&h)), (true, true));
        // The preview and the Advanced row stand alone and close the card before them.
        assert_eq!(edges(Some(&a), &m, Some(&a)), (true, true));
        assert_eq!(edges(Some(&a), &b, Some(&m)), (false, true));
        assert_eq!(edges(Some(&hero), &a, None), (true, true));
        assert_eq!(gap_after(&h, true), 0.0);
        assert_eq!(gap_after(&a, false), 0.0);
        assert_eq!(gap_after(&a, true), GAP);
    }

    #[test]
    fn fun_try_buttons_play_their_word() {
        for r in PAGES.iter().flat_map(|p| p.rows.iter()) {
            if let Item(t, _, Ctl::Btn(_, Act::Fun(i))) = r {
                if t.chars().all(|c| c.is_ascii_lowercase()) {
                    assert_eq!(crate::plugins::fun::DEMOS[*i], *t);
                }
            }
        }
    }

    #[test]
    fn advanced_starts_collapsed() {
        let rows = [Head("H"), Item("a", "", Ctl::Note), Item("Advanced", "", Ctl::More), Head("X"), Item("x", "", Ctl::Note)];
        assert_eq!(shown(&rows, false), 3);
        assert_eq!(shown(&rows, true), 5);
        assert_eq!(shown(&rows[..2], false), 2); // no Advanced row: everything shows
        // Every page has at most one Advanced row, never as its first row, and opens with at
        // most a handful of settings before it.
        for (k, p) in PAGES.iter().enumerate() {
            let n = p.rows.iter().filter(|r| matches!(r, Item(_, _, Ctl::More))).count();
            assert!(n <= 1, "{}", p.name);
            let up_front = p.rows[..shown(p.rows, false)].iter().filter(|r| matches!(r, Item(t, _, c) if !t.is_empty() && *c != Ctl::More && !matches!(c, Ctl::Choice(_)))).count();
            assert!((1..=7).contains(&up_front) || k == P_SETUP || p.name == "Obsidot", "{} shows {up_front}", p.name);
            assert!(!is_open(k), "collapsed by default");
        }
        // The state is remembered per page for the session.
        set_open(P_TUNE, true);
        assert!(is_open(P_TUNE) && !is_open(P_SYSTEM));
        set_open(P_TUNE, false);
        assert!(!is_open(P_TUNE));
        // Search still finds Advanced rows, never the toggle itself.
        assert!(find("blur").iter().any(|&(k, j)| k == 1 && j >= shown(PAGES[1].rows, false)));
        assert!(find("advanced").is_empty());
    }

    #[test]
    fn search_finds_settings_across_pages() {
        let names = |q: &str| find(q).into_iter().map(|(k, j)| if let Item(t, _, _) = PAGES[k].rows[j] { t } else { "" }).collect::<Vec<_>>();
        assert!(names("blur").contains(&"Blur"));
        assert!(names("MIC").contains(&"Lower music while mic is on")); // case-insensitive
        assert!(names("dock icon").contains(&"Icon size")); // every word, page name counts
        assert!(names("corner").contains(&"Corner actions"));
        assert!(names("zzzz").is_empty());
        assert!(names("   ").is_empty());
        // The live preview row has no title and never shows up.
        assert!(find("appearance").iter().all(|&(k, j)| !matches!(PAGES[k].rows[j], Item("", _, _))));
    }

    #[test]
    fn cards_grow_to_fit_their_text() {
        for scale in [1.0f32, 1.25, 1.5] {
            set_scale(scale);
            let k = scale as f64;
            // One line of title + description fits the classic card; more lines grow it, padded evenly.
            assert_eq!(card_top(36.0 * k), CARD_H * k);
            assert!((card_top(70.0 * k) - (70.0 + 2.0 * VPAD) * k).abs() < 1e-3);
            // The text column leaves room for the control and never collapses.
            let cw = (WIN_W - SIDEBAR - 2.0 * MARGIN) * k;
            let switch = text_col(cw, 42.0 * k);
            assert!((switch + 42.0 * k + (PAD * 2.0 + CTL_GAP) * k - cw).abs() < 1e-3);
            assert!(text_col(cw, cw) >= 80.0 * k - 1e-3);
            assert!(text_col(cw, 0.0) > switch);
        }
        set_scale(1.0);
        assert_eq!(page_index("tune"), Some(P_TUNE));
        assert_eq!(page_index("Calendar"), Some(P_CALENDAR));
        assert_eq!(page_index("well"), Some(P_WELLBEING));
        assert_eq!(page_index("dock"), Some(1)); // its page before 1.4
        assert_eq!(page_index(""), None);
        assert_eq!(page_index("nope"), None);
        // Every page fits the poke encoding (16 scroll steps each).
        assert!(TIMER_PAGE + PAGES.len() * 16 < TIMER_PAGE + 0x100);
        assert!(card_clickable(Ctl::Flag(0)) && card_clickable(Ctl::Tune("ad_id")) && card_clickable(Ctl::More));
        assert!(!card_clickable(Ctl::Note) && !card_clickable(Ctl::About) && !card_clickable(Ctl::Keys("Space")));
    }

    #[test]
    fn corner_actions_cycle() {
        assert_eq!(next_action("none"), "task_view");
        assert_eq!(next_action("task_view"), "desktop");
        assert_eq!(next_action("clipboard"), "none"); // wraps
        assert_eq!(next_action("bogus"), "task_view"); // unknown starts over
        let mut a = "none";
        for _ in 0..CORNER_ACTIONS.len() {
            a = next_action(a);
        }
        assert_eq!(a, "none");
        assert_eq!(corner_label(3, "none").0, "Off \u{00B7} dock side");
        assert_eq!(corner_label(0, "lock").0, "Lock");
    }
}
