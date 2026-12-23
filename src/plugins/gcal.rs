//! Google Calendar meetings from a sentence: "meeting today 5pm with Raj about ERP" in search
//! creates the event in your Google Calendar with a Google Meet link, copies the link, and
//! keeps a local copy so the heads-up (with Join) works right away.
//!
//! One-time setup: a Google Cloud "Desktop app" OAuth client (its downloaded
//! `client_secret_….json` is picked up from Downloads), then one Google sign-in in the browser
//! (loopback redirect to 127.0.0.1). The client and the refresh token live in Windows
//! Credential Manager ("LumiBar/google/…"), never in a file or the log. Scope: calendar events only.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::rc::Rc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use windows::core::{w, HSTRING, PWSTR};
use windows::Foundation::Uri;
use windows::Storage::Streams::UnicodeEncoding;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::Web::Http::Headers::HttpCredentialsHeaderValue;
use windows::Web::Http::{HttpClient, HttpStringContent};

use super::calendar::{self, Draft};
use super::namecall::CallView;
use crate::gfx::rgba;
use crate::island::{self, Activity};
use crate::ui;

const CLIENT: &str = "LumiBar/google/client";
const TOKEN: &str = "LumiBar/google/token";
const SCOPE: &str = "https://www.googleapis.com/auth/calendar.events";
const KEY: &str = "gcal";
const GREEN: windows::UI::Color = rgba(48, 209, 88, 255);
const AMBER: windows::UI::Color = rgba(255, 159, 10, 255);
/// Where to make the OAuth client (shown when it's missing).
const CONSOLE: &str = "https://console.cloud.google.com/apis/credentials";

static ACCESS: Mutex<Option<(String, Instant)>> = Mutex::new(None);

// ───────────────────────────── pure ─────────────────────────────

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn dec(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => match std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                Some(v) => {
                    out.push(v);
                    i += 2;
                }
                None => out.push(b'%'),
            },
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A query parameter from "GET /?state=..&code=.. HTTP/1.1".
fn param(request_line: &str, key: &str) -> Option<String> {
    let target = request_line.split_whitespace().nth(1)?;
    let query = target.split_once('?')?.1;
    query.split('&').find_map(|p| p.strip_prefix(key)?.strip_prefix('=')).map(dec)
}

/// Seconds since the epoch (UTC) -> "2026-11-29T11:30:00Z".
fn rfc3339(t: i64) -> String {
    let (y, m, d) = calendar::civil_from_days(t.div_euclid(86_400));
    let s = t.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60)
}

/// (client_id, client_secret) from a downloaded Google OAuth client file ("installed" type).
fn parse_client(json: &str) -> Option<(String, String)> {
    let v: Value = serde_json::from_str(json).ok()?;
    let c = v.get("installed")?;
    Some((c.get("client_id")?.as_str()?.to_string(), c.get("client_secret")?.as_str()?.to_string()))
}

fn nonce() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    h.write_u32(std::process::id());
    format!("{:016x}{:016x}", h.finish(), std::collections::hash_map::RandomState::new().build_hasher().finish())
}

// ───────────────────────────── Credential Manager ─────────────────────────────

pub(super) fn cred_write(target: &str, user: &str, secret: &str) -> bool {
    cred_write_blob(target, user, secret.as_bytes().to_vec())
}

pub(super) fn cred_write_blob(target: &str, user: &str, mut blob: Vec<u8>) -> bool {
    use windows::Win32::Security::Credentials::{CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC};
    let mut t: Vec<u16> = target.encode_utf16().chain([0]).collect();
    let mut u: Vec<u16> = user.encode_utf16().chain([0]).collect();
    let c = CREDENTIALW { Type: CRED_TYPE_GENERIC, TargetName: PWSTR(t.as_mut_ptr()), UserName: PWSTR(u.as_mut_ptr()), CredentialBlobSize: blob.len() as u32, CredentialBlob: blob.as_mut_ptr(), Persist: CRED_PERSIST_LOCAL_MACHINE, ..Default::default() };
    unsafe { CredWriteW(&c, 0).is_ok() }
}

pub(super) fn cred_read(target: &str) -> Option<(String, String)> {
    use windows::Win32::Security::Credentials::{CredFree, CredReadW, CREDENTIALW, CRED_TYPE_GENERIC};
    unsafe {
        let mut p: *mut CREDENTIALW = std::ptr::null_mut();
        CredReadW(&HSTRING::from(target), CRED_TYPE_GENERIC, 0, &mut p).ok()?;
        let c = &*p;
        let user = if c.UserName.is_null() { String::new() } else { c.UserName.to_string().unwrap_or_default() };
        let secret = if c.CredentialBlob.is_null() { String::new() } else { String::from_utf8_lossy(std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize)).into_owned() };
        CredFree(p as _);
        Some((user, secret))
    }
}

/// Signed in to Google (a refresh token is saved)?
pub fn connected() -> bool {
    cred_read(TOKEN).is_some_and(|(_, t)| !t.is_empty())
}

// ───────────────────────────── HTTP ─────────────────────────────

/// POST `body` (`media` type), optional Bearer token -> (status, response text). Worker thread.
fn post(url: &str, body: &str, media: &str, bearer: Option<&str>) -> Option<(u16, String)> {
    let c = HttpClient::new().ok()?;
    if let Some(t) = bearer {
        let auth = HttpCredentialsHeaderValue::CreateFromSchemeWithToken(&HSTRING::from("Bearer"), &HSTRING::from(t)).ok()?;
        c.DefaultRequestHeaders().ok()?.SetAuthorization(&auth).ok()?;
    }
    let uri = Uri::CreateUri(&HSTRING::from(url)).ok()?;
    let content = HttpStringContent::CreateFromStringWithEncodingAndMediaType(&HSTRING::from(body), UnicodeEncoding::Utf8, &HSTRING::from(media)).ok()?;
    let r = calendar::wait_p(&c.PostAsync(&uri, &content).ok()?, 20_000)?;
    let code = r.StatusCode().map(|c| c.0.clamp(0, 999) as u16).unwrap_or(0);
    let text = r.Content().and_then(|c| c.ReadAsStringAsync()).ok().and_then(|op| calendar::wait_p(&op, 20_000)).map(|h| h.to_string()).unwrap_or_default();
    Some((code, text))
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs.iter().map(|(k, v)| format!("{k}={}", enc(v))).collect::<Vec<_>>().join("&")
}

// ───────────────────────────── sign-in ─────────────────────────────

/// When the saved client was written (unix seconds).
fn client_saved_at() -> Option<u64> {
    use windows::Win32::Security::Credentials::{CredFree, CredReadW, CREDENTIALW, CRED_TYPE_GENERIC};
    unsafe {
        let mut p: *mut CREDENTIALW = std::ptr::null_mut();
        CredReadW(&HSTRING::from(CLIENT), CRED_TYPE_GENERIC, 0, &mut p).ok()?;
        let t = (*p).LastWritten;
        CredFree(p as _);
        Some((((t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64) / 10_000_000).saturating_sub(11_644_473_600))
    }
}

/// The OAuth client: the saved one, or picked up from Downloads (client_secret_….json) and
/// saved. `signing_in`: a file downloaded since then replaces the saved one (its client was
/// deleted, or the wrong one was picked). Not at other times: a sign-in belongs to its client.
fn client(signing_in: bool) -> Option<(String, String)> {
    let saved = cred_read(CLIENT).filter(|(id, s)| !id.is_empty() && !s.is_empty());
    if saved.is_some() && !signing_in {
        return saved;
    }
    let since = saved.as_ref().and_then(|_| client_saved_at()).unwrap_or(0);
    client_file(since).filter(|(id, secret)| cred_write(CLIENT, id, secret)).or(saved)
}

/// The newest client_secret_….json in Downloads, if it's from after `since` (unix seconds).
fn client_file(since: u64) -> Option<(String, String)> {
    let dl = super::notify::known_folder(&windows::Win32::UI::Shell::FOLDERID_Downloads)?;
    let mut files: Vec<_> = std::fs::read_dir(dl).ok()?.flatten().filter_map(|e| {
        let n = e.file_name().to_string_lossy().to_lowercase();
        let t = e.metadata().and_then(|m| m.modified()).ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
        (n.starts_with("client_secret") && n.ends_with(".json") && t > since).then(|| (t, e.path()))
    }).collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    files.iter().find_map(|(_, p)| std::fs::read_to_string(p).ok().and_then(|t| parse_client(&t)))
}

fn open_url(url: &str) {
    unsafe {
        ShellExecuteW(None, w!("open"), &HSTRING::from(url), None, None, SW_SHOWNORMAL);
    }
}

/// Browser sign-in with a loopback redirect; saves the refresh token. Worker thread.
fn sign_in() -> Result<(), &'static str> {
    let (id, secret) = client(true).ok_or("no-client")?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| "port")?;
    let redirect = format!("http://127.0.0.1:{}", listener.local_addr().map_err(|_| "port")?.port());
    let state = nonce();
    let url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent&state={state}",
        enc(&id),
        enc(&redirect),
        enc(SCOPE)
    );
    open_url(&url);
    // Wait (up to 5 min) for the browser to come back with ?code=…
    listener.set_nonblocking(true).map_err(|_| "port")?;
    let deadline = Instant::now() + Duration::from_secs(300);
    let code = loop {
        if Instant::now() > deadline {
            return Err("timeout");
        }
        let Ok((mut s, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        };
        let _ = s.set_nonblocking(false);
        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = [0u8; 4096];
        let n = s.read(&mut buf).unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]);
        let line = req.lines().next().unwrap_or("");
        let ok = param(line, "state").as_deref() == Some(state.as_str());
        let code = param(line, "code").filter(|_| ok);
        let page = if code.is_some() { "LumiBar is connected to Google Calendar. You can close this tab." } else { "LumiBar didn't get permission. You can close this tab and try again." };
        let html = format!("<html><body style='font:20px Segoe UI;background:#111;color:#eee;display:grid;place-items:center;height:90vh'>{page}</body></html>");
        let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}", html.len()).as_bytes());
        if param(line, "error").is_some() {
            return Err("denied");
        }
        if let Some(c) = code {
            break c;
        }
    };
    let body = form(&[("code", &code), ("client_id", &id), ("client_secret", &secret), ("redirect_uri", &redirect), ("grant_type", "authorization_code")]);
    let (status, text) = post("https://oauth2.googleapis.com/token", &body, "application/x-www-form-urlencoded", None).ok_or("network")?;
    let v: Value = serde_json::from_str(&text).unwrap_or_default();
    let refresh = v.get("refresh_token").and_then(Value::as_str).filter(|_| status == 200).ok_or("token")?;
    if let Some(a) = v.get("access_token").and_then(Value::as_str) {
        *ACCESS.lock().unwrap() = Some((a.to_string(), Instant::now() + Duration::from_secs(v.get("expires_in").and_then(Value::as_u64).unwrap_or(3600).saturating_sub(60))));
    }
    cred_write(TOKEN, "refresh", refresh).then_some(()).ok_or("save")
}

/// A fresh access token (cached until shortly before it expires). Worker thread.
fn access() -> Result<String, &'static str> {
    if let Some((t, until)) = ACCESS.lock().unwrap().clone() {
        if Instant::now() < until {
            return Ok(t);
        }
    }
    let (id, secret) = client(false).ok_or("no-client")?;
    let (_, refresh) = cred_read(TOKEN).ok_or("signed-out")?;
    let body = form(&[("client_id", &id), ("client_secret", &secret), ("refresh_token", &refresh), ("grant_type", "refresh_token")]);
    let (status, text) = post("https://oauth2.googleapis.com/token", &body, "application/x-www-form-urlencoded", None).ok_or("network")?;
    let v: Value = serde_json::from_str(&text).unwrap_or_default();
    if status == 400 || status == 401 {
        return Err("signed-out"); // revoked / expired: sign in again
    }
    let t = v.get("access_token").and_then(Value::as_str).ok_or("token")?.to_string();
    *ACCESS.lock().unwrap() = Some((t.clone(), Instant::now() + Duration::from_secs(v.get("expires_in").and_then(Value::as_u64).unwrap_or(3600).saturating_sub(60))));
    Ok(t)
}

// ───────────────────────────── create ─────────────────────────────

/// The event as Google wants it, with a Meet link requested.
fn event_json(d: &Draft, start_utc: i64, end_utc: i64, request_id: &str) -> Value {
    json!({
        "summary": d.title,
        "description": "Created from LumiBar",
        "start": { "dateTime": rfc3339(start_utc) },
        "end": { "dateTime": rfc3339(end_utc) },
        "conferenceData": { "createRequest": { "requestId": request_id, "conferenceSolutionKey": { "type": "hangoutsMeet" } } }
    })
}

/// Create the meeting in Google Calendar (Worker thread) -> (Meet link, event page, event id).
fn create_remote(d: &Draft) -> Result<(String, String, String), &'static str> {
    let body = event_json(d, calendar::local_to_utc(d.start), calendar::local_to_utc(d.end), &nonce()).to_string();
    let url = "https://www.googleapis.com/calendar/v3/calendars/primary/events?conferenceDataVersion=1";
    let mut tries = 0;
    loop {
        let token = access()?;
        let (status, text) = post(url, &body, "application/json", Some(&token)).ok_or("network")?;
        if status == 401 && tries == 0 {
            *ACCESS.lock().unwrap() = None; // stale token: refresh once
            tries += 1;
            continue;
        }
        if status == 403 && text.contains("accessNotConfigured") {
            return Err("api-off");
        }
        if !(200..300).contains(&status) {
            crate::dlog(&format!("gcal: create failed {status}"));
            return Err("create");
        }
        let v: Value = serde_json::from_str(&text).unwrap_or_default();
        let link = v.get("hangoutLink").and_then(Value::as_str).unwrap_or("").to_string();
        let page = v.get("htmlLink").and_then(Value::as_str).unwrap_or("").to_string();
        let id = v.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        return Ok((link, page, id));
    }
}

/// DELETE with a Bearer token -> status. Worker thread.
fn delete(url: &str, bearer: &str) -> Option<u16> {
    let c = HttpClient::new().ok()?;
    let auth = HttpCredentialsHeaderValue::CreateFromSchemeWithToken(&HSTRING::from("Bearer"), &HSTRING::from(bearer)).ok()?;
    c.DefaultRequestHeaders().ok()?.SetAuthorization(&auth).ok()?;
    let r = calendar::wait_p(&c.DeleteAsync(&Uri::CreateUri(&HSTRING::from(url)).ok()?).ok()?, 20_000)?;
    Some(r.StatusCode().map(|c| c.0.clamp(0, 999) as u16).unwrap_or(0))
}

/// Cancel (delete) the event in Google Calendar; guests get Google's cancellation email.
fn cancel_remote(gid: &str) -> Result<(), &'static str> {
    let url = format!("https://www.googleapis.com/calendar/v3/calendars/primary/events/{}?sendUpdates=all", enc(gid));
    for attempt in 0..2 {
        let token = access()?;
        match delete(&url, &token).ok_or("network")? {
            200 | 204 | 410 => return Ok(()), // 410: already cancelled
            401 if attempt == 0 => *ACCESS.lock().unwrap() = None,
            404 => return Err("not-mine"),
            s => {
                crate::dlog(&format!("gcal: cancel failed {s}"));
                return Err("cancel");
            }
        }
    }
    Err("cancel")
}

/// From the calendar's Cancel: cancel `title` (Google event `gid`) and forget it locally.
pub fn cancel(gid: String, title: String) {
    pill("Calendar", AMBER, &format!("cancelling \u{201C}{title}\u{201D}\u{2026}"), 15.0, None);
    std::thread::spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let r = (if connected() { Ok(()) } else { sign_in() }).and_then(|_| match cancel_remote(&gid) {
            Err("signed-out") => sign_in().and_then(|_| cancel_remote(&gid)),
            r => r,
        });
        crate::event::run_on_ui(move || match r {
            Ok(()) => {
                calendar::forget_gid(&gid);
                pill("Cancelled", GREEN, &format!("{title} \u{00B7} removed from Google Calendar"), 6.0, None);
            }
            Err("not-mine") => pill("Calendar", AMBER, "that event isn't in your own Google Calendar, so it can't be cancelled from here", 8.0, None),
            Err(e) => explain(e),
        });
    });
}

fn pill(tag: &str, color: windows::UI::Color, text: &str, secs: f64, click: Option<String>) {
    island::show(Activity {
        key: KEY.into(),
        priority: 80,
        view: ui::view(CallView::new(tag, color, text, if click.is_some() { "Click to open" } else { "" })),
        expanded: None,
        duration: Some(secs),
        on_click: click.map(|u| Rc::new(move || open_url(&u)) as Rc<dyn Fn()>),
    });
}

fn explain(err: &str) {
    match err {
        "no-client" => pill("Google", AMBER, "setup needed: download your OAuth client file (click), then try again", 12.0, Some(CONSOLE.into())),
        "api-off" => pill("Google", AMBER, "turn on the Google Calendar API in Cloud Console (click), then try again", 12.0, Some("https://console.cloud.google.com/apis/library/calendar-json.googleapis.com".into())),
        "timeout" | "denied" => pill("Google", AMBER, "sign-in didn't finish. Try the meeting again", 8.0, None),
        "network" => pill("Google", AMBER, "no internet. The meeting wasn't created", 8.0, None),
        _ => pill("Google", AMBER, "couldn't create the meeting. Try again", 8.0, None),
    }
}

/// From search: create `d` in Google Calendar with a Meet link (signing in first if needed).
pub fn create(d: Draft) {
    pill("Google", GREEN, &format!("creating \u{201C}{}\u{201D}\u{2026}", d.title), 20.0, None);
    std::thread::spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let result = (if connected() { Ok(()) } else { sign_in() }).and_then(|_| match create_remote(&d) {
            Err("signed-out") => sign_in().and_then(|_| create_remote(&d)),
            r => r,
        });
        crate::event::run_on_ui(move || match result {
            Ok((link, page, id)) => {
                calendar::add_meeting(&d, &link, &id);
                let copied = !link.is_empty() && super::search::copy_text(&link);
                let what = if copied { "Meet link copied" } else { "added to Google Calendar" };
                pill("Meeting", GREEN, &format!("{} \u{00B7} {what}", d.title), 8.0, Some(if link.is_empty() { page } else { link }));
            }
            Err(e) => explain(e),
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_bits() {
        assert_eq!(enc("http://127.0.0.1:5000"), "http%3A%2F%2F127.0.0.1%3A5000");
        assert_eq!(dec("4%2F0Ab_x+y"), "4/0Ab_x y");
        let line = "GET /?state=abc&code=4%2F0AbCd&scope=https%3A%2F%2Fwww.googleapis.com HTTP/1.1";
        assert_eq!(param(line, "code").as_deref(), Some("4/0AbCd"));
        assert_eq!(param(line, "state").as_deref(), Some("abc"));
        assert_eq!(param("GET /favicon.ico HTTP/1.1", "code"), None);
    }

    #[test]
    fn event_shape() {
        assert_eq!(rfc3339(1_795_939_200), "2026-11-29T08:00:00Z");
        let d = Draft { title: "Meeting with Raj".into(), start: 0, end: 3600, all_day: false, task: false };
        let v = event_json(&d, 1_795_939_200, 1_795_942_800, "req1");
        assert_eq!(v["summary"], "Meeting with Raj");
        assert_eq!(v["conferenceData"]["createRequest"]["conferenceSolutionKey"]["type"], "hangoutsMeet");
        assert_eq!(v["end"]["dateTime"], "2026-11-29T09:00:00Z");
    }

    #[test]
    fn client_file() {
        let j = r#"{"installed":{"client_id":"123.apps.googleusercontent.com","client_secret":"GOCSPX-abc","redirect_uris":["http://localhost"]}}"#;
        assert_eq!(parse_client(j), Some(("123.apps.googleusercontent.com".into(), "GOCSPX-abc".into())));
        assert_eq!(parse_client(r#"{"web":{"client_id":"x","client_secret":"y"}}"#), None); // must be a Desktop app client
    }
}
