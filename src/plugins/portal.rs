//! Captive-portal auto sign-in (driven by the tray's portal detection): credentials live in
//! Windows Credential Manager as the generic credential "LumiBar/wifi/<SSID>" and are read
//! only while signing in — never logged, saved or shown (the user name may be shown).
//!
//! Anyone can run a hotspot with a known name, so the login goes only to the portal addresses
//! the user said yes to for that network (wifi-hosts.json); see `Client::sends_login`.
//!
//! Portals: UniBox / Unisoft (Wifi-soft) and any HTML login form, Sophos / Cyberoam
//! (login.xml + keep-alive), Fortinet FortiGate (fgtauth magic + keep-alive). Success is
//! judged by the caller's re-probe, not by what the portal says.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use windows::core::HSTRING;

// ───────────────────────────── credentials ─────────────────────────────

const PREFIX: &str = "LumiBar/wifi/";

/// (user, password) saved for this Wi-Fi; the password is only read when `pass`.
fn read(ssid: &str, pass: bool) -> Option<(String, String)> {
    use windows::Win32::Security::Credentials::{CredFree, CredReadW, CREDENTIALW, CRED_TYPE_GENERIC};
    unsafe {
        let mut p: *mut CREDENTIALW = std::ptr::null_mut();
        CredReadW(&HSTRING::from(format!("{PREFIX}{ssid}")), CRED_TYPE_GENERIC, 0, &mut p).ok()?;
        let c = &*p;
        let user = if c.UserName.is_null() { String::new() } else { c.UserName.to_string().unwrap_or_default() };
        let mut pw = String::new();
        if pass && !c.CredentialBlob.is_null() {
            // UTF-16, as cmdkey stores it (and `save`).
            let w: Vec<u16> = std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
            pw = String::from_utf16_lossy(&w).trim_end_matches('\0').to_string();
        }
        CredFree(p as _);
        (!user.is_empty()).then_some((user, pw))
    }
}

/// The saved user name for this Wi-Fi (no password read).
pub(super) fn user(ssid: &str) -> Option<String> {
    if ssid.is_empty() { None } else { read(ssid, false).map(|c| c.0) }
}

pub(super) fn creds(ssid: &str) -> Option<(String, String)> {
    read(ssid, true)
}

/// The first saved Wi-Fi sign-in: (SSID, user name).
// ponytail: first entry only; list them all if anyone saves a second network.
pub(super) fn saved() -> Option<(String, String)> {
    use windows::Win32::Security::Credentials::{CredEnumerateW, CredFree, CREDENTIALW, CRED_ENUMERATE_FLAGS};
    unsafe {
        let (mut n, mut list): (u32, *mut *mut CREDENTIALW) = (0, std::ptr::null_mut());
        CredEnumerateW(&HSTRING::from(format!("{PREFIX}*")), CRED_ENUMERATE_FLAGS(0), &mut n, &mut list).ok()?;
        let first = (n > 0).then(|| &**list).and_then(|c| {
            let t = c.TargetName.to_string().ok()?;
            let u = if c.UserName.is_null() { String::new() } else { c.UserName.to_string().unwrap_or_default() };
            Some((t.strip_prefix(PREFIX)?.to_string(), u))
        });
        CredFree(list as _);
        first
    }
}

pub(super) fn save(ssid: &str, user: &str, pass: &str) -> bool {
    let blob: Vec<u8> = pass.encode_utf16().flat_map(u16::to_le_bytes).collect();
    super::gcal::cred_write_blob(&format!("{PREFIX}{ssid}"), user, blob)
}

pub(super) fn forget(ssid: &str) {
    use windows::Win32::Security::Credentials::{CredDeleteW, CRED_TYPE_GENERIC};
    unsafe {
        let _ = CredDeleteW(&HSTRING::from(format!("{PREFIX}{ssid}")), CRED_TYPE_GENERIC, 0);
    }
    let mut all = hosts();
    if all.remove(ssid).is_some() {
        save_hosts(&all);
    }
}

/// Portal addresses ("https://portal.example") the login may be sent to, per Wi-Fi name.
type Hosts = std::collections::BTreeMap<String, Vec<String>>;

fn hosts_file() -> std::path::PathBuf {
    crate::install::data_root("APPDATA").map(std::path::PathBuf::from).unwrap_or_default().join(crate::DATA_DIR).join("wifi-hosts.json")
}
fn hosts() -> Hosts {
    std::fs::read(hosts_file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}
fn save_hosts(h: &Hosts) {
    if let Ok(j) = serde_json::to_vec_pretty(h) {
        let _ = crate::theme::write_atomic(&hosts_file(), &j);
    }
}

/// The user said yes: this network's login may go to `origin`.
pub(super) fn approve(ssid: &str, origin: &str) {
    let mut all = hosts();
    let v = all.entry(ssid.into()).or_default();
    if !v.iter().any(|o| o == origin) {
        v.push(origin.into());
        save_hosts(&all);
    }
}

/// `origin` for a question: https goes without saying, and a long name keeps its end (the part
/// that says whose it is).
pub(super) fn host_name(origin: &str) -> String {
    let h = origin.strip_prefix("https://").unwrap_or(origin);
    let n = h.chars().count();
    if n <= 34 { h.into() } else { format!("\u{2026}{}", h.chars().skip(n - 33).collect::<String>()) }
}

// ───────────────────────────── URLs & HTML (pure) ─────────────────────────────

/// application/x-www-form-urlencoded (UTF-8).
pub(super) fn enc(s: &str) -> String {
    enc_bytes(s.as_bytes())
}

/// The same for a page served as ISO-8859-1 / Windows-1252: browsers submit its forms in the
/// page's charset, so "é" goes out as %E9, not %C3%A9.
fn enc_latin1(s: &str) -> String {
    enc_bytes(&s.chars().map(|c| if (c as u32) < 256 { c as u8 } else { b'?' }).collect::<Vec<u8>>())
}

/// Re-encode a UTF-8 form body for a Latin-1 page.
fn latin1_body(body: &str) -> String {
    use super::phonedrop::url_decode;
    body.split('&').map(|kv| kv.split_once('=').unwrap_or((kv, ""))).map(|(k, v)| format!("{}={}", enc_latin1(&url_decode(k)), enc_latin1(&url_decode(v)))).collect::<Vec<_>>().join("&")
}

fn enc_bytes(bytes: &[u8]) -> String {
    let mut o = String::new();
    for &b in bytes {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => o.push(b as char),
            b' ' => o.push('+'),
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&")
}

/// "scheme://authority" of an http(s) URL. None for addresses that could read as another host
/// ("good.example@evil.example").
fn origin(u: &str) -> Option<String> {
    let (scheme, rest) = u.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    ((scheme == "http" || scheme == "https") && end > 0 && !rest[..end].contains(['@', '\\'])).then(|| format!("{scheme}://{}", &rest[..end]))
}

/// (https, host, port, path+query).
fn parts(u: &str) -> Option<(bool, String, u16, String)> {
    let o = origin(u)?;
    let https = o.starts_with("https");
    let auth = &o[o.find("://")? + 3..];
    let (host, port) = match auth.rsplit_once(':').and_then(|(h, p)| Some((h, p.parse::<u16>().ok()?))) {
        Some(hp) => hp,
        None => (auth, if https { 443 } else { 80 }),
    };
    let path = u[o.len()..].split('#').next().unwrap_or("");
    Some((https, host.to_string(), port, if path.starts_with('/') { path.to_string() } else { format!("/{path}") }))
}

/// Resolve a link found on page `base`.
fn join(base: &str, rel: &str) -> String {
    let rel = rel.trim();
    let l = rel.to_ascii_lowercase();
    let Some(o) = origin(base) else { return rel.into() };
    if l.starts_with("http://") || l.starts_with("https://") {
        return rel.into();
    }
    if let Some(r) = rel.strip_prefix("//") {
        return format!("{}://{r}", &o[..o.find("://").unwrap_or(0)]);
    }
    if rel.starts_with('/') {
        return format!("{o}{rel}");
    }
    let path = base[o.len()..].split(['?', '#']).next().unwrap_or("");
    if rel.starts_with('?') {
        return format!("{o}{path}{rel}");
    }
    let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
    format!("{o}{}{}", if dir.is_empty() { "/" } else { dir }, rel.trim_start_matches("./"))
}

fn unescape(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&#39;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&#x2F;", "/").replace("&amp;", "&")
}

/// The attribute text of every `<name …>` tag.
fn tags<'a>(html: &'a str, name: &str) -> Vec<&'a str> {
    let low = html.to_ascii_lowercase(); // same byte offsets as `html`
    let pat = format!("<{name}");
    let (mut out, mut i) = (Vec::new(), 0);
    while let Some(k) = low[i..].find(&pat) {
        let s = i + k + pat.len();
        let end = low[s..].find('>').map_or(low.len(), |e| s + e);
        if low[s..].starts_with(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/') {
            out.push(&html[s..end]);
        }
        i = end;
    }
    out
}

/// An attribute's value (`Some("")` for a bare attribute like `checked`).
fn attr(tag: &str, name: &str) -> Option<String> {
    let b = tag.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        let ks = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' && b[i] != b'/' {
            i += 1;
        }
        let key = &tag[ks..i];
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut val = "";
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                let vs = i + 1;
                i = vs;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                val = &tag[vs..i];
                i = (i + 1).min(b.len());
            } else {
                let vs = i;
                while i < b.len() && !b[i].is_ascii_whitespace() {
                    i += 1;
                }
                val = &tag[vs..i];
            }
        } else {
            i = i.max(ks);
        }
        if !key.is_empty() && key.eq_ignore_ascii_case(name) {
            return Some(unescape(val));
        }
        if i == start {
            i += 1;
        }
    }
    None
}

/// `value` of the `<input name=…>` on the page.
fn input_value(html: &str, name: &str) -> Option<String> {
    tags(html, "input").into_iter().find(|t| attr(t, "name").is_some_and(|n| n.eq_ignore_ascii_case(name))).map(|t| attr(t, "value").unwrap_or_default())
}

/// The (quoted, or up to a delimiter) URL around the first `needle` in `body`.
fn url_around(body: &str, needle: &str) -> Option<String> {
    let i = body.to_ascii_lowercase().find(&needle.to_ascii_lowercase())?;
    let stop = |c: char| c == '"' || c == '\'' || c == '<' || c == '>' || c == '(' || c == ')' || c.is_whitespace();
    let s = body[..i].rfind(|c| stop(c) || c == '=').map_or(0, |k| k + body[k..].chars().next().map_or(1, char::len_utf8));
    let e = body[i..].find(stop).map_or(body.len(), |k| i + k);
    Some(body[s..e].to_string()).filter(|u| !u.is_empty())
}

/// A meta-refresh / script redirect on an interstitial page (no login form of its own).
fn page_redirect(html: &str) -> Option<String> {
    for m in tags(html, "meta") {
        if attr(m, "http-equiv").is_some_and(|v| v.eq_ignore_ascii_case("refresh")) {
            let c = attr(m, "content").unwrap_or_default();
            if let Some(k) = c.to_ascii_lowercase().find("url=") {
                return Some(c[k + 4..].trim().trim_matches(['\'', '"']).to_string()).filter(|u| !u.is_empty());
            }
        }
    }
    quoted_after(html, &["location.href", "location.replace", "window.location", "document.location"])
}

/// A link that would sign us out again (a status page's button).
fn logs_out(url: &str) -> bool {
    let l = url.split('?').next().unwrap_or("").to_ascii_lowercase();
    ["logout", "logoff", "signout"].iter().any(|k| l.contains(k))
}

/// A page with nothing to fill in that submits its own form as it loads ("Processing your
/// request…"): what the browser would send.
fn auto_submit(html: &str, page: &str) -> Option<FormReq> {
    let low = html.to_ascii_lowercase();
    let at_load = tags(html, "body").iter().filter_map(|b| attr(b, "onload")).any(|o| o.contains("submit"))
        || low.split("<script").skip(1).map(|s| s.split("</script").next().unwrap_or("")).any(|s| s.contains(".submit(") && (s.contains("onload") || !s.contains("function")));
    if !at_load || has_password(html) {
        return None;
    }
    let s = low.find("<form")?;
    let chunk = &html[s..low[s + 5..].find("</form").map_or(low.len(), |e| s + 5 + e)];
    let form = *tags(chunk, "form").first()?;
    let mut pairs = Vec::new();
    for t in tags(chunk, "input") {
        match attr(t, "type").unwrap_or_default().to_ascii_lowercase().as_str() {
            "hidden" => pairs.extend(attr(t, "name").filter(|n| !n.is_empty()).map(|n| (n, attr(t, "value").unwrap_or_default()))),
            "submit" | "button" | "image" => {}
            _ => return None, // something for a person to fill in
        }
    }
    let action = attr(form, "action").filter(|a| !a.trim().is_empty()).map_or_else(|| page.to_string(), |a| join(page, &a));
    let post = attr(form, "method").is_some_and(|m| m.eq_ignore_ascii_case("post"));
    let body = pairs.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&");
    (!logs_out(&action)).then_some(FormReq { action, post, body })
}

/// The first quoted string right after one of `keys` (`key = "…"`, `key("…")`).
fn quoted_after(html: &str, keys: &[&str]) -> Option<String> {
    let low = html.to_ascii_lowercase();
    for k in keys {
        let mut from = 0;
        while let Some(p) = low[from..].find(k) {
            let rest = &html[from + p + k.len()..];
            let t = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '=' || c == '(' || c == ':');
            if let Some(q) = t.chars().next().filter(|c| *c == '"' || *c == '\'') {
                if let Some(e) = t[1..].find(q) {
                    let v = &t[1..1 + e];
                    if !v.is_empty() && !v.starts_with('#') && !v.to_ascii_lowercase().starts_with("javascript:") && !logs_out(v) {
                        return Some(v.to_string());
                    }
                }
            }
            from += p + k.len();
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// UniBox / Unisoft (Wifi-soft): an HTML form (handled like `Form`).
    Unibox,
    Sophos,
    Fortinet,
    Form,
}

fn kind(url: &str, html: &str) -> Kind {
    let (u, h) = (url.to_ascii_lowercase(), html.to_ascii_lowercase());
    let port = parts(&u).map(|p| p.2);
    if ["unibox", "wifisoft", "wifi-soft", "unisoft"].iter().any(|k| u.contains(k) || h.contains(k)) {
        Kind::Unibox
    } else if u.contains("fgtauth") || u.contains("/keepalive?") || matches!(port, Some(1000 | 1003)) || h.contains("fgtauth") || (input_value(html, "magic").is_some() && h.contains("4tredir")) {
        Kind::Fortinet
    } else if port == Some(8090) || u.contains("httpclient.html") || h.contains("login.xml") || h.contains("cyberoam") || h.contains("sophos") {
        Kind::Sophos
    } else {
        Kind::Form
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Login {
    Ok,
    /// The portal said no (bad password, account limit): don't retry.
    Denied,
    Unknown,
}

fn sophos(xml: &str) -> Login {
    let l = xml.to_ascii_lowercase();
    if l.contains("<![cdata[live]]>") || l.contains("you are signed in as") || l.contains("successfully logged in") {
        Login::Ok
    } else if ["invalid user name/password", "login failed", "maximum login limit"].iter().any(|k| l.contains(k)) {
        Login::Denied
    } else {
        Login::Unknown
    }
}

/// Cyberoam keep-alive reply: still signed in?
fn sophos_live(xml: &str) -> bool {
    let l = xml.to_ascii_lowercase();
    !l.contains("login_again") && (l.contains("<![cdata[ack]]>") || l.contains("<![cdata[live]]>"))
}

fn looks_user(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ["user", "uid", "uname", "login", "mail"].iter().any(|k| n.contains(k))
}
fn looks_pass(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(), "password" | "pass" | "pwd" | "passwd" | "pword")
}

#[derive(Debug, PartialEq)]
struct FormReq {
    action: String,
    post: bool,
    body: String,
}

/// Fill one form's inputs (`form` = the `<form …>` attributes, None for a script-driven page).
fn fill(form: Option<&str>, inputs: &[&str], page: &str, fallback_action: Option<String>, user: &str, pass: &str) -> Option<FormReq> {
    let ty = |t: &str| attr(t, "type").unwrap_or_else(|| "text".into()).to_ascii_lowercase();
    let named: Vec<(&str, String, String)> = inputs.iter().filter_map(|t| Some((*t, ty(t), attr(t, "name").filter(|n| !n.is_empty())?))).collect();
    let is_pass = |k: &str, n: &str| k == "password" || (k == "text" && looks_pass(n));
    let texty = |k: &str| matches!(k, "text" | "email" | "tel");
    let pi = named.iter().position(|(_, k, n)| is_pass(k, n));
    let ui = named.iter().position(|(_, k, n)| texty(k) && looks_user(n) && !looks_pass(n)).or_else(|| named.iter().position(|(_, k, n)| texty(k) && !is_pass(k, n)));
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut submit = false;
    for (i, (t, k, n)) in named.iter().enumerate() {
        let v = match k.as_str() {
            _ if Some(i) == pi => pass.to_string(),
            _ if Some(i) == ui => user.to_string(),
            "password" => pass.to_string(), // a second (confirm) password box
            // UniBox: a hidden user name its script fills from the visible box, "name@realm".
            "hidden" if ui.is_some() && looks_user(n) && attr(t, "value").unwrap_or_default().is_empty() => match named.iter().find(|(_, _, n)| n.eq_ignore_ascii_case("realm")).and_then(|(t, ..)| attr(t, "value")).filter(|r| !r.is_empty()) {
                Some(realm) => format!("{}@{realm}", user.split('@').next().unwrap_or(user)),
                None => user.to_string(),
            },
            "submit" if !submit => {
                submit = true;
                attr(t, "value").unwrap_or_default()
            }
            // Ticked as a person would (usually "I accept the terms").
            "checkbox" => attr(t, "value").unwrap_or_else(|| "on".into()),
            "radio" if attr(t, "checked").is_none() => continue,
            "submit" | "button" | "image" | "reset" | "file" => continue,
            _ => attr(t, "value").unwrap_or_default(),
        };
        pairs.push((n.clone(), v));
    }
    // A script-built login with no named boxes: the usual names.
    if pi.is_none() {
        if form.is_some() || fallback_action.is_none() {
            return None;
        }
        if ui.is_none() {
            pairs.push(("username".into(), user.into()));
        }
        pairs.push(("password".into(), pass.into()));
    }
    let action = form.and_then(|f| attr(f, "action")).filter(|a| !a.trim().is_empty() && !a.trim().to_ascii_lowercase().starts_with("javascript:")).or(fallback_action);
    let action = action.map(|a| join(page, &a)).unwrap_or_else(|| page.split('#').next().unwrap_or(page).to_string());
    let post = form.map_or(true, |f| attr(f, "method").is_some_and(|m| m.eq_ignore_ascii_case("post")));
    let body = pairs.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&");
    Some(FormReq { action, post, body })
}

/// The login request for a page: the first `<form>` with a password box; else (a page that
/// builds its login in script) a POST of the page's inputs to the URL its script points at.
fn form_request(html: &str, page: &str, user: &str, pass: &str) -> Option<FormReq> {
    let low = html.to_ascii_lowercase();
    let mut i = 0;
    while let Some(k) = low[i..].find("<form") {
        let s = i + k;
        let e = low[s + 5..].find("</form").map_or(low.len(), |e| s + 5 + e);
        let chunk = &html[s..e];
        if let Some(f) = tags(chunk, "form").first() {
            let mut inputs = tags(chunk, "input");
            inputs.extend(tags(chunk, "button").into_iter().filter(|b| attr(b, "type").is_some_and(|t| t.eq_ignore_ascii_case("submit"))));
            if let Some(r) = fill(Some(f), &inputs, page, None, user, pass) {
                return Some(r);
            }
        }
        i = e;
    }
    if !has_password(html) {
        return None; // any page with a script: not something to give a password to
    }
    // ponytail: guesses the target from inline script; tailor from portal-debug.html once seen.
    let target = quoted_after(html, &[".action", "action:", "url:"]).or_else(|| ["login.php", "/userlogin", "login.cgi", "/login"].iter().find_map(|n| url_around(html, n)));
    fill(None, &tags(html, "input"), page, target, user, pass)
}

fn has_password(html: &str) -> bool {
    tags(html, "input").iter().any(|t| attr(t, "type").is_some_and(|k| k.eq_ignore_ascii_case("password")))
}

/// What gets written to portal-debug.html: the page with its URL (query values naming the user
/// dropped), every occurrence of the user name / password redacted.
fn debug_dump(url: &str, html: &str, user: &str, pass: &str) -> String {
    let (base, q) = url.split('#').next().unwrap_or("").split_once('?').unwrap_or((url, ""));
    let keep: Vec<&str> = q.split('&').filter(|kv| !kv.is_empty()).filter(|kv| kv.split_once('=').map_or(true, |(k, v)| !looks_user(k) && !v.eq_ignore_ascii_case(&enc(user)) && !v.eq_ignore_ascii_case(user))).collect();
    let url = if keep.is_empty() { base.to_string() } else { format!("{base}?{}", keep.join("&")) };
    let mut out = format!("<!-- portal: {url} -->\n{html}");
    for s in [pass, user, &enc(user)] {
        if !s.is_empty() {
            out = out.replace(s, "[redacted]");
        }
    }
    let mut n = out.len().min(512 * 1024);
    while !out.is_char_boundary(n) {
        n -= 1;
    }
    out.truncate(n);
    out
}

// ───────────────────────────── HTTP ─────────────────────────────

#[derive(Default)]
struct Resp {
    code: u16,
    location: Option<String>,
    /// Raw Set-Cookie values (with their attributes).
    cookies: Vec<String>,
    body: String,
    /// Served as ISO-8859-1 / Windows-1252 (its form goes back in that charset).
    latin1: bool,
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Every value of header `name` in a response head.
fn headers<'a>(head: &'a str, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    head.lines().skip(1).filter_map(|l| l.split_once(':')).filter(move |(k, _)| k.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim())
}

fn chunked(head: &str) -> bool {
    headers(head, "transfer-encoding").any(|v| v.to_ascii_lowercase().contains("chunked"))
}

/// Chunked transfer-coding → the body (a truncated tail is kept as far as it goes).
fn dechunk(b: &[u8]) -> Vec<u8> {
    let (mut out, mut i) = (Vec::new(), 0);
    while let Some(e) = find(&b[i..], b"\r\n") {
        let size = std::str::from_utf8(&b[i..i + e]).ok().and_then(|l| usize::from_str_radix(l.split(';').next()?.trim(), 16).ok());
        let Some(n) = size.filter(|&n| n > 0) else { break };
        i += e + 2;
        let end = i.saturating_add(n).min(b.len()); // the size is the network's word
        out.extend_from_slice(&b[i..end]);
        i = (end + 2).min(b.len());
    }
    out
}

/// A whole response has arrived (portals that keep the connection open despite
/// `Connection: close` would otherwise cost a read timeout per request).
fn complete(buf: &[u8]) -> bool {
    let Some(he) = find(buf, b"\r\n\r\n") else { return false };
    let head = String::from_utf8_lossy(&buf[..he]);
    let body = &buf[he + 4..];
    if chunked(&head) {
        return body.starts_with(b"0\r\n\r\n") || body.ends_with(b"\r\n0\r\n\r\n");
    }
    let len = headers(&head, "content-length").next().and_then(|v| v.parse::<usize>().ok());
    match len {
        Some(n) => body.len() >= n,
        None => head.split_whitespace().nth(1).is_some_and(|c| c == "204" || c == "304"),
    }
}

/// The page's charset is a Latin-1 family one (header, else `<meta charset>`).
fn is_latin1(head: &str, body: &[u8]) -> bool {
    let cs = |s: &str| {
        let l = s.to_ascii_lowercase();
        let i = l.find("charset=")? + 8;
        Some(l[i..].trim_start_matches(['"', '\'']).chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect::<String>())
    };
    let found = headers(head, "content-type").find_map(cs).or_else(|| cs(&String::from_utf8_lossy(&body[..body.len().min(4096)])));
    found.is_some_and(|c| matches!(c.as_str(), "iso-8859-1" | "iso8859-1" | "latin1" | "latin-1" | "windows-1252" | "cp1252"))
}

fn parse_resp(raw: &[u8]) -> Option<Resp> {
    let (head, body) = match find(raw, b"\r\n\r\n") {
        Some(i) => (&raw[..i], &raw[i + 4..]),
        None => (raw, &[][..]),
    };
    let head = String::from_utf8_lossy(head);
    let code = head.lines().next()?.split_whitespace().nth(1)?.parse().ok()?;
    let body = if chunked(&head) { dechunk(body) } else { body.to_vec() };
    // ponytail: we ask for identity; a portal that compresses anyway reads as an empty page
    // (no inflate without a dependency) and the re-probe reports it as not signed in.
    let compressed = headers(&head, "content-encoding").any(|v| !v.is_empty() && !v.eq_ignore_ascii_case("identity"));
    let latin1 = is_latin1(&head, &body);
    let text = if compressed {
        String::new()
    } else if latin1 {
        body.iter().map(|&b| b as char).collect()
    } else {
        String::from_utf8_lossy(&body).into_owned()
    };
    let location = headers(&head, "location").next().map(String::from);
    let cookies = headers(&head, "set-cookie").map(String::from).collect();
    Some(Resp { code, location, cookies, body: text, latin1 })
}

/// A Set-Cookie on a response from `host` → (domain it belongs to, "name=value", delete?).
/// A Domain attribute only counts for `host` itself or a parent of it.
fn set_cookie(v: &str, host: &str) -> Option<(String, String, bool)> {
    let mut parts = v.split(';');
    let pair = parts.next()?.trim();
    let (name, value) = pair.split_once('=')?;
    if name.trim().is_empty() {
        return None;
    }
    let (mut domain, mut gone) = (host.to_ascii_lowercase(), value.trim().is_empty());
    for a in parts {
        let (k, val) = a.split_once('=').unwrap_or((a, ""));
        let (k, val) = (k.trim().to_ascii_lowercase(), val.trim());
        if k == "domain" {
            let d = val.trim_start_matches('.').to_ascii_lowercase();
            if !d.is_empty() && domain_match(host, &d) {
                domain = d;
            }
        } else if (k == "max-age" && val.parse::<i64>().is_ok_and(|n| n <= 0)) || (k == "expires" && val.contains("1970")) {
            gone = true;
        }
    }
    Some((domain, pair.to_string(), gone))
}

fn domain_match(host: &str, domain: &str) -> bool {
    let h = host.to_ascii_lowercase();
    h == domain || h.ends_with(&format!(".{domain}"))
}

const TIMEOUT: Duration = Duration::from_secs(5);

/// One sign-in session: a cookie jar (by domain, so redirects between a portal's hosts keep
/// the session), GET or (with a body) POST.
#[derive(Default)]
struct Client {
    /// (domain, "name=value").
    cookies: Vec<(String, String)>,
    /// The password being used; a request carrying it goes only to `allowed` origins.
    pass: String,
    allowed: Vec<String>,
    /// The origin a request was stopped for.
    ask: Option<String>,
}

impl Client {
    /// Does this request carry the password (in its address or body, however encoded)?
    fn sends_login(&self, url: &str, body: Option<&str>) -> bool {
        let raw = format!("{url}\n{}", body.unwrap_or(""));
        !self.pass.is_empty() && (raw.contains(&self.pass) || raw.contains(&enc_latin1(&self.pass)) || super::phonedrop::url_decode(&raw).contains(&self.pass))
    }

    /// Every request of a sign-in goes through here, redirects and self-submitting pages too.
    fn req(&mut self, url: &str, body: Option<&str>) -> Option<Resp> {
        let (https, host, port, path) = parts(url)?;
        let to = origin(url)?.to_ascii_lowercase();
        if self.sends_login(url, body) && !self.allowed.contains(&to) {
            self.ask = Some(to);
            return None;
        }
        if https {
            return https_req(url, body);
        }
        use std::net::{TcpStream, ToSocketAddrs};
        let mut c = (host.as_str(), port).to_socket_addrs().ok()?.find_map(|a| TcpStream::connect_timeout(&a, TIMEOUT).ok())?;
        let _ = c.set_read_timeout(Some(TIMEOUT));
        let _ = c.set_write_timeout(Some(TIMEOUT));
        let jar: Vec<&str> = self.cookies.iter().filter(|(d, _)| domain_match(&host, d)).map(|(_, c)| c.as_str()).collect();
        let cookie = if jar.is_empty() { String::new() } else { format!("Cookie: {}\r\n", jar.join("; ")) };
        let auth = if port == 80 { host.clone() } else { format!("{host}:{port}") };
        // identity: we can't inflate gzip (no dependency for it).
        let head = format!("Host: {auth}\r\nUser-Agent: Mozilla/5.0 (Windows NT 10.0; Win64; x64)\r\nAccept: text/html,*/*\r\nAccept-Encoding: identity\r\n{cookie}Connection: close\r\n");
        let req = match body {
            Some(b) => format!("POST {path} HTTP/1.0\r\n{head}Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{b}", b.len()),
            None => format!("GET {path} HTTP/1.0\r\n{head}\r\n"),
        };
        c.write_all(req.as_bytes()).ok()?;
        // Read to close or to the end of the message (some portals keep the connection open or
        // chunk even for HTTP/1.0), with a hard deadline and size cap.
        let (t, mut buf, mut chunk) = (Instant::now(), Vec::new(), [0u8; 8192]);
        while t.elapsed() < Duration::from_secs(8) && buf.len() < 1 << 20 && !complete(&buf) {
            match c.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        let r = parse_resp(&buf)?;
        for (domain, pair, gone) in r.cookies.iter().filter_map(|v| set_cookie(v, &host)) {
            let name = pair.split('=').next().unwrap_or("").to_string();
            self.cookies.retain(|(d, c)| !(*d == domain && c.split('=').next() == Some(name.as_str())));
            if !gone {
                self.cookies.push((domain, pair));
            }
        }
        Some(r)
    }

    /// GET the sign-in page, following where it leads: (final URL, page).
    fn page(&mut self, url: &str) -> Option<(String, Resp)> {
        self.follow(url.to_string(), None)
    }

    /// Request `url` and go on as a browser would: redirects (HTTP and, on pages without a
    /// password box, meta/script ones) and pages that submit themselves.
    fn follow(&mut self, mut url: String, mut body: Option<String>) -> Option<(String, Resp)> {
        for _ in 0..8 {
            let r = self.req(&url, body.take().as_deref())?;
            let next = match r.code {
                300..=399 => r.location.clone().map(|l| (join(&url, &l), None)),
                200 if !has_password(&r.body) => match auto_submit(&r.body, &url) {
                    Some(f) if f.post => Some((f.action, Some(f.body))),
                    Some(f) => Some((with_query(&f.action, &f.body), None)),
                    None => page_redirect(&r.body).map(|n| (join(&url, &n), None)),
                },
                _ => None,
            };
            match next.filter(|(n, _)| origin(n).is_some()) {
                Some((n, b)) => (url, body) = (n, b),
                None => return Some((url, r)),
            }
        }
        None
    }
}

/// A gateway on the local network: nobody can issue it a proper certificate.
fn private_ip(host: &str) -> bool {
    host.parse::<std::net::Ipv4Addr>().is_ok_and(|a| a.is_private() || a.is_loopback() || a.is_link_local())
}

/// HTTPS portals (rare): WinRT HttpClient, no auto-redirects, its own cookie jar. Self-signed
/// certs are accepted from a private-IP gateway only: a named portal must prove its name, or a
/// hotspot faking it would get the login. Polled with a deadline, never `.get()`.
fn https_req(url: &str, body: Option<&str>) -> Option<Resp> {
    use super::calendar::wait_p;
    use windows::Foundation::Uri;
    use windows::Security::Cryptography::Certificates::ChainValidationResult;
    use windows::Storage::Streams::UnicodeEncoding;
    use windows::Web::Http::Filters::HttpBaseProtocolFilter;
    use windows::Web::Http::{HttpClient, HttpStringContent};
    let f = HttpBaseProtocolFilter::new().ok()?;
    let _ = f.SetAllowAutoRedirect(false);
    if let (true, Ok(ign)) = (parts(url).is_some_and(|p| private_ip(&p.1)), f.IgnorableServerCertificateErrors()) {
        for e in [ChainValidationResult::Untrusted, ChainValidationResult::InvalidName, ChainValidationResult::Expired] {
            let _ = ign.Append(e);
        }
    }
    let c = HttpClient::Create(&f).ok()?;
    let uri = Uri::CreateUri(&HSTRING::from(url)).ok()?;
    let op = match body {
        Some(b) => c.PostAsync(&uri, &HttpStringContent::CreateFromStringWithEncodingAndMediaType(&HSTRING::from(b), UnicodeEncoding::Utf8, &HSTRING::from("application/x-www-form-urlencoded")).ok()?),
        None => c.GetAsync(&uri),
    }
    .ok()?;
    let r = wait_p(&op, TIMEOUT.as_millis())?;
    let code = r.StatusCode().map(|c| c.0.clamp(0, 999) as u16).unwrap_or(0);
    let location = r.Headers().and_then(|h| h.Location()).and_then(|u| u.AbsoluteUri()).map(|h| h.to_string()).ok();
    let body = r.Content().and_then(|c| c.ReadAsStringAsync()).ok().and_then(|op| wait_p(&op, TIMEOUT.as_millis())).map(|h| h.to_string()).unwrap_or_default();
    Some(Resp { code, location, cookies: Vec::new(), body, latin1: false })
}

/// A GET form's address: its fields go in the query.
fn with_query(action: &str, body: &str) -> String {
    format!("{action}{}{body}", if action.contains('?') { '&' } else { '?' })
}

fn now_ms() -> String {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0).to_string()
}

// ───────────────────────────── sign-in ─────────────────────────────

/// Pinging this keeps the session alive (portals that log idle users out).
pub(super) enum Keep {
    Sophos { origin: String, user: String },
    Fortinet(String),
}

impl Keep {
    pub(super) fn every(&self) -> Duration {
        Duration::from_secs(if matches!(self, Keep::Sophos { .. }) { 180 } else { 240 })
    }

    /// Some(false) = the portal says we're signed out; None = no answer.
    pub(super) fn ping(&self) -> Option<bool> {
        let mut c = Client::default();
        match self {
            Keep::Sophos { origin, user } => c.req(&format!("{origin}/live?mode=192&username={}&a={}&producttype=0", enc(user), now_ms()), None).map(|r| sophos_live(&r.body)),
            Keep::Fortinet(url) => c.req(url, None).map(|r| r.code == 200 && !r.body.to_ascii_lowercase().contains("fgtauth")),
        }
    }
}

pub(super) struct Attempt {
    pub login: Login,
    pub keep: Option<Keep>,
    /// The sign-in page as served (for portal-debug.html).
    pub url: String,
    pub page: String,
    /// The login was not sent: it would have gone to this address, which the user hasn't
    /// approved for this network.
    pub ask: Option<String>,
}

/// Where the portal at `url` would have the login sent (asks the portal, sends no login).
pub(super) fn login_origin(url: &str) -> Option<String> {
    let (url, r) = Client::default().page(url)?;
    let to = match kind(&url, &r.body) {
        Kind::Sophos | Kind::Fortinet => url,
        Kind::Unibox | Kind::Form => form_request(&r.body, &url, "", "")?.action,
    };
    origin(&to).map(|o| o.to_ascii_lowercase())
}

/// One sign-in try against `ssid`'s portal at `url` (worker threads only; every request ≤ ~13 s).
pub(super) fn sign_in(ssid: &str, url: &str, user: &str, pass: &str) -> Attempt {
    let mut c = Client { pass: pass.into(), allowed: hosts().remove(ssid).unwrap_or_default(), ..Default::default() };
    let (url, page, latin1) = match c.page(url) {
        Some((u, r)) => (u, r.body, r.latin1),
        None => (url.to_string(), String::new(), false),
    };
    let (login, keep) = match kind(&url, &page) {
        Kind::Sophos => match origin(&url) {
            Some(o) => {
                let body = form(&[("mode", "191"), ("username", user), ("password", pass), ("a", &now_ms()), ("producttype", "0")]);
                let l = c.req(&format!("{o}/login.xml"), Some(&body)).map_or(Login::Unknown, |r| sophos(&r.body));
                (l, (l == Login::Ok).then(|| Keep::Sophos { origin: o, user: user.into() }))
            }
            None => (Login::Unknown, None),
        },
        Kind::Fortinet => {
            let magic = input_value(&page, "magic").or_else(|| url.split_once("fgtauth?").map(|(_, m)| m.to_string()));
            match (magic, origin(&url)) {
                (Some(magic), Some(o)) => {
                    let redir = input_value(&page, "4Tredir").unwrap_or_default();
                    let body = form(&[("4Tredir", &redir), ("magic", &magic), ("username", user), ("password", pass)]);
                    match c.req(&format!("{o}/"), Some(&body)) {
                        Some(r) => {
                            let keep = url_around(&r.body, "keepalive?").or(r.location.clone().filter(|l| l.contains("keepalive?"))).map(|k| join(&format!("{o}/"), &k));
                            let l = if keep.is_some() {
                                Login::Ok
                            } else if input_value(&r.body, "magic").is_some() || r.body.to_ascii_lowercase().contains("failed") {
                                Login::Denied
                            } else {
                                Login::Unknown
                            };
                            (l, keep.map(Keep::Fortinet))
                        }
                        None => (Login::Unknown, None),
                    }
                }
                _ => (Login::Unknown, None),
            }
        }
        Kind::Unibox | Kind::Form => match form_request(&page, &url, user, pass) {
            Some(f) => {
                let body = if latin1 { latin1_body(&f.body) } else { f.body };
                // Many portals answer with more hops (a status page, or a form that takes the
                // sign-in to the gateway) that complete it: follow them, cookies and all.
                let r = if f.post { c.follow(f.action, Some(body)) } else { c.page(&with_query(&f.action, &body)) };
                // The login form again = refused; anything else is judged by the re-probe.
                (if r.is_some_and(|(_, r)| r.code == 200 && has_password(&r.body)) { Login::Denied } else { Login::Unknown }, None)
            }
            None => (Login::Unknown, None),
        },
    };
    Attempt { login, keep, url, page, ask: c.ask }
}

/// %APPDATA%\LumiBar\portal-debug.html: the portal page (credentials redacted), so a handler
/// can be tailored to it later. Overwritten each time.
pub(super) fn save_debug(a: &Attempt, user: &str, pass: &str) {
    if let Some(d) = crate::install::data_root("APPDATA").map(|p| std::path::PathBuf::from(p).join(crate::DATA_DIR)) {
        let _ = std::fs::create_dir_all(&d);
        let _ = std::fs::write(d.join("portal-debug.html"), debug_dump(&a.url, &a.page, user, pass));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const U: &str = "u@x";
    const P: &str = "p@ss w&rd";

    #[test]
    fn url_encoding_and_joining() {
        assert_eq!(enc(P), "p%40ss+w%26rd");
        assert_eq!(enc("a-b_c.d*~é"), "a-b_c.d*%7E%C3%A9");
        assert_eq!(form(&[("username", U), ("password", P)]), "username=u%40x&password=p%40ss+w%26rd");
        let base = "http://10.1.2.3:8090/portal/login.html?x=1#f";
        assert_eq!(origin(base).unwrap(), "http://10.1.2.3:8090");
        assert_eq!(parts(base).unwrap(), (false, "10.1.2.3".into(), 8090, "/portal/login.html?x=1".into()));
        assert_eq!(parts("http://gw").unwrap(), (false, "gw".into(), 80, "/".into()));
        assert_eq!(join(base, "/login.xml"), "http://10.1.2.3:8090/login.xml");
        assert_eq!(join(base, "auth.php"), "http://10.1.2.3:8090/portal/auth.php");
        assert_eq!(join(base, "./auth.php"), "http://10.1.2.3:8090/portal/auth.php");
        assert_eq!(join(base, "?a=2"), "http://10.1.2.3:8090/portal/login.html?a=2");
        assert_eq!(join(base, "//other/x"), "http://other/x");
        assert_eq!(join("http://gw", "a"), "http://gw/a");
        assert_eq!(join(base, "https://x.y/z"), "https://x.y/z");
        assert_eq!(origin("file:///C:/x"), None);
    }

    #[test]
    fn portal_kinds() {
        assert_eq!(kind("http://172.16.0.1:8090/httpclient.html", ""), Kind::Sophos);
        assert_eq!(kind("http://gw/login.html", "<script src=x></script>Cyberoam"), Kind::Sophos);
        assert_eq!(kind("http://10.0.0.1:1000/fgtauth?0a1b2c", ""), Kind::Fortinet);
        assert_eq!(kind("https://10.0.0.1:1003/", ""), Kind::Fortinet);
        assert_eq!(kind("http://gw/", "<input type=hidden name=magic value=1><input name=4Tredir>"), Kind::Fortinet);
        assert_eq!(kind("http://192.168.100.1/", "<title>UniBox Login</title>"), Kind::Unibox);
        assert_eq!(kind("http://uniboxlogin.wifisoft.com/login", ""), Kind::Unibox);
        assert_eq!(kind("http://10.0.0.1/", "Powered by Unisoft"), Kind::Unibox);
        assert_eq!(kind("http://login.campus.edu/", "<form><input type=password></form>"), Kind::Form);
    }

    #[test]
    fn sophos_replies() {
        assert_eq!(sophos("<requestresponse><status><![CDATA[LIVE]]></status><message><![CDATA[You are signed in as {username}]]></message></requestresponse>"), Login::Ok);
        assert_eq!(sophos("<message><![CDATA[You have successfully logged in]]></message>"), Login::Ok);
        assert_eq!(sophos("<status><![CDATA[LOGIN]]></status><message><![CDATA[Invalid user name/password. Please contact the administrator]]></message>"), Login::Denied);
        assert_eq!(sophos("<message>Login failed. You have reached the maximum login limit.</message>"), Login::Denied);
        assert_eq!(sophos(""), Login::Unknown);
        assert!(sophos_live("<requestresponse><ack><![CDATA[ack]]></ack></requestresponse>"));
        assert!(!sophos_live("<requestresponse><ack><![CDATA[login_again]]></ack></requestresponse>"));
        assert!(!sophos_live(""));
    }

    #[test]
    fn fortinet_fields() {
        let page = r#"<form action="/" method="post"><input type="hidden" name="4Tredir" value="http://www.msftconnecttest.com/redirect"><input type="hidden" name="magic" value="0a1b2c3d4e5f"><input type="text" name="username"><input type="password" name="password"></form>"#;
        assert_eq!(input_value(page, "magic").unwrap(), "0a1b2c3d4e5f");
        assert_eq!(input_value(page, "4tredir").unwrap(), "http://www.msftconnecttest.com/redirect");
        let ok = r#"<script>window.location="http://10.0.0.1:1000/keepalive?0102030405";</script>"#;
        assert_eq!(url_around(ok, "keepalive?").unwrap(), "http://10.0.0.1:1000/keepalive?0102030405");
        assert_eq!(url_around("<a href=/keepalive?ab>", "keepalive?").unwrap(), "/keepalive?ab");
    }

    #[test]
    fn generic_form() {
        let html = r#"<html><form id=s action="/search"><input name=q></form>
            <FORM Method='POST' action='auth.php?zone=lan&amp;r=1'>
              <input type="hidden" name="csrf" value="a&quot;b">
              <input type=text name=auth_user value="">
              <input type="password" name="auth_pass">
              <input type="checkbox" name="terms">
              <input type="radio" name="lang" value="en" checked><input type="radio" name="lang" value="hi">
              <input type="submit" name="accept" value="Log in"><input type=submit name=other value=x>
            </FORM></html>"#;
        let f = form_request(html, "http://gw:8002/index.php?zone=lan", U, P).unwrap();
        assert_eq!(f, FormReq { action: "http://gw:8002/auth.php?zone=lan&r=1".into(), post: true, body: "csrf=a%22b&auth_user=u%40x&auth_pass=p%40ss+w%26rd&terms=on&lang=en&accept=Log+in".into() });
        // GET form, no action: back to the page itself; email box as the user field.
        let f = form_request(r#"<form><input type=email name=e><input type=password name=pw></form>"#, "http://gw/l#x", U, P).unwrap();
        assert_eq!((f.action.as_str(), f.post, f.body.as_str()), ("http://gw/l", false, "e=u%40x&pw=p%40ss+w%26rd"));
        assert!(form_request("<form><input name=q></form>", "http://gw/", U, P).is_none());
    }

    #[test]
    fn unibox_style_pages() {
        // Plausible UniBox page: hidden fields, uname/pwd (pwd as a text box), relative action.
        let html = r#"<div class="unibox"><form name="frmLogin" method="post" action="userlogin/verify.php">
            <input type="hidden" name="mac" value="aa:bb:cc:dd:ee:ff"><input type="hidden" name="ip" value="192.168.100.23">
            <input type="hidden" name="url" value="http://www.msftconnecttest.com/redirect">
            <input type="text" name="uname" placeholder="Username"><input type="password" name="pwd">
            <button type="submit">Login</button></form></div>"#;
        assert_eq!(kind("http://192.168.100.1/login/index.php", html), Kind::Unibox);
        let f = form_request(html, "http://192.168.100.1/login/index.php?mac=aa", U, P).unwrap();
        assert_eq!(f.action, "http://192.168.100.1/login/userlogin/verify.php");
        assert!(f.post);
        assert_eq!(f.body, "mac=aa%3Abb%3Acc%3Add%3Aee%3Aff&ip=192.168.100.23&url=http%3A%2F%2Fwww.msftconnecttest.com%2Fredirect&uname=u%40x&pwd=p%40ss+w%26rd");
        // Script-built login (no <form>): POST the page's boxes to the URL its script uses.
        let js = r#"<input id=u name="userid"><input id=p type=password name="pass"><a onclick="go()">Login</a>
            <script>function go(){ $.ajax({ url: "/userlogin/auth.php", type: "POST" }); }</script>"#;
        let f = form_request(js, "http://192.168.100.1/", U, P).unwrap();
        assert_eq!(f, FormReq { action: "http://192.168.100.1/userlogin/auth.php".into(), post: true, body: "userid=u%40x&pass=p%40ss+w%26rd".into() });
        let js = r#"<script>document.f.action = 'login.php'; document.f.submit();</script>"#;
        assert_eq!(form_request(js, "http://gw/p/", U, P), None, "no password box: not a login page");
        let js = format!("<input type=password id=p>{js}"); // a box without a name
        assert_eq!(form_request(&js, "http://gw/p/", U, P).unwrap().body, "username=u%40x&password=p%40ss+w%26rd");
        // Interstitial: no login of its own → follow its redirect.
        assert_eq!(page_redirect(r#"<meta http-equiv="refresh" content="0; URL='http://192.168.100.1/login'">"#).unwrap(), "http://192.168.100.1/login");
        assert_eq!(page_redirect(r#"<script>window.location.href = "/portal";</script>"#).unwrap(), "/portal");
    }

    /// A campus UniBox portal, as served (names, session and device ids replaced).
    const WAIT_PAGE: &str = r#"<html><head><title>User State</title></head><body><b>Processing your request. Please wait...</b></body></html>
	<!DOCTYPE html><html>
	<body onload='document.redir.submit()'>
	<form name='redir' action="/onboardPortalEngine/redir.php?controllername=campus_cont&origurl=http://www.msftconnecttest.com/connecttest.txt" method='POST'>
	<input type='hidden' name='controllername' value='campus_cont'>
	<input type='hidden' name='origurl' value='http://www.msftconnecttest.com/connecttest.txt'>
	<input type='hidden' name='logout' value=>
	<input type='hidden' name='isrealrequest' value=1>
	</form></body></html>"#;
    const LOGIN_PAGE: &str = r#"<form class="form-vertical login-form" action="https://unibox.portal.example/onboardPortalEngine/login.php" name="loginform" method="post" onsubmit="return process_params_login(this,'campus');">
        <input type="hidden" name="username" value=""><input type="hidden" name="button" value='Login'>
        <input type="hidden" name="controllerProfileId" value= "5" /><input type="hidden" name="realm" value= "campus" /><input type="hidden" name="sid" value= "s1" />
        <input class="m-wrap" type="text" autocomplete="off" placeholder="Username" name="uname"/>
        <input class="m-wrap" type="password" placeholder="Password" name="password" onpaste="return false"/>
        <button type="submit" class="btn blue" name="submitLogin" id="submit">Login</button></form>
        <button type="button" class="close" data-dismiss="modal">x</button>"#;

    #[test]
    fn a_page_that_submits_itself_is_followed() {
        let url = "https://unibox.portal.example/onboardPortalEngine/redir.php?controllername=campus_cont";
        let f = auto_submit(WAIT_PAGE, url).expect("the waiting page leads on");
        assert!(f.post);
        assert_eq!(f.action, "https://unibox.portal.example/onboardPortalEngine/redir.php?controllername=campus_cont&origurl=http://www.msftconnecttest.com/connecttest.txt");
        assert_eq!(f.body, "controllername=campus_cont&origurl=http%3A%2F%2Fwww.msftconnecttest.com%2Fconnecttest.txt&logout=&isrealrequest=1");
        // Straight from a script after the form, as gateways do once the password is accepted.
        let f = auto_submit(r#"<form name=f action="http://10.0.0.1/login" method=post><input type=hidden name=username value=a><input type=hidden name=password value=b></form><script>document.f.submit();</script>"#, url).unwrap();
        assert_eq!((f.action.as_str(), f.body.as_str()), ("http://10.0.0.1/login", "username=a&password=b"));
        // Never: a login form, a button's script (a status page's "Log out"), or anything to log out.
        assert_eq!(auto_submit(LOGIN_PAGE, url), None);
        assert_eq!(auto_submit("<form name=f action=bye.php><input type=hidden name=sid value=1></form><script>function out(){ document.f.submit(); }</script>", url), None);
        assert_eq!(auto_submit("<body onload='document.f.submit()'><form name=f action=/logout.php><input type=hidden name=sid value=1></form>", url), None);
        assert_eq!(page_redirect("<script>function out(){ location.href = 'logout.php'; }</script>"), None);
    }

    #[test]
    fn a_realm_login_is_filled_as_its_script_does() {
        let page = "https://unibox.portal.example//portals/Campus-Student/index.php?sid=s1";
        let f = form_request(LOGIN_PAGE, page, "someone", P).unwrap();
        assert_eq!(f.action, "https://unibox.portal.example/onboardPortalEngine/login.php");
        assert_eq!(f.body, "username=someone%40campus&button=Login&controllerProfileId=5&realm=campus&sid=s1&uname=someone&password=p%40ss+w%26rd&submitLogin=");
        // Saved with a domain already: the script swaps it for the portal's.
        assert!(form_request(LOGIN_PAGE, page, "someone@campus.example", P).unwrap().body.starts_with("username=someone%40campus&"));
    }

    #[test]
    fn http_responses() {
        // Chunked body (some portals chunk even for HTTP/1.0), split mid-tag, with an extension.
        let raw: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nSet-Cookie: PHPSESSID=abc; path=/; HttpOnly\r\nSet-Cookie: lang=en\r\n\r\n6\r\n<form \r\n19;ext=1\r\n><input type=password></f\r\n5\r\norm>\n\r\n0\r\n\r\n";
        assert!(complete(raw));
        assert!(!complete(&raw[..raw.len() - 7]));
        let r = parse_resp(raw).unwrap();
        assert_eq!(r.body, "<form ><input type=password></form>\n");
        assert!(has_password(&r.body) && !r.latin1);
        assert_eq!(r.cookies, ["PHPSESSID=abc; path=/; HttpOnly", "lang=en"]);
        // Content-Length ends the read without waiting for close; 204 has no body.
        assert!(complete(b"HTTP/1.1 302 Found\r\nLocation: /x\r\nContent-Length: 2\r\n\r\nok"));
        assert!(!complete(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nok"));
        assert!(!complete(b"HTTP/1.0 200 OK\r\n\r\n<html>")); // no length: read to close
        assert!(complete(b"HTTP/1.1 204 No Content\r\n\r\n"));
        // Latin-1 page: decoded byte for byte, and its form goes back in Latin-1.
        let r = parse_resp(b"HTTP/1.0 200 OK\r\nContent-Type: text/html; charset=ISO-8859-1\r\n\r\n<input name=c value=\"caf\xe9\">").unwrap();
        assert!(r.latin1);
        assert_eq!(input_value(&r.body, "c").unwrap(), "caf\u{e9}");
        assert!(parse_resp(b"HTTP/1.0 200 OK\r\n\r\n<meta charset=\"windows-1252\">").unwrap().latin1);
        assert!(!parse_resp(b"HTTP/1.0 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\r\ncaf\xc3\xa9").unwrap().latin1);
        assert_eq!(latin1_body("c=caf%C3%A9&u=a+b%2Bc&x="), "c=caf%E9&u=a+b%2Bc&x=");
        // Compressed despite Accept-Encoding: identity: treated as an empty page.
        assert_eq!(parse_resp(b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\n\r\n\x1f\x8b\x08").unwrap().body, "");
    }

    #[test]
    fn cookies_follow_the_portal_domain() {
        assert_eq!(set_cookie("sid=1; Domain=.portal.example; Path=/", "login.portal.example"), Some(("portal.example".into(), "sid=1".into(), false)));
        // A Domain the host doesn't belong to is ignored (kept for the host only).
        assert_eq!(set_cookie("sid=1; Domain=evil.example", "gw.portal.example"), Some(("gw.portal.example".into(), "sid=1".into(), false)));
        assert!(set_cookie("sid=; Max-Age=0", "gw").unwrap().2);
        assert!(set_cookie("sid=x; expires=Thu, 01 Jan 1970 00:00:00 GMT", "gw").unwrap().2);
        assert_eq!(set_cookie("garbage", "gw"), None);
        assert!(domain_match("a.portal.example", "portal.example") && !domain_match("notportal.example", "portal.example"));
    }

    #[test]
    fn the_login_goes_only_where_it_was_approved() {
        let c = Client { pass: P.into(), ..Default::default() };
        let body = form(&[("user", U), ("pw", P)]);
        assert!(c.sends_login("http://gw/login", Some(&body)));
        assert!(c.sends_login("http://gw/go?pw=p%40ss%20w%26rd", None), "handed on in a redirect");
        assert!(!c.sends_login("http://gw/status?user=u%40x", None));
        let c = Client { pass: "café".into(), ..Default::default() };
        assert!(c.sends_login("http://gw/", Some("pw=caf%E9")) && c.sends_login("http://gw/", Some("pw=caf%C3%A9")));
        // Not approved: stopped before anything is sent, and the address is asked about.
        let mut c = Client { pass: P.into(), allowed: vec!["https://portal.example".into()], ..Default::default() };
        assert!(c.req("http://Portal.example/login", Some(&body)).is_none());
        assert_eq!(c.ask.as_deref(), Some("http://portal.example"), "http is not the approved https");
        assert_eq!(origin("https://portal.example@evil.example/"), None);
        assert!(private_ip("192.168.1.1") && !private_ip("8.8.8.8") && !private_ip("portal.example"));
        assert_eq!(host_name("https://portal.example"), "portal.example");
        assert!(host_name(&format!("https://portal.example.{}.evil.example", "a".repeat(40))).ends_with(".evil.example"));
    }

    #[test]
    fn odd_replies_do_not_panic() {
        assert_eq!(url_around("\u{2003}/keepalive?ab ", "keepalive?").unwrap(), "/keepalive?ab");
        assert_eq!(dechunk(b"ffffffffffffffff\r\nabc"), b"abc");
        assert_eq!(dechunk(b"3\r\nabc\r\nffffffffffffffff\r\nde"), b"abcde");
    }

    #[test]
    fn debug_dump_redacts() {
        let d = debug_dump("http://gw/login?user=u%40x&mac=aa&id=u@x#f", "<p>Hi u@x, bad p@ss w&rd</p>", U, P);
        assert_eq!(d, "<!-- portal: http://gw/login?mac=aa -->\n<p>Hi [redacted], bad [redacted]</p>");
        assert!(!d.contains(U) && !d.contains(P));
        assert!(debug_dump("http://gw/", &"é".repeat(400_000), U, P).len() <= 512 * 1024);
    }

    /// Live check on the portal network: `cargo test --bin LumiBar live_portal -- --ignored --nocapture`.
    /// Prints the portal kind only (never credentials).
    #[test]
    #[ignore]
    fn live_portal_kind() {
        let mut c = Client::default();
        match c.page("http://www.msftconnecttest.com/redirect") {
            Some((u, r)) => println!("{:?} at {}", kind(&u, &r.body), origin(&u).unwrap_or_default()),
            None => println!("no answer"),
        }
    }
}
