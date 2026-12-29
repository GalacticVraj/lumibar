//! The small local HTTP server's shared parts (Lumi Files): reading a request, and running
//! something on the UI thread from a server thread.

use std::io::Read;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crate::event;

const MAX_BODY: usize = 1 << 20;
/// How long a request waits for the UI thread before answering without it.
const UI_WAIT: Duration = Duration::from_secs(3);
/// The whole request (head and body) must arrive within this: a trickling client can't hold a slot.
const READ_WAIT: Duration = Duration::from_secs(5);

/// Run `f` on the UI thread and wait (bounded) for its result. None = the UI thread was busy, and
/// then `f` never runs (the caller already said it didn't happen, so a retry can't apply twice).
pub(in crate::plugins) fn on_ui<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    let claimed = Arc::new(AtomicBool::new(false));
    let c = claimed.clone();
    event::run_on_ui(move || {
        if !c.swap(true, Ordering::AcqRel) {
            let _ = tx.send(f());
        }
    });
    match rx.recv_timeout(UI_WAIT) {
        Ok(v) => Some(v),
        // Not started: claim it so it never runs.
        Err(_) if !claimed.swap(true, Ordering::AcqRel) => None,
        // Started just now: it's on the UI thread and will finish.
        Err(_) => rx.recv().ok(),
    }
}

#[derive(Debug, Default, PartialEq)]
pub(in crate::plugins) struct Req {
    pub method: String,
    pub path: String,
    pub query: String,
    pub host: String,
    pub dry: bool,
    pub len: usize,
    /// `Range: bytes=a-b` / `bytes=a-` (suffix ranges are ignored).
    pub range: Option<(u64, Option<u64>)>,
    pub if_none_match: String,
}

/// Request line + headers (without the blank line).
pub(in crate::plugins) fn parse_head(head: &str) -> Option<Req> {
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, target, version) = (first.next()?, first.next()?, first.next()?);
    if !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return None;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut r = Req { method: method.into(), path: path.into(), query: query.into(), ..Default::default() };
    for l in lines {
        let (k, v) = l.split_once(':')?;
        let v = v.trim();
        match k.trim().to_ascii_lowercase().as_str() {
            "host" => r.host = v.to_ascii_lowercase(),
            "x-dry-run" => r.dry = v == "1",
            "content-length" => r.len = v.parse().ok()?,
            "range" => r.range = parse_range(v),
            "if-none-match" => r.if_none_match = v.to_string(),
            _ => {}
        }
    }
    Some(r)
}

fn parse_range(v: &str) -> Option<(u64, Option<u64>)> {
    let (a, b) = v.strip_prefix("bytes=")?.split_once('-')?;
    let a = a.trim().parse().ok()?;
    let b = b.trim();
    Some((a, if b.is_empty() { None } else { Some(b.parse().ok()?) }))
}

pub(in crate::plugins) fn read_request(s: &mut TcpStream) -> Option<(Req, Vec<u8>)> {
    let deadline = Instant::now() + READ_WAIT;
    let mut chunk = [0u8; 4096];
    let mut more = |buf: &mut Vec<u8>| -> Option<()> {
        let left = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
        s.set_read_timeout(Some(left)).ok()?;
        let n = s.read(&mut chunk).ok().filter(|&n| n > 0)?;
        buf.extend_from_slice(&chunk[..n]);
        Some(())
    };
    let mut buf = Vec::with_capacity(2048);
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > 16 * 1024 {
            return None;
        }
        more(&mut buf)?;
    };
    let req = parse_head(std::str::from_utf8(&buf[..end]).ok()?)?;
    if req.len > MAX_BODY {
        return None;
    }
    let mut body = buf.split_off(end + 4);
    while body.len() < req.len {
        more(&mut body)?;
    }
    body.truncate(req.len);
    Some((req, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_head_reads_range_and_etag() {
        let r = parse_head("GET /x HTTP/1.1\r\nHost: a\r\nRange: bytes=100-\r\nIf-None-Match: \"abc\"").unwrap();
        assert_eq!(r.range, Some((100, None)));
        assert_eq!(r.if_none_match, "\"abc\"");
        assert_eq!(parse_head("GET /x HTTP/1.1\r\nRange: bytes=0-499").unwrap().range, Some((0, Some(499))));
        assert_eq!(parse_head("GET /x HTTP/1.1\r\nRange: bytes=-500").unwrap().range, None);
        assert_eq!(parse_head("GET /x HTTP/1.1\r\nHost: a").unwrap().range, None);
    }
}
