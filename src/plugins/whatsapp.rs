//! WhatsApp in LumiBar. LumiBar keeps its own WhatsApp Web running in the background (linked
//! once with a QR code, like any browser), so messages reach the island whether or not a
//! browser tab is open:
//! - one pill keeps the count ("WhatsApp · 3 new · Mom, Raj") until you look;
//! - resting on it (or clicking) unfolds the latest messages, each with Reply;
//! - Reply (or Win+Shift+W) opens a compact WhatsApp window on that chat, cursor in the box;
//! - during a call messages wait quietly; when it ends, one summary.
//!
//! Off, or not linked yet: WhatsApp Web's own notifications from a browser tab feed the same
//! pill (and Reply opens that tab). The page script (assets/whatsapp/inject.js) only reports
//! messages and state and opens a chat; it never sends anything by itself.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use webview2_com::{CreateCoreWebView2ControllerCompletedHandler, NavigationCompletedEventHandler, NavigationStartingEventHandler, NewWindowRequestedEventHandler, PermissionRequestedEventHandler, ProcessFailedEventHandler, WebMessageReceivedEventHandler};
use windows::core::{w, Error, HSTRING, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::{ContainerVisual, Visual};

use super::notify::{self, Icon};
use super::webview::{self, *};
use super::Plugin;
use crate::event::{self, Btn, Event, Hotkey, MouseEv, MouseKind};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::theme::{palette, settings};
use crate::ui::{Fill, Img, Label, View, ViewRc};
use crate::win;

const URL: &str = "https://web.whatsapp.com/";
const SCRIPT: &str = include_str!("../../assets/whatsapp/inject.js");
const CLASS: windows::core::PCWSTR = w!("LumiWhatsAppWindow");
/// Start WhatsApp this long after LumiBar starts (the desktop settles first).
const TIMER_START: usize = 0xA7A1;
/// During a call: check every 3 s whether it ended, then show what came in.
const TIMER_CALL: usize = 0xA7A2;
/// Not linked a while after starting: offer to link, once per run.
const TIMER_LINK: usize = 0xA7A3;
/// Reminders to reply: checked every 30 s while any are waiting.
const TIMER_REMIND: usize = 0xA7A4;
/// Sending files: if the chat's message box hasn't said it's ready by then, say how to paste.
const TIMER_PASTE: usize = 0xA7A5;
/// Show the peek now with sample messages (`LumiBar --whatsapp-demo`, via win::poke).
pub const TIMER_DEMO: usize = 0xA7A6;
/// "Later": the reminder comes back after this long.
const LATER_S: u64 = 3600;
const WA_GREEN: windows::UI::Color = rgba(37, 211, 102, 255);

#[derive(Clone, Debug, PartialEq)]
struct Msg {
    chat: String,
    text: String,
}

thread_local! {
    static HWND_: Cell<isize> = const { Cell::new(0) };
    static CTL: RefCell<Option<ICoreWebView2Controller>> = const { RefCell::new(None) };
    static CREATING: Cell<bool> = const { Cell::new(false) };
    /// The page didn't load (offline).
    static FAILED: Cell<bool> = const { Cell::new(false) };
    /// LumiBar's WhatsApp is linked (its chat list is up).
    static LINKED: Cell<bool> = const { Cell::new(false) };
    /// The latest messages, oldest first (for the peek).
    static RECENT: RefCell<Vec<(std::time::Instant, Msg)>> = const { RefCell::new(Vec::new()) };
    /// Chats of messages not yet looked at, oldest first (the pill).
    static UNSEEN: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// Chats of messages that came during a call.
    static HELD: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// Where browser WhatsApp notifications came from: (site, browser or app AUMID).
    static BROWSER: RefCell<Option<(Option<String>, String)>> = const { RefCell::new(None) };
    static ASKED_LINK: Cell<bool> = const { Cell::new(false) };
    /// "Later" on a message: when to bring it back.
    static REMIND: RefCell<Vec<(std::time::Instant, Msg)>> = const { RefCell::new(Vec::new()) };
    /// Files waiting for the chat picker.
    static SENDING: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// Files are on the clipboard: paste them once the chosen chat's message box is ready.
    static PASTE: Cell<bool> = const { Cell::new(false) };
    /// People's profile photos, by chat name.
    static PHOTOS: RefCell<std::collections::HashMap<String, windows::Win32::Graphics::Imaging::IWICBitmapSource>> = RefCell::new(std::collections::HashMap::new());
}

/// A photo's bytes from "data:image/...;base64,...", if it's an image.
fn photo_bytes(data: &str) -> Option<Vec<u8>> {
    let (head, b64) = data.split_once(',')?;
    (head.starts_with("data:image/") && head.ends_with(";base64")).then(|| super::calendar::b64_decode(b64))?
}

/// Only WhatsApp's own photo server is ever fetched.
fn photo_url_ok(u: &str) -> bool {
    u.strip_prefix("https://").and_then(|r| r.split('/').next()).is_some_and(|h| h == "whatsapp.net" || h.ends_with(".whatsapp.net"))
}

fn set_photo(chat: String, bytes: &[u8]) {
    if let Some(img) = decode_image(bytes) {
        PHOTOS.with(|p| p.borrow_mut().insert(chat, img));
    }
}

/// A profile photo came from the page: decoded now, or fetched (with curl, like site logos).
fn got_photo(chat: &str, data: Option<&str>, url: Option<&str>) {
    let chat = chat.trim().to_string();
    if chat.is_empty() {
        return;
    }
    if let Some(b) = data.and_then(photo_bytes) {
        return set_photo(chat, &b);
    }
    let Some(u) = url.filter(|u| photo_url_ok(u)).map(String::from) else { return };
    std::thread::spawn(move || {
        use std::os::windows::process::CommandExt;
        let out = std::process::Command::new("curl.exe").args(["-s", "-f", "--max-time", "8", "--max-filesize", "2000000", &u]).creation_flags(0x0800_0000).output();
        if let Some(o) = out.ok().filter(|o| o.status.success() && !o.stdout.is_empty()) {
            let bytes = o.stdout;
            event::run_on_ui(move || set_photo(chat, &bytes));
        }
    });
}

fn hwnd() -> HWND {
    win::hwnd_of(HWND_.with(|h| h.get()))
}
fn ctl() -> Option<ICoreWebView2Controller> {
    CTL.with(|c| c.borrow().clone())
}
fn on() -> bool {
    settings().whatsapp_on
}

/// LumiBar's own WhatsApp is running and linked (then browser copies are ignored).
pub(crate) fn linked() -> bool {
    on() && LINKED.with(|l| l.get())
}

// ───────────────────────────── messages ─────────────────────────────

/// "Mom, Raj, College group +2": chats, most recent first, each once.
fn names(chats: &[String]) -> String {
    let mut seen: Vec<&str> = Vec::new();
    for c in chats.iter().rev() {
        if !seen.contains(&c.as_str()) {
            seen.push(c);
        }
    }
    let more = seen.len().saturating_sub(3);
    let mut s = seen.iter().take(3).copied().collect::<Vec<_>>().join(", ");
    if more > 0 {
        s += &format!(" +{more}");
    }
    s
}

/// "During your call · 7 messages from 3 chats".
fn summary(held: &[String]) -> String {
    let mut chats: Vec<&String> = held.iter().collect();
    chats.sort();
    chats.dedup();
    let m = if held.len() == 1 { "1 message".to_string() } else { format!("{} messages", held.len()) };
    let c = if chats.len() == 1 { format!("from {}", chats[0]) } else { format!("from {} chats", chats.len()) };
    format!("During your call \u{00B7} {m} {c}")
}

fn short(s: &str, n: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= n {
        s
    } else {
        s.chars().take(n - 1).collect::<String>() + "\u{2026}"
    }
}

/// What a message does to the state: kept for the peek (the last 30), counted as unseen, and
/// held if it came during a call. The answer: Some(message) to show as a card now, None if not
/// (no chat name, held for the call, or `card` off).
fn record(chat: &str, text: &str, card: bool, in_call: bool) -> Option<Msg> {
    let chat = chat.trim();
    if chat.is_empty() {
        return None;
    }
    let m = Msg { chat: chat.to_string(), text: text.trim().to_string() };
    // The same message twice (LumiBar's WhatsApp and a browser tab, or the chat list's catch):
    // once is enough.
    if have(&m) {
        return None;
    }
    RECENT.with(|r| {
        let mut r = r.borrow_mut();
        r.push((std::time::Instant::now(), m.clone()));
        let n = r.len();
        if n > 30 {
            r.drain(..n - 30);
        }
    });
    UNSEEN.with(|u| u.borrow_mut().push(m.chat.clone()));
    if in_call {
        HELD.with(|h| h.borrow_mut().push(m.chat.clone()));
        return None;
    }
    card.then_some(m)
}

/// Had this message (same chat and text) in the last 30 s?
fn have(m: &Msg) -> bool {
    RECENT.with(|r| r.borrow().iter().rev().take_while(|(t, _)| t.elapsed().as_secs() < 30).any(|(_, x)| x == m))
}

/// A browser's WhatsApp notification: already here (LumiBar's WhatsApp told it first)?
pub(crate) fn already_have(chat: &str, text: &str) -> bool {
    have(&Msg { chat: chat.trim().to_string(), text: text.trim().to_string() })
}

/// A message came in. `card`: show it in the island (a browser's copy already shows as the
/// mirrored notification). In a call it waits, and the end of the call brings one summary.
fn incoming(chat: &str, text: &str, card: bool) {
    let in_call = crate::dock::mic_live();
    if chat.trim().is_empty() {
        return;
    }
    if let Some(m) = record(chat, text, card, in_call) {
        let c = m.chat.clone();
        notify::transient("whatsapp-msg", 55, 5.0, notify::toast(Icon::Glyph("\u{E8BD}", WA_GREEN), &m.chat, &short(&m.text, 60)), Some(Rc::new(move || open(Some(c.clone())))));
    }
    if in_call {
        win::set_timer(TIMER_CALL, 3000);
    }
    helpers(chat.trim(), text, in_call);
    pill();
}

/// A one-time code in a message ("Your code is 482913", "OTP: 4821", "G-482913"): 4 to 8
/// digits (one dash allowed), with a code word in the message unless it's 6 digits. Never a
/// phone number (too long), an amount or a year (no code word).
fn code_in(text: &str) -> Option<String> {
    let low = text.to_lowercase();
    let worded = ["code", "otp", "verification", "verify", "pin", "passcode", "password", "one-time", "one time"].iter().any(|w| low.contains(w));
    text.split(|c: char| !(c.is_ascii_digit() || c == '-')).find_map(|tok| {
        let t = tok.trim_matches('-');
        let digits: String = t.chars().filter(|c| c.is_ascii_digit()).collect();
        let dashes = t.len() - digits.len();
        ((4..=8).contains(&digits.len()) && dashes <= 1 && (worded || digits.len() == 6)).then_some(digits)
    })
}

/// A code to copy, or a time for the calendar: offered in the island, one click each.
fn helpers(chat: &str, text: &str, in_call: bool) {
    if let Some(code) = code_in(text) {
        let c = code.clone();
        let copy: Rc<dyn Fn()> = Rc::new(move || {
            if super::search::copy_text(&c) {
                notify::transient("whatsapp-copied", 55, 2.0, notify::toast(Icon::Glyph("\u{E73E}", notify::GREEN), "Copied", &c), None);
            }
        });
        notify::ask("whatsapp-code", 70, 25.0, &format!("{chat} sent a code \u{00B7} {code}"), vec![("\u{E8C8}", "Copy", true, copy)]);
        return;
    }
    if in_call {
        return;
    }
    if let Some((d, when)) = super::calendar::from_message(chat, text) {
        let add: Rc<dyn Fn()> = Rc::new(move || super::calendar::add_draft(d.clone()));
        notify::ask("whatsapp-date", 56, 15.0, &format!("{chat} \u{00B7} {when}"), vec![("\u{E787}", "Add to calendar", true, add)]);
    }
}

/// Sample messages (not yours) in the pill, and the peek opened on them: to see the design.
fn demo() {
    let now = std::time::Instant::now();
    let samples = [
        (3600, "College group", "Priya: Notes for unit 3 are uploaded on the drive"),
        (240, "Raj", "Bro the exam got moved to Friday 10 am, check the college group. Also bring the lab record, sir said he'll sign it before the exam."),
        (20, "Mom", "Are you coming home for dinner tonight? I'm making your favourite paneer, and Papa wants to talk about the trip next month. Call when you're free."),
        (5, "Mom", "Also pick up milk on the way"),
    ];
    RECENT.with(|r| {
        let mut r = r.borrow_mut();
        r.clear();
        r.extend(samples.iter().map(|(ago, c, t)| (now - std::time::Duration::from_secs(*ago), Msg { chat: c.to_string(), text: t.to_string() })));
    });
    UNSEEN.with(|u| *u.borrow_mut() = samples.iter().map(|(_, c, _)| c.to_string()).collect());
    pill();
    crate::sheet::open("whatsapp", crate::ui::view(Peek::new()), crate::sheet::Anchor::Island, false);
}

// ───────────────────────────── remind me later ─────────────────────────────

/// "Later" on a message: it comes back in an hour.
fn later(m: Msg) {
    crate::sheet::close(Some("whatsapp"));
    notify::transient("whatsapp-later", 50, 2.5, notify::toast(Icon::Glyph("\u{E823}", WA_GREEN), "Reminder in 1 hour", &m.chat), None);
    REMIND.with(|r| r.borrow_mut().push((std::time::Instant::now() + std::time::Duration::from_secs(LATER_S), m)));
    win::set_timer(TIMER_REMIND, 30_000);
}

/// Split reminders into the ones due at `now` and the ones still waiting.
fn due(list: Vec<(std::time::Instant, Msg)>, now: std::time::Instant) -> (Vec<Msg>, Vec<(std::time::Instant, Msg)>) {
    let (d, w): (Vec<_>, Vec<_>) = list.into_iter().partition(|(t, _)| *t <= now);
    (d.into_iter().map(|(_, m)| m).collect(), w)
}

fn remind_check() {
    let (now_due, waiting) = due(REMIND.with(|r| std::mem::take(&mut *r.borrow_mut())), std::time::Instant::now());
    let empty = waiting.is_empty();
    REMIND.with(|r| *r.borrow_mut() = waiting);
    if empty {
        win::kill_timer(TIMER_REMIND);
    }
    for m in now_due {
        let (a, b) = (m.chat.clone(), m.clone());
        let reply: Rc<dyn Fn()> = Rc::new(move || open(Some(a.clone())));
        let again: Rc<dyn Fn()> = Rc::new(move || later(b.clone()));
        notify::ask("whatsapp-remind", 65, 30.0, &format!("Reply to {} \u{00B7} {}", m.chat, short(&m.text, 40)), vec![("\u{E97A}", "Reply", true, reply), ("\u{E823}", "Later", false, again)]);
    }
}

// ───────────────────────────── send files ─────────────────────────────

/// Lumi Files: send these files. Pick one of your recent chats; WhatsApp opens on it with the
/// files attached, and you press Send (nothing is ever sent by itself).
pub(crate) fn send_files(paths: Vec<String>) {
    if paths.is_empty() {
        return;
    }
    if !linked() {
        // Not linked (or off): WhatsApp up with the files on the clipboard, and how to paste.
        if crate::plugins::files::ops::set_clipboard(&paths, false) {
            start();
            // Its window, even while it's still loading; without WebView2 it would stay blank.
            if on() && (ctl().is_some() || CREATING.with(|c| c.get())) {
                show();
            } else {
                open(None);
            }
            paste_hint(paths.len());
        }
        return;
    }
    SENDING.with(|s| *s.borrow_mut() = paths);
    post(r#"{"cmd":"chats"}"#); // its answer opens the picker
}

fn files_word(n: usize) -> String {
    if n == 1 { "1 file".into() } else { format!("{n} files") }
}

fn paste_hint(n: usize) {
    notify::transient("whatsapp-send", 60, 6.0, notify::toast(Icon::Glyph("\u{E8BD}", WA_GREEN), "Pick a chat, press Ctrl+V", &format!("to send {}", files_word(n))), None);
}

/// The chat picker: your recent chats, then "Another chat" (search in WhatsApp).
fn picker(names: Vec<String>) {
    let n = SENDING.with(|s| s.borrow().len());
    if n == 0 {
        return;
    }
    let mut rows: Vec<Row> = names.into_iter().map(|c| Row { title: c.clone(), sub: String::new(), acts: vec![("Send".into(), Rc::new(move || send_to(Some(c.clone()))))] }).collect();
    rows.push(Row { title: "Another chat".into(), sub: "Open WhatsApp and pick it there".into(), acts: vec![("Open".into(), Rc::new(|| send_to(None)))] });
    crate::sheet::open("whatsapp-send", crate::ui::view(List::new(&format!("Send {} to\u{2026}", files_word(n)), rows)), crate::sheet::Anchor::Island, false);
}

/// Chosen: the files go on the clipboard, WhatsApp opens on the chat, and once its message box
/// is ready the files are pasted in (WhatsApp shows them, with Send).
fn send_to(chat: Option<String>) {
    crate::sheet::close(Some("whatsapp-send"));
    let files = SENDING.with(|s| std::mem::take(&mut *s.borrow_mut()));
    if files.is_empty() || !crate::plugins::files::ops::set_clipboard(&files, false) {
        return;
    }
    PASTE.with(|p| p.set(true));
    show();
    let m = match &chat {
        Some(c) => serde_json::json!({"cmd": "open", "chat": c, "paste": true}),
        None => serde_json::json!({"cmd": "focus", "paste": true}),
    };
    post(&m.to_string());
    win::set_timer(TIMER_PASTE, 6000);
}

/// Ctrl+V into WhatsApp (only while it's in front).
fn paste_now() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_CONTROL, VK_V};
    if crate::shell::foreground() != hwnd().0 as isize {
        return;
    }
    let key = |vk: VIRTUAL_KEY, up: bool| INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) }, ..Default::default() } } };
    let keys = [key(VK_CONTROL, false), key(VK_V, false), key(VK_V, true), key(VK_CONTROL, true)];
    unsafe {
        SendInput(&keys, std::mem::size_of::<INPUT>() as i32);
    }
}

/// The browser's WhatsApp Web sent a notification (used when LumiBar's own isn't linked).
pub(crate) fn from_toast(chat: &str, text: &str, site: Option<String>, aumid: &str) {
    crate::dlog("whatsapp: message (browser)");
    if !linked() {
        BROWSER.with(|b| *b.borrow_mut() = Some((site, aumid.to_string())));
    }
    incoming(chat, text, false);
}

/// The pill: "WhatsApp · 3 new · Mom, Raj"; resting on it (or a click) unfolds the peek.
fn pill() {
    let (n, who) = UNSEEN.with(|u| (u.borrow().len(), names(&u.borrow())));
    if n == 0 {
        island::hide("whatsapp");
        return;
    }
    let v = notify::toast(Icon::Glyph("\u{E8BD}", WA_GREEN), &format!("WhatsApp \u{00B7} {n} new"), &who);
    island::show(Activity { key: "whatsapp".into(), priority: 22, view: v, expanded: Some(Rc::new(|| -> ViewRc { crate::ui::view(Peek::new()) })), duration: None, on_click: Some(Rc::new(|| open(None))) });
    crate::motion::request_frame();
}

fn seen() {
    if UNSEEN.with(|u| std::mem::take(&mut *u.borrow_mut())).is_empty() {
        return;
    }
    pill();
}

// ───────────────────────────── opening ─────────────────────────────

/// Open WhatsApp, on `chat` if given: LumiBar's own window, else the browser tab / the app.
fn open(chat: Option<String>) {
    crate::sheet::close(Some("whatsapp"));
    seen();
    if on() && ctl().is_some() {
        show();
        let m = match &chat {
            Some(c) => serde_json::json!({"cmd": "open", "chat": c}),
            None => serde_json::json!({"cmd": "focus"}),
        };
        post(&m.to_string());
        return;
    }
    match BROWSER.with(|b| b.borrow().clone()) {
        Some((None, aumid)) => notify::open_app(&aumid),
        from => {
            let browser = from.map(|(_, a)| a).or_else(|| crate::shell::mru().into_iter().map(|w| w.app_name()).find(|n| super::screentime::is_browser(n))).unwrap_or_else(|| "Chrome".into());
            super::screentime::open_tab(chat.as_deref().unwrap_or("WhatsApp"), "web.whatsapp.com", &browser);
        }
    }
}

/// Win+Shift+W: WhatsApp up, or (already in front) away again.
fn toggle() {
    let h = hwnd();
    if on() && h.0 as isize != 0 && crate::shell::foreground() == h.0 as isize {
        hide();
        return;
    }
    if on() && ctl().is_none() {
        start();
    }
    open(None);
}

fn show() {
    let h = hwnd();
    if h.0 as isize == 0 {
        return;
    }
    if let Some(c) = ctl() {
        webview::set_hidden(&c, false);
    }
    unsafe {
        let _ = ShowWindow(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW });
    }
    win::force_foreground(h);
    fit();
    if let Some(c) = ctl() {
        unsafe {
            let _ = c.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        }
    }
}

/// Closing only hides it: WhatsApp keeps running so messages keep coming.
fn hide() {
    unsafe {
        let _ = ShowWindow(hwnd(), SW_HIDE);
    }
    if let Some(c) = ctl() {
        unsafe {
            let _ = c.SetIsVisible(false);
        }
    }
}

fn post(json: &str) {
    if let Some(c) = ctl() {
        unsafe {
            if let Ok(wv) = c.CoreWebView2() {
                let _ = wv.PostWebMessageAsJson(&HSTRING::from(json));
            }
        }
    }
}

fn on_message(s: &str) {
    let v: serde_json::Value = serde_json::from_str(s).unwrap_or_default();
    match v["cmd"].as_str().unwrap_or_default() {
        "msg" => {
            crate::dlog(&format!("whatsapp: message ({})", v["from"].as_str().unwrap_or("notification")));
            // WhatsApp in front: you're reading it already.
            let front = crate::shell::foreground() == hwnd().0 as isize;
            if !front {
                incoming(v["chat"].as_str().unwrap_or_default(), v["text"].as_str().unwrap_or_default(), true);
            }
        }
        "avatar" => got_photo(v["chat"].as_str().unwrap_or_default(), v["data"].as_str(), v["url"].as_str()),
        "chats" => picker(v["names"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()),
        "composer" => {
            if PASTE.with(|p| p.replace(false)) {
                win::kill_timer(TIMER_PASTE);
                paste_now();
            }
        }
        "state" => {
            crate::dlog(&format!("whatsapp: unread {}", v["unread"].as_u64().unwrap_or(0)));
            let l = v["linked"].as_bool().unwrap_or(false);
            if LINKED.with(|x| x.replace(l)) != l {
                crate::dlog(&format!("whatsapp: linked {l}"));
                if l {
                    post(r#"{"cmd":"photos"}"#);
                }
            }
        }
        _ => {}
    }
}

/// Not linked yet: one gentle offer to link (scan the QR code with the phone).
fn offer_link() {
    win::kill_timer(TIMER_LINK);
    if !on() || LINKED.with(|l| l.get()) || ASKED_LINK.with(|a| a.replace(true)) {
        return;
    }
    let link: Rc<dyn Fn()> = Rc::new(show);
    notify::ask("whatsapp-link", 60, 20.0, "Get WhatsApp in LumiBar \u{00B7} scan a QR code once", vec![("\u{E8BD}", "Link now", true, link)]);
}

// ───────────────────────────── the window and its WebView ─────────────────────────────

fn start() {
    if !on() {
        return;
    }
    if HWND_.with(|h| h.get()) == 0 {
        match make_window() {
            Ok(h) => HWND_.with(|x| x.set(h.0 as isize)),
            Err(e) => return crate::dlog(&format!("whatsapp: no window ({e})")),
        }
    }
    if ctl().is_none() && !CREATING.with(|c| c.replace(true)) {
        if let Err(e) = webview::start_env(Box::new(on_env)) {
            CREATING.with(|c| c.set(false));
            crate::dlog(&format!("whatsapp: WebView2 unavailable ({e})"));
        }
    }
}

fn on_env(env: windows::core::Result<ICoreWebView2Environment>) {
    let r = (|| -> windows::core::Result<()> {
        let env = env?;
        let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(|hr, c| {
            on_controller(hr.and_then(|_| c.ok_or_else(|| Error::from(E_POINTER))));
            Ok(())
        }));
        unsafe { env.CreateCoreWebView2Controller(hwnd(), &handler) }
    })();
    if let Err(e) = r {
        CREATING.with(|c| c.set(false));
        crate::dlog(&format!("whatsapp: WebView2 failed ({e})"));
    }
}

fn on_controller(c: windows::core::Result<ICoreWebView2Controller>) {
    CREATING.with(|x| x.set(false));
    match c.and_then(|c| setup(&c).map(|_| c)) {
        Ok(c) => {
            CTL.with(|x| *x.borrow_mut() = Some(c.clone()));
            fit();
            unsafe {
                let visible = IsWindowVisible(hwnd()).as_bool();
                let _ = c.SetIsVisible(visible);
                if let Ok(wv) = c.CoreWebView2() {
                    let _ = wv.Navigate(&HSTRING::from(URL));
                }
            }
            win::set_timer(TIMER_LINK, 40_000);
        }
        Err(e) => crate::dlog(&format!("whatsapp: WebView2 failed ({e})")),
    }
}

fn uri_of(get: impl FnOnce(&mut PWSTR) -> windows::core::Result<()>) -> String {
    let mut p = PWSTR::null();
    let _ = get(&mut p);
    let u = unsafe { p.to_string().unwrap_or_default() };
    unsafe { CoTaskMemFree(Some(p.0 as _)) };
    u
}

/// web.whatsapp.com (and its own blob:/data: media) stays in; any other link opens in your
/// default browser.
fn inside(u: &str) -> bool {
    let host = u.strip_prefix("https://").map(|r| r.split(['/', '?', '#']).next().unwrap_or_default());
    host == Some("web.whatsapp.com") || u.starts_with("blob:https://web.whatsapp.com/") || u.starts_with("data:") || u.starts_with("about:")
}

fn setup(c: &ICoreWebView2Controller) -> windows::core::Result<()> {
    let mut tok = windows::Win32::System::WinRT::EventRegistrationToken::default();
    unsafe {
        let wv = c.CoreWebView2()?;
        let st = wv.Settings()?;
        let _ = st.SetIsStatusBarEnabled(false);
        let _ = wv.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(SCRIPT), None);
        wv.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(|_, a| {
                if let Some(a) = a {
                    let u = uri_of(|p| a.Uri(p));
                    if !inside(&u) {
                        let _ = a.SetCancel(true);
                        crate::apps::launch(&u);
                    }
                }
                Ok(())
            })),
            &mut tok,
        )?;
        // No internet yet (just logged in): try again until the page is there.
        wv.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(|_, a| {
                if let Some(a) = a {
                    let (mut ok, mut why) = (BOOL(0), COREWEBVIEW2_WEB_ERROR_STATUS::default());
                    let _ = a.IsSuccess(&mut ok);
                    let _ = a.WebErrorStatus(&mut why);
                    // (Cancelled = a link we opened in the browser instead.)
                    let failed = !ok.as_bool() && why != COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED;
                    FAILED.with(|f| f.set(failed));
                    if failed {
                        win::set_timer(TIMER_START, 30_000);
                    }
                }
                Ok(())
            })),
            &mut tok,
        )?;
        wv.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(|_, a| {
                if let Some(a) = a {
                    let u = uri_of(|p| a.Uri(p));
                    let _ = a.SetHandled(true);
                    if !u.is_empty() {
                        crate::apps::launch(&u);
                    }
                }
                Ok(())
            })),
            &mut tok,
        )?;
        // Notifications go to LumiBar; the microphone is for voice notes; pasting images.
        wv.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new(|_, a| {
                if let Some(a) = a {
                    let mut k = COREWEBVIEW2_PERMISSION_KIND::default();
                    let _ = a.PermissionKind(&mut k);
                    if [COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS, COREWEBVIEW2_PERMISSION_KIND_MICROPHONE, COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ].contains(&k) {
                        let _ = a.SetState(COREWEBVIEW2_PERMISSION_STATE_ALLOW);
                    }
                }
                Ok(())
            })),
            &mut tok,
        )?;
        wv.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(|_, a| {
                if let Some(a) = a {
                    let mut p = PWSTR::null();
                    if a.TryGetWebMessageAsString(&mut p).is_ok() && !p.is_null() {
                        let s = p.to_string().unwrap_or_default();
                        CoTaskMemFree(Some(p.0 as _));
                        event::run_on_ui(move || on_message(&s));
                    }
                }
                Ok(())
            })),
            &mut tok,
        )?;
        wv.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(|_, _| {
                event::run_on_ui(|| {
                    if let Some(c) = CTL.with(|c| c.borrow_mut().take()) {
                        let _ = c.Close();
                    }
                    LINKED.with(|l| l.set(false));
                    win::set_timer(TIMER_START, 5000);
                });
                Ok(())
            })),
            &mut tok,
        )?;
    }
    Ok(())
}

fn fit() {
    let Some(c) = ctl() else { return };
    unsafe {
        let mut r = RECT::default();
        let _ = GetClientRect(hwnd(), &mut r);
        let _ = c.SetBounds(r);
    }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CLOSE => {
            event::run_on_ui(hide);
            LRESULT(0)
        }
        WM_SIZE => {
            fit();
            LRESULT(0)
        }
        _ => DefWindowProcW(h, msg, wp, lp),
    }
}

fn make_window() -> windows::core::Result<HWND> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: LoadIconW(hinst, windows::core::PCWSTR(1 as _)).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let k = GetDpiForSystem().max(96) as f64 / 96.0;
        let (w, h) = ((960.0 * k) as i32, (720.0 * k) as i32);
        let hw = CreateWindowExW(WINDOW_EX_STYLE(0), CLASS, w!("WhatsApp"), WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, CW_USEDEFAULT, CW_USEDEFAULT, w, h, None, None, hinst, None)?;
        let dark = BOOL::from(true);
        let _ = DwmSetWindowAttribute(hw, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as _, 4);
        Ok(hw)
    }
}

// ───────────────────────────── the peek ─────────────────────────────

/// A row of a list card: a title, a line under it, and its actions at the right (the last one
/// is what a click anywhere else on the row does).
struct Row {
    title: String,
    sub: String,
    acts: Vec<(String, Rc<dyn Fn()>)>,
}

/// The latest messages per person, for reading: people newest first, each one's messages in
/// the order they came, with when the last one came. At most `max` messages in all.
fn groups(recent: &[(std::time::Instant, Msg)], max: usize) -> Vec<(String, Vec<String>, std::time::Instant)> {
    let mut out: Vec<(String, Vec<String>, std::time::Instant)> = Vec::new();
    for (at, m) in recent.iter().rev().take(max) {
        match out.iter_mut().find(|g| g.0 == m.chat) {
            Some(g) => g.1.push(m.text.clone()),
            None => out.push((m.chat.clone(), vec![m.text.clone()], *at)),
        }
    }
    for g in &mut out {
        g.1.reverse();
    }
    out
}

/// "now", "4 min", "2 h".
fn ago(secs: u64) -> String {
    match secs {
        0..=59 => "now".into(),
        60..=3599 => format!("{} min", secs / 60),
        _ => format!("{} h", secs / 3600),
    }
}

/// A person's colour for their avatar, the same every time.
fn avatar_color(name: &str) -> windows::UI::Color {
    const C: [windows::UI::Color; 6] = [rgba(37, 211, 102, 255), rgba(83, 189, 235, 255), rgba(255, 159, 10, 255), rgba(191, 90, 242, 255), rgba(255, 55, 95, 255), rgba(100, 210, 255, 255)];
    C[name.bytes().fold(7usize, |h, b| h.wrapping_mul(31).wrapping_add(b as usize)) % C.len()]
}

/// The peek: a reading card. Each person: their avatar, name and how long ago; their messages
/// in full, one bubble each; Reply and Later. "Open WhatsApp" at the bottom.
struct Peek {
    root: ContainerVisual,
    _labels: Vec<Label>,
    _fills: Vec<Fill>,
    _imgs: Vec<Img>,
    /// Clickable areas: (rect, hover fill index, what it does).
    hits: Vec<((f32, f32, f32, f32), Option<usize>, Rc<dyn Fn()>)>,
    hover_fills: Vec<(Fill, f32)>,
    w: f32,
    h: f32,
}

impl Peek {
    fn new() -> Peek {
        let p = palette();
        let root = container();
        let (w, pad) = (s(420.0), s(14.0));
        let (mut labels, mut fills, mut hits, mut hover_fills, mut imgs) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut y = pad;
        let unseen = UNSEEN.with(|u| u.borrow().len());
        let head = Label::new("WhatsApp", Font::semibold(15.0), p.text, w);
        head.pos(pad, y);
        add(&root, &head.visual);
        if unseen > 0 {
            let n = Label::new(&format!("{unseen} new"), Font::text(12.5), p.subtext, s(100.0));
            n.pos(w - pad - n.w, y + (head.h - n.h) / 2.0);
            add(&root, &n.visual);
            labels.push(n);
        }
        y += head.h + s(12.0);
        labels.push(head);
        let gs = RECENT.with(|r| groups(&r.borrow(), 6));
        let text_x = pad + s(44.0);
        let bubble_w = w - text_x - pad;
        let now = std::time::Instant::now();
        if gs.is_empty() {
            let none = Label::new("No new messages", Font::text(13.0), p.subtext, w);
            none.pos(pad, y);
            add(&root, &none.visual);
            y += none.h + s(14.0);
            labels.push(none);
        }
        for (chat, texts, at) in gs.into_iter().take(4) {
            let top = y;
            // their photo in a circle, or a coloured circle with their first letter
            let d = s(32.0);
            match PHOTOS.with(|p| p.borrow().get(&chat).cloned()) {
                Some(src) => {
                    let mut img = Img::new();
                    img.set_image(Some(&src), d, d);
                    img.frame(pad, y, d, d, d / 2.0);
                    add(&root, &img.visual);
                    imgs.push(img);
                }
                None => {
                    let av = Fill::new(avatar_color(&chat));
                    av.frame(pad, y, d, d, d / 2.0);
                    add(&root, &av.visual);
                    let letter = chat.chars().find(|c| c.is_alphanumeric()).map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "?".into());
                    let l = Label::new(&letter, Font::semibold(14.0), rgba(255, 255, 255, 255), d);
                    l.pos(pad + (d - l.w) / 2.0, y + (d - l.h) / 2.0);
                    add(&root, &l.visual);
                    labels.push(l);
                    fills.push(av);
                }
            }
            let name = Label::new(&chat, Font::semibold(13.5), p.text, bubble_w - s(70.0));
            name.pos(text_x, y);
            add(&root, &name.visual);
            let when = Label::new(&ago(now.duration_since(at).as_secs()), Font::text(11.5), p.subtext, s(70.0));
            when.pos(w - pad - when.w, y + (name.h - when.h) / 2.0);
            add(&root, &when.visual);
            y += name.h + s(6.0);
            labels.push(name);
            labels.push(when);
            // every message in full, in its own bubble
            let reply_to = chat.clone();
            for t in texts {
                let body: String = t.chars().take(600).collect();
                let lb = Label::new(if body.is_empty() { "\u{2026}" } else { &body }, Font { wrap: true, ..Font::text(13.0) }, p.text, bubble_w - s(22.0));
                let bh = lb.h + s(14.0);
                let b = Fill::new(p.inner);
                b.frame(text_x, y, bubble_w, bh, s(12.0));
                add(&root, &b.visual);
                lb.pos(text_x + s(11.0), y + s(7.0));
                add(&root, &lb.visual);
                labels.push(lb);
                fills.push(b);
                y += bh + s(4.0);
            }
            // Reply (the main action) and Later
            y += s(4.0);
            let mut bx = text_x;
            let msg = Msg { chat: chat.clone(), text: String::new() };
            let reply: Rc<dyn Fn()> = Rc::new(move || open(Some(reply_to.clone())));
            let later_f: Rc<dyn Fn()> = Rc::new(move || later(msg.clone()));
            for (label, f, main) in [("Reply", reply.clone(), true), ("Later", later_f, false)] {
                let t = Label::new(label, Font::semibold(12.5), if main { p.on_accent } else { p.text }, s(100.0));
                let (bw, bh) = (t.w + s(28.0), s(28.0));
                let b = Fill::new(if main { p.accent } else { p.inner });
                b.frame(bx, y, bw, bh, bh / 2.0);
                add(&root, &b.visual);
                t.pos(bx + s(14.0), y + (bh - t.h) / 2.0);
                add(&root, &t.visual);
                labels.push(t);
                hits.push(((bx, y, bw, bh), Some(hover_fills.len()), f));
                hover_fills.push((b, 1.0));
                bx += bw + s(8.0);
            }
            // a click on the messages replies too
            hits.push(((text_x, top, bubble_w, y - top), None, reply));
            y += s(28.0) + s(16.0);
        }
        // Open WhatsApp
        let open_l = Label::new("Open WhatsApp", Font::semibold(13.0), p.accent, w);
        let keys = Label::new("Win+Shift+W", Font::text(12.0), p.subtext, s(120.0));
        let rh = s(34.0);
        let row = Fill::new(p.inner_hover);
        row.frame(s(6.0), y - s(6.0), w - s(12.0), rh, s(8.0));
        row.visual.opacity(0.0);
        add(&root, &row.visual);
        open_l.pos(pad, y - s(6.0) + (rh - open_l.h) / 2.0);
        keys.pos(w - pad - keys.w, y - s(6.0) + (rh - keys.h) / 2.0);
        add(&root, &open_l.visual);
        add(&root, &keys.visual);
        hits.push(((s(6.0), y - s(6.0), w - s(12.0), rh), Some(hover_fills.len()), Rc::new(|| open(None))));
        hover_fills.push((row, 0.0));
        labels.push(open_l);
        labels.push(keys);
        y += rh;
        Peek { root, _labels: labels, _fills: fills, _imgs: imgs, hits, hover_fills, w, h: y + pad - s(6.0) }
    }

    fn hit(&self, x: f32, y: f32) -> Option<usize> {
        self.hits.iter().position(|((rx, ry, rw, rh), _, _)| x >= *rx && x < rx + rw && y >= *ry && y < ry + rh)
    }
}

impl View for Peek {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let at = if ev.kind == MouseKind::Leave { None } else { self.hit(ev.x, ev.y) };
        let lit = at.and_then(|i| self.hits[i].1);
        // Buttons brighten under the pointer; the bottom row lights up.
        for (i, (f, base)) in self.hover_fills.iter().enumerate() {
            f.visual.opacity(if Some(i) == lit { if *base > 0.0 { 0.82 } else { 1.0 } } else { *base });
        }
        if let (MouseKind::Up(Btn::Left), Some(i)) = (ev.kind, at) {
            let f = self.hits[i].2.clone();
            f();
            return true;
        }
        at.is_some()
    }
}

/// A card of rows, each with its actions at the right.
struct List {
    root: ContainerVisual,
    _labels: Vec<Label>,
    /// Each row: hover fill, its rect, and its actions' x spans with what they do.
    rows: Vec<(Fill, (f32, f32, f32, f32), Vec<((f32, f32), Rc<dyn Fn()>)>)>,
    w: f32,
    h: f32,
}

impl List {
    fn new(title: &str, rows: Vec<Row>) -> List {
        let p = palette();
        let root = container();
        let (w, pad) = (s(380.0), s(12.0));
        let mut labels = Vec::new();
        let mut out = Vec::new();
        let mut y = pad;
        let head = Label::new(title, Font::semibold(14.0), p.text, w);
        head.pos(pad, y);
        add(&root, &head.visual);
        y += head.h + s(8.0);
        labels.push(head);
        for r in rows {
            let h = if r.sub.is_empty() { s(36.0) } else { s(52.0) };
            let bg = Fill::new(p.inner_hover);
            bg.frame(s(6.0), y, w - s(12.0), h, s(8.0));
            bg.visual.opacity(0.0);
            add(&root, &bg.visual);
            let mut x = w - pad - s(4.0);
            let mut spans = Vec::new();
            for (label, f) in r.acts.into_iter().rev() {
                let a = Label::new(&label, Font::semibold(12.5), p.accent, s(110.0));
                x -= a.w;
                a.pos(x, y + (h - a.h) / 2.0);
                add(&root, &a.visual);
                spans.push(((x - s(6.0), x + a.w + s(6.0)), f));
                x -= s(16.0);
                labels.push(a);
            }
            spans.reverse();
            let tw = (x - pad - s(8.0)).max(s(60.0));
            let t = Label::new(&r.title, Font::semibold(13.0), p.text, tw);
            t.pos(pad + s(4.0), y + s(8.0));
            add(&root, &t.visual);
            if !r.sub.is_empty() {
                let b = Label::new(&r.sub, Font::text(12.5), p.subtext, tw);
                b.pos(pad + s(4.0), y + s(10.0) + t.h);
                add(&root, &b.visual);
                labels.push(b);
            }
            labels.push(t);
            out.push((bg, (s(6.0), y, w - s(12.0), h), spans));
            y += h + s(4.0);
        }
        List { root, _labels: labels, rows: out, w, h: y + pad - s(4.0) }
    }

    fn hit(&self, x: f32, y: f32) -> Option<usize> {
        self.rows.iter().position(|(_, (rx, ry, rw, rh), _)| x >= *rx && x < rx + rw && y >= *ry && y < ry + rh)
    }
}

impl View for List {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let at = if ev.kind == MouseKind::Leave { None } else { self.hit(ev.x, ev.y) };
        for (i, (bg, _, acts)) in self.rows.iter().enumerate() {
            bg.visual.opacity(if Some(i) == at && !acts.is_empty() { 1.0 } else { 0.0 });
        }
        if let (MouseKind::Up(Btn::Left), Some(i)) = (ev.kind, at) {
            let acts = &self.rows[i].2;
            let f = acts.iter().find(|((x0, x1), _)| ev.x >= *x0 && ev.x < *x1).or(acts.last()).map(|(_, f)| f.clone());
            if let Some(f) = f {
                f();
            }
            return true;
        }
        at.is_some()
    }
}

// ───────────────────────────── the plugin ─────────────────────────────

struct WhatsApp;

impl Plugin for WhatsApp {
    fn name(&self) -> &'static str {
        "whatsapp"
    }
    fn init(&mut self) {
        if on() {
            win::set_timer(TIMER_START, 15_000);
        }
    }
    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Timer(TIMER_START) => {
                win::kill_timer(TIMER_START);
                start();
                if let (true, Some(c)) = (FAILED.with(|f| f.replace(false)), ctl()) {
                    if let Ok(wv) = unsafe { c.CoreWebView2() } {
                        let _ = unsafe { wv.Navigate(&HSTRING::from(URL)) };
                    }
                }
            }
            Event::Timer(TIMER_LINK) => offer_link(),
            Event::Timer(TIMER_REMIND) => remind_check(),
            Event::Timer(TIMER_DEMO) => {
                win::kill_timer(TIMER_DEMO);
                demo();
            }
            Event::Timer(TIMER_PASTE) => {
                win::kill_timer(TIMER_PASTE);
                if PASTE.with(|p| p.replace(false)) {
                    notify::transient("whatsapp-send", 60, 6.0, notify::toast(Icon::Glyph("\u{E8BD}", WA_GREEN), "Press Ctrl+V to attach", "then Send"), None);
                }
            }
            Event::Timer(TIMER_CALL) => {
                if !crate::dock::mic_live() {
                    win::kill_timer(TIMER_CALL);
                    let held = HELD.with(|h| std::mem::take(&mut *h.borrow_mut()));
                    if !held.is_empty() {
                        notify::transient("whatsapp-call", 60, 10.0, notify::toast(Icon::Glyph("\u{E8BD}", WA_GREEN), &summary(&held), &names(&held)), Some(Rc::new(|| open(None))));
                    }
                }
            }
            Event::Hotkey(Hotkey::WhatsApp) => toggle(),
            // Looking at WhatsApp (LumiBar's window, or its tab in a browser): seen.
            Event::Shell(crate::event::ShellEv::Foreground(h) | crate::event::ShellEv::Title(h)) if *h == crate::shell::foreground() => {
                if *h == hwnd().0 as isize || crate::shell::find(*h).is_some_and(|w| w.title.contains("WhatsApp")) {
                    seen();
                }
            }
            Event::ThemeChanged if on() && ctl().is_none() && HWND_.with(|h| h.get()) == 0 => win::set_timer(TIMER_START, 2000),
            _ => {}
        }
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(WhatsApp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(x: &[&str]) -> Vec<String> {
        x.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_pill_names_chats_newest_first_once() {
        assert_eq!(names(&v(&["Mom"])), "Mom");
        assert_eq!(names(&v(&["Raj", "Mom", "Raj"])), "Raj, Mom");
        assert_eq!(names(&v(&["A", "B", "C", "D", "E"])), "E, D, C +2");
    }

    #[test]
    fn after_a_call_one_summary() {
        assert_eq!(summary(&v(&["Mom"])), "During your call \u{00B7} 1 message from Mom");
        assert_eq!(summary(&v(&["Mom", "Raj", "Mom", "College"])), "During your call \u{00B7} 4 messages from 3 chats");
    }

    #[test]
    fn only_whatsapp_stays_inside() {
        assert!(inside("https://web.whatsapp.com/"));
        assert!(inside("blob:https://web.whatsapp.com/abc"));
        assert!(!inside("https://youtube.com/watch?v=x"));
        assert!(!inside("https://web.whatsapp.com.evil.example/"), "a lookalike host isn't WhatsApp");
    }

    fn reset() {
        RECENT.with(|r| r.borrow_mut().clear());
        UNSEEN.with(|r| r.borrow_mut().clear());
        HELD.with(|r| r.borrow_mut().clear());
    }

    #[test]
    fn messages_are_counted_shown_or_held_through_a_call() {
        reset();
        // Before a call: shown as a card, counted, kept for the peek.
        assert_eq!(record("Mom", "Dinner at 8?", true, false), Some(Msg { chat: "Mom".into(), text: "Dinner at 8?".into() }));
        // A browser's copy (already mirrored): counted, no second card.
        assert_eq!(record(" Raj ", "  hi ", false, false), None);
        // During a call: no card, held for the summary.
        assert_eq!(record("College group", "Raj: exam moved", true, true), None);
        assert_eq!(record("Mom", "Call me after", true, true), None);
        // Nameless notifications are ignored.
        assert_eq!(record("  ", "x", true, false), None);
        // The same message again (a browser tab's copy, the chat list's catch): once is enough.
        assert_eq!(record("Mom", "Dinner at 8?", true, false), None);
        assert!(already_have("Mom", " Dinner at 8? "));
        assert!(!already_have("Mom", "something else"));
        assert_eq!(UNSEEN.with(|u| u.borrow().clone()), v(&["Mom", "Raj", "College group", "Mom"]));
        assert_eq!(names(&UNSEEN.with(|u| u.borrow().clone())), "Mom, College group, Raj", "the pill: newest first, once each");
        let held = HELD.with(|h| h.borrow().clone());
        assert_eq!(summary(&held), "During your call \u{00B7} 2 messages from 2 chats");
        assert_eq!(RECENT.with(|r| r.borrow().iter().map(|(_, m)| m.text.clone()).collect::<Vec<_>>()), v(&["Dinner at 8?", "hi", "Raj: exam moved", "Call me after"]), "trimmed, oldest first");
        for i in 0..40 {
            record("Spam", &i.to_string(), false, false);
        }
        assert_eq!(RECENT.with(|r| r.borrow().len()), 30, "the peek keeps the last 30");
        assert_eq!(RECENT.with(|r| r.borrow().last().unwrap().1.text.clone()), "39");
        reset();
    }

    #[test]
    fn codes_are_found_and_nothing_else() {
        assert_eq!(code_in("Your WhatsApp code is 482913. Don't share it").as_deref(), Some("482913"));
        assert_eq!(code_in("OTP: 4821 for your login").as_deref(), Some("4821"));
        assert_eq!(code_in("G-482913 is your Google verification code").as_deref(), Some("482913"));
        assert_eq!(code_in("Use 123-456 to sign in").as_deref(), Some("123456"), "6 digits need no code word");
        assert_eq!(code_in("Call me on 9876543210"), None, "a phone number");
        assert_eq!(code_in("Paid 4500 for the tickets"), None, "an amount");
        assert_eq!(code_in("See you in 2026!"), None, "a year");
        assert_eq!(code_in("hi"), None);
    }

    #[test]
    fn reminders_come_back_when_due() {
        let now = std::time::Instant::now();
        let m = |c: &str| Msg { chat: c.into(), text: "x".into() };
        let list = vec![(now - std::time::Duration::from_secs(1), m("Mom")), (now + std::time::Duration::from_secs(60), m("Raj"))];
        let (d, w) = due(list, now);
        assert_eq!(d, vec![m("Mom")]);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].1, m("Raj"));
    }

    #[test]
    fn the_peek_reads_per_person_newest_first() {
        let t0 = std::time::Instant::now();
        let at = |s: u64| t0 + std::time::Duration::from_secs(s);
        let m = |c: &str, t: &str| Msg { chat: c.into(), text: t.into() };
        let recent = vec![(at(1), m("Mom", "Are you coming?")), (at(2), m("Raj", "exam moved")), (at(3), m("Mom", "Dinner at 8")), (at(4), m("Mom", "Call me"))];
        let g = groups(&recent, 6);
        assert_eq!(g.len(), 2);
        assert_eq!((g[0].0.as_str(), g[0].1.clone()), ("Mom", v(&["Are you coming?", "Dinner at 8", "Call me"])), "Mom first (newest), her messages in order");
        assert_eq!(g[0].2, at(4), "when her last one came");
        assert_eq!((g[1].0.as_str(), g[1].1.clone()), ("Raj", v(&["exam moved"])));
        assert_eq!(groups(&recent, 2)[0].1, v(&["Dinner at 8", "Call me"]), "only the latest few in all");
        assert_eq!(ago(5), "now");
        assert_eq!(ago(240), "4 min");
        assert_eq!(ago(7300), "2 h");
        assert_eq!(avatar_color("Mom"), avatar_color("Mom"), "the same colour every time");
    }

    #[test]
    fn photos_only_from_whatsapp() {
        assert!(photo_url_ok("https://pps.whatsapp.net/v/t61/1.jpg?oh=x"));
        assert!(!photo_url_ok("https://evil.example/whatsapp.net/a.jpg"));
        assert!(!photo_url_ok("https://whatsapp.net.evil.example/a.jpg"));
        assert!(!photo_url_ok("http://pps.whatsapp.net/a.jpg"), "https only");
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        assert!(photo_bytes(&format!("data:image/png;base64,{png}")).is_some_and(|b| b.starts_with(b"\x89PNG")));
        assert!(photo_bytes(&format!("data:text/html;base64,{png}")).is_none(), "images only");
        assert!(photo_bytes("not a data url").is_none());
    }

    #[test]
    fn long_previews_are_cut() {
        assert_eq!(short("hello   there", 20), "hello there");
        assert_eq!(short("abcdefghij", 5), "abcd\u{2026}");
    }
}
