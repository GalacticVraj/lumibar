//! Site logos (ChatGPT, WhatsApp Web, Claude, YouTube…) for web notifications and per-site
//! screen time. Fetched once from the site itself — its `<link rel="icon">` /
//! apple-touch-icon / favicon.ico, never a third-party icon service — and cached in
//! `%APPDATA%\LumiBar\site-icons\<host>`. A site without one leaves an empty file, retried after a week.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use windows::Win32::Graphics::Imaging::IWICBitmapSource;

use crate::gfx::decode_image;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36";

/// Hosts being fetched right now (any thread).
static FETCHING: Mutex<Vec<String>> = Mutex::new(Vec::new());

thread_local! {
    /// Decoded logos (UI thread).
    static MEM: RefCell<HashMap<String, IWICBitmapSource>> = RefCell::new(HashMap::new());
}

/// "web.whatsapp.com" from a URL or a notification's site line; None unless it's a plain host.
pub(crate) fn host_of(s: &str) -> Option<String> {
    let u = s.trim();
    if u.is_empty() || u.contains(char::is_whitespace) {
        return None;
    }
    let rest = u.split_once("://").map_or(u, |(_, r)| r);
    let host = rest.split(['/', '?', '#', ':']).next()?.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    let tld_ok = host.rsplit('.').next().is_some_and(|t| t.len() >= 2 && t.chars().all(|c| c.is_ascii_alphabetic()));
    let chars_ok = host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    (host.contains('.') && tld_ok && chars_ok && !host.starts_with('.')).then_some(host)
}

fn file(host: &str) -> PathBuf {
    crate::install::data_root("APPDATA").map(PathBuf::from).unwrap_or_default().join(crate::DATA_DIR).join("site-icons").join(host)
}

/// The site's logo if it's cached; otherwise starts fetching it (the next call has it).
pub(crate) fn logo(host: &str) -> Option<IWICBitmapSource> {
    if let Some(img) = MEM.with(|m| m.borrow().get(host).cloned()) {
        return Some(img);
    }
    let img = std::fs::read(file(host)).ok().filter(|b| !b.is_empty()).and_then(|b| decode_image(&b));
    match img {
        Some(img) => {
            MEM.with(|m| m.borrow_mut().insert(host.to_string(), img.clone()));
            Some(img)
        }
        None => {
            prefetch(host);
            None
        }
    }
}

/// Fetch the logo in the background unless it's cached (or failed in the last week).
pub(crate) fn prefetch(host: &str) {
    let f = file(host);
    if let Ok(m) = std::fs::metadata(&f) {
        let fresh_fail = m.len() == 0 && m.modified().ok().and_then(|t| SystemTime::now().duration_since(t).ok()).is_some_and(|d| d < Duration::from_secs(7 * 86_400));
        if m.len() > 0 || fresh_fail {
            return;
        }
    }
    {
        let mut busy = FETCHING.lock().unwrap_or_else(|e| e.into_inner());
        if busy.iter().any(|h| h == host) {
            return;
        }
        busy.push(host.to_string());
    }
    let host = host.to_string();
    std::thread::spawn(move || {
        let (bytes, answered) = fetch(&host);
        // Empty = "tried, none found"; offline, nothing is remembered.
        if bytes.is_some() || answered {
            if let Some(d) = f.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let _ = std::fs::write(&f, bytes.unwrap_or_default());
        }
        FETCHING.lock().unwrap_or_else(|e| e.into_inner()).retain(|h| *h != host);
    });
}

/// `answered` is set when the site replied at all, even with an error page.
fn curl(url: &str, max: &str, answered: &mut bool) -> Option<Vec<u8>> {
    // curl ships with Windows; only the site's own address is requested.
    let out = std::process::Command::new("curl.exe").args(["-s", "-f", "-L", "--max-time", "8", "--max-filesize", max, "-A", UA, url]).creation_flags(0x0800_0000).output().ok()?;
    *answered |= matches!(out.status.code(), Some(0 | 22 | 63)); // 22 = HTTP error, 63 = too big
    (out.status.success() && !out.stdout.is_empty()).then_some(out.stdout)
}

/// PNG, ICO, JPEG, GIF or WebP (SVG and HTML error pages are refused).
fn is_image(b: &[u8]) -> bool {
    b.starts_with(b"\x89PNG") || b.starts_with(&[0, 0, 1, 0]) || b.starts_with(&[0xFF, 0xD8]) || b.starts_with(b"GIF8") || (b.len() > 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP")
}

/// (the logo, did the site answer).
fn fetch(host: &str) -> (Option<Vec<u8>>, bool) {
    let mut answered = false;
    let mut urls = curl(&format!("https://{host}/"), "4000000", &mut answered).map(|page| icon_links(&String::from_utf8_lossy(&page), host)).unwrap_or_default();
    urls.push(format!("https://{host}/apple-touch-icon.png"));
    urls.push(format!("https://{host}/favicon.ico"));
    let img = urls.iter().find_map(|u| curl(u, "2000000", &mut answered).filter(|b| is_image(b)));
    (img, answered)
}

/// A quoted attribute's value from one tag (name matched case-insensitively).
fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let at = lower.find(&format!("{name}="))? + name.len() + 1;
    let q = tag[at..].chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let rest = &tag[at + 1..];
    Some(rest[..rest.find(q)?].to_string())
}

/// The page's icon links, best first: apple-touch-icon, then the largest `sizes`. SVG skipped
/// (Windows can't decode it).
fn icon_links(html: &str, host: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase(); // same byte offsets as `html`
    let mut found: Vec<(u32, String)> = Vec::new();
    let mut i = 0;
    while let Some(p) = lower[i..].find("<link") {
        let s = i + p;
        let Some(e) = lower[s..].find('>').map(|e| s + e) else { break };
        let tag = &html[s..e];
        i = e;
        let rel = attr(tag, "rel").unwrap_or_default().to_ascii_lowercase();
        let Some(href) = attr(tag, "href").filter(|h| !h.is_empty() && !h.starts_with("data:")) else { continue };
        if !rel.contains("icon") || href.to_ascii_lowercase().ends_with(".svg") || lower[s..e].contains("svg+xml") {
            continue;
        }
        let size = attr(tag, "sizes").and_then(|v| v.split(['x', 'X']).next().and_then(|n| n.trim().parse().ok())).unwrap_or(16);
        let score = if rel.contains("apple-touch-icon") { 10_000 } else { size };
        let url = if href.starts_with("http") {
            href
        } else if let Some(r) = href.strip_prefix("//") {
            format!("https://{r}")
        } else if href.starts_with('/') {
            format!("https://{host}{href}")
        } else {
            format!("https://{host}/{href}")
        };
        found.push((score, url.replace("&amp;", "&")));
    }
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.into_iter().map(|f| f.1).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        assert_eq!(host_of("web.whatsapp.com"), Some("web.whatsapp.com".into()));
        assert_eq!(host_of("https://www.youtube.com/watch?v=1"), Some("youtube.com".into()));
        assert_eq!(host_of("chatgpt.com/c/6afb"), Some("chatgpt.com".into()));
        assert_eq!(host_of("Hey, see you at 5"), None);
        assert_eq!(host_of("v2.0"), None);
        assert_eq!(host_of("192.168.1.1"), None);
        assert_eq!(host_of("localhost:3000"), None);
        assert_eq!(host_of("chrome://newtab"), None);
    }

    #[test]
    fn icon_links_best_first() {
        let html = r#"<head><link rel="icon" href="/cdn/favicon.svg" type="image/svg+xml"/>
            <LINK REL="icon" href="/cdn/favicon-48x48.png" sizes="48x48">
            <link rel="apple-touch-icon" href="/cdn/touch-180.png" sizes="180x180"/>
            <link rel="stylesheet" href="/a.css"><link rel='icon' href='//cdn.example.com/i.png'></head>"#;
        assert_eq!(icon_links(html, "chatgpt.com"), vec!["https://chatgpt.com/cdn/touch-180.png", "https://chatgpt.com/cdn/favicon-48x48.png", "https://cdn.example.com/i.png"]);
        assert!(is_image(b"\x89PNG\r\n") && !is_image(b"<!doctype html>"));
    }
}
