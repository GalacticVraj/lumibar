//! Screen-share safe mode: while a browser shares your whole screen or a window (Google Meet's
//! "Present"), the island holds notifications, the desktop icons hide and the wallpaper becomes
//! one "made for this meeting": the call's topic, your name, today's date and a fitting quote,
//! drawn at the moment sharing starts onto a base picked from the topic's words (marble for
//! client / startup work, a contour map for MBA classes, a network for IEEE / tech; see `Theme`).
//! When sharing stops, everything comes back as it was.
//!
//! The topic: when a call starts the island asks "Presenting in this call?"; a click opens
//! search with "topic " typed (Enter sets it). Ignore it when only attending. Without a topic
//! the Meet tab's own title is used if it has a real name, else "Rock solid. Literally.".
//!
//! Sharing is detected by the browser's own sharing bar ("meet.google.com is sharing your
//! screen."), a top-level window titled with that text. Tab sharing shows only the tab, so it
//! needs nothing. The wallpaper change is not saved to the profile: if LumiBar dies mid-share,
//! the real one is still in the registry, and the next LumiBar (or sign-in) puts it back.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{BOOL, GENERIC_WRITE, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_POINT_2F};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Factory, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_FACTORY_OPTIONS, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
    D2D1_RENDER_TARGET_USAGE_NONE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE, DWRITE_FONT_STYLE_ITALIC, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_LIGHT, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, IWICBitmapFrameEncode, IWICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR, GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad, WICBitmapDitherTypeNone,
    WICBitmapEncoderNoCache, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowTextW, IsWindowVisible, SendNotifyMessageW, SystemParametersInfoW, HWND_BROADCAST, SPI_GETDESKWALLPAPER, SPI_SETDESKWALLPAPER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WM_SETTINGCHANGE};

use super::callview::CallView;
use crate::gfx::rgba;
use crate::island::{self, Activity};
use crate::theme::settings;
use crate::ui;

const KEY: &str = "share-safe";
const ASK_KEY: &str = "share-topic";
const GREEN: windows::UI::Color = rgba(48, 209, 88, 255);
/// The topic belongs to one call: forgotten this long after the call ends.
const TOPIC_KEEP: Duration = Duration::from_secs(120);
/// Don't re-ask when a call flickers (mute / rejoin).
const ASK_EVERY: Duration = Duration::from_secs(30 * 60);
/// How long `leave` waits for the real wallpaper to be back (LumiBar may be about to exit).
const RESTORE_WAIT: Duration = Duration::from_millis(1000);
/// The look of the share wallpaper, picked from the meeting topic's words.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Theme {
    /// Black-gold marble: startup / client work.
    Marble,
    /// Navy contour map: MBA classes, cases, strategy.
    Map,
    /// Constellation network: IEEE, tech, research.
    Network,
}

impl Theme {
    /// The picture it is drawn on: your own file of this name in the data folder, else ours.
    fn base(self) -> (&'static str, &'static [u8]) {
        match self {
            Theme::Marble => ("share-base.jpg", include_bytes!("../../assets/share/marble.jpg")),
            Theme::Map => ("share-base-map.jpg", include_bytes!("../../assets/share/map.jpg")),
            Theme::Network => ("share-base-network.jpg", include_bytes!("../../assets/share/network.jpg")),
        }
    }
    /// (line, author): the big line when there's no topic, the footnote when there is.
    /// Its words and line (custom.json).
    fn custom(self) -> crate::custom::Share {
        let c = crate::custom::get();
        match self {
            Theme::Marble => &c.share_marble,
            Theme::Map => &c.share_map,
            Theme::Network => &c.share_network,
        }
        .clone()
    }
}

/// Topic words -> theme; no topic (or no match) rotates by day so it stays fresh.
fn theme_for(topic: Option<&str>, day_of_year: u32) -> Theme {
    let words: Vec<String> = topic.unwrap_or("").to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_string).collect();
    let has = |t: &Theme| t.custom().words.iter().any(|w| words.contains(&w.trim().to_lowercase()));
    [Theme::Network, Theme::Map, Theme::Marble].into_iter().find(has).unwrap_or([Theme::Marble, Theme::Map, Theme::Network][(day_of_year % 3) as usize])
}

thread_local! {
    static TOPIC: RefCell<Option<String>> = const { RefCell::new(None) };
}
/// Bumped on every enter / leave: a slow wallpaper render that finishes after sharing
/// stopped must not put the share wallpaper back.
static GEN: AtomicU64 = AtomicU64::new(0);

// ───────────────────────────── pure ─────────────────────────────

/// The browser's sharing bar: "<site> is sharing your screen." / "<site> is sharing a window."
fn is_share_bar(title: &str) -> bool {
    let t = title.to_lowercase();
    t.contains(" is sharing your screen") || t.contains(" is sharing a window") || t.contains(" is sharing your entire screen")
}

/// The meeting's name from a Meet window title, if it has a real one (not just "abc-defg-hij").
/// "Meet: Acme ERP Evaluation - Camera and microphone recording - Google Chrome".
fn meeting_name(title: &str) -> Option<String> {
    let parts: Vec<&str> = title
        .split(" - ")
        .filter(|p| {
            let l = p.to_lowercase();
            !(l == "google chrome" || l.starts_with("microsoft") || l.contains("recording") || l.contains("sharing") || l.contains("memory usage") || l.starts_with("audio playing"))
        })
        .collect();
    let joined = parts.join(" - ");
    let rest = joined.strip_prefix("Meet: ").or_else(|| joined.strip_prefix("Meet - ")).or_else(|| joined.strip_prefix("Meet \u{2013} "))?.trim();
    let code = rest.len() == 12 && rest.matches('-').count() == 2 && rest.chars().all(|c| c.is_ascii_lowercase() || c == '-');
    (!rest.is_empty() && !code).then(|| rest.to_string())
}

/// "29 NOV 2026".
fn date_caps(day: u16, month: u16, year: u16) -> String {
    const M: [&str; 12] = ["JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC"];
    format!("{day} {} {year}", M[(month.clamp(1, 12) - 1) as usize])
}

/// Roughly the day of the year (only used to rotate themes day by day).
fn day_of_year(month: u16, day: u16) -> u32 {
    (month.clamp(1, 12) as u32 - 1) * 31 + day as u32
}

/// What goes on the slab. With a topic: PREPARED FOR / topic / NAME · DATE, and the theme's quote
/// low down. Without: the quote is the big line (its author as the footnote).
fn words_for(theme: Theme, topic: Option<String>, name: &str, date: &str) -> Words {
    let name = name.trim().to_uppercase();
    let under = if name.is_empty() { spaced(date) } else { format!("{}   \u{00B7}   {}", spaced(&name), spaced(date)) };
    let own = theme.custom();
    let (line, author) = (own.line, Some(own.by).filter(|b| !b.is_empty()));
    match topic {
        Some(t) => Words {
            over: "Prepared for".into(),
            title: t,
            under,
            foot: match author {
                Some(a) => format!("\u{201C}{line}\u{201D}  \u{2014} {a}"),
                None => line.into(),
            },
        },
        None => Words { over: String::new(), title: line.into(), under, foot: author.map(|a| format!("\u{2014} {a}")).unwrap_or_default() },
    }
}

/// Letter-spaced caps: "ACME" -> "A C M E".
fn spaced(s: &str) -> String {
    s.to_uppercase().chars().map(|c| c.to_string()).collect::<Vec<_>>().join(" ")
}

// ───────────────────────────── windows ─────────────────────────────

/// A Meet call (or its lobby) is the front tab of some browser window. Joined with the mic off,
/// nothing holds the mic, so this is what says "in a call" then.
pub fn meet_window_open() -> bool {
    titles().iter().any(|t| is_meet_tab(t))
}

fn is_meet_tab(t: &str) -> bool {
    ["Meet - ", "Meet: ", "Meet \u{2013} "].iter().any(|p| t.starts_with(p))
}

/// Titles of all visible top-level windows.
fn titles() -> Vec<String> {
    unsafe extern "system" fn each(h: HWND, out: LPARAM) -> BOOL {
        if IsWindowVisible(h).as_bool() {
            let mut buf = [0u16; 256];
            let n = GetWindowTextW(h, &mut buf) as usize;
            if n > 0 {
                (*(out.0 as *mut Vec<String>)).push(String::from_utf16_lossy(&buf[..n]));
            }
        }
        true.into()
    }
    let mut out: Vec<String> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut out as *mut Vec<String> as isize));
    }
    out
}

fn wallpaper() -> String {
    let mut buf = [0u16; 520];
    unsafe {
        let _ = SystemParametersInfoW(SPI_GETDESKWALLPAPER, buf.len() as u32, Some(buf.as_mut_ptr() as _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
    String::from_utf16_lossy(&buf[..n])
}

/// Set for this session only (no SPIF_UPDATEINIFILE). "" = plain background colour. Any thread.
/// Other windows are told without waiting for them (SPIF_SENDCHANGE would wait, also for our own
/// UI thread while that waits in `leave`).
fn apply_wallpaper(path: &str) {
    let w: Vec<u16> = path.encode_utf16().chain([0]).collect();
    unsafe {
        let _ = SystemParametersInfoW(SPI_SETDESKWALLPAPER, 0, Some(w.as_ptr() as _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
        let _ = SendNotifyMessageW(HWND_BROADCAST, WM_SETTINGCHANGE, WPARAM(SPI_SETDESKWALLPAPER.0 as usize), LPARAM(0));
    }
}

/// The share wallpaper we draw.
fn share_paper() -> PathBuf {
    data_dir().join("share-now.jpg")
}

fn is_ours(paper: &str) -> bool {
    paper.eq_ignore_ascii_case(&share_paper().to_string_lossy())
}

/// The wallpaper to put back: the one showing, unless that is ours (LumiBar died mid-share).
/// Then it is the one saved in the profile, which a session-only change never touches.
fn original(showing: String, saved: impl FnOnce() -> String) -> String {
    if is_ours(&showing) { saved() } else { showing }
}

fn saved_wallpaper() -> String {
    match super::tune::reg_read(false, r"Control Panel\Desktop", "WallPaper") {
        super::tune::Saved::Sz(s) if !is_ours(&s) => s,
        _ => String::new(),
    }
}

fn data_dir() -> PathBuf {
    crate::install::data_root("APPDATA").map(PathBuf::from).unwrap_or_default().join(crate::DATA_DIR)
}

// ───────────────────────────── wallpaper render ─────────────────────────────

struct Words {
    over: String,  // small caps above ("PREPARED FOR"), may be empty
    title: String, // the big italic line
    under: String, // small caps below (name · date)
    foot: String,  // small italic line low on the slab (a quote), may be empty
}

/// Draw `words` in gold onto the picture `base` (a JPEG's bytes) and save a JPEG at `out`. Background thread.
unsafe fn render(base: &[u8], out: &Path, words: &Words) -> windows::core::Result<()> {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
    let input = wic.CreateStream()?;
    input.InitializeFromMemory(base)?;
    let dec = wic.CreateDecoderFromStream(&input, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?;
    let conv = wic.CreateFormatConverter()?;
    conv.Initialize(&dec.GetFrame(0)?, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
    let bmp = wic.CreateBitmapFromSource(&conv, WICBitmapCacheOnLoad)?;
    let (mut wpx, mut hpx) = (0u32, 0u32);
    bmp.GetSize(&mut wpx, &mut hpx)?;
    let (w, h) = (wpx as f32, hpx as f32);

    let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, Some(&D2D1_FACTORY_OPTIONS::default()))?;
    let props = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: 96.0,
        dpiY: 96.0,
        usage: D2D1_RENDER_TARGET_USAGE_NONE,
        minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
    };
    let rt = d2d.CreateWicBitmapRenderTarget(&bmp, &props)?;
    let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
    let rgb = |r: u8, g: u8, b: u8, a: f32| D2D1_COLOR_F { r: r as f32 / 255.0, g: g as f32 / 255.0, b: b as f32 / 255.0, a };
    let cream = rt.CreateSolidColorBrush(&rgb(232, 220, 196, 1.0), None)?;
    let gold = rt.CreateSolidColorBrush(&rgb(176, 150, 104, 1.0), None)?;
    let shadow = rt.CreateSolidColorBrush(&rgb(0, 0, 0, 0.85), None)?;
    let faint = rt.CreateSolidColorBrush(&rgb(70, 62, 48, 1.0), None)?;
    // A centred text block of at most `max_w`; returns (layout, height).
    let block = |text: &str, family: &HSTRING, weight: DWRITE_FONT_WEIGHT, style: DWRITE_FONT_STYLE, size: f32, max_w: f32| -> windows::core::Result<(windows::Win32::Graphics::DirectWrite::IDWriteTextLayout, f32)> {
        let fmt = dw.CreateTextFormat(family, None, weight, style, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))?;
        fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        let wide: Vec<u16> = text.encode_utf16().collect();
        let l = dw.CreateTextLayout(&wide, &fmt, max_w, h)?;
        let mut m = DWRITE_TEXT_METRICS::default();
        l.GetMetrics(&mut m)?;
        Ok((l, m.height))
    };
    let serif = HSTRING::from("Georgia");
    let sans = HSTRING::from("Segoe UI");
    let max_w = w * 0.72;
    // Long topics get a smaller size (at most two lines).
    let size = match words.title.chars().count() {
        0..=26 => h * 0.06,
        27..=44 => h * 0.048,
        _ => h * 0.04,
    };
    let (title, th) = block(&words.title, &serif, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_ITALIC, size, max_w)?;
    let cap = h * 0.0165;
    let x = (w - max_w) / 2.0;
    let mid = h * 0.43;
    let mut y = mid - th / 2.0;

    rt.BeginDraw();
    if !words.over.is_empty() {
        let (over, oh) = block(&spaced(&words.over), &sans, DWRITE_FONT_WEIGHT_SEMI_LIGHT, DWRITE_FONT_STYLE_NORMAL, cap, max_w)?;
        rt.DrawTextLayout(D2D_POINT_2F { x, y: y - oh - h * 0.02 }, &over, &gold, D2D1_DRAW_TEXT_OPTIONS_NONE);
    }
    rt.DrawTextLayout(D2D_POINT_2F { x: x + 2.0, y: y + 3.0 }, &title, &shadow, D2D1_DRAW_TEXT_OPTIONS_NONE);
    rt.DrawTextLayout(D2D_POINT_2F { x, y }, &title, &cream, D2D1_DRAW_TEXT_OPTIONS_NONE);
    y += th + h * 0.024;
    rt.DrawLine(D2D_POINT_2F { x: w / 2.0 - h * 0.038, y }, D2D_POINT_2F { x: w / 2.0 + h * 0.038, y }, &gold, 2.0, None);
    let (under, _) = block(&words.under, &sans, DWRITE_FONT_WEIGHT_SEMI_LIGHT, DWRITE_FONT_STYLE_NORMAL, cap, max_w)?;
    rt.DrawTextLayout(D2D_POINT_2F { x, y: y + h * 0.014 }, &under, &gold, D2D1_DRAW_TEXT_OPTIONS_NONE);
    if !words.foot.is_empty() {
        let (foot, _) = block(&words.foot, &serif, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_ITALIC, h * 0.019, max_w)?;
        rt.DrawTextLayout(D2D_POINT_2F { x, y: h * 0.80 }, &foot, &gold, D2D1_DRAW_TEXT_OPTIONS_NONE);
    }
    // The easter egg: tiny, bottom-right, nearly the colour of the stone.
    let egg_fmt = dw.CreateTextFormat(&sans, None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, h * 0.0095, w!("en-us"))?;
    egg_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING)?;
    let egg: Vec<u16> = "if you can read this, the demo is going well".encode_utf16().collect();
    let egg = dw.CreateTextLayout(&egg, &egg_fmt, w * 0.5, h * 0.05)?;
    rt.DrawTextLayout(D2D_POINT_2F { x: w * 0.5 - w * 0.016, y: h - h * 0.032 }, &egg, &faint, D2D1_DRAW_TEXT_OPTIONS_NONE);
    rt.EndDraw(None, None)?;

    // JPEG out (24-bit).
    let stream = wic.CreateStream()?;
    stream.InitializeFromFilename(&HSTRING::from(out.as_os_str()), GENERIC_WRITE.0)?;
    let enc = wic.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())?;
    enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
    let (mut frame, mut bag) = (None, None);
    enc.CreateNewFrame(&mut frame, &mut bag)?;
    let frame: IWICBitmapFrameEncode = frame.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
    frame.Initialize(bag.as_ref())?;
    frame.SetSize(wpx, hpx)?;
    let mut fmt = GUID_WICPixelFormat24bppBGR;
    frame.SetPixelFormat(&mut fmt)?;
    let to24 = wic.CreateFormatConverter()?;
    to24.Initialize(&bmp, &GUID_WICPixelFormat24bppBGR, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
    frame.WriteSource(&to24, std::ptr::null())?;
    frame.Commit()?;
    enc.Commit()?;
    Ok(())
}

/// On your own picture, or on ours when there is none or it can't be read.
unsafe fn render_or(own: Option<&[u8]>, ours: &[u8], out: &Path, words: &Words) -> windows::core::Result<()> {
    match own.map(|b| render(b, out, words)) {
        Some(Ok(())) => return Ok(()),
        Some(Err(e)) => crate::dlog(&format!("share-safe: your picture can't be used {e:?}")),
        None => {}
    }
    render(ours, out, words)
}

// ───────────────────────────── topic ─────────────────────────────

/// From search ("topic …"): this call's share topic. UI thread.
pub fn set_topic(t: String) {
    island::show(Activity {
        key: ASK_KEY.into(),
        priority: 80,
        view: ui::view(CallView::new("Topic", GREEN, &t, "Shown on your wallpaper when you share")),
        expanded: None,
        duration: Some(4.0),
        on_click: None,
    });
    TOPIC.with(|c| *c.borrow_mut() = Some(t));
}

fn ask_topic(meet: Option<String>) {
    let prefill = format!("topic {}", meet.unwrap_or_default());
    island::show(Activity {
        key: ASK_KEY.into(),
        priority: 80,
        view: ui::view(CallView::new("Presenting?", GREEN, "click to set the topic clients see when you share", "Only attending? Ignore this")),
        expanded: None,
        duration: Some(25.0),
        on_click: Some(Rc::new(move || {
            island::hide(ASK_KEY);
            super::search::open_with(&prefill);
        })),
    });
}

// ───────────────────────────── driver ─────────────────────────────

/// Owned by `corners`; fed its 1 s meeting poll.
#[derive(Default)]
pub struct ShareSafe {
    /// Some while safe mode is on: (wallpaper to put back, icons were hidden by us).
    on: Option<(String, bool)>,
    in_call: bool,
    asked: Option<Instant>,
    call_ended: Option<Instant>,
    /// The first tick looked for a share wallpaper left by a LumiBar that died mid-share.
    checked: bool,
}

impl ShareSafe {
    /// `on_call`: a call (not dictation) holds the mic.
    pub fn tick(&mut self, on_call: bool) {
        // Still sharing? Then `leave` puts the real one back.
        if !std::mem::replace(&mut self.checked, true) && is_ours(&wallpaper()) && !titles().iter().any(|t| is_share_bar(t)) {
            std::thread::spawn(|| apply_wallpaper(&saved_wallpaper()));
        }
        if !settings().share_safe {
            self.leave();
            return;
        }
        let wins = titles();
        let meet = || wins.iter().find_map(|t| meeting_name(t));
        // A call starts: ask once whether you're presenting.
        if on_call && !self.in_call {
            self.call_ended = None;
            if self.asked.is_none_or(|t| t.elapsed() >= ASK_EVERY) {
                self.asked = Some(Instant::now());
                ask_topic(meet());
                // and a reminder of the call shortcuts (private card, hidden from share)
                crate::event::post(crate::event::Event::Hotkey(crate::event::Hotkey::MeetKeys));
            }
        }
        if !on_call && self.in_call {
            self.call_ended = Some(Instant::now());
        }
        self.in_call = on_call;
        if self.call_ended.is_some_and(|t| t.elapsed() > TOPIC_KEEP) {
            self.call_ended = None;
            TOPIC.with(|c| c.borrow_mut().take());
        }
        let sharing = wins.iter().any(|t| is_share_bar(t));
        match (sharing, self.on.is_some()) {
            (true, false) => self.enter(meet()),
            (false, true) => self.leave(),
            _ => {}
        }
    }

    fn enter(&mut self, meet: Option<String>) {
        crate::dlog("share-safe: on");
        island::set_quiet_for("share", true); // notifications wait (notify's busy check)
        island::hide(ASK_KEY);
        let paper = original(wallpaper(), saved_wallpaper);
        let gen = GEN.fetch_add(1, Ordering::SeqCst) + 1;
        let topic = TOPIC.with(|c| c.borrow().clone()).or(meet);
        let t = unsafe { GetLocalTime() };
        let theme = theme_for(topic.as_deref(), day_of_year(t.wMonth, t.wDay));
        let words = words_for(theme, topic, &settings().your_name, &date_caps(t.wDay, t.wMonth, t.wYear));
        crate::dlog(&format!("share-safe: {theme:?} \"{}\"", words.title));
        std::thread::spawn(move || {
            let ((name, ours), out) = (theme.base(), share_paper());
            let own = std::fs::read(data_dir().join(name)).ok();
            if let Err(e) = unsafe { render_or(own.as_deref(), ours, &out, &words) } {
                crate::dlog(&format!("share-safe: render failed {e:?}"));
                return; // your wallpaper stays
            }
            // Still the same share? (it may have stopped while drawing)
            if GEN.load(Ordering::SeqCst) == gen {
                apply_wallpaper(&out.to_string_lossy());
            }
        });
        let icons = !super::fun::icons_hidden_by_user();
        if icons {
            super::fun::show_desktop_icons(false);
        }
        self.on = Some((paper, icons));
        island::show(Activity {
            key: KEY.into(),
            priority: 80,
            view: ui::view(CallView::new("Sharing", GREEN, "notifications held, desktop dressed up", "Screen-share safe mode")),
            expanded: None,
            duration: Some(4.0),
            on_click: Some(Rc::new(|| island::hide(KEY))),
        });
    }

    /// Put back exactly what `enter` changed.
    pub fn leave(&mut self) {
        let Some((paper, icons)) = self.on.take() else { return };
        crate::dlog("share-safe: off");
        GEN.fetch_add(1, Ordering::SeqCst);
        // Not ours any more (never drawn, or you picked another one meanwhile): leave it.
        if is_ours(&wallpaper()) {
            // ponytail: one path for every monitor; different pictures per monitor come back at the
            // next sign-in. IDesktopWallpaper could restore each, if that is ever asked for.
            let (done, wait) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                apply_wallpaper(&paper); // "" (Spotlight / solid colour) stays plain, as before
                let _ = done.send(());
            });
            // On quit the process ends right after this: give it a moment, never a hang.
            let _ = wait.recv_timeout(RESTORE_WAIT);
        }
        if icons {
            super::fun::show_desktop_icons(true);
        }
        island::set_quiet_for("share", false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spots_the_browser_sharing_bar() {
        assert!(is_share_bar("meet.google.com is sharing your screen."));
        assert!(is_share_bar("meet.google.com is sharing a window."));
        assert!(!is_share_bar("Google Meet - Acme ERP Evaluation"));
        assert!(!is_share_bar("Screen sharing tips - YouTube")); // a page about sharing is not a share
    }

    #[test]
    fn meeting_name_from_the_tab() {
        assert_eq!(meeting_name("Meet: Acme ERP Evaluation - Camera and microphone recording - Google Chrome").as_deref(), Some("Acme ERP Evaluation"));
        assert_eq!(meeting_name("Meet - Q3 review - Google Chrome").as_deref(), Some("Q3 review"));
        assert_eq!(meeting_name("Meet - abc-defg-hij - Google Chrome"), None); // just a code
        assert_eq!(meeting_name("YouTube - Google Chrome"), None);
        assert!(is_meet_tab("Meet - Meeting with Priya - Google Chrome"));
        assert!(is_meet_tab("Meet - abc-defg-hij - Google Chrome"));
        assert!(!is_meet_tab("Google Meet - Google Chrome")); // the home page is not a call
    }

    /// Renders a sample next to the base: `cargo test render_sample -- --ignored`, then look at it.
    #[test]
    #[ignore]
    fn render_sample() {
        for (theme, topic) in [(Theme::Marble, Some("ERP Demo for Acme")), (Theme::Map, Some("Marketing Case: Acme")), (Theme::Network, None)] {
            let out = std::env::temp_dir().join(format!("share-sample-{theme:?}.jpg"));
            let words = words_for(theme, topic.map(str::to_string), "Priya", "29 NOV 2026");
            unsafe { render(theme.base().1, &out, &words) }.unwrap();
            println!("sample: {}", out.display());
        }
    }

    #[test]
    fn a_broken_picture_of_yours_falls_back_to_ours() {
        let out = std::env::temp_dir().join(format!("lumi-share-{}.jpg", std::process::id()));
        let words = words_for(Theme::Marble, None, "Priya", "29 NOV 2026");
        unsafe { render_or(Some(b"not a picture"), Theme::Marble.base().1, &out, &words) }.unwrap();
        assert!(std::fs::read(&out).unwrap().starts_with(&[0xFF, 0xD8, 0xFF]));
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn share_wallpapers_ship_with_the_app() {
        for t in [Theme::Marble, Theme::Map, Theme::Network] {
            assert!(t.base().1.starts_with(&[0xFF, 0xD8, 0xFF]), "{t:?} is a JPEG");
        }
    }

    #[test]
    fn our_own_wallpaper_is_never_the_original() {
        let saved = || r"C:\saved.jpg".to_string();
        assert_eq!(original(r"D:\beach.jpg".into(), saved), r"D:\beach.jpg");
        assert_eq!(original(String::new(), saved), ""); // a plain colour stays plain
        assert_eq!(original(share_paper().to_string_lossy().to_ascii_uppercase(), saved), r"C:\saved.jpg");
    }

    #[test]
    fn theme_from_topic() {
        assert_eq!(theme_for(Some("ERP Demo for Acme"), 1), Theme::Marble);
        assert_eq!(theme_for(Some("Marketing case discussion"), 1), Theme::Map);
        assert_eq!(theme_for(Some("IEEE branch meet"), 1), Theme::Network);
        assert_eq!(theme_for(Some("AI workshop for clients"), 1), Theme::Network); // tech wins
        assert_eq!(theme_for(None, 3), Theme::Marble);
        assert_eq!(theme_for(None, 4), Theme::Map);
        assert_eq!(theme_for(Some("Catch-up"), 5), Theme::Network); // no match: rotates
        let w = words_for(Theme::Map, Some("Q3 review".into()), "Priya", "29 NOV 2026");
        assert_eq!((w.over.as_str(), w.title.as_str()), ("Prepared for", "Q3 review"));
        assert!(w.foot.contains("Michael Porter"));
        let w = words_for(Theme::Marble, None, "", "29 NOV 2026");
        assert_eq!((w.title.as_str(), w.foot.as_str(), w.under.as_str()), ("Rock solid. Literally.", "", "2 9   N O V   2 0 2 6"));
    }

    #[test]
    fn wallpaper_words() {
        assert_eq!(date_caps(29, 11, 2026), "29 NOV 2026");
        assert_eq!(spaced("Priya"), "P R I Y A");
    }
}
