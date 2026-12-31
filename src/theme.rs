//! Theme engine: persisted user settings, five curated presets, and the derived palette
//! every surface reads from. Wallpaper-aware: the glass tint leans slightly toward the
//! average wallpaper color so the dock feels like it belongs on the desktop.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use windows::UI::Color;

use crate::gfx::{mix, rgba, with_alpha};

pub const PRESETS: [&str; 10] = ["Vision Glass", "Apple Frost", "Fluent Pro", "Pure Dark", "Pure Light", "Midnight", "Plum", "Forest", "Rose", "Sand"];

/// A saved set of apps and where their windows were.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Workspace {
    pub name: String,
    pub apps: Vec<WorkspaceApp>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct WorkspaceApp {
    /// What to launch if the app isn't running (shortcut / exe / shell:AppsFolder\\AUMID).
    pub target: String,
    /// Lower-cased exe path and AUMID, to recognise an already-running window.
    pub exe: String,
    pub aumid: Option<String>,
    /// Window frame in screen px (left, top, width, height) and whether it was maximized.
    pub rect: (i32, i32, i32, i32),
    pub maximized: bool,
    /// A browser window's page when saved ("https://chatgpt.com/c/…"): reopened in its own window.
    pub url: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub preset: String,
    /// 0..1 — 0 disables the backdrop blur entirely.
    pub blur: f64,
    /// 0..1 — how much of the backdrop shows through the tint.
    pub transparency: f64,
    /// Corner radius of sheets (DIP). The dock is always a pill.
    pub radius: f64,
    /// Dock icon size (DIP).
    pub icon_size: f64,
    /// Peak magnification factor (1 = off).
    pub magnification: f64,
    /// Animation speed multiplier.
    pub animation_speed: f64,
    /// 0..1 shadow strength.
    pub shadows: f64,
    /// "#RRGGBB", "system" (Windows' own) or "wallpaper" (its main color).
    pub accent: String,
    /// Gap between dock icons (DIP).
    pub spacing: f64,
    pub hide_taskbar: bool,
    pub reserve_space: bool,
    pub replace_alt_tab: bool,
    pub replace_task_view: bool,
    pub gestures: bool,
    pub window_animations: bool,
    /// Launch LumiBar automatically at sign-in.
    pub start_with_windows: bool,
    /// Saved app layouts (restored with one click / from search).
    pub workspaces: Vec<Workspace>,
    pub pinned: Vec<String>,
    pub first_run_done: bool,
    /// The version Set up last opened for ("1.4").
    pub seen_version: String,
    /// Set up's "How do you use this PC?": 0 everything, 1 study, 2 work, 3 calm.
    pub use_for: u32,
    /// Hot corners on/off, and what each does (TL, TR, BL, BR): "task_view" | "desktop" | "focus" | "none".
    pub hot_corners: bool,
    pub corners: [String; 4],
    /// Warn when a background app keeps draining the battery.
    pub drain_guard: bool,
    /// 20-20-20 eye-care nudges.
    pub eye_breaks: bool,
    /// Every hour of screen time, a nudge to drink water; counts the day's glasses.
    pub water_reminder: bool,
    /// Remind to unplug at 80% / 100% while charging.
    pub battery_guard: bool,
    /// Lower other apps' sound while a microphone is live (calls, dictation).
    pub auto_duck: bool,
    /// Expand typed abbreviations (;mail …) anywhere.
    pub snippets: bool,
    /// A small action pill (Search, Translate, Define, …) over text you select anywhere.
    pub selection_actions: bool,
    /// Show other apps' Windows notifications in the island.
    pub mirror_notifications: bool,
    /// Heads-up in the island before calendar events.
    pub meeting_reminders: bool,
    /// How many minutes before an event the heads-up shows (5 / 10 / 15).
    pub reminder_minutes: u32,
    /// ICS subscription links (secrets: never log or show them in full).
    pub calendars: Vec<String>,
    /// Island nudge when disk space or memory runs low (Clean up).
    pub cleanup_alerts: bool,
    /// Claude Code status in the island (needs the `LumiBar --claude` hooks).
    pub claude_status: bool,
    /// Pause playing media when Claude needs you.
    pub claude_pause_media: bool,
    /// Plain Print Screen opens the capture overlay through LumiBar (one press, one selection).
    pub prtsc_capture: bool,
    /// A study tab in front for 2 min (and no focus running): offer a Focus session.
    pub study_offer: bool,
    /// From midnight to 5 AM the screen stays grayscale (skippable per night).
    pub wind_down: bool,
    /// After 7 days without a restart, one nudge at a quiet moment.
    pub restart_nudge: bool,
    /// Wind-down starts at this hour (22, 23, 0 or 1) and lasts until 5 AM.
    pub wind_down_hour: u32,
    /// Restart reminder after this many days up.
    pub restart_days: u32,
    /// The screenshot popup's timed delete, in minutes.
    pub shot_delete_min: u32,
    // ── Added for the new Settings board (defaults keep the old fixed behaviour) ──
    /// Minutes of screen time between eye breaks.
    pub eye_interval_min: u32,
    /// How long an eye break lasts, in seconds.
    pub eye_break_secs: u32,
    /// Turn the whole screen grayscale while an eye break runs.
    pub eye_gray: bool,
    /// Battery care: remind to unplug at this charge (percent).
    pub battery_limit: u32,
    /// Meetings: music volume while the mic is live (percent of normal).
    pub duck_level: u32,
    /// What happens when Claude needs you: "pause" (chime + pause media), "chime", "silent".
    pub claude_ask: String,
    /// When island notifications wait: "busy" (while you're busy) or "never".
    pub notify_hold: String,
    /// Quiet: hold every notification in the island until switched off.
    pub quiet: bool,
    /// Hot corners: how long the pointer must rest before a corner fires (ms).
    pub corners_delay_ms: u32,
    /// Hot corners: ignore corners while a fullscreen app is in front.
    pub corners_skip_fullscreen: bool,
    /// App guard: flag an idle app using more than this much memory (GB).
    pub guard_threshold_gb: f64,
    /// Selection pill actions: "all" (Search, Define, Copy, Phone) or "min" (Search, Copy).
    pub selection_mode: String,
    /// Fun: magic words typed anywhere (party, snow, quake, gravity, lumitrap).
    pub fun_magic: bool,
    /// Fun: a little moment when you open the lid and sign in.
    pub fun_wake: bool,
    /// Fun: balloons on your birthday, good luck on exam mornings.
    pub fun_days: bool,
    /// Fun: a glowing intro with a chime when LumiBar starts with Windows.
    pub fun_intro: bool,
    /// What the startup greeting calls you ("Good Morning, <name>"); empty = no name.
    pub your_name: String,
    /// Your own words for the startup greeting, taking turns with "Good Morning"; empty = none.
    pub greeting: String,
    /// "YYYY-MM-DD" or "MM-DD"; empty = no birthday surprise.
    pub birthday: String,
    /// The island capsule warms to amber / red while the CPU runs hot, and names the culprit.
    pub heat_glow: bool,
    /// Put a saved Wi-Fi place's setup back when connecting to that network.
    pub places_on: bool,
    /// Saved Wi-Fi places (Settings > System > Remember this Wi-Fi).
    pub places: Vec<Place>,
    /// Once a day after 7 AM: the island walks through three business headlines.
    pub news_brief: bool,
    /// On a call, nudge when you've talked most of it.
    pub talk_meter: bool,
    /// While a browser shares your screen: hold notifications, plain wallpaper, hide desktop icons.
    pub share_safe: bool,
    /// Low battery and not charging when a Meet page or call is up: "plug in before the call".
    pub call_battery: bool,
    /// Lumi Files' window, where it was last closed: x, y, width, height (physical px).
    pub files_rect: Option<[i32; 4]>,
    /// Folders, drives, This PC, Win+E and the dock's Explorer icon open Lumi Files.
    pub files_takeover: bool,
    /// The programs that come with LumiBar (plugins::companions): Orbit's Alt+Q ring, and
    /// Obsidot, the desktop clock (off until asked for: it puts something on the desktop).
    pub orbit: bool,
    pub obsidot: bool,
    /// The glass leans toward the wallpaper's color, and toward the light of the hour.
    pub wall_tint: bool,
    pub hour_tint: bool,
    /// The dock's corners: 0 = square, 1 = a full capsule.
    pub dock_round: f64,
    /// Dip between the dock and the bottom of the screen.
    pub dock_gap: f64,
    /// The mark under an open app: "dot", "line" or "none".
    pub dock_mark: String,
    /// Modules switched off (names from plugins::OPTIONAL); applied at the next start.
    pub modules_off: Vec<String>,
}

/// How the PC was set up on one Wi-Fi network. `None` = leave that alone.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Place {
    pub ssid: String,
    /// Windows power mode: 0 Efficiency, 1 Balanced, 2 Performance.
    pub power: Option<usize>,
    /// Speaker volume in percent (0 = muted).
    pub volume: Option<u32>,
    /// Hold notifications (Settings.quiet).
    pub quiet: bool,
}

impl Default for Settings {
    fn default() -> Self {
        let mut s = Settings {
            preset: PRESETS[0].into(),
            blur: 1.0,
            transparency: 0.55,
            radius: 26.0,
            icon_size: 48.0,
            magnification: 1.7,
            animation_speed: 1.0,
            shadows: 0.65,
            accent: "#8AB4FF".into(),
            spacing: 8.0,
            hide_taskbar: true,
            reserve_space: false, // windows use the full screen; the dock collapses to a handle over them
            replace_alt_tab: true,
            replace_task_view: true,
            gestures: true,
            window_animations: true,
            start_with_windows: true,
            workspaces: Vec::new(),
            pinned: Vec::new(),
            first_run_done: false,
            seen_version: String::new(),
            use_for: 0,
            hot_corners: true,
            corners: ["task_view".into(), "desktop".into(), "focus".into(), "none".into()],
            drain_guard: true,
            eye_breaks: true,
            water_reminder: true,
            battery_guard: true,
            auto_duck: true,
            snippets: true,
            selection_actions: true,
            mirror_notifications: true,
            meeting_reminders: true,
            reminder_minutes: 5,
            calendars: Vec::new(),
            cleanup_alerts: true,
            claude_status: true,
            claude_pause_media: true,
            prtsc_capture: true,
            study_offer: false,
            wind_down: false,
            restart_nudge: true,
            wind_down_hour: 0,
            restart_days: 7,
            shot_delete_min: 10,
            eye_interval_min: 20,
            eye_break_secs: 20,
            eye_gray: true,
            battery_limit: 80,
            duck_level: 30,
            claude_ask: "pause".into(),
            notify_hold: "busy".into(),
            quiet: false,
            corners_delay_ms: 300,
            corners_skip_fullscreen: true,
            guard_threshold_gb: 2.0,
            selection_mode: "all".into(),
            fun_magic: true,
            fun_wake: true,
            fun_days: true,
            fun_intro: true,
            your_name: String::new(),
            greeting: String::new(),
            birthday: String::new(),
            heat_glow: true,
            places_on: true,
            places: Vec::new(),
            modules_off: Vec::new(),
            news_brief: true,
            talk_meter: true,
            share_safe: true,
            call_battery: true,
            files_rect: None,
            files_takeover: true,
            orbit: true,
            obsidot: false,
            wall_tint: true,
            hour_tint: true,
            dock_round: 1.0,
            dock_gap: 10.0,
            dock_mark: "dot".into(),
        };
        apply_preset(&mut s, PRESETS[0]);
        s
    }
}

/// Load a preset's look onto settings (keeps behavior settings and pins).
pub fn apply_preset(s: &mut Settings, name: &str) {
    s.preset = name.to_string();
    let (blur, tr, rad, sh, acc) = match name {
        "Apple Frost" => (1.0, 0.62, 22.0, 0.45, "#0A84FF"),
        "Fluent Pro" => (1.0, 0.40, 12.0, 0.55, "system"),
        "Pure Dark" => (0.0, 0.06, 24.0, 0.8, "#E6E6EA"),
        "Pure Light" => (0.0, 0.04, 24.0, 0.35, "#1C1C1E"),
        "Midnight" => (1.0, 0.42, 26.0, 0.7, "#7C9CFF"),
        "Plum" => (1.0, 0.42, 26.0, 0.65, "#E08CFF"),
        "Forest" => (1.0, 0.42, 22.0, 0.65, "#5FD6A0"),
        "Rose" => (1.0, 0.45, 26.0, 0.4, "#E0457B"),
        "Sand" => (1.0, 0.45, 20.0, 0.4, "#B9731F"),
        _ => (1.0, 0.55, 26.0, 0.65, "#8AB4FF"),
    };
    s.blur = blur;
    s.transparency = tr;
    s.radius = rad;
    s.shadows = sh;
    s.accent = acc.to_string();
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mark {
    Dot,
    Line,
    Off,
}

/// Everything a surface needs to paint itself.
#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub dark: bool,
    /// Glass tint over the backdrop (dock pill).
    pub fill: Color,
    /// Slightly denser tint for sheets (more text on them).
    pub fill_strong: Color,
    /// Inner capsules, tiles, buttons at rest.
    pub inner: Color,
    pub inner_hover: Color,
    /// Specular rim (top → bottom).
    pub rim_top: Color,
    pub rim_bottom: Color,
    pub text: Color,
    pub subtext: Color,
    pub accent: Color,
    /// Text drawn on top of the accent color.
    pub on_accent: Color,
    pub shadow: f64,
    /// The dock: its corners (0..1), its distance from the edge (dip), its open-app mark.
    pub round: f64,
    pub gap: f64,
    pub mark: Mark,
    pub backdrop: bool,
    /// How strongly the blurred backdrop shows (0 = crisp see-through, 1 = fully frosted).
    pub blur: f64,
    /// Background dim for full-screen overlays (task view, switcher).
    pub dim: Color,
}

thread_local! {
    static SETTINGS: RefCell<Settings> = RefCell::new(load());
    static PALETTE: Cell<Option<Palette>> = const { Cell::new(None) };
    static WALL: Cell<Option<Color>> = const { Cell::new(None) };
    static WALL_KEY: RefCell<Option<(String, Option<std::time::SystemTime>)>> = const { RefCell::new(None) };
}

fn path() -> PathBuf {
    let base = crate::install::data_root("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join(crate::DATA_DIR).join("settings.json")
}

fn load() -> Settings {
    let p = path();
    if !p.exists() {
        return Settings::default();
    }
    // Something (a backup, an antivirus) may hold the file for a moment at sign-in.
    let text = (0..10).find_map(|i| {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        std::fs::read(&p).ok()
    });
    let text = String::from_utf8_lossy(&text.unwrap_or_default()).into_owned();
    let (s, clean) = parse(&text);
    if !clean {
        // The next save replaces the file: keep what couldn't be read.
        let _ = std::fs::copy(&p, p.with_file_name("settings.bad.json"));
    }
    s
}

/// Settings from JSON, and whether all of it was understood. A field with a bad value falls
/// back to its default alone; the others are kept.
fn parse(text: &str) -> (Settings, bool) {
    let text = text.trim_start_matches('\u{feff}');
    if let Ok(s) = serde_json::from_str(text) {
        return (s, true);
    }
    let Ok(serde_json::Value::Object(fields)) = serde_json::from_str(text) else { return (Settings::default(), false) };
    let mut good = serde_json::Map::new();
    for (k, v) in fields {
        let one = serde_json::Map::from_iter([(k.clone(), v.clone())]);
        if serde_json::from_value::<Settings>(one.into()).is_ok() {
            good.insert(k, v);
        }
    }
    (serde_json::from_value(good.into()).unwrap_or_default(), false)
}

#[cfg(test)]
mod load_tests {
    #[test]
    fn one_bad_field_does_not_lose_the_rest() {
        let (s, clean) = super::parse("\u{feff}{\"icon_size\": 60, \"first_run_done\": true}");
        assert!(clean && s.icon_size == 60.0 && s.first_run_done);
        let (s, clean) = super::parse(r#"{"icon_size": "big", "pinned": ["a.lnk"], "first_run_done": true}"#);
        assert!(!clean && s.icon_size == 48.0 && s.pinned == ["a.lnk"] && s.first_run_done);
        assert!(!super::parse("{\"icon_size\": 6").1);
    }
}

/// Replace `path` with `data` in one step: a crash or power cut leaves the old file or the new
/// one, never half of it.
pub fn write_atomic(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)
}

fn save(s: &Settings) {
    if let Ok(j) = serde_json::to_string_pretty(s) {
        let _ = write_atomic(&path(), j.as_bytes());
    }
}

pub fn settings() -> Settings {
    SETTINGS.with(|s| s.borrow().clone())
}

/// Mutate settings, persist, recompute palette and notify everyone (ThemeChanged).
pub fn update(f: impl FnOnce(&mut Settings)) {
    let changed = SETTINGS.with(|s| {
        let mut s = s.borrow_mut();
        let before = s.clone();
        f(&mut s);
        let changed = *s != before;
        if changed {
            save(&s);
        }
        changed
    });
    if changed {
        PALETTE.with(|p| p.set(None));
        crate::motion::set_speed(settings().animation_speed);
        crate::event::post(crate::event::Event::ThemeChanged);
    }
}

fn local_hour() -> u32 {
    unsafe { windows::Win32::System::SystemInformation::GetLocalTime() }.wHour as u32
}

/// Morning 5–10, day 11–16, evening 17–19, night.
fn bucket(h: u32) -> u32 {
    match h {
        5..=10 => 0,
        11..=16 => 1,
        17..=19 => 2,
        _ => 3,
    }
}

/// The colour the hour lends the dock's and island's glass, and how much.
fn hour_light(h: u32) -> Option<(Color, f64)> {
    match bucket(h) {
        0 => Some((rgba(255, 186, 100, 255), 0.08)),
        2 => Some((rgba(255, 112, 67, 255), 0.10)),
        3 => Some((rgba(88, 96, 255, 255), 0.10)),
        _ => None,
    }
}

thread_local! {
    /// The hour's light the palette was made with (so a new part of the day can redo it).
    static HOUR_LIGHT: Cell<u32> = const { Cell::new(u32::MAX) };
}

/// Once a minute: a new part of the day re-tints the glass.
pub fn refresh_hour() {
    let h = local_hour();
    let now = hour_light(h).map(|(_, k)| (k * 100.0) as u8).unwrap_or(0) as u32 + 1000 * bucket(h);
    if HOUR_LIGHT.with(|l| l.get()) != now && HOUR_LIGHT.with(|l| l.get()) != u32::MAX {
        PALETTE.with(|p| p.set(None));
        crate::event::post(crate::event::Event::ThemeChanged);
    }
}

/// The wallpaper's average color, once sampled.
pub fn wallpaper_color() -> Option<Color> {
    WALL.with(|w| w.get())
}

pub fn palette() -> Palette {
    if let Some(p) = PALETTE.with(|p| p.get()) {
        return p;
    }
    let p = compute(&settings());
    PALETTE.with(|c| c.set(Some(p)));
    p
}

pub fn parse_hex(s: &str) -> Option<Color> {
    let h = s.trim().trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some(rgba((v >> 16) as u8, (v >> 8) as u8, v as u8, 255))
}

/// The color an `accent` setting stands for.
pub fn accent_color(a: &str) -> Color {
    match (a, wallpaper_color()) {
        ("wallpaper", Some(w)) => crate::gfx::vivid(w),
        ("system" | "wallpaper", _) => system_accent(),
        _ => parse_hex(a).unwrap_or(rgba(0x8A, 0xB4, 0xFF, 255)),
    }
}

pub fn hue_of(c: Color) -> f64 {
    let (r, g, b) = (c.R as f64, c.G as f64, c.B as f64);
    let (hi, lo) = (r.max(g).max(b), r.min(g).min(b));
    let d = (hi - lo).max(1.0);
    let h = if hi == r { (g - b) / d } else if hi == g { (b - r) / d + 2.0 } else { (r - g) / d + 4.0 };
    (h * 60.0).rem_euclid(360.0)
}

/// A bright, soft color of this hue (0..360), good as an accent.
pub fn from_hue(h: f64) -> Color {
    let ch = |n: f64| {
        let k = (n + h / 60.0).rem_euclid(6.0);
        ((1.0 - 0.62 * k.min(4.0 - k).clamp(0.0, 1.0)) * 255.0).round() as u8
    };
    rgba(ch(5.0), ch(3.0), ch(1.0), 255)
}

pub fn system_accent() -> Color {
    use windows::UI::ViewManagement::{UIColorType, UISettings};
    UISettings::new().and_then(|u| u.GetColorValue(UIColorType::AccentLight1)).unwrap_or(rgba(0x60, 0xCD, 0xFF, 255))
}

fn luminance(c: Color) -> f64 {
    (0.2126 * c.R as f64 + 0.7152 * c.G as f64 + 0.0722 * c.B as f64) / 255.0
}

fn compute(s: &Settings) -> Palette {
    let dark = !matches!(s.preset.as_str(), "Apple Frost" | "Pure Light" | "Rose" | "Sand");
    let base = match s.preset.as_str() {
        "Apple Frost" => rgba(246, 246, 250, 255),
        "Pure Light" => rgba(252, 252, 253, 255),
        "Pure Dark" => rgba(14, 14, 16, 255),
        "Fluent Pro" => rgba(32, 32, 36, 255),
        "Midnight" => rgba(14, 20, 48, 255),
        "Plum" => rgba(46, 22, 56, 255),
        "Forest" => rgba(14, 38, 32, 255),
        "Rose" => rgba(255, 234, 241, 255),
        "Sand" => rgba(252, 243, 226, 255),
        _ => rgba(28, 30, 38, 255),
    };
    // Wallpaper awareness: lean 12% toward the wallpaper hue (glass presets only).
    let base = match (WALL.with(|w| w.get()), s.wall_tint && s.blur > 0.0) {
        (Some(w), true) => mix(base, w, if dark { 0.12 } else { 0.08 }),
        _ => base,
    };
    // The hour's light on the glass: gold mornings, warm evenings, indigo nights.
    let hour = local_hour();
    HOUR_LIGHT.with(|h| h.set(hour_light(hour).map(|(_, k)| (k * 100.0) as u8).unwrap_or(0) as u32 + 1000 * bucket(hour)));
    let base = match (hour_light(hour), s.hour_tint && s.blur > 0.0) {
        (Some((c, k)), true) => mix(base, c, if dark { k } else { k * 0.6 }),
        _ => base,
    };
    let opacity = 1.0 - s.transparency.clamp(0.0, 0.95);
    let accent = accent_color(&s.accent);
    let on_accent = if luminance(accent) > 0.6 { rgba(10, 10, 12, 255) } else { rgba(255, 255, 255, 255) };
    let (text, subtext, inner, inner_hover, rim_top, rim_bottom) = if dark {
        (
            rgba(255, 255, 255, 245),
            rgba(235, 235, 245, 165),
            rgba(255, 255, 255, 22),
            rgba(255, 255, 255, 40),
            rgba(255, 255, 255, 70),
            rgba(255, 255, 255, 12),
        )
    } else {
        (
            rgba(18, 18, 22, 240),
            rgba(40, 40, 50, 200),
            rgba(0, 0, 0, 14),
            rgba(0, 0, 0, 26),
            rgba(255, 255, 255, 200),
            rgba(255, 255, 255, 60),
        )
    };
    Palette {
        dark,
        fill: with_alpha(base, opacity),
        // Text sheets stay readable however transparent the dock is set.
        fill_strong: with_alpha(base, (opacity + 0.18).clamp(0.72, 0.97)),
        inner,
        inner_hover,
        rim_top,
        rim_bottom,
        text,
        subtext,
        accent,
        on_accent,
        shadow: s.shadows,
        round: s.dock_round.clamp(0.0, 1.0),
        gap: s.dock_gap.clamp(0.0, 40.0),
        mark: match s.dock_mark.as_str() {
            "line" => Mark::Line,
            "none" => Mark::Off,
            _ => Mark::Dot,
        },
        backdrop: s.blur > 0.0,
        blur: s.blur.clamp(0.0, 1.0),
        dim: if dark { rgba(0, 0, 0, 120) } else { rgba(20, 20, 30, 70) },
    }
}

/// Sample the wallpaper's average color (bottom-center band, where the dock lives).
/// Returns true if the wallpaper tint changed.
pub fn refresh_wallpaper() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETDESKWALLPAPER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS};
    let mut buf = [0u16; 520];
    let ok = unsafe { SystemParametersInfoW(SPI_GETDESKWALLPAPER, buf.len() as u32, Some(buf.as_mut_ptr() as _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)) };
    let path = String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)]);
    // Display/work-area notifications are frequent; only re-sample when the file changed.
    let stamp = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
    let key = (path.clone(), stamp);
    if WALL_KEY.with(|k| k.borrow().as_ref() == Some(&key)) {
        return false;
    }
    WALL_KEY.with(|k| *k.borrow_mut() = Some(key));
    let color = if ok.is_ok() && !path.is_empty() { crate::gfx::average_color_of_file(&path) } else { None };
    let changed = WALL.with(|w| w.replace(color)) != color;
    if changed {
        PALETTE.with(|p| p.set(None));
    }
    changed
}

pub fn init() {
    crate::motion::set_speed(settings().animation_speed);
    refresh_wallpaper();
}

#[cfg(test)]
mod hour_tests {
    use super::*;

    #[test]
    fn any_hue_makes_an_accent_and_back() {
        assert_eq!(from_hue(0.0), rgba(255, 97, 97, 255));
        for h in [5.0, 60.0, 128.0, 215.0, 300.0, 350.0] {
            assert!((hue_of(from_hue(h)) - h).abs() < 1.0, "{h}: {}", hue_of(from_hue(h)));
        }
    }

    #[test]
    fn every_look_is_its_own() {
        for (i, a) in PRESETS.iter().enumerate() {
            let mut s = Settings::default();
            apply_preset(&mut s, a);
            assert!(i == 0 || s != Settings::default());
            let p = compute(&s);
            let l = |c: Color| 0.2126 * c.R as f64 + 0.7152 * c.G as f64 + 0.0722 * c.B as f64;
            assert!((l(p.fill_strong) - l(p.text)).abs() > 120.0, "{a}: text reads on the glass");
            assert!(parse_hex(&s.accent).is_some() || s.accent == "system");
        }
    }

    #[test]
    fn the_glass_takes_the_hours_light() {
        assert!(hour_light(7).is_some_and(|(c, _)| c.R > c.B), "a gold morning");
        assert!(hour_light(13).is_none(), "plain by day");
        assert!(hour_light(18).is_some_and(|(c, _)| c.R > c.G && c.G > 0), "a warm evening");
        assert!(hour_light(23).is_some_and(|(c, _)| c.B > c.R), "an indigo night");
        assert!(hour_light(2).is_some_and(|(c, _)| c.B > c.R));
        assert_eq!(bucket(4), 3);
        assert_eq!(bucket(5), 0);
    }
}
