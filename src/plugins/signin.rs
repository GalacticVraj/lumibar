//! Google sign-in with a fingerprint: Win+Shift+P on Google's sign-in page (or anywhere:
//! it opens Gmail for that account first), touch the reader, and LumiBar types the saved email
//! and password.
//!
//! The password is typed once into Windows' own credential box and lives in Windows Credential
//! Manager ("LumiBar/college-login"). It is read only after Windows Hello says yes, never logged,
//! shown or put on the clipboard, and typed only into a focused password box while the browser's
//! address bar says accounts.google.com.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::core::{HSTRING, PCWSTR, PWSTR, VARIANT};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

use super::gcal::{cred_read, cred_write};
use super::notify::{self, Icon};
use super::Plugin;
use crate::event::{self, Event, Hotkey};

/// Named when this was for one account only; kept, so logins saved then still work.
const TARGET: &str = "LumiBar/college-login";

/// Is this address-bar text Google's sign-in page? The host must be exactly that one: no
/// look-alike, no "accounts.google.com@elsewhere", no other scheme.
fn google_sign_in(bar: &str) -> bool {
    let b = bar.trim();
    let b = b.strip_prefix("https://").unwrap_or(b);
    b.split(['/', '?', '#']).next() == Some("accounts.google.com")
}

/// What has the keyboard on the page.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Field {
    Password,
    /// The "Email or phone" box.
    Email,
    Other,
}

/// The sign-in page in browser window `h` and its focused box; None when `h` isn't on it.
fn look(h: isize) -> Option<Field> {
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Accessibility::*;
    unsafe {
        let ua: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
        let root = ua.ElementFromHandle(HWND(h as _)).ok()?;
        let edits = ua.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_EditControlTypeId.0)).ok()?;
        // The address bar comes before the page. With it hidden (fullscreen) the first box would
        // be one of the page's own, which can say anything: it must not be inside a page.
        let bar = root.FindFirst(TreeScope_Descendants, &edits).ok()?;
        let walk = ua.ControlViewWalker().ok()?;
        let mut up = walk.GetParentElement(&bar).ok();
        while let Some(e) = up {
            if e.CurrentControlType().ok()? == UIA_DocumentControlTypeId {
                return None;
            }
            up = walk.GetParentElement(&e).ok();
        }
        let url = bar.GetCurrentPropertyValue(UIA_ValueValuePropertyId).ok().and_then(|v| windows::core::BSTR::try_from(&v).ok())?.to_string();
        if !google_sign_in(&url) {
            return None;
        }
        let Ok(f) = ua.GetFocusedElement() else { return Some(Field::Other) };
        let edit = f.CurrentControlType().is_ok_and(|t| t == UIA_EditControlTypeId);
        Some(if f.CurrentIsPassword().is_ok_and(|b| b.as_bool()) {
            Field::Password
        } else if edit && url.contains("/identifier") {
            Field::Email
        } else {
            Field::Other
        })
    }
}

fn foreground() -> isize {
    unsafe { GetForegroundWindow().0 as isize }
}

fn say(title: &str, sub: &str, ok: bool) {
    let (t, s) = (title.to_string(), sub.to_string());
    event::run_on_ui(move || notify::transient("signin", 70, if ok { 3.0 } else { 6.0 }, notify::toast(Icon::Glyph("\u{E928}", if ok { notify::GREEN } else { notify::ORANGE }), &t, &s), None));
}

/// Windows Hello (fingerprint, face or PIN) for `why`, over window `h`.
fn verified(h: isize, why: &str) -> bool {
    use windows::Foundation::IAsyncOperation;
    use windows::Security::Credentials::UI::{UserConsentVerificationResult, UserConsentVerifier};
    use windows::Win32::System::WinRT::IUserConsentVerifierInterop;
    let why = HSTRING::from(why);
    let op = windows::core::factory::<UserConsentVerifier, IUserConsentVerifierInterop>()
        .and_then(|f| unsafe { f.RequestVerificationForWindowAsync::<_, IAsyncOperation<UserConsentVerificationResult>>(HWND(h as _), &why) })
        .or_else(|_| UserConsentVerifier::RequestVerificationAsync(&why));
    op.ok().and_then(|o| notify::wait(&o, 60_000)) == Some(UserConsentVerificationResult::Verified)
}

/// Windows' own credential box: (user name, password), empty when unreadable. None = cancelled.
fn ask_login(title: &str, text: &str) -> Option<(String, String)> {
    use windows::Win32::Security::Credentials::*;
    use windows::Win32::System::Com::CoTaskMemFree;
    let (title, text) = (HSTRING::from(title), HSTRING::from(text));
    let info = CREDUI_INFOW { cbSize: std::mem::size_of::<CREDUI_INFOW>() as u32, pszMessageText: PCWSTR(text.as_ptr()), pszCaptionText: PCWSTR(title.as_ptr()), ..Default::default() };
    let (mut package, mut out, mut len) = (0u32, std::ptr::null_mut(), 0u32);
    let (mut user, mut pass) = ([0u16; 514], [0u16; 257]);
    let got = unsafe {
        if CredUIPromptForWindowsCredentialsW(Some(&info), 0, &mut package, None, 0, &mut out, &mut len, None, CREDUIWIN_GENERIC) != 0 {
            return None;
        }
        let (mut un, mut pn) = (user.len() as u32, pass.len() as u32);
        let r = CredUnPackAuthenticationBufferW(CRED_PACK_FLAGS(0), out, len, PWSTR(user.as_mut_ptr()), &mut un, PWSTR::null(), None, PWSTR(pass.as_mut_ptr()), &mut pn);
        std::slice::from_raw_parts_mut(out as *mut u8, len as usize).fill(0);
        CoTaskMemFree(Some(out));
        r.is_ok()
    };
    let text = |b: &[u16]| String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())]);
    let (u, p) = (text(&user).trim().to_string(), text(&pass));
    pass.fill(0);
    Some(if got { (u, p) } else { Default::default() })
}

/// Ask for the Google login and keep it. False = cancelled or not saved.
fn set_up() -> bool {
    let Some((u, p)) = ask_login("Google login", "Enter your full Google email and its password. Windows keeps it on this PC; LumiBar types it only on Google's sign-in page, after your fingerprint.") else { return false };
    if !u.contains('@') || p.is_empty() {
        say("Google login not saved", "Enter the full email, like you@example.com", false);
        return false;
    }
    let saved = cred_write(TARGET, &u, &p);
    say(if saved { "Google login saved" } else { "Google login not saved" }, if saved { "Win+Shift+P signs you in" } else { "Windows wouldn't store it" }, saved);
    saved
}

/// Ask for the login of the Wi-Fi we're on and keep it; signs in if its portal is waiting.
fn set_up_wifi() {
    use super::{portal, tray};
    let Some(ssid) = tray::wifi_ssid() else {
        return say("Not on Wi-Fi", "Connect to the network first, then save its login", false);
    };
    let to = tray::portal_url().and_then(|u| portal::login_origin(&u));
    let sent = match &to {
        Some(o) => format!("sends it only to {o}"),
        None => "asks before sending it to a sign-in page".into(),
    };
    let text = format!("Enter the user name and password that {ssid} asks for on its sign-in page (not the Wi-Fi password). Windows keeps them on this PC; LumiBar {sent}.");
    let Some((u, p)) = ask_login(&format!("{ssid} login"), &text) else { return };
    if u.is_empty() || p.is_empty() {
        return say("Wi-Fi login not saved", "Enter both the user name and the password", false);
    }
    if !portal::save(&ssid, &u, &p) {
        return say("Wi-Fi login not saved", "Windows wouldn't store it", false);
    }
    if let Some(o) = to {
        portal::approve(&ssid, &o);
    }
    match tray::portal_url() {
        Some(url) if tray::wifi_ssid().as_deref() == Some(ssid.as_str()) => event::run_on_ui(move || {
            tray::auto_sign_in(&ssid, &url);
        }),
        _ => say("Wi-Fi login saved", &format!("LumiBar signs in to {ssid} for you"), true),
    }
}

/// Replace what's in the focused box with `text` and press Enter.
fn type_in(text: &str) {
    let held = |k: VIRTUAL_KEY| unsafe { GetAsyncKeyState(k.0 as i32) as u16 & 0x8000 != 0 };
    // The shortcut's own keys would turn letters into shortcuts.
    let t = Instant::now();
    while [VK_LWIN, VK_RWIN, VK_SHIFT, VK_CONTROL, VK_MENU].into_iter().any(held) && t.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(20));
    }
    use super::snippets::{key_input, keystrokes};
    let (down, up) = (KEYBD_EVENT_FLAGS(0), KEYEVENTF_KEYUP);
    let mut v = vec![key_input(VK_CONTROL, 0, down), key_input(VK_A, 0, down), key_input(VK_A, 0, up), key_input(VK_CONTROL, 0, up)];
    v.extend(keystrokes(0, text));
    v.extend(keystrokes(0, "\n"));
    unsafe {
        SendInput(&v, std::mem::size_of::<INPUT>() as i32);
    }
}

/// Wait up to `secs` for the window in front to be on Google's sign-in page.
fn page(secs: u64) -> Option<isize> {
    let t = Instant::now();
    loop {
        let h = foreground();
        if h != 0 && look(h).is_some() {
            return Some(h);
        }
        if t.elapsed() >= Duration::from_secs(secs) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn sign_in() {
    let Some((user, _)) = cred_read(TARGET) else {
        set_up();
        return;
    };
    let h = match page(1) {
        Some(h) => h,
        None => {
            // Gmail for that account: straight in while the session lasts, else its sign-in page.
            let url = format!("https://accounts.google.com/AccountChooser?Email={}&continue=https://mail.google.com/mail/", super::portal::enc(&user));
            event::run_on_ui(move || {
                crate::apps::launch(&url);
            });
            // Still signed in, the page only passes through Google's: nothing to do.
            let Some(h) = page(10) else { return };
            std::thread::sleep(Duration::from_millis(2500));
            if foreground() != h || look(h).is_none() {
                return;
            }
            h
        }
    };
    if !verified(h, "Sign in to your Google account") {
        return say("Not signed in", "Windows Hello didn't confirm it's you", false);
    }
    let Some((user, pass)) = cred_read(TARGET) else { return };
    event::run_on_ui(move || crate::win::force_foreground(HWND(h as _)));
    let (t, mut named) = (Instant::now(), false);
    while t.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(250));
        let field = if foreground() == h { look(h) } else { None };
        // `look` takes a moment: the window must still be the one in front when typing starts.
        match field.filter(|_| foreground() == h) {
            Some(Field::Password) => return type_in(&pass),
            Some(Field::Email) if !named => {
                named = true;
                type_in(&user);
            }
            _ => {}
        }
    }
    say("Couldn't find the password box", "Click it, then press Win+Shift+P again", false);
}

/// Run `f` on a worker, one at a time.
fn alone(f: fn()) {
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::spawn(move || {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let _free = super::tray::Free(&BUSY);
        f();
    });
}

/// Save or replace the login ("change Google login" in search).
pub fn change() {
    alone(|| {
        set_up();
    });
}

/// Save or replace the sign-in for the Wi-Fi network we're on (any thread).
pub fn save_wifi() {
    alone(set_up_wifi);
}

struct SignIn;

impl Plugin for SignIn {
    fn name(&self) -> &'static str {
        "signin"
    }
    fn event(&mut self, ev: &Event) {
        if let Event::Hotkey(Hotkey::SignIn) = ev {
            alone(sign_in);
        }
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(SignIn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_googles_own_sign_in_page_counts() {
        for ok in ["accounts.google.com/v3/signin/challenge/pwd?x=1", "https://accounts.google.com/signin", " accounts.google.com "] {
            assert!(google_sign_in(ok), "{ok}");
        }
        for no in [
            "accounts.google.com.evil.com/signin", "accounts.google.com@evil.com/", "https://evil.com/accounts.google.com", "http://accounts.google.com/",
            "evil.com/?u=https://accounts.google.com/", "accounts-google.com", "accounts.google.com:8080/", r"accounts.google.com\.evil.com", "mail.google.com", "xn--accounts-google.com", "",
        ] {
            assert!(!google_sign_in(no), "{no}");
        }
    }

    /// Live, types nothing: what's seen in the window in front 5 s from now.
    /// `cargo test --bin LumiBar live_look -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_look() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        std::thread::sleep(Duration::from_secs(5));
        for _ in 0..6 {
            let t = Instant::now();
            println!("{:?} ({} ms)", look(foreground()), t.elapsed().as_millis());
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}
