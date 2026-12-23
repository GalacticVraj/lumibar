//! Calendar: what the tray sheet's calendar card shows and what the island reminds you of.
//! Sources: the Windows appointment store, ICS subscription links (Google "secret address in
//! iCal format", Outlook "publish calendar") and LumiBar's own events/tasks (added from the
//! command palette: "add lunch with Sam tomorrow 1pm", "todo pay rent friday").
//!
//! Remote sources are fetched on a worker thread every 15 min (and when the sheet opens) and
//! cached to %APPDATA%\LumiBar\calendar-cache.json so the card works offline and at startup.
//! Heads-ups use one timer armed for the next reminder; nothing polls. ICS links are secrets
//! (they grant read access to the calendar): they are never logged or shown in full.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{ERROR_SUCCESS, SYSTEMTIME};
use windows::UI::Color;
use windows::UI::Composition::{ContainerVisual, Visual};

use super::notify::{toast, Icon};
use super::{search, Plugin};
use crate::event::{self, Btn, Event, MouseEv, MouseKind};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion::{self, Rect, Spring};
use crate::sheet::Anchor;
use crate::theme::{self, palette, settings};
use crate::ui::{self, Button, Content, Fill, Label, View};
use crate::{apps, sheet, win};

const TIMER_REFRESH: usize = 0xCA1E;
const TIMER_REMIND: usize = 0xCA1F;
/// Minute tick for the "Up next" countdown, only while a calendar card is alive.
const TIMER_TICK: usize = 0xCA20;
/// Previews (posted via win::WM_POKE_NEXUS): toggle the tray sheet (opens on tomorrow) / the
/// add card / the add card with a sample sentence typed.
pub const TIMER_PREVIEW_TRAY: usize = 0xCA21;
pub const TIMER_PREVIEW_ADD: usize = 0xCA22;
pub const TIMER_PREVIEW_ADD_TYPED: usize = 0xCA23;

const DAY: i64 = 86_400;

/// Heads-up lead time for events (Settings.reminder_minutes).
fn lead() -> i64 {
    settings().reminder_minutes.clamp(1, 60) as i64 * 60
}

// ───────────────────────────── model ─────────────────────────────

/// One occurrence. Times are unix seconds (UTC); all-day items span local midnights.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Appt {
    pub start: i64,
    pub end: i64,
    pub all_day: bool,
    pub title: String,
    pub location: String,
    /// Join link (Meet / Zoom / Teams / Webex) found anywhere in the event.
    pub link: String,
    /// 0 = LumiBar (local), 1 = Windows calendar, 2.. = ICS link index + 2.
    pub src: u8,
    /// Local items only.
    pub id: u64,
    pub task: bool,
    pub done: bool,
    /// Google Calendar event id (one-off events from a Google feed, or created by LumiBar):
    /// lets "Cancel" delete it in Google Calendar too.
    pub gid: String,
}

/// The Google event id behind an ICS UID ("abc123@google.com"), for one-off events only:
/// deleting a recurring event's id would cancel the whole series.
fn google_id(uid: &str, recurring: bool) -> String {
    match uid.strip_suffix("@google.com") {
        Some(id) if !recurring && !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => id.to_string(),
        _ => String::new(),
    }
}

/// Forget an event cancelled in Google: drop it from LumiBar's own list and the feed cache now
/// (the feed's next refresh agrees).
pub(super) fn forget_gid(gid: &str) {
    if gid.is_empty() {
        return;
    }
    with_local(|l| {
        l.retain(|a| a.gid != gid);
        write_json("events.json", l);
    });
    FEEDS.lock().unwrap().retain(|a| a.gid != gid);
    changed();
}

static FEEDS: Mutex<Vec<Appt>> = Mutex::new(Vec::new());
/// The links FEEDS' `src` indexes refer to (indexes shift when a link is removed).
static FEED_URLS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static VER: AtomicU64 = AtomicU64::new(1);
static BUSY: AtomicBool = AtomicBool::new(false);
static AGAIN: AtomicBool = AtomicBool::new(false);

thread_local! {
    static LOCAL: RefCell<Option<Vec<Appt>>> = const { RefCell::new(None) };
    static LAST: Cell<Option<std::time::Instant>> = const { Cell::new(None) };
    static FIRED: RefCell<HashSet<(i64, String)>> = RefCell::new(HashSet::new());
    static SHEETS: Cell<u32> = const { Cell::new(0) };
    static MINUTE: Cell<u64> = const { Cell::new(0) };
    /// Day the next calendar card opens on (set after saving from the add card).
    static OPENER: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
    static PENDING_SEL: Cell<Option<i64>> = const { Cell::new(None) };
}

/// Last sync result per feed URL (secret: never logged).
#[derive(Clone, Debug, PartialEq)]
enum Sync {
    /// (occurrences in the window, unix time)
    Ok(usize, i64),
    /// HTTP status, or 0 = unreachable, 1 = not a calendar file.
    Failed(u16),
}
static STATUS: Mutex<Vec<(String, Sync)>> = Mutex::new(Vec::new());
static STATUS_VER: AtomicU64 = AtomicU64::new(0);

/// Bumps whenever a feed's sync status changes (Settings re-reads `feed_status`).
pub fn status_ver() -> u64 {
    STATUS_VER.load(Ordering::Acquire)
}

fn ago(secs: i64) -> String {
    match secs.max(0) {
        s if s < 60 => "just now".into(),
        s if s < 3600 => format!("{} min ago", s / 60),
        s if s < DAY => format!("{} h ago", s / 3600),
        s => format!("{} d ago", s / DAY),
    }
}

/// "42 events · synced 5 min ago" / a plain-words error, for Settings.
pub fn feed_status(url: &str) -> String {
    let st = STATUS.lock().unwrap().iter().find(|s| s.0 == url).map(|s| s.1.clone());
    match st {
        None => "Syncing\u{2026}".into(),
        Some(Sync::Ok(n, at)) => format!("{n} event{} \u{00B7} synced {}", if n == 1 { "" } else { "s" }, ago(now() - at)),
        Some(Sync::Failed(404)) if url.contains("/public/") => "Private calendar \u{2014} use its Secret address instead".into(),
        Some(Sync::Failed(401 | 403 | 404 | 410)) => "Link not found \u{2014} it may have been reset".into(),
        Some(Sync::Failed(1)) => "That link isn't a calendar file".into(),
        Some(Sync::Failed(0)) => "Can't reach it \u{2014} will retry".into(),
        Some(Sync::Failed(c)) => format!("Server error {c} \u{2014} will retry"),
    }
}

/// What clicking a heads-up without a join link does (the tray opens its sheet).
pub fn set_opener(f: Rc<dyn Fn()>) {
    OPENER.with(|o| *o.borrow_mut() = Some(f));
}

fn data_path(name: &str) -> Option<std::path::PathBuf> {
    crate::install::data_root("APPDATA").map(|a| std::path::PathBuf::from(a).join(crate::DATA_DIR).join(name))
}

fn read_json(name: &str) -> Vec<Appt> {
    data_path(name).and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn write_json(name: &str, v: &[Appt]) {
    let Some(p) = data_path(name) else { return };
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Ok(j) = serde_json::to_string(v) {
        let tmp = p.with_extension("tmp");
        if std::fs::write(&tmp, j).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

fn with_local<R>(f: impl FnOnce(&mut Vec<Appt>) -> R) -> R {
    LOCAL.with(|l| f(l.borrow_mut().get_or_insert_with(|| read_json("events.json"))))
}

/// Everything (feeds + local), sorted by start. Undone tasks from past days roll over to today.
pub fn all() -> Vec<Appt> {
    let today0 = local_to_utc(utc_to_local(now()).div_euclid(DAY) * DAY);
    let mut v = FEEDS.lock().unwrap().clone();
    let feed_has = |a: &Appt, v: &[Appt]| v.iter().any(|f| (!a.gid.is_empty() && f.gid == a.gid) || (f.start == a.start && f.title.eq_ignore_ascii_case(&a.title)));
    with_local(|l| {
        for a in l.iter() {
            // A meeting LumiBar created in Google Calendar comes back through the feed: show it once.
            if !a.task && feed_has(a, &v) {
                continue;
            }
            let mut a = a.clone();
            if a.task && !a.done && a.end.max(a.start + 1) <= today0 {
                (a.start, a.end, a.all_day) = (today0, today0 + DAY, true);
            }
            v.push(a);
        }
    });
    v.sort_by_key(|a| a.start);
    v
}

fn changed() {
    VER.fetch_add(1, Ordering::AcqRel);
    reschedule();
    motion::request_frame();
}

pub fn toggle_done(id: u64) {
    with_local(|l| {
        if let Some(a) = l.iter_mut().find(|a| a.id == id) {
            a.done = !a.done;
        }
        write_json("events.json", l);
    });
    changed();
}

pub fn delete(id: u64) {
    with_local(|l| {
        l.retain(|a| a.id != id);
        write_json("events.json", l);
    });
    changed();
}

/// A meeting created in Google Calendar: kept locally too (with its Meet link) so the heads-up
/// and Join button work right away, before the feed's next refresh. No toast (gcal shows one).
pub(super) fn add_meeting(d: &Draft, link: &str, gid: &str) {
    with_local(|l| {
        let id = l.iter().map(|a| a.id).max().unwrap_or(0) + 1;
        l.push(Appt { start: local_to_utc(d.start), end: local_to_utc(d.end), all_day: false, title: d.title.clone(), link: link.to_string(), id, gid: gid.to_string(), ..Default::default() });
        write_json("events.json", l);
    });
    changed();
}

/// Save a palette draft as a local event/task and confirm in the island.
pub fn add_draft(d: Draft) {
    let desc = describe(&d, utc_to_local(now()));
    with_local(|l| {
        let id = l.iter().map(|a| a.id).max().unwrap_or(0) + 1;
        l.push(Appt { start: local_to_utc(d.start), end: local_to_utc(d.end), all_day: d.all_day, title: d.title.clone(), id, task: d.task, ..Default::default() });
        write_json("events.json", l);
    });
    let view = toast(Icon::Glyph(if d.task { "\u{E73E}" } else { "\u{E787}" }, palette().accent), &d.title, &desc);
    island::show(Activity { key: "calendar-added".into(), priority: 50, view, expanded: None, duration: Some(2.4), on_click: None });
    changed();
}

// ───────────────────────────── time ─────────────────────────────

pub(crate) fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

pub(super) fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}

/// 0 = Sunday, for a day number.
fn wdn(day: i64) -> i64 {
    (day + 4).rem_euclid(7)
}

fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}
fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        2 if is_leap(y) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}
/// 0 = Sunday.
fn weekday(y: i32, m: u32, d: u32) -> u32 {
    wdn(days_from_civil(y as i64, m, d)) as u32
}
fn weeks(y: i32, m: u32) -> u32 {
    (weekday(y, m, 1) + days_in_month(y, m)).div_ceil(7)
}

fn st_of(t: i64) -> SYSTEMTIME {
    let (y, m, d) = civil_from_days(t.div_euclid(DAY));
    let r = t.rem_euclid(DAY);
    SYSTEMTIME { wYear: y as u16, wMonth: m as u16, wDay: d as u16, wHour: (r / 3600) as u16, wMinute: (r / 60 % 60) as u16, wSecond: (r % 60) as u16, ..Default::default() }
}
fn of_st(s: &SYSTEMTIME) -> i64 {
    days_from_civil(s.wYear as i64, s.wMonth as u32, s.wDay as u32) * DAY + s.wHour as i64 * 3600 + s.wMinute as i64 * 60 + s.wSecond as i64
}
/// Local wall-clock seconds (as if UTC) → unix seconds, DST-aware.
pub fn local_to_utc(t: i64) -> i64 {
    use windows::Win32::System::Time::TzSpecificLocalTimeToSystemTime;
    let mut o = SYSTEMTIME::default();
    if unsafe { TzSpecificLocalTimeToSystemTime(None, &st_of(t), &mut o) }.is_ok() { of_st(&o) } else { t }
}
pub fn utc_to_local(t: i64) -> i64 {
    use windows::Win32::System::Time::SystemTimeToTzSpecificLocalTime;
    let mut o = SYSTEMTIME::default();
    if unsafe { SystemTimeToTzSpecificLocalTime(None, &st_of(t), &mut o) }.is_ok() { of_st(&o) } else { t }
}

/// Wall-clock seconds in time zone `tzid` ("" = this PC's) → unix seconds, for feeds: IANA
/// names (Google), Windows names (Outlook). Keeps the zones it has looked up.
// ponytail: a name Windows doesn't know (a home-made VTIMEZONE) reads as this PC's zone; exact
// needs that block's rules parsed.
#[derive(Default)]
struct Zones(RefCell<std::collections::HashMap<String, Zone>>);

enum Zone {
    Pc,
    Windows(windows::Win32::System::Time::DYNAMIC_TIME_ZONE_INFORMATION),
    Iana(windows::Globalization::Calendar),
}

impl Zones {
    fn to_utc(&self, t: i64, tzid: &str) -> i64 {
        if tzid.is_empty() {
            return local_to_utc(t);
        }
        let mut zones = self.0.borrow_mut();
        match zones.entry(tzid.to_string()).or_insert_with(|| zone(tzid)) {
            Zone::Pc => local_to_utc(t),
            Zone::Windows(z) => {
                let mut o = SYSTEMTIME::default();
                if unsafe { windows::Win32::System::Time::TzSpecificLocalTimeToSystemTimeEx(Some(&*z), &st_of(t), &mut o) }.is_ok() { of_st(&o) } else { t }
            }
            Zone::Iana(c) => {
                // The offset at about that moment, then the one at the moment it gives.
                let off = |u: i64| wall_in(c, u).map_or(0, |w| w - u);
                t - off(t - off(t))
            }
        }
    }
}

fn zone(tzid: &str) -> Zone {
    use windows::Win32::System::Time::{EnumDynamicTimeZoneInformation, DYNAMIC_TIME_ZONE_INFORMATION};
    let mut z = DYNAMIC_TIME_ZONE_INFORMATION::default();
    for i in 0.. {
        if unsafe { EnumDynamicTimeZoneInformation(i, &mut z) } != 0 {
            break;
        }
        let k = &z.TimeZoneKeyName;
        if String::from_utf16_lossy(&k[..k.iter().position(|&c| c == 0).unwrap_or(k.len())]).eq_ignore_ascii_case(tzid) {
            return Zone::Windows(z);
        }
    }
    let iana = || -> windows::core::Result<windows::Globalization::Calendar> {
        let c = windows::Globalization::Calendar::new()?;
        c.ChangeCalendarSystem(&HSTRING::from("GregorianCalendar"))?;
        c.ChangeClock(&HSTRING::from("24HourClock"))?;
        c.ChangeTimeZone(&HSTRING::from(tzid))?;
        Ok(c)
    };
    iana().map_or(Zone::Pc, Zone::Iana)
}

/// What `c`'s clock shows at unix time `t`.
fn wall_in(c: &windows::Globalization::Calendar, t: i64) -> Option<i64> {
    c.SetDateTime(windows::Foundation::DateTime { UniversalTime: (t + 11_644_473_600) * 10_000_000 }).ok()?;
    let day = days_from_civil(c.Year().ok()? as i64, c.Month().ok()? as u32, c.Day().ok()? as u32);
    Some(day * DAY + c.Hour().ok()? as i64 * 3600 + c.Minute().ok()? as i64 * 60 + c.Second().ok()? as i64)
}

const MONTH_NAMES: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
const DAY_NAMES: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];

/// "1:05 PM" for local wall-clock seconds.
fn clock_text(t: i64) -> String {
    let m = t.rem_euclid(DAY) / 60;
    let h = m / 60;
    format!("{}:{:02} {}", if h % 12 == 0 { 12 } else { h % 12 }, m % 60, if h < 12 { "AM" } else { "PM" })
}

fn dur_text(secs: i64) -> String {
    let m = (secs.max(0) + 59) / 60;
    match (m / 60, m % 60) {
        (0, mm) => format!("{mm} min"),
        (h, 0) => format!("{h} h"),
        (h, mm) => format!("{h} h {mm} min"),
    }
}

fn day_text(day: i64, today: i64) -> String {
    let (_, m, d) = civil_from_days(day);
    match day - today {
        0 => "Today".into(),
        1 => "Tomorrow".into(),
        2..=6 => DAY_NAMES[wdn(day) as usize].into(),
        _ => format!("{}, {} {d}", &DAY_NAMES[wdn(day) as usize][..3], &MONTH_NAMES[m as usize - 1][..3]),
    }
}

// ───────────────────────────── ICS ─────────────────────────────

#[derive(Default)]
struct Raw {
    /// Wall-clock seconds in `tz` (or UTC).
    start: Option<i64>,
    tz: String,
    end: Option<Moment>,
    dur: Option<i64>,
    utc: bool,
    all_day: bool,
    title: String,
    location: String,
    desc: String,
    url: String,
    conf: String,
    rrule: String,
    exdates: Vec<Moment>,
    uid: String,
    rid: Option<Moment>,
    cancelled: bool,
}

/// A date or date-time property: as written, and as unix seconds.
#[derive(Clone, Copy)]
struct Moment {
    wall: i64,
    unix: i64,
    date: bool,
}

fn unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut it = v.chars();
    while let Some(c) = it.next() {
        match c {
            '\\' => match it.next() {
                Some('n' | 'N') => out.push('\n'),
                Some(o) => out.push(o),
                None => {}
            },
            c => out.push(c),
        }
    }
    out
}

/// Unfold continuation lines (CRLF + space/tab).
fn unfold(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in text.split('\n') {
        let l = l.strip_suffix('\r').unwrap_or(l);
        match out.last_mut() {
            Some(last) if l.starts_with([' ', '\t']) => last.push_str(&l[1..]),
            _ if !l.is_empty() => out.push(l.to_string()),
            _ => {}
        }
    }
    out
}

/// "NAME;P=V;P2=\"x:y\":value" → (NAME, params, value).
fn split_prop(line: &str) -> Option<(String, &str, &str)> {
    let mut quoted = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ':' if !quoted => {
                let head = &line[..i];
                let (name, params) = head.split_once(';').unwrap_or((head, ""));
                return Some((name.to_ascii_uppercase(), params, &line[i + 1..]));
            }
            _ => {}
        }
    }
    None
}

fn param<'a>(params: &'a str, key: &str) -> Option<&'a str> {
    params.split(';').find_map(|p| {
        let (k, v) = p.split_once('=')?;
        k.eq_ignore_ascii_case(key).then(|| v.trim_matches('"'))
    })
}

/// DATE / DATE-TIME → (wall-clock seconds in its own frame, is UTC, date-only).
fn when(params: &str, v: &str) -> Option<(i64, bool, bool)> {
    let v = v.trim();
    let num = |a: usize, b: usize| v.get(a..b).and_then(|s| s.parse::<i64>().ok());
    let (m, d) = (num(4, 6)?, num(6, 8)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let day = days_from_civil(num(0, 4)?, m as u32, d as u32);
    if v.len() == 8 {
        return Some((day * DAY, false, true));
    }
    if v.as_bytes().get(8) != Some(&b'T') {
        return None;
    }
    let t = day * DAY + num(9, 11)? * 3600 + num(11, 13)? * 60 + num(13, 15).unwrap_or(0);
    let utc = v.ends_with('Z') || param(params, "TZID").is_some_and(|z| matches!(z, "UTC" | "Etc/UTC" | "GMT" | "Etc/GMT" | "Z" | "tzone://Microsoft/Utc"));
    Some((t, utc, false))
}

/// ISO 8601 duration ("PT1H30M", "P1D", "-PT15M") → seconds.
fn duration(v: &str) -> Option<i64> {
    let v = v.trim();
    let (neg, v) = match v.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, v.trim_start_matches('+')),
    };
    let (mut total, mut n) = (0i64, 0i64);
    for c in v.strip_prefix('P')?.chars() {
        let unit = match c {
            '0'..='9' => {
                n = n.checked_mul(10)?.checked_add(c as i64 - '0' as i64)?; // feeds are untrusted
                continue;
            }
            'T' => continue,
            'W' => 7 * DAY,
            'D' => DAY,
            'H' => 3600,
            'M' => 60,
            'S' => 1,
            _ => return None,
        };
        total = total.checked_add(n.checked_mul(unit)?)?;
        n = 0;
    }
    Some(if neg { -total } else { total })
}

const MEETING_HOSTS: [&str; 7] = ["meet.google.com/", "zoom.us/j/", "zoom.us/my/", "teams.microsoft.com/meet/", "teams.microsoft.com/l/meetup-join", "teams.live.com/meet", "webex.com/"];

/// First Meet / Zoom / Teams / Webex link in any of `texts`.
pub fn meeting_link(texts: &[&str]) -> String {
    for t in texts {
        let mut rest = *t;
        while let Some(i) = rest.find("https://") {
            let tail = &rest[i..];
            let end = tail.find(|c: char| c.is_whitespace() || "<>\"'()[]{}|\\".contains(c)).unwrap_or(tail.len());
            let u = tail[..end].trim_end_matches(['.', ',', ';']);
            if MEETING_HOSTS.iter().any(|h| u.contains(h)) {
                return u.to_string();
            }
            rest = &tail[8..];
        }
    }
    String::new()
}

const WD2: [&str; 7] = ["SU", "MO", "TU", "WE", "TH", "FR", "SA"];

/// Occurrence starts (wall-clock seconds, the event's own frame) from `start` up to `limit`.
/// Covers FREQ=DAILY/WEEKLY/MONTHLY/YEARLY with INTERVAL, COUNT, UNTIL, BYMONTH, BYDAY (incl.
/// "2TU", "-1FR" within a month), BYMONTHDAY, BYSETPOS and WKST. Anything else yields just the
/// first occurrence. `conv` = the event's frame → unix seconds (an UNTIL is mostly in UTC).
fn recur(start: i64, rule: &str, limit: i64, conv: &dyn Fn(i64) -> i64) -> Vec<i64> {
    let get = |k: &str| rule.split(';').find_map(|p| p.strip_prefix(k)?.strip_prefix('='));
    let freq = get("FREQ").unwrap_or("");
    let interval = get("INTERVAL").and_then(|v| v.parse::<i64>().ok()).unwrap_or(1).max(1);
    let count = get("COUNT").and_then(|v| v.parse::<usize>().ok());
    let until = get("UNTIL").and_then(|v| when("", v));
    let past = |t: i64| match until {
        Some((u, true, _)) => t > u + DAY || (t > u - DAY && conv(t) > u), // (converted only when close)
        Some((u, _, date)) => t > if date { u + DAY - 1 } else { u },
        None => false,
    };
    let byday: Vec<(i64, i64)> = get("BYDAY")
        .map(|v| {
            v.split(',')
                .filter_map(|d| {
                    let d = d.trim();
                    let wd = WD2.iter().position(|w| d.ends_with(w))? as i64;
                    Some((d[..d.len() - 2].parse::<i64>().unwrap_or(0), wd))
                })
                .collect()
        })
        .unwrap_or_default();
    let nums = |k: &str| -> Vec<i64> { get(k).map(|v| v.split(',').filter_map(|x| x.trim().parse().ok()).collect()).unwrap_or_default() };
    let (bymd, bymonth, setpos) = (nums("BYMONTHDAY"), nums("BYMONTH"), nums("BYSETPOS"));
    let week0 = get("WKST").and_then(|v| WD2.iter().position(|w| *w == v)).unwrap_or(1) as i64;
    // ("Every 20th Monday of the year" is a BYDAY that isn't within a month.)
    let year_wide = freq == "YEARLY" && bymonth.is_empty() && !byday.is_empty();
    if year_wide || get("BYWEEKNO").or(get("BYYEARDAY")).is_some() || ["BYHOUR", "BYMINUTE", "BYSECOND"].iter().any(|k| get(k).is_some_and(|v| v.contains(','))) {
        return vec![start];
    }
    let (d0, tod) = (start.div_euclid(DAY), start.rem_euclid(DAY));
    let (y0, m0, dd0) = civil_from_days(d0);
    // The days of a month the rule names (else the start's day of the month).
    let in_month = |y: i64, m: u32| -> Vec<i64> {
        let dim = days_in_month(y as i32, m) as i64;
        let first = days_from_civil(y, m, 1);
        let by_date = |mds: &[i64]| -> Vec<i64> { mds.iter().map(|&md| if md < 0 { dim + md + 1 } else { md }).filter(|d| (1..=dim).contains(d)).map(|d| first + d - 1).collect() };
        if byday.is_empty() {
            return if bymd.is_empty() { by_date(&[dd0 as i64]) } else { by_date(&bymd) };
        }
        let dated = by_date(&bymd);
        byday
            .iter()
            .flat_map(|&(ord, wd)| {
                let off = (wd - wdn(first)).rem_euclid(7);
                let all: Vec<i64> = (0..).map(|i| first + off + 7 * i).take_while(|&d| d < first + dim).collect();
                let pick = match ord {
                    0 => return all,
                    o if o > 0 => all.get(o as usize - 1),
                    o => all.len().checked_sub(o.unsigned_abs() as usize).and_then(|i| all.get(i)),
                };
                pick.copied().into_iter().collect()
            })
            .filter(|d| bymd.is_empty() || dated.contains(d)) // "Friday the 13th"
            .collect()
    };
    let mut out = Vec::new();
    let mut n = 0usize;
    for k in 0..20_000i64 {
        let mut days: Vec<i64> = match freq {
            "DAILY" => {
                let d = d0 + k * interval;
                let (y, m, _) = civil_from_days(d);
                let on = if bymd.is_empty() { byday.is_empty() || byday.iter().any(|b| b.1 == wdn(d)) } else { in_month(y, m).contains(&d) };
                if on { vec![d] } else { vec![] }
            }
            "WEEKLY" if byday.is_empty() => vec![d0 + k * 7 * interval],
            "WEEKLY" => {
                let first = d0 - (wdn(d0) - week0).rem_euclid(7) + k * 7 * interval;
                byday.iter().map(|b| first + (b.1 - week0).rem_euclid(7)).collect()
            }
            "MONTHLY" => {
                let mi = y0 * 12 + m0 as i64 - 1 + k * interval;
                in_month(mi.div_euclid(12), (mi.rem_euclid(12) + 1) as u32)
            }
            "YEARLY" => {
                let y = y0 + k * interval;
                match (bymonth.is_empty(), bymd.is_empty()) {
                    (true, true) => in_month(y, m0),
                    (true, false) => (1..=12).flat_map(|m| in_month(y, m)).collect(),
                    _ => bymonth.iter().filter(|m| (1..=12).contains(*m)).flat_map(|&m| in_month(y, m as u32)).collect(),
                }
            }
            _ => return vec![start],
        };
        days.retain(|&d| bymonth.is_empty() || bymonth.contains(&(civil_from_days(d).1 as i64)));
        days.sort_unstable();
        days.dedup();
        if !setpos.is_empty() {
            let n = days.len() as i64;
            let keep = |i: i64| setpos.contains(&(i + 1)) || setpos.contains(&(i - n));
            days = days.iter().enumerate().filter(|(i, _)| keep(*i as i64)).map(|(_, &d)| d).collect();
        }
        for d in days {
            let t = d * DAY + tod;
            if t < start {
                continue;
            }
            if t > limit || past(t) || count.is_some_and(|c| n >= c) {
                return out;
            }
            n += 1;
            out.push(t);
        }
    }
    out
}

/// Parse an ICS feed into occurrences overlapping [from, to) (unix seconds).
/// `to_utc` maps wall-clock seconds in a TZID ("" = none given: this PC's) to unix seconds.
pub fn parse_ics(text: &str, from: i64, to: i64, to_utc: &dyn Fn(i64, &str) -> i64) -> Vec<Appt> {
    let moment = |params: &str, v: &str| {
        when(params, v).map(|(wall, utc, date)| Moment { wall, unix: if utc { wall } else { to_utc(wall, param(params, "TZID").unwrap_or("")) }, date })
    };
    let mut raws: Vec<Raw> = Vec::new();
    let mut cur: Option<Raw> = None;
    let mut nested = 0u32; // VALARM etc. inside a VEVENT
    for line in unfold(text) {
        let Some((name, params, val)) = split_prop(&line) else { continue };
        let Some(r) = cur.as_mut() else {
            if name == "BEGIN" && val.eq_ignore_ascii_case("VEVENT") {
                cur = Some(Raw::default());
                nested = 0;
            }
            continue;
        };
        match name.as_str() {
            "BEGIN" => nested += 1,
            "END" if nested > 0 => nested -= 1,
            "END" => raws.extend(cur.take()),
            _ if nested > 0 => {}
            "DTSTART" => {
                if let Some((t, utc, date)) = when(params, val) {
                    (r.start, r.utc, r.all_day) = (Some(t), utc, date);
                    r.tz = param(params, "TZID").unwrap_or("").to_string();
                }
            }
            "DTEND" => r.end = moment(params, val),
            "DURATION" => r.dur = duration(val),
            "SUMMARY" => r.title = unescape(val),
            "LOCATION" => r.location = unescape(val),
            "DESCRIPTION" => r.desc = unescape(val),
            "URL" => r.url = val.to_string(),
            "X-GOOGLE-CONFERENCE" => r.conf = val.to_string(),
            "RRULE" => r.rrule = val.to_ascii_uppercase(),
            "EXDATE" => r.exdates.extend(val.split(',').filter_map(|v| moment(params, v))),
            "UID" => r.uid = val.to_string(),
            "RECURRENCE-ID" => r.rid = moment(params, val),
            "STATUS" => r.cancelled = val.trim().eq_ignore_ascii_case("CANCELLED"),
            _ => {}
        }
    }
    // A moved/edited instance of a series is its own VEVENT (same UID + RECURRENCE-ID):
    // it replaces the series' slot.
    let moved: Vec<(String, Moment)> = raws.iter().filter_map(|r| Some((r.uid.clone(), r.rid?))).collect();
    for r in raws.iter_mut().filter(|r| !r.rrule.is_empty()) {
        r.exdates.extend(moved.iter().filter(|m| m.0 == r.uid).map(|m| m.1));
    }
    let mut out = Vec::new();
    for r in raws.iter().filter(|r| !r.cancelled) {
        let Some(start) = r.start else { continue };
        let conv = |t: i64| if r.utc { t } else { to_utc(t, &r.tz) };
        let len = match (r.end, r.dur) {
            (Some(e), _) if r.all_day => e.wall - start,
            (Some(e), _) => e.unix - conv(start), // (a flight ends in another zone)
            (None, Some(d)) => d,
            _ if r.all_day => DAY,
            _ => 0,
        }
        .max(0);
        let occ = if r.rrule.is_empty() { vec![start] } else { recur(start, &r.rrule, to + 2 * DAY, &conv) };
        // The slot of an occurrence that was skipped or moved, in whatever zone it was written.
        let skipped = |o: i64, s: i64| r.exdates.iter().any(|x| if x.date || r.all_day { x.wall.div_euclid(DAY) == o.div_euclid(DAY) } else { x.unix == s });
        let link = meeting_link(&[&r.conf, &r.location, &r.url, &r.desc]);
        let title = if r.title.trim().is_empty() { "(No title)".to_string() } else { r.title.trim().to_string() };
        let gid = google_id(&r.uid, !r.rrule.is_empty() || r.rid.is_some());
        // (Years of past occurrences aren't worth converting: no zone is 2 days off.)
        for o in occ.into_iter().filter(|o| o + len + 2 * DAY >= from) {
            let s = conv(o);
            let e = if r.all_day { conv(o + len) } else { s + len };
            if e.max(s + 1) <= from || s >= to || skipped(o, s) {
                continue;
            }
            out.push(Appt { start: s, end: e, all_day: r.all_day, title: title.clone(), location: r.location.clone(), link: link.clone(), gid: gid.clone(), ..Default::default() });
        }
    }
    out
}

// ───────────────────────────── sources ─────────────────────────────

const EPOCH_1601: i64 = 11_644_473_600;

/// The Windows appointment store (Outlook/Mail accounts added to Windows), read-only.
fn read_store(from: i64, days: i64) -> Vec<Appt> {
    use windows::ApplicationModel::Appointments::*;
    use windows::Foundation::{DateTime, TimeSpan};
    let run = || -> windows::core::Result<Vec<Appt>> {
        let store = super::notify::wait(&AppointmentManager::RequestStoreAsync(AppointmentStoreAccessType::AllCalendarsReadOnly)?, 10_000).ok_or_else(windows::core::Error::empty)?;
        let opts = FindAppointmentsOptions::new()?;
        let props = opts.FetchProperties()?;
        for p in [AppointmentProperties::Subject()?, AppointmentProperties::Location()?, AppointmentProperties::StartTime()?, AppointmentProperties::Duration()?, AppointmentProperties::AllDay()?, AppointmentProperties::Details()?, AppointmentProperties::OnlineMeetingLink()?, AppointmentProperties::Uri()?, AppointmentProperties::IsCanceledMeeting()?] {
            props.Append(&p)?;
        }
        let list = super::notify::wait(&store.FindAppointmentsAsyncWithOptions(DateTime { UniversalTime: (from + EPOCH_1601) * 10_000_000 }, TimeSpan { Duration: days * DAY * 10_000_000 }, &opts)?, 10_000).ok_or_else(windows::core::Error::empty)?;
        let mut out = Vec::new();
        for a in list {
            if a.IsCanceledMeeting().unwrap_or(false) {
                continue;
            }
            let start = a.StartTime()?.UniversalTime / 10_000_000 - EPOCH_1601;
            let s = |h: windows::core::Result<HSTRING>| h.map(|h| h.to_string()).unwrap_or_default();
            let (loc, det, online) = (s(a.Location()), s(a.Details()), s(a.OnlineMeetingLink()));
            let uri = a.Uri().and_then(|u| u.ToString()).map(|h| h.to_string()).unwrap_or_default();
            out.push(Appt {
                start,
                end: start + a.Duration().map(|d| d.Duration / 10_000_000).unwrap_or(0),
                all_day: a.AllDay().unwrap_or(false),
                title: s(a.Subject()),
                link: meeting_link(&[&online, &loc, &uri, &det]),
                location: loc,
                src: 1,
                ..Default::default()
            });
        }
        Ok(out)
    };
    run().unwrap_or_default()
}

/// `notify::wait` for ops with progress (HTTP): poll with a deadline, never `.get()`.
pub(super) fn wait_p<T: windows::core::RuntimeType + 'static, P: windows::core::RuntimeType + 'static>(op: &windows::Foundation::IAsyncOperationWithProgress<T, P>, ms: u128) -> Option<T> {
    use windows::Foundation::AsyncStatus;
    let t = std::time::Instant::now();
    loop {
        match op.Status().ok()? {
            AsyncStatus::Completed => return op.GetResults().ok(),
            AsyncStatus::Started if t.elapsed().as_millis() < ms => std::thread::sleep(std::time::Duration::from_millis(40)),
            _ => {
                let _ = op.Cancel();
                return None;
            }
        }
    }
}

/// GET an ICS feed. Err = HTTP status, or 0 unreachable / 1 not a calendar (the caller keeps
/// the cached copy).
fn fetch(url: &str) -> Result<String, u16> {
    use windows::Foundation::Uri;
    use windows::Storage::Streams::DataReader;
    use windows::Web::Http::Filters::{HttpBaseProtocolFilter, HttpCacheReadBehavior};
    use windows::Web::Http::HttpClient;
    let url = match url.strip_prefix("webcal://") {
        Some(r) => format!("https://{r}"),
        None => url.to_string(),
    };
    let filter = HttpBaseProtocolFilter::new().map_err(|_| 0u16)?;
    let _ = filter.CacheControl().and_then(|c| c.SetReadBehavior(HttpCacheReadBehavior::MostRecent));
    let client = HttpClient::Create(&filter).map_err(|_| 0u16)?;
    let uri = Uri::CreateUri(&HSTRING::from(url)).map_err(|_| 1u16)?;
    let resp = client.GetAsync(&uri).ok().and_then(|op| wait_p(&op, 20_000)).ok_or(0u16)?;
    let code = resp.StatusCode().map(|c| c.0).unwrap_or(0);
    if !(200..300).contains(&code) {
        return Err(code.clamp(0, 999) as u16);
    }
    let buf = resp.Content().and_then(|c| c.ReadAsBufferAsync()).ok().and_then(|op| wait_p(&op, 20_000)).ok_or(0u16)?;
    let mut bytes = vec![0u8; buf.Length().unwrap_or(0) as usize];
    DataReader::FromBuffer(&buf).and_then(|r| r.ReadBytes(&mut bytes)).map_err(|_| 0u16)?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if text.contains("BEGIN:VCALENDAR") {
        Ok(text)
    } else {
        Err(1)
    }
}

/// A link the user pasted that looks like an ICS subscription.
pub fn is_feed_url(u: &str) -> bool {
    let l = u.trim().to_ascii_lowercase();
    (l.starts_with("https://") || l.starts_with("http://") || l.starts_with("webcal://")) && !l.contains(char::is_whitespace) && (l.contains(".ics") || l.contains("ical"))
}

/// Safe-to-show name for a feed link ("calendar.google.com"): the rest is the secret.
pub fn feed_label(u: &str) -> String {
    let rest = u.split_once("://").map(|x| x.1).unwrap_or(u);
    rest.split(['/', '?', '#']).next().unwrap_or("calendar").to_string()
}

/// The cached events of link `url` (now source `src`), matched by link, not index: after a
/// link is removed the old index points at another calendar.
fn cached(old: &[Appt], old_urls: &[String], url: &str, src: u8) -> Vec<Appt> {
    let Some(k) = old_urls.iter().position(|o| o == url) else { return Vec::new() };
    let was = (k + 2).min(255) as u8;
    old.iter().filter(|a| a.src == was).map(|a| Appt { src, ..a.clone() }).collect()
}

/// Re-read every source in the background (throttled to once a minute unless `force`).
pub fn refresh(force: bool) {
    if !force && LAST.with(|l| l.get()).is_some_and(|t| t.elapsed().as_secs() < 60) {
        return;
    }
    if BUSY.swap(true, Ordering::AcqRel) {
        AGAIN.store(true, Ordering::Release);
        return;
    }
    LAST.with(|l| l.set(Some(std::time::Instant::now())));
    let urls = settings().calendars;
    let t = now();
    let (from, to) = (t - DAY, t + 46 * DAY);
    std::thread::spawn(move || {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let old = FEEDS.lock().unwrap().clone();
        let old_urls = FEED_URLS.lock().unwrap().clone();
        let zones = Zones::default();
        let mut out = read_store(from, 47);
        let mut status = Vec::new();
        for (i, u) in urls.iter().enumerate() {
            let src = (i + 2).min(255) as u8;
            match fetch(u) {
                Ok(text) => {
                    let v = parse_ics(&text, from, to, &|t, tz| zones.to_utc(t, tz));
                    status.push((u.clone(), Sync::Ok(v.len(), now())));
                    out.extend(v.into_iter().map(|a| Appt { src, ..a }));
                }
                Err(code) => {
                    status.push((u.clone(), Sync::Failed(code)));
                    out.extend(cached(&old, &old_urls, u, src));
                }
            }
        }
        out.sort_by_key(|a| a.start);
        write_json("calendar-cache.json", &out);
        *FEEDS.lock().unwrap() = out;
        *FEED_URLS.lock().unwrap() = urls;
        *STATUS.lock().unwrap() = status;
        STATUS_VER.fetch_add(1, Ordering::AcqRel);
        VER.fetch_add(1, Ordering::AcqRel);
        BUSY.store(false, Ordering::Release);
        event::run_on_ui(|| {
            reschedule();
            motion::request_frame();
            if AGAIN.swap(false, Ordering::AcqRel) {
                refresh(true);
            }
        });
    });
}

// ───────────────────────────── heads-up ─────────────────────────────

/// When to remind: `lead` s before events, at the time for tasks; never for all-day/done items.
fn remind_at(a: &Appt, lead: i64) -> Option<i64> {
    (!a.all_day && !a.done).then_some(if a.task { a.start } else { a.start - lead })
}

fn fired(a: &Appt) -> bool {
    FIRED.with(|f| f.borrow().contains(&(a.start, a.title.clone())))
}

/// Arm the single reminder timer for the next heads-up (UI thread).
fn reschedule() {
    win::kill_timer(TIMER_REMIND);
    if !settings().meeting_reminders {
        return;
    }
    let t = now();
    let lead = lead();
    let next = all().iter().filter(|a| a.start + 60 > t && !fired(a)).filter_map(|a| remind_at(a, lead)).min();
    if let Some(at) = next {
        win::set_timer(TIMER_REMIND, ((at - t).max(1) * 1000).min(0x7FFF_FFFF) as u32);
    }
}

fn fire_due() {
    let t = now();
    let lead = lead();
    let on = settings().meeting_reminders;
    let due: Vec<Appt> = all().into_iter().filter(|a| on && remind_at(a, lead).is_some_and(|at| at <= t + 1) && a.start + 60 > t && !fired(a)).collect();
    let n = due.len();
    for (i, a) in due.into_iter().enumerate() {
        FIRED.with(|f| f.borrow_mut().insert((a.start, a.title.clone())));
        let mins = (a.start - t + 30).div_euclid(60);
        let mut sub = if a.task { "Reminder".to_string() } else if mins <= 0 { "now".to_string() } else { format!("in {mins} min") };
        if !a.link.is_empty() {
            sub.push_str(" \u{00B7} Join");
        }
        let view = toast(Icon::Glyph(if a.task { "\u{E73E}" } else { "\u{E787}" }, palette().accent), &a.title, &sub);
        let link = a.link.clone();
        let click: Rc<dyn Fn()> = Rc::new(move || {
            if !link.is_empty() {
                apps::launch(&link);
            } else if let Some(f) = OPENER.with(|o| o.borrow().clone()) {
                f();
            }
        });
        // Two at the same time: one card each, the newest in front, 20 s for every one.
        let key = format!("calendar-{}-{}", a.start, a.title);
        island::show(Activity { key, priority: 80, view, expanded: None, duration: Some(20.0 * (n - i) as f64), on_click: Some(click) });
    }
    reschedule();
}

// ───────────────────────────── quick add (command palette) ─────────────────────────────

/// A parsed "add …" line. Times are local wall-clock seconds.
#[derive(Clone, Debug, PartialEq)]
pub struct Draft {
    pub title: String,
    pub start: i64,
    pub end: i64,
    pub all_day: bool,
    pub task: bool,
}

const WEEKDAYS: [&[&str]; 7] = [&["sun", "sunday"], &["mon", "monday"], &["tue", "tues", "tuesday"], &["wed", "weds", "wednesday"], &["thu", "thur", "thurs", "thursday"], &["fri", "friday"], &["sat", "saturday"]];

fn weekday_of(w: &str) -> Option<i64> {
    WEEKDAYS.iter().position(|n| n.contains(&w)).map(|i| i as i64)
}
fn month_of(w: &str) -> Option<u32> {
    (w.len() >= 3).then(|| MONTH_NAMES.iter().position(|m| m.to_ascii_lowercase().starts_with(w)).map(|i| i as u32 + 1)).flatten()
}
fn day_num(w: &str) -> Option<u32> {
    let w = ["st", "nd", "rd", "th"].iter().find_map(|s| w.strip_suffix(s)).unwrap_or(w);
    w.parse().ok().filter(|d| (1..=31).contains(d))
}
/// Next date with this month/day (this year, or next if it has passed).
fn upcoming(today: i64, m: u32, d: u32) -> Option<i64> {
    let (y, ..) = civil_from_days(today);
    let y = if days_from_civil(y, m, d) < today { y + 1 } else { y };
    (d <= days_in_month(y as i32, m)).then(|| days_from_civil(y, m, d))
}
/// "3/12", "3/12/2026" in the system's day/month order.
fn slash_date(w: &str, dmy: bool, today: i64) -> Option<i64> {
    let p: Vec<u32> = w.split('/').map(|x| x.parse().ok()).collect::<Option<_>>()?;
    let (a, b) = (*p.first()?, *p.get(1)?);
    let (d, m) = if dmy { (a, b) } else { (b, a) };
    if !(1..=12).contains(&m) || p.len() > 3 {
        return None;
    }
    match p.get(2) {
        Some(&y) => {
            let y = if y < 100 { 2000 + y } else { y } as i64;
            (d >= 1 && d <= days_in_month(y as i32, m)).then(|| days_from_civil(y, m, d))
        }
        None => upcoming(today, m, d.max(1)).filter(|_| d >= 1),
    }
}
/// "1pm", "1:30 pm", "9.30am", "13:00", "noon"; `bare` (after "at") also takes "5" → 5 PM.
fn clock(w: &str, next: Option<&str>, bare: bool) -> Option<(i64, usize)> {
    match w {
        "noon" => return Some((12 * 3600, 1)),
        "midnight" => return Some((0, 1)),
        _ => {}
    }
    fn suffix(s: &str) -> Option<(&str, bool)> {
        ["am", "a.m"].iter().find_map(|x| s.strip_suffix(x)).map(|b| (b, false)).or_else(|| ["pm", "p.m"].iter().find_map(|x| s.strip_suffix(x)).map(|b| (b, true)))
    }
    let (body, mer, used) = match (suffix(w), next) {
        (Some((b, pm)), _) => (b, Some(pm), 1),
        (None, Some(n)) if matches!(n, "am" | "a.m" | "pm" | "p.m") => (w, Some(n.starts_with('p')), 2),
        _ => (w, None, 1),
    };
    let seps: &[char] = if mer.is_some() { &[':', '.'] } else { &[':'] };
    let (h, m, colon) = match body.split_once(seps) {
        Some((h, m)) if m.len() == 2 => (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?, true),
        Some(_) => return None,
        None => (body.parse::<i64>().ok()?, 0, false),
    };
    if m > 59 {
        return None;
    }
    let h = match mer {
        Some(pm) if (1..=12).contains(&h) => h % 12 + if pm { 12 } else { 0 },
        Some(_) => return None,
        None if colon && h <= 23 => h,
        None if bare && (1..=6).contains(&h) => h + 12,
        None if bare && (7..=23).contains(&h) => h,
        None => return None,
    };
    Some((h * 3600 + m * 60, used))
}
/// "30 min", "30min", "1.5h", "2 hours", "an hour" → seconds, words used.
fn span(w: &str, next: Option<&str>) -> Option<(i64, usize)> {
    let unit = |u: &str| match u {
        "m" | "min" | "mins" | "minute" | "minutes" => Some(60.0),
        "h" | "hr" | "hrs" | "hour" | "hours" => Some(3600.0),
        "d" | "day" | "days" => Some(86400.0),
        _ => None,
    };
    let num = |s: &str| match s {
        "a" | "an" => Some(1.0),
        _ => s.parse::<f64>().ok().filter(|v| *v > 0.0 && *v < 1000.0),
    };
    if let (Some(n), Some(u)) = (num(w), next.and_then(unit)) {
        return Some(((n * u) as i64, 2));
    }
    let (n, u) = w.split_at(w.find(|c: char| c.is_ascii_alphabetic())?);
    Some(((num(n)? * unit(u)?) as i64, 1))
}

enum Tok {
    Date(i64),
    Time(i64),
}

fn date_or_time(lw: &[String], i: usize, today: i64, dmy: bool, bare: bool) -> Option<(Tok, usize)> {
    let w = lw.get(i)?.as_str();
    let nx = lw.get(i + 1).map(String::as_str);
    let ahead = |wd: i64, min: i64| today + min + (wd - wdn(today + min)).rem_euclid(7);
    match w {
        "today" | "tonight" => return Some((Tok::Date(today), 1)),
        "tomorrow" | "tmrw" | "tmr" | "tomorow" => return Some((Tok::Date(today + 1), 1)),
        "next" => return Some((Tok::Date(ahead(weekday_of(nx?)?, 1)), 2)),
        _ => {}
    }
    if let Some(wd) = weekday_of(w) {
        return Some((Tok::Date(ahead(wd, 0)), 1));
    }
    if let (Some(m), Some(d)) = (month_of(w), nx.and_then(day_num)) {
        return Some((Tok::Date(upcoming(today, m, d)?), 2));
    }
    if let (Some(d), Some(m)) = (day_num(w), nx.and_then(month_of)) {
        return Some((Tok::Date(upcoming(today, m, d)?), 2));
    }
    if w.contains('/') {
        return Some((Tok::Date(slash_date(w, dmy, today)?), 1));
    }
    clock(w, nx, bare).map(|(t, n)| (Tok::Time(t), n))
}

/// "add lunch with Sam tomorrow 1pm", "add dentist fri 4:30pm for 1h", "add task buy milk",
/// "todo pay rent friday", "remind me to stretch in 30 min". `now` = local wall-clock seconds;
/// `dmy` = numeric dates are day/month. Returns None unless it starts with add/todo/remind.
pub fn parse_quick(q: &str, now: i64, dmy: bool) -> Option<Draft> {
    let words: Vec<&str> = q.split_whitespace().collect();
    let lw: Vec<String> = words.iter().map(|w| w.to_lowercase().trim_end_matches([',', '.', '!', '?']).to_string()).collect();
    let is = |k: usize, s: &str| lw.get(k).is_some_and(|w| w == s);
    let mut i = 1;
    let mut task = match lw.first()?.as_str() {
        "add" => false,
        "todo" | "remind" => true,
        _ => return None,
    };
    if is(0, "add") && (is(1, "task") || is(1, "todo")) {
        (task, i) = (true, 2);
    }
    if is(0, "remind") {
        i += is(i, "me") as usize;
        i += is(i, "to") as usize;
    }
    let sc = scan(&words, &lw, i, now.div_euclid(DAY), dmy);
    (!sc.title.is_empty()).then(|| draft_of(sc, now, task))
}

/// "meeting today 5pm with Raj about ERP", "call Acme tomorrow 11am for 30 min",
/// "meet IEEE team fri 6pm": a timed meeting (the word stays in the title). None without a time,
/// so "meeting notes" or "meet.google.com" never turn into events.
pub fn parse_meeting(q: &str, now: i64, dmy: bool) -> Option<Draft> {
    let words: Vec<&str> = q.split_whitespace().collect();
    let lw: Vec<String> = words.iter().map(|w| w.to_lowercase().trim_end_matches([',', '.', '!', '?']).to_string()).collect();
    if !matches!(lw.first()?.as_str(), "meeting" | "meet" | "call") {
        return None;
    }
    let sc = scan(&words, &lw, 0, now.div_euclid(DAY), dmy);
    (sc.time.is_some() && sc.title.split_whitespace().count() >= 1).then(|| draft_of(sc, now, false))
}

/// The palette's live parse of "meeting …" (None = not a meeting).
pub fn quick_meeting(q: &str) -> Option<(Draft, String)> {
    let now = utc_to_local(now());
    parse_meeting(q, now, dmy()).map(|d| {
        let s = describe(&d, now);
        (d, s)
    })
}

/// What a sentence says: the title words left over, plus any date / time / length found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scan {
    pub title: String,
    /// Day number (local).
    pub date: Option<i64>,
    /// Seconds after local midnight.
    pub time: Option<i64>,
    pub dur: Option<i64>,
    /// "in 30 min".
    pub rel: Option<i64>,
}

/// A sentence (no leading verb) as typed in the add card's title field.
pub fn scan_text(text: &str, today: i64, dmy: bool) -> Scan {
    let words: Vec<&str> = text.split_whitespace().collect();
    let lw: Vec<String> = words.iter().map(|w| w.to_lowercase().trim_end_matches([',', '.', '!', '?']).to_string()).collect();
    scan(&words, &lw, 0, today, dmy)
}

/// A scan → concrete times. `now` = local wall-clock seconds.
fn draft_of(sc: Scan, now: i64, task: bool) -> Draft {
    let today = now.div_euclid(DAY);
    let (title, date, time, dur, rel) = (sc.title, sc.date, sc.time, sc.dur, sc.rel);
    let start = match (rel, time) {
        (Some(r), _) => Some((now + r) / 60 * 60),
        (None, Some(t)) => {
            let s = date.unwrap_or(today) * DAY + t;
            // "call mom at 9am" after 9am means tomorrow.
            Some(if date.is_none() && s <= now { s + DAY } else { s })
        }
        _ => None,
    };
    match start {
        Some(s) => Draft { title, start: s, end: if task { s } else { s + dur.unwrap_or(3600) }, all_day: false, task },
        None => {
            let s = date.unwrap_or(today) * DAY;
            Draft { title, start: s, end: s + DAY, all_day: true, task }
        }
    }
}

fn scan(words: &[&str], lw: &[String], mut i: usize, today: i64, dmy: bool) -> Scan {
    let (mut date, mut time, mut dur, mut rel) = (None, None, None, None);
    let mut title: Vec<&str> = Vec::new();
    while i < words.len() {
        let w = lw[i].as_str();
        let nx = |k: usize| lw.get(i + k).map(String::as_str);
        let (tok, used) = if matches!(w, "on" | "at" | "by") {
            match date_or_time(&lw, i + 1, today, dmy, w == "at") {
                Some((t, n)) => (Some(t), n + 1),
                None => (None, 0),
            }
        } else if matches!(w, "for" | "in") {
            match nx(1).and_then(|x| span(x, nx(2))) {
                Some((secs, n)) => {
                    *(if w == "for" { &mut dur } else { &mut rel }) = Some(secs);
                    i += n + 1;
                    continue;
                }
                None => (None, 0),
            }
        } else {
            match date_or_time(&lw, i, today, dmy, false) {
                Some((t, n)) => (Some(t), n),
                None => (None, 0),
            }
        };
        match tok {
            Some(Tok::Date(d)) => date = Some(d),
            Some(Tok::Time(t)) => time = Some(t),
            None => {
                title.push(words[i]);
                i += 1;
                continue;
            }
        }
        i += used;
    }
    let mut title = title.join(" ").trim_matches([',', ' ']).to_string();
    if let Some(first) = title.chars().next() {
        title.replace_range(..first.len_utf8(), &first.to_uppercase().to_string());
    }
    Scan { title, date, time, dur, rel }
}

/// Preview line: "Tomorrow 1:00 PM", "Fri 4:30 PM · 1 h 30 min", "Today · Task".
pub fn describe(d: &Draft, now: i64) -> String {
    let mut s = day_text(d.start.div_euclid(DAY), now.div_euclid(DAY));
    if !d.all_day {
        s = format!("{s} {}", clock_text(d.start));
        if !d.task && d.end - d.start != 3600 {
            s = format!("{s} \u{00B7} {}", dur_text(d.end - d.start));
        }
    }
    if d.task {
        s.push_str(" \u{00B7} Task");
    } else if d.all_day {
        s.push_str(" \u{00B7} All day");
    }
    s
}

/// Numeric dates read day-first unless Windows is set to month/day/year (iDate = 0).
fn dmy() -> bool {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
    let mut buf = [0u16; 4];
    let mut n = 8u32;
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, w!("Control Panel\\International"), w!("iDate"), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as _), Some(&mut n)) };
    !(r == ERROR_SUCCESS && buf[0] == '0' as u16)
}

/// A time named in a message ("dinner at 8 pm tomorrow?"): the event to offer, titled
/// "who: what", and its description ("Tomorrow 8:00 PM"). Only messages naming a time.
pub(crate) fn from_message(who: &str, text: &str) -> Option<(Draft, String)> {
    from_message_at(who, text, utc_to_local(now()), dmy())
}

fn from_message_at(who: &str, text: &str, now: i64, dmy: bool) -> Option<(Draft, String)> {
    let sc = scan_text(text, now.div_euclid(DAY), dmy);
    sc.time?;
    let what: String = sc.title.trim_end_matches(['?', '!', '.', ',']).chars().take(50).collect();
    let title = if what.is_empty() { who.to_string() } else { format!("{who}: {what}") };
    let d = draft_of(Scan { title, ..sc }, now, false);
    let s = describe(&d, now);
    Some((d, s))
}

/// The palette's live parse of what's typed (None = not a calendar command).
pub fn quick(q: &str) -> Option<(Draft, String)> {
    let now = utc_to_local(now());
    parse_quick(q, now, dmy()).map(|d| {
        let s = describe(&d, now);
        (d, s)
    })
}

// ───────────────────────────── tray calendar card ─────────────────────────────

fn src_color(src: u8) -> Color {
    const C: [Color; 5] = [rgba(48, 209, 88, 255), rgba(255, 159, 10, 255), rgba(191, 90, 242, 255), rgba(255, 55, 95, 255), rgba(100, 210, 255, 255)];
    match src {
        0 => palette().accent,
        1 => rgba(10, 132, 255, 255),
        n => C[(n as usize - 2) % C.len()],
    }
}

/// What an event is, from its words and link: it decides the event's colour everywhere.
#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
enum Kind {
    // Order = importance (a day's dot takes its most important event's colour).
    Other,
    Task,
    Special,
    Class,
    Call,
    Exam,
}

fn kind_of(title: &str, link: &str, task: bool) -> Kind {
    let words: Vec<String> = title.to_lowercase().split(|c: char| !c.is_alphanumeric() && c != '-').map(str::to_string).collect();
    let has = |list: &[&str]| words.iter().any(|w| list.contains(&w.as_str()));
    if has(&["exam", "exams", "viva", "quiz", "test", "midsem", "endsem", "mid-sem", "end-sem", "deadline", "submission", "due", "presentation"]) {
        Kind::Exam
    } else if !link.is_empty() || has(&["meeting", "meet", "call", "demo", "interview", "sync", "standup", "1:1", "pitch"]) {
        Kind::Call
    } else if has(&["class", "lecture", "lab", "tutorial", "seminar", "workshop", "session", "practical"]) {
        Kind::Class
    } else if has(&["birthday", "bday", "holiday", "festival", "diwali", "holi", "anniversary", "vacation", "leave"]) {
        Kind::Special
    } else if task {
        Kind::Task
    } else {
        Kind::Other
    }
}

fn kind_color(k: Kind, src: u8) -> Color {
    match k {
        Kind::Call => rgba(10, 132, 255, 255),
        Kind::Exam => rgba(255, 69, 58, 255),
        Kind::Class => rgba(191, 90, 242, 255),
        Kind::Task => rgba(48, 209, 88, 255),
        Kind::Special => rgba(255, 159, 10, 255),
        Kind::Other => src_color(src),
    }
}

fn appt_kind(a: &Appt) -> Kind {
    kind_of(&a.title, &a.link, a.task)
}

const CANCEL_RED: Color = rgba(255, 69, 58, 255);

/// One frame of eased scrolling from `from` toward `to` (exponential, frame-rate independent).
fn glide(from: f32, to: f32, dt: f32) -> f32 {
    from + (to - from) * (1.0 - (-GLIDE * dt).exp())
}

/// An event "Cancel" can act on: LumiBar's own, or one with its Google event id.
fn can_cancel(a: &Appt) -> bool {
    !a.task && (a.src == 0 || !a.gid.is_empty())
}

/// Width of the row's right-hand action area (× for tasks, "Cancel" for events).
fn action_zone(a: &Appt) -> f32 {
    if can_cancel(a) {
        s(76.0)
    } else {
        s(34.0)
    }
}

/// Cancel an event: in Google Calendar when it has an id there, else LumiBar's own copy.
fn cancel_event(a: &Appt) {
    if !a.gid.is_empty() {
        super::gcal::cancel(a.gid.clone(), a.title.clone());
    } else if a.src == 0 {
        delete(a.id);
    }
}

fn day_range(day: i64) -> (i64, i64) {
    (local_to_utc(day * DAY), local_to_utc((day + 1) * DAY))
}
fn overlaps(a: &Appt, (s, e): (i64, i64)) -> bool {
    a.start < e && a.end.max(a.start + 1) > s
}

/// Items on a local day: all-day first, then by start.
fn day_items(items: &[Appt], day: i64) -> Vec<Appt> {
    let r = day_range(day);
    let mut v: Vec<Appt> = items.iter().filter(|a| overlaps(a, r)).cloned().collect();
    v.sort_by_key(|a| (!a.all_day, a.start));
    v
}

fn clicked(b: &mut Button, ev: MouseEv) -> bool {
    b.mouse(ev) && matches!(ev.kind, MouseKind::Up(Btn::Left))
}

/// "Today · Nov 18", "Tomorrow · Nov 19", "Friday, Nov 20".
fn day_title(day: i64, today: i64) -> String {
    let (_, m, d) = civil_from_days(day);
    let md = format!("{} {d}", &MONTH_NAMES[m as usize - 1][..3]);
    match day - today {
        0 | 1 => format!("{} \u{00B7} {md}", day_text(day, today)),
        _ => format!("{}, {md}", DAY_NAMES[wdn(day) as usize]),
    }
}

struct MonthGrid {
    root: ContainerVisual,
    _labels: Vec<Label>,
    _fills: Vec<Fill>,
}

impl MonthGrid {
    /// `marks[d]` = the colour of day d's most important event, if any. Today: accent ring;
    /// selected: soft fill; both: accent.
    fn new(y: i32, m: u32, today: Option<u32>, sel: Option<u32>, marks: &[Option<Color>], w: f32, cell_h: f32) -> MonthGrid {
        let p = palette();
        let root = container();
        let cw = w / 7.0;
        let first = weekday(y, m, 1);
        let dia = (cw.min(cell_h) * 0.86).round();
        let (mut labels, mut fills) = (Vec::new(), Vec::new());
        for d in 1..=days_in_month(y, m) {
            let idx = first + d - 1;
            let (cx, cy) = ((idx % 7) as f32 * cw + cw / 2.0, (idx / 7) as f32 * cell_h + cell_h / 2.0);
            let (is_today, is_sel) = (today == Some(d), sel == Some(d));
            if is_sel {
                let f = Fill::new(if is_today { p.accent } else { p.inner_hover });
                f.frame(cx - dia / 2.0, cy - dia / 2.0, dia, dia, dia / 2.0);
                add(&root, &f.visual);
                fills.push(f);
            } else if is_today {
                let ring = Label::new("\u{EA3A}", Font::icon((dia / s(1.0)) as f64), p.accent, dia * 2.0);
                ring.pos(cx - ring.w / 2.0, cy - ring.h / 2.0);
                add(&root, &ring.visual);
                labels.push(ring);
            }
            let (font, color) = match (is_today, is_sel) {
                (true, true) => (Font::semibold(12.5), p.on_accent),
                (true, false) => (Font::semibold(12.5), p.accent),
                (false, true) => (Font::semibold(12.5), p.text),
                _ => (Font::text(12.5), p.text),
            };
            let l = Label::new(&d.to_string(), font, color, cw);
            l.pos(cx - l.w / 2.0, cy - l.h / 2.0 - s(1.5));
            add(&root, &l.visual);
            labels.push(l);
            if let Some(c) = marks.get(d as usize).copied().flatten() {
                let r = s(5.0);
                let f = Fill::new(if is_today && is_sel { p.on_accent } else { c });
                f.frame(cx - r / 2.0, cy + s(7.0), r, r, r / 2.0);
                add(&root, &f.visual);
                fills.push(f);
            }
        }
        MonthGrid { root, _labels: labels, _fills: fills }
    }
}

/// One agenda line: an event (`appt`), or a day header / "Nothing planned" (`appt` None).
struct DayRow {
    appt: Option<Appt>,
    del: Option<Label>,
    /// "Join" for calls; on hover it makes way for Cancel in the same spot.
    join: Option<Label>,
    _parts: Vec<Label>,
    _fills: Vec<Fill>,
}

const ROW_H: f64 = 34.0;
/// Rows of the day's list on show; a busier day scrolls. Always this tall, like the month above
/// it: the panel is the same size whatever the month or day.
const LIST_ROWS: f64 = 3.0;
const GRID_H: f64 = 155.0;
/// Agenda rows per wheel notch (touchpads send fractions of a notch).
const WHEEL_ROWS: f32 = 0.7;
/// How fast the agenda glides to its target (per second; higher = snappier).
const GLIDE: f32 = 12.0;
/// Wheel travel that turns the month, and the pause before it can turn again.
const FLIP_AT: f32 = 1.0;
const FLIP_PAUSE_S: f64 = 0.45;
/// The height of a week's row: months of 4 to 6 weeks share the same space.
fn cell_h(y: i32, m: u32) -> f32 {
    s(GRID_H) / weeks(y, m).max(5) as f32
}

/// The calendar in the bell's panel: a month and, under it, the day you pick: its events, then
/// its tasks.
pub struct Calendar {
    root: ContainerVisual,
    /// Where it sits in the panel (px).
    pub at: (f32, f32),
    title: Label,
    prev: Button,
    next: Button,
    /// Jump back to today (shown when you've moved away from it).
    today_b: Button,
    /// Wheel travel over the month grid not yet turned into a month change.
    wheel: f32,
    /// When the wheel last changed the month (a short pause before the next change).
    last_flip: Option<std::time::Instant>,
    /// Where the agenda is gliding to (`scroll` eases toward it every frame).
    scroll_to: f32,
    /// A row whose Cancel was clicked once (a second click within a few seconds confirms).
    armed: Option<(usize, std::time::Instant)>,
    heads: Vec<Label>,
    clip_host: ContainerVisual,
    clip: RoundClip,
    cur: MonthGrid,
    old: Option<MonthGrid>,
    slide: Spring,
    dir: f32,
    y: i32,
    m: u32,
    today: i64,
    sel: i64,
    rule: Fill,
    day_head: Label,
    add: Button,
    /// Clips the scrolling agenda (`list`) to its viewport.
    list_clip: ContainerVisual,
    list: ContainerVisual,
    row_hl: Fill,
    rows: Vec<DayRow>,
    /// "Scroll for more" under the agenda while there's more below.
    more: Label,
    scroll: f32,
    items: Vec<Appt>,
    ver: u64,
    minute: u64,
    w: f32,
    h: f32,
    grid_y: f32,
    list_y: f32,
    hover: Option<usize>,
    down_row: Option<usize>,
    grid_down: bool,
}

impl Drop for Calendar {
    fn drop(&mut self) {
        SHEETS.with(|c| c.set(c.get().saturating_sub(1)));
    }
}

impl Calendar {
    pub fn new(w: f32) -> Calendar {
        let p = palette();
        let today = utc_to_local(now()).div_euclid(DAY);
        let sel = PENDING_SEL.with(|c| c.take()).unwrap_or(today);
        let (sy, sm, _) = civil_from_days(sel);
        let root = container();
        let title = Label::new("", Font::semibold(15.0), p.text, w);
        let prev = Button::glyph("\u{E76B}", 11.0);
        let next = Button::glyph("\u{E76C}", 11.0);
        let mut today_b = Button::text("Today", Font::semibold(11.5));
        today_b.solid = true;
        today_b.theme_changed();
        let heads: Vec<Label> = ["S", "M", "T", "W", "T", "F", "S"].iter().map(|d| Label::new(d, Font::semibold(11.0), p.subtext, 40.0)).collect();
        let clip_host = container();
        let clip = RoundClip::attach(&clip_host);
        let cur = MonthGrid::new(sy as i32, sm, None, None, &[], w, cell_h(sy as i32, sm));
        add(&clip_host, &cur.root);
        let rule = Fill::new(with_alpha(p.text, 0.08));
        let day_head = Label::new("", Font::semibold(13.0), p.text, w);
        let mut add_b = Button::text("+  Add", Font::semibold(12.5));
        add_b.active = true;
        add_b.theme_changed();
        let list_clip = container();
        if let Ok(c) = comp().CreateInsetClip() {
            let _ = list_clip.SetClip(&c);
        }
        let list = container();
        add(&list_clip, &list);
        let row_hl = Fill::new(p.inner_hover);
        row_hl.visual.opacity(0.0);
        let more = Label::new("", Font::text(11.5), p.subtext, w);
        add(&root, &title.visual);
        add(&root, &prev.root);
        add(&root, &next.root);
        add(&root, &today_b.root);
        for h in &heads {
            add(&root, &h.visual);
        }
        add(&root, &clip_host);
        add(&root, &rule.visual);
        add(&root, &day_head.visual);
        add(&root, &add_b.root);
        add(&root, &list_clip);
        add(&root, &more.visual);
        SHEETS.with(|c| c.set(c.get() + 1));
        win::set_timer(TIMER_TICK, 30_000);
        refresh(false);
        let mut c = Calendar {
            root,
            at: (0.0, 0.0),
            title,
            prev,
            next,
            today_b,
            wheel: 0.0,
            last_flip: None,
            scroll_to: 0.0,
            armed: None,
            heads,
            clip_host,
            clip,
            cur,
            old: None,
            slide: Spring::new(1.0, motion::SMOOTH),
            dir: 1.0,
            y: sy as i32,
            m: sm,
            today,
            sel,
            rule,
            day_head,
            add: add_b,
            list_clip,
            list,
            row_hl,
            rows: Vec::new(),
            more,
            scroll: 0.0,
            items: Vec::new(),
            ver: 0,
            minute: MINUTE.with(|m| m.get()),
            w,
            h: 0.0,
            grid_y: 0.0,
            list_y: 0.0,
            hover: None,
            down_row: None,
            grid_down: false,
        };
        c.reload();
        c
    }

    /// Show `day` and its month.
    fn go_to(&mut self, day: i64) {
        let (y, m, _) = civil_from_days(day);
        let delta = (y as i32 * 12 + m as i32) - (self.y * 12 + self.m as i32);
        if delta != 0 {
            self.shift(delta);
        }
        self.select(day);
    }

    fn pad(&self) -> f32 {
        s(16.0)
    }

    fn inner_w(&self) -> f32 {
        self.w - self.pad() * 2.0
    }

    /// Per day of the month (index = day): the colour of its most important event.
    fn marks(&self, y: i32, m: u32) -> Vec<Option<Color>> {
        let base = days_from_civil(y as i64, m, 1);
        (0..=days_in_month(y, m))
            .map(|d| {
                if d == 0 {
                    return None;
                }
                let r = day_range(base + d as i64 - 1);
                self.items.iter().filter(|a| overlaps(a, r)).max_by_key(|a| appt_kind(a)).map(|a| kind_color(appt_kind(a), a.src))
            })
            .collect()
    }

    fn grid(&self, y: i32, m: u32) -> MonthGrid {
        let base = days_from_civil(y as i64, m, 1);
        let day_in = |d: i64| (d >= base && d < base + days_in_month(y, m) as i64).then(|| (d - base + 1) as u32);
        MonthGrid::new(y, m, day_in(self.today), day_in(self.sel), &self.marks(y, m), self.inner_w(), cell_h(y, m))
    }

    /// Swap the visible month's grid in place (no slide).
    fn regrid(&mut self) {
        let g = self.grid(self.y, self.m);
        add(&self.clip_host, &g.root);
        remove(&self.clip_host, &self.cur.root);
        self.cur = g;
        self.layout_grids();
    }

    /// Re-read items and rebuild everything that shows them.
    fn reload(&mut self) {
        self.ver = VER.load(Ordering::Acquire);
        self.items = all();
        self.regrid();
        self.build_list();
        self.layout();
    }

    /// The picked day: its events by time, then its tasks (each under a heading when it has
    /// both). Every line has the same columns: what it is, when, its name.
    fn build_list(&mut self) {
        let p = palette();
        remove(&self.list_clip, &self.list);
        let list = container();
        add(&self.list_clip, &list);
        add(&list, &self.row_hl.visual);
        self.row_hl.visual.opacity(0.0);
        self.hover = None;
        let (pad, rh, w) = (self.pad(), s(ROW_H), self.w);
        // Columns: colour stripe or checkbox, time, name.
        let (mark_x, time_x, name_x) = (pad + s(6.0), pad + s(30.0), pad + s(92.0));
        let mut rows: Vec<DayRow> = Vec::new();
        let plain = |l: Label| DayRow { appt: None, del: None, join: None, _parts: vec![l], _fills: Vec::new() };
        let (tasks, events): (Vec<Appt>, Vec<Appt>) = day_items(&self.items, self.sel).into_iter().partition(|a| a.task);
        if tasks.is_empty() && events.is_empty() {
            let l = Label::new("Nothing planned", Font::text(12.5), p.subtext, w - pad * 2.0);
            l.pos((w - l.w) / 2.0, (s(ROW_H * LIST_ROWS) - l.h) / 2.0);
            add(&list, &l.visual);
            rows.push(plain(l));
        }
        let both = !tasks.is_empty() && !events.is_empty();
        for (name, items) in [("EVENTS", events), ("TASKS", tasks)] {
            if both {
                let h = Label::new(name, Font::semibold(11.0), p.subtext, w);
                h.pos(mark_x, rows.len() as f32 * rh + rh - h.h - s(5.0));
                add(&list, &h.visual);
                rows.push(plain(h));
            }
            for a in &items {
                let top = rows.len() as f32 * rh;
                let mid = |h: f32| top + (rh - h) / 2.0;
                let color = kind_color(appt_kind(a), a.src);
                let (mut parts, mut fills) = (Vec::new(), Vec::new());
                if a.task {
                    let c = Label::new(if a.done { "\u{EC61}" } else { "\u{EA3A}" }, Font::icon(15.0), if a.done { color } else { p.subtext }, 40.0);
                    c.pos(mark_x, mid(c.h));
                    add(&list, &c.visual);
                    parts.push(c);
                } else {
                    let stripe = Fill::new(color);
                    stripe.frame(mark_x + s(6.0), top + s(8.0), s(3.5), rh - s(16.0), s(2.0));
                    add(&list, &stripe.visual);
                    fills.push(stripe);
                }
                let tt = match (a.all_day, a.task) {
                    (true, true) => "Any time".into(),
                    (true, false) => "All day".into(),
                    _ => clock_text(utc_to_local(a.start)),
                };
                let time = Label::new(&tt, Font::text(12.0), p.subtext, name_x - time_x - s(4.0));
                time.pos(time_x, mid(time.h));
                add(&list, &time.visual);
                parts.push(time);
                let join = !a.link.is_empty();
                let cancellable = can_cancel(a);
                // Join and Cancel share the right edge (Cancel replaces Join on hover).
                let right = if cancellable || join || (a.task && a.src == 0) { action_zone(a).max(if join { s(52.0) } else { 0.0 }) } else { s(6.0) };
                let title = Label::new(&a.title, Font::semibold(13.0), if a.done { p.subtext } else { p.text }, (w - pad - name_x - right).max(s(40.0)));
                title.pos(name_x, mid(title.h));
                add(&list, &title.visual);
                if a.done {
                    let f = Fill::new(p.subtext);
                    f.frame(name_x, (top + rh / 2.0).round(), title.w, s(1.0).max(1.0), 0.0);
                    add(&list, &f.visual);
                    fills.push(f);
                }
                parts.push(title);
                let join_l = join.then(|| {
                    let j = Label::new("Join", Font::semibold(12.0), kind_color(Kind::Call, 0), s(60.0));
                    j.pos(w - pad - s(10.0) - j.w, mid(j.h));
                    add(&list, &j.visual);
                    j
                });
                // On hover: × deletes a task; "Cancel" (then "Confirm?") cancels an event.
                let del = (cancellable || (a.task && a.src == 0)).then(|| {
                    let d = if cancellable { Label::new("Cancel", Font::semibold(11.5), CANCEL_RED, s(90.0)) } else { Label::new("\u{E711}", Font::icon(11.0), p.subtext, 40.0) };
                    d.pos(w - pad - s(10.0) - d.w, mid(d.h));
                    d.visual.opacity(0.0);
                    add(&list, &d.visual);
                    d
                });
                rows.push(DayRow { appt: Some(a.clone()), del, join: join_l, _parts: parts, _fills: fills });
            }
        }
        self.list = list;
        self.rows = rows;
        self.day_head.set_text(&day_title(self.sel, self.today));
    }

    fn layout(&mut self) {
        let (w, pad) = (self.w, self.pad());
        let inner = self.inner_w();
        let mut y = s(8.0);
        // Month header.
        let b = s(30.0);
        self.title.set_text(&format!("{} {}", MONTH_NAMES[self.m as usize - 1], self.y));
        self.title.pos(pad + s(6.0), y + (b - self.title.h) / 2.0);
        self.next.set_rect(Rect::new((w - pad) as f64 - b as f64, y as f64, b as f64, b as f64), b / 2.0);
        self.prev.set_rect(Rect::new((w - pad) as f64 - b as f64 * 2.0 - 2.0, y as f64, b as f64, b as f64), b / 2.0);
        // "Today" only once you've moved away from today.
        let (ty, tm, _) = civil_from_days(self.today);
        let away = (ty as i32, tm) != (self.y, self.m) || self.sel != self.today;
        self.today_b.root.visible(away);
        let tw = match &self.today_b.content {
            Content::Text(l) | Content::Glyph(l) => l.w,
        } + s(20.0);
        let th = b - s(6.0);
        self.today_b.set_rect(Rect::new((w - pad - b * 2.0 - s(8.0) - tw) as f64, (y + s(3.0)) as f64, tw as f64, th as f64), th / 2.0);
        y += b + s(6.0);
        let cw = inner / 7.0;
        for (i, l) in self.heads.iter().enumerate() {
            l.pos(pad + i as f32 * cw + (cw - l.w) / 2.0, y);
        }
        y += s(20.0);
        self.grid_y = y;
        let gh = s(GRID_H);
        self.clip_host.frame(pad, self.grid_y, inner, gh);
        self.clip.set(0.0, 0.0, inner, gh, 0.0);
        y += gh + s(8.0);
        self.rule.frame(pad + s(6.0), y, inner - s(12.0), s(1.0).max(1.0), 0.0);
        y += s(8.0);
        // Selected day + Add.
        let hh = s(30.0);
        self.day_head.pos(pad + s(6.0), y + (hh - self.day_head.h) / 2.0);
        let aw = s(70.0);
        self.add.set_rect(Rect::new((w - pad - aw) as f64, y as f64, aw as f64, hh as f64), hh / 2.0);
        y += hh + s(4.0);
        // The day's list: a fixed window, scrolled with the wheel when the day is fuller.
        self.list_y = y;
        let content = self.rows.len() as f32 * s(ROW_H);
        let view = s(ROW_H * LIST_ROWS);
        self.list_clip.pos(0.0, y);
        self.list_clip.size(w, view);
        let max_scroll = (content - view).max(0.0);
        self.scroll_to = self.scroll_to.clamp(0.0, max_scroll);
        self.scroll = self.scroll.clamp(0.0, max_scroll);
        self.list.pos(0.0, -self.scroll.round());
        y += view;
        // How many are still below; its line is always there, so nothing moves.
        let below = ((content - view - self.scroll) / s(ROW_H)).round().max(0.0) as usize;
        self.more.visual.visible(below > 0);
        if below > 0 {
            let t = format!("\u{25BE}  {below} more");
            if self.more.text() != t {
                self.more.set_text(&t);
            }
            self.more.pos((w - self.more.w) / 2.0, y + s(2.0));
        }
        self.h = y + s(22.0) + s(8.0);
    }

    fn shift(&mut self, delta: i32) {
        let idx = self.y * 12 + self.m as i32 - 1 + delta;
        self.y = idx.div_euclid(12);
        self.m = (idx.rem_euclid(12) + 1) as u32;
        let grid = self.grid(self.y, self.m);
        add(&self.clip_host, &grid.root);
        if let Some(o) = self.old.take() {
            remove(&self.clip_host, &o.root);
        }
        self.old = Some(std::mem::replace(&mut self.cur, grid));
        self.dir = delta.signum() as f32;
        self.slide.snap(0.0);
        self.slide.set(1.0);
        self.layout();
        self.layout_grids();
    }

    fn layout_grids(&self) {
        let w = self.inner_w();
        let t = self.slide.f();
        self.cur.root.pos(self.dir * w * (1.0 - t), 0.0);
        self.cur.root.opacity(0.35 + 0.65 * t);
        if let Some(o) = &self.old {
            o.root.pos(-self.dir * w * t, 0.0);
            o.root.opacity(1.0 - t);
        }
    }

    fn select(&mut self, day: i64) {
        self.sel = day;
        self.scroll = 0.0;
        self.scroll_to = 0.0;
        self.regrid();
        self.build_list();
        self.layout();
        motion::request_frame();
    }

    fn set_hover(&mut self, row: Option<usize>) {
        if row == self.hover {
            return;
        }
        // Moving off a row disarms its "Confirm?".
        if let Some((k, _)) = self.armed.take() {
            self.label_cancel(k, "Cancel");
        }
        if let Some(r) = self.hover.and_then(|k| self.rows.get(k)) {
            if let Some(d) = &r.del {
                d.visual.opacity(0.0);
            }
            if let Some(j) = &r.join {
                j.visual.opacity(1.0);
            }
        }
        if let Some(r) = row.and_then(|k| self.rows.get(k)) {
            if let Some(d) = &r.del {
                d.visual.opacity(1.0);
                if let Some(j) = &r.join {
                    j.visual.opacity(0.0); // Cancel takes Join's spot while hovered
                }
            }
        }
        match row {
            Some(k) => {
                let rh = s(ROW_H);
                self.row_hl.frame(self.pad() + s(2.0), k as f32 * rh + s(1.0), self.inner_w() - s(4.0), rh - s(2.0), s(9.0));
                self.row_hl.visual.opacity(1.0);
            }
            None => self.row_hl.visual.opacity(0.0),
        }
        self.hover = row;
        motion::request_frame();
    }

    /// Row `k`'s action label ("Cancel" / "Confirm?"), right-aligned again after the change.
    fn label_cancel(&mut self, k: usize, text: &str) {
        let (w, pad, rh) = (self.w, self.pad(), s(ROW_H));
        if let Some(d) = self.rows.get_mut(k).filter(|r| r.appt.as_ref().is_some_and(can_cancel)).and_then(|r| r.del.as_mut()) {
            d.set_text(text);
            d.pos(w - pad - s(10.0) - d.w, k as f32 * rh + (rh - d.h) / 2.0);
        }
    }

    fn input(&mut self, ev: MouseEv) {
        if clicked(&mut self.prev, ev) {
            self.shift(-1);
        }
        if clicked(&mut self.next, ev) {
            self.shift(1);
        }
        if clicked(&mut self.today_b, ev) {
            self.go_to(self.today);
            return;
        }
        // The wheel over the month (header, weekdays, grid) moves between months.
        if let MouseKind::Wheel(n) = ev.kind {
            let grid_bottom = self.grid_y + s(GRID_H);
            if ev.y >= 0.0 && ev.y < grid_bottom && ev.x >= 0.0 && ev.x < self.w {
                // One month per gesture: after a turn, ignore the wheel briefly (a touchpad
                // swipe is many small events) so months don't race past.
                if self.last_flip.is_some_and(|t| t.elapsed().as_secs_f64() < FLIP_PAUSE_S) {
                    self.wheel = 0.0;
                    return;
                }
                self.wheel += n;
                if self.wheel.abs() >= FLIP_AT {
                    self.shift(if self.wheel > 0.0 { -1 } else { 1 });
                    self.wheel = 0.0;
                    self.last_flip = Some(std::time::Instant::now());
                    motion::request_frame();
                }
                return;
            }
        }
        if clicked(&mut self.add, ev) {
            let r = self.add.rect.offset(self.at.0 as f64, self.at.1 as f64);
            sheet::within(r, || open_compose(self.sel, ""));
            return;
        }
        let (pad, inner) = (self.pad(), self.inner_w());
        let leave = ev.kind == MouseKind::Leave;
        // Day cells.
        let (gx, gy) = (ev.x - pad, ev.y - self.grid_y);
        let in_grid = !leave && gx >= 0.0 && gy >= 0.0 && gx < inner && gy < s(GRID_H);
        match ev.kind {
            MouseKind::Down(Btn::Left) => self.grid_down = in_grid,
            MouseKind::Up(Btn::Left) if self.grid_down && in_grid => {
                self.grid_down = false;
                let idx = (gy / cell_h(self.y, self.m)) as u32 * 7 + (gx / (inner / 7.0)) as u32;
                let first = weekday(self.y, self.m, 1);
                if idx >= first && idx - first < days_in_month(self.y, self.m) {
                    self.select(days_from_civil(self.y as i64, self.m, idx - first + 1));
                }
            }
            _ => {}
        }
        let (ly, rh) = (ev.y - self.list_y, s(ROW_H));
        let in_view = !leave && ly >= 0.0 && ly < s(ROW_H * LIST_ROWS) && ev.x >= pad && ev.x < self.w - pad;
        // The wheel moves the agenda's target; `tick` glides there smoothly.
        if let (MouseKind::Wheel(n), true) = (ev.kind, in_view) {
            let content = self.rows.len() as f32 * rh;
            self.scroll_to = (self.scroll_to - n * rh * WHEEL_ROWS).clamp(0.0, (content - s(ROW_H * LIST_ROWS)).max(0.0));
            motion::request_frame();
        }
        // Agenda rows: hover shows × (tasks) or Cancel (events); a click toggles a task, deletes
        // it, cancels an event (Cancel, then Confirm?), or joins a call.
        let row = in_view
            .then(|| ((ly + self.scroll) / rh) as usize)
            .filter(|&k| self.rows.get(k).and_then(|r| r.appt.as_ref()).is_some_and(|a| a.src == 0 || !a.link.is_empty() || !a.gid.is_empty()));
        self.set_hover(row);
        match ev.kind {
            MouseKind::Down(Btn::Left) => self.down_row = row,
            MouseKind::Up(Btn::Left) if row.is_some() && self.down_row == row => {
                let k = row.unwrap_or(0);
                let Some(a) = self.rows[k].appt.clone() else { return };
                let on_action = ev.x > self.w - pad - action_zone(&a);
                if on_action && can_cancel(&a) {
                    if self.armed.is_some_and(|(r, t)| r == k && t.elapsed().as_secs_f64() < 4.0) {
                        self.armed = None;
                        cancel_event(&a);
                    } else {
                        self.armed = Some((k, std::time::Instant::now()));
                        self.label_cancel(k, "Confirm?");
                        motion::request_frame();
                    }
                } else if on_action && a.task && a.src == 0 {
                    delete(a.id);
                } else if a.task && a.src == 0 {
                    toggle_done(a.id);
                } else if !a.link.is_empty() {
                    apps::launch(&a.link);
                    sheet::close(Some("tray"));
                }
            }
            _ => {}
        }
    }

    fn step(&mut self, dt: f64) -> bool {
        if let Some(day) = PENDING_SEL.with(|c| c.take()) {
            self.go_to(day); // something was just added there
        }
        if VER.load(Ordering::Acquire) != self.ver {
            self.reload();
        } else if MINUTE.with(|m| m.get()) != self.minute {
            self.minute = MINUTE.with(|m| m.get());
            // Left open past midnight: today moves on.
            let today = utc_to_local(now()).div_euclid(DAY);
            if today != self.today {
                self.today = today;
                self.reload();
            }
        }
        let mut m = self.prev.tick(dt) | self.next.tick(dt) | self.add.tick(dt) | self.today_b.tick(dt);
        // Smooth scrolling: ease toward the target, then land exactly.
        let gap = self.scroll_to - self.scroll;
        if gap != 0.0 {
            m |= gap.abs() > 0.5;
            self.scroll = if gap.abs() > 0.5 { glide(self.scroll, self.scroll_to, dt as f32) } else { self.scroll_to };
            self.layout();
        }
        if self.slide.step(dt) {
            m = true;
            self.layout_grids();
        } else if let Some(o) = self.old.take() {
            remove(&self.clip_host, &o.root);
            self.layout_grids();
        }
        m
    }

    fn recolor(&mut self) {
        let p = palette();
        self.title.set_color(p.text);
        self.day_head.set_color(p.text);
        self.rule.set_color(with_alpha(p.text, 0.08));
        self.row_hl.set_color(p.inner_hover);
        self.more.set_color(p.subtext);
        for h in &mut self.heads {
            h.set_color(p.subtext);
        }
        for b in [&mut self.prev, &mut self.next, &mut self.today_b, &mut self.add] {
            b.theme_changed();
        }
        self.reload();
    }
}

impl View for Calendar {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        self.input(ev);
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        self.step(dt)
    }
    fn theme_changed(&mut self) {
        self.recolor();
    }
}

// ───────────────────────────── add card ─────────────────────────────

const COMPOSE_KEY: &str = "calendar-add";
/// Time chips: 9 AM, 12 PM, 3 PM, 6 PM.
const PRESET_TIMES: [i64; 4] = [9 * 3600, 12 * 3600, 15 * 3600, 18 * 3600];

#[derive(Clone, Copy, PartialEq, Debug)]
enum DaySel {
    Today,
    Tomorrow,
    Other,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum TimeSel {
    AllDay,
    At(usize),
    Custom,
}

/// Open the add card (grows out of the tray) for `day`, optionally with text typed.
pub fn open_compose(day: i64, text: &str) {
    sheet::open(COMPOSE_KEY, ui::view(Compose::new(day, text)), Anchor::Tray, true);
}

fn set_btn_text(b: &mut Button, t: &str) {
    let (Content::Text(l) | Content::Glyph(l)) = &mut b.content;
    l.set_text(t);
    b.set_rect(b.rect, b.radius);
}

fn chip(t: &str) -> Button {
    let mut b = Button::text(t, Font::text(12.5));
    b.solid = true;
    b.theme_changed();
    b
}

fn short_day(day: i64) -> String {
    let (_, m, d) = civil_from_days(day);
    format!("{}, {} {d}", &DAY_NAMES[wdn(day) as usize][..3], &MONTH_NAMES[m as usize - 1][..3])
}

/// "7:30 PM" → "7:30 PM", "9:00 AM" → "9 AM".
fn chip_clock(t: i64) -> String {
    let c = clock_text(t);
    c.replace(":00 ", " ")
}

/// The add card: a title you type in, Date and Time chips, Event / Task, Save. Typing a date
/// or time in the title ("lunch with sam tomorrow 1pm") picks the chips; those words are not
/// saved in the title.
struct Compose {
    root: ContainerVisual,
    text: String,
    field: Label,
    placeholder: Label,
    caret: Fill,
    rule: Fill,
    days: Vec<Button>,
    day_step: (Button, Label, Button),
    times: Vec<Button>,
    time_step: (Button, Label, Button),
    kind_bg: Fill,
    kinds: Vec<Button>,
    save: Button,
    hint: Label,
    today: i64,
    now: i64,
    dmy: bool,
    day: DaySel,
    other_day: i64,
    time: TimeSel,
    custom: i64,
    task: bool,
    manual: (DaySel, TimeSel),
    last: (Option<i64>, Option<i64>),
    /// Opened from the calendar, as a card in its panel.
    card: bool,
    w: f32,
    h: f32,
}

impl Compose {
    fn new(day: i64, text: &str) -> Compose {
        let p = palette();
        let w = s(380.0);
        let root = container();
        let field = Label::new("", Font::display(19.0, 400), p.text, w - s(40.0));
        let placeholder = Label::new("What's happening?", Font::display(19.0, 400), p.subtext, w - s(40.0));
        let caret = Fill::new(p.accent);
        let rule = Fill::new(with_alpha(p.text, 0.08));
        let days = vec![chip("Today"), chip("Tomorrow"), chip("Other day")];
        let times = vec![chip("All day"), chip("9 AM"), chip("12 PM"), chip("3 PM"), chip("6 PM"), chip("Custom")];
        let stepper = || {
            let mut arrows = [Button::glyph("\u{E76B}", 10.0), Button::glyph("\u{E76C}", 10.0)];
            for b in &mut arrows {
                b.solid = true;
                b.theme_changed();
            }
            let [l, r] = arrows;
            (l, Label::new("", Font::semibold(13.0), p.text, s(200.0)), r)
        };
        let (day_step, time_step) = (stepper(), stepper());
        let kind_bg = Fill::new(p.inner);
        let kinds = vec![Button::text("Event", Font::semibold(12.5)), Button::text("Task", Font::semibold(12.5))];
        let mut save = Button::text("Save", Font::semibold(13.0));
        save.active = true;
        let hint = Label::new("", Font::text(12.0), p.subtext, w - s(36.0));
        for v in [&placeholder.visual, &field.visual, &caret.visual, &rule.visual] {
            add(&root, v);
        }
        for b in days.iter().chain(times.iter()) {
            add(&root, &b.root);
        }
        for st in [&day_step, &time_step] {
            add(&root, &st.0.root);
            add(&root, &st.1.visual);
            add(&root, &st.2.root);
        }
        add(&root, &kind_bg.visual);
        for b in &kinds {
            add(&root, &b.root);
        }
        add(&root, &save.root);
        add(&root, &hint.visual);
        let now = utc_to_local(now());
        let today = now.div_euclid(DAY);
        let (sel_day, other_day) = match day - today {
            0 => (DaySel::Today, today + 2),
            1 => (DaySel::Tomorrow, today + 2),
            _ => (DaySel::Other, day),
        };
        let custom = ((now / 1800 + 1) * 1800).rem_euclid(DAY);
        let mut c = Compose {
            card: sheet::origin().is_some(),
            root,
            text: String::new(),
            field,
            placeholder,
            caret,
            rule,
            days,
            day_step,
            times,
            time_step,
            kind_bg,
            kinds,
            save,
            hint,
            today,
            now,
            dmy: dmy(),
            day: sel_day,
            other_day,
            time: TimeSel::AllDay,
            custom,
            task: false,
            manual: (sel_day, TimeSel::AllDay),
            last: (None, None),
            w,
            h: 0.0,
        };
        c.text = text.to_string();
        c.edited();
        c
    }

    fn scan(&self) -> Scan {
        scan_text(&self.text, self.today, self.dmy)
    }

    /// Parsed date / time from the title, as (day number, seconds after midnight).
    fn parsed(&self) -> (Option<i64>, Option<i64>) {
        let sc = self.scan();
        if let Some(r) = sc.rel {
            let t = (self.now + r) / 60 * 60;
            return (Some(t.div_euclid(DAY)), Some(t.rem_euclid(DAY)));
        }
        // "call mom 9am" after 9 AM means tomorrow.
        let date = sc.date.or_else(|| sc.time.filter(|t| self.today * DAY + t <= self.now).map(|_| self.today + 1));
        (date, sc.time)
    }

    fn edited(&mut self) {
        let (date, time) = self.parsed();
        if date != self.last.0 {
            self.day = match date {
                Some(d) if d == self.today => DaySel::Today,
                Some(d) if d == self.today + 1 => DaySel::Tomorrow,
                Some(d) => {
                    self.other_day = d;
                    DaySel::Other
                }
                None => self.manual.0,
            };
        }
        if time != self.last.1 {
            self.time = match time {
                Some(t) => match PRESET_TIMES.iter().position(|&p| p == t) {
                    Some(i) => TimeSel::At(i),
                    None => {
                        self.custom = t;
                        TimeSel::Custom
                    }
                },
                None => self.manual.1,
            };
        }
        self.last = (date, time);
        self.field.set_text(&self.text);
        search::caret_blink(&self.caret.visual);
        self.refresh();
    }

    fn day_num(&self) -> i64 {
        match self.day {
            DaySel::Today => self.today,
            DaySel::Tomorrow => self.today + 1,
            DaySel::Other => self.other_day,
        }
    }

    /// Repaint chips / steppers / Save from the current state, then lay out.
    fn refresh(&mut self) {
        for (i, b) in self.days.iter_mut().enumerate() {
            b.active = [DaySel::Today, DaySel::Tomorrow, DaySel::Other][i] == self.day;
            b.theme_changed();
        }
        let other = if self.day == DaySel::Other { short_day(self.other_day) } else { "Other day".into() };
        set_btn_text(&mut self.days[2], &other);
        for (i, b) in self.times.iter_mut().enumerate() {
            b.active = match self.time {
                TimeSel::AllDay => i == 0,
                TimeSel::At(k) => i == k + 1,
                TimeSel::Custom => i == 5,
            };
            b.theme_changed();
        }
        let custom = if self.time == TimeSel::Custom { chip_clock(self.custom) } else { "Custom".into() };
        set_btn_text(&mut self.times[5], &custom);
        self.day_step.1.set_text(&short_day(self.other_day));
        // "‹" can't go before today.
        self.day_step.0.enabled = self.other_day > self.today;
        self.day_step.0.theme_changed();
        self.time_step.1.set_text(&clock_text(self.custom));
        for (i, b) in self.kinds.iter_mut().enumerate() {
            b.active = (i == 1) == self.task;
            b.theme_changed();
        }
        // What Save will store (the date/time words typed in the title are not part of it).
        let hint = match self.draft() {
            Some(d) => format!("\u{201C}{}\u{201D} \u{00B7} {}", d.title, describe(&d, self.now)),
            None if self.text.trim().is_empty() => "Try \u{201C}gym tomorrow 7am\u{201D} \u{00B7} Enter saves \u{00B7} Esc closes".into(),
            None => "Add a few words for the title".into(),
        };
        self.hint.set_text(&hint);
        self.save.enabled = self.draft().is_some();
        self.save.theme_changed();
        self.layout();
        motion::request_frame();
    }

    fn layout(&mut self) {
        let (w, pad) = (self.w, s(18.0));
        let inner = w - pad * 2.0;
        // Title field.
        let fh = s(46.0);
        let cy = pad + fh / 2.0 - s(4.0);
        self.field.pos(pad, cy - self.field.h.max(self.placeholder.h) / 2.0);
        self.placeholder.pos(pad, cy - self.placeholder.h / 2.0);
        self.placeholder.visual.opacity(if self.text.is_empty() { 1.0 } else { 0.0 });
        let ch = s(24.0);
        let cx = pad + if self.text.is_empty() { 0.0 } else { self.field.w + s(1.0) };
        self.caret.frame(cx, cy - ch / 2.0, s(2.0).max(1.0), ch, s(1.0));
        self.rule.frame(pad, pad + fh, inner, s(1.0).max(1.0), 0.0);
        let mut y = pad + fh + s(14.0);
        let (rh, gap) = (s(32.0), s(6.0));
        // One row of equal chips.
        let row = |bs: &mut [Button], y: f32| {
            let n = bs.len() as f32;
            let cw = (inner - gap * (n - 1.0)) / n;
            for (i, b) in bs.iter_mut().enumerate() {
                b.set_rect(Rect::new((pad + i as f32 * (cw + gap)) as f64, y as f64, cw as f64, rh as f64), rh / 2.0);
            }
        };
        let stepper = |st: &mut (Button, Label, Button), show: bool, y: f32| {
            for v in [&st.0.root, &st.2.root] {
                v.visible(show);
            }
            st.1.visual.visible(show);
            let b = s(30.0);
            st.0.set_rect(Rect::new(pad as f64, y as f64, b as f64, b as f64), b / 2.0);
            st.2.set_rect(Rect::new((pad + s(170.0)) as f64, y as f64, b as f64, b as f64), b / 2.0);
            st.1.pos(pad + b + (s(170.0) - b - st.1.w) / 2.0, y + (b - st.1.h) / 2.0);
        };
        row(&mut self.days, y);
        y += rh + gap;
        let show = self.day == DaySel::Other;
        stepper(&mut self.day_step, show, y);
        if show {
            y += s(30.0) + gap;
        }
        y += s(4.0);
        row(&mut self.times, y);
        y += rh + gap;
        let show = self.time == TimeSel::Custom;
        stepper(&mut self.time_step, show, y);
        if show {
            y += s(30.0) + gap;
        }
        y += s(12.0);
        // Event | Task, Save.
        let (sw, sh) = (s(160.0), s(34.0));
        self.kind_bg.frame(pad, y, sw, sh, sh / 2.0);
        let half = (sw - s(6.0)) / 2.0;
        for (i, b) in self.kinds.iter_mut().enumerate() {
            b.set_rect(Rect::new((pad + s(3.0) + i as f32 * half) as f64, (y + s(3.0)) as f64, half as f64, (sh - s(6.0)) as f64), (sh - s(6.0)) / 2.0);
        }
        let bw = s(96.0);
        self.save.set_rect(Rect::new((w - pad - bw) as f64, y as f64, bw as f64, sh as f64), sh / 2.0);
        y += sh + s(10.0);
        self.hint.pos(pad + s(2.0), y);
        self.h = y + self.hint.h + pad - s(4.0);
    }

    /// What Save stores: the chips' day and time, the title minus any date/time words.
    fn draft(&self) -> Option<Draft> {
        let sc = self.scan();
        if sc.title.is_empty() {
            return None;
        }
        let day = self.day_num();
        let (start, end, all_day) = match self.time {
            TimeSel::AllDay => (day * DAY, day * DAY + DAY, true),
            sel => {
                let s0 = day * DAY + if let TimeSel::At(i) = sel { PRESET_TIMES[i] } else { self.custom };
                (s0, if self.task { s0 } else { s0 + sc.dur.unwrap_or(3600) }, false)
            }
        };
        Some(Draft { title: sc.title, start, end, all_day, task: self.task })
    }

    fn save(&mut self) {
        let Some(d) = self.draft() else { return };
        let day = d.start.div_euclid(DAY);
        add_draft(d);
        // Back to the calendar on that day: the new item is right there.
        PENDING_SEL.with(|c| c.set(Some(day)));
        match OPENER.with(|o| o.borrow().clone()) {
            Some(f) if !self.card => f(),
            _ => sheet::close(None),
        }
    }
}

impl View for Compose {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }

    fn key(&mut self, vk: u32, down: bool) -> bool {
        if !down {
            return vk != 0x1B;
        }
        match vk {
            0x08 => {
                let ctrl = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x11) } < 0;
                search::backspace(&mut self.text, ctrl);
                self.edited();
            }
            0x0D => self.save(),
            _ => return false,
        }
        true
    }

    fn char(&mut self, ch: char) -> bool {
        if (ch as u32) < 0x20 || ch == '\u{7f}' {
            return true;
        }
        if self.text.chars().count() < 120 {
            self.text.push(ch);
            self.edited();
        }
        true
    }

    fn mouse(&mut self, ev: MouseEv) -> bool {
        let mut changed = false;
        for (i, sel) in [DaySel::Today, DaySel::Tomorrow, DaySel::Other].into_iter().enumerate() {
            if clicked(&mut self.days[i], ev) {
                (self.day, self.manual.0, changed) = (sel, sel, true);
            }
        }
        for i in 0..self.times.len() {
            if clicked(&mut self.times[i], ev) {
                let sel = match i {
                    0 => TimeSel::AllDay,
                    5 => TimeSel::Custom,
                    k => TimeSel::At(k - 1),
                };
                (self.time, self.manual.1, changed) = (sel, sel, true);
            }
        }
        if self.day == DaySel::Other {
            if clicked(&mut self.day_step.0, ev) {
                self.other_day = (self.other_day - 1).max(self.today);
                changed = true;
            }
            if clicked(&mut self.day_step.2, ev) {
                self.other_day += 1;
                changed = true;
            }
        }
        if self.time == TimeSel::Custom {
            if clicked(&mut self.time_step.0, ev) {
                self.custom = (self.custom - 900).rem_euclid(DAY);
                changed = true;
            }
            if clicked(&mut self.time_step.2, ev) {
                self.custom = (self.custom + 900).rem_euclid(DAY);
                changed = true;
            }
        }
        for i in 0..2 {
            if clicked(&mut self.kinds[i], ev) {
                self.task = i == 1;
                changed = true;
            }
        }
        if changed {
            self.refresh();
        }
        if clicked(&mut self.save, ev) {
            self.save();
        }
        true
    }

    fn tick(&mut self, dt: f64) -> bool {
        let mut m = self.save.tick(dt);
        for b in self.days.iter_mut().chain(self.times.iter_mut()).chain(self.kinds.iter_mut()) {
            m |= b.tick(dt);
        }
        for st in [&mut self.day_step, &mut self.time_step] {
            m |= st.0.tick(dt) | st.2.tick(dt);
        }
        m
    }

    fn theme_changed(&mut self) {
        let p = palette();
        self.field.set_color(p.text);
        self.placeholder.set_color(p.subtext);
        self.caret.set_color(p.accent);
        self.rule.set_color(with_alpha(p.text, 0.08));
        self.kind_bg.set_color(p.inner);
        self.hint.set_color(p.subtext);
        for st in [&mut self.day_step, &mut self.time_step] {
            st.0.theme_changed();
            st.2.theme_changed();
            st.1.set_color(p.text);
        }
        self.refresh();
    }
}

// ───────────────────────────── calendar links ─────────────────────────────

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard or URL-safe base64, padding optional.
pub(crate) fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.trim_end_matches('=').bytes() {
        let v = match c {
            b'-' => 62,
            b'_' => 63,
            c => B64.iter().position(|&b| b == c)? as u32,
        };
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// Standard base64 without padding (how Google writes calendar ids in its URLs).
fn b64_encode(b: &[u8]) -> String {
    let mut out = String::new();
    for ch in b.chunks(3) {
        let n = ch.iter().enumerate().fold(0u32, |a, (i, &x)| a | (x as u32) << (16 - 8 * i));
        for i in 0..=ch.len() {
            out.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |k: usize| b.get(k).and_then(|c| (*c as char).to_digit(16));
        match (b[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (b'+', ..) => {
                out.push(b' ');
                i += 1;
            }
            (c, ..) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What a pasted link is.
#[derive(Debug, PartialEq)]
pub enum Link {
    /// An ICS subscription: add it.
    Feed,
    /// A Google Calendar share/embed link (no events in it): the settings page of that exact
    /// calendar, where its "Secret address in iCal format" is.
    Share(String),
    Other,
}

pub fn classify(u: &str) -> Link {
    let u = u.trim();
    let l = u.to_ascii_lowercase();
    if l.contains("calendar.google.com/calendar") && !l.contains("/ical/") {
        let query = u.split_once('?').map(|q| q.1).unwrap_or("");
        let param = |k: &str| query.split('&').find_map(|p| p.strip_prefix(k)?.strip_prefix('=')).map(url_decode);
        // Keep the signed-in account (".../calendar/u/2?cid=..."), or the page opens another one.
        let acct = l.split("/calendar/u/").nth(1).map(|r| r.chars().take_while(char::is_ascii_digit).collect::<String>()).filter(|n| !n.is_empty());
        let id_b64 = param("cid")
            .and_then(|c| {
                let c = c.trim_end_matches('=').to_string();
                let id = String::from_utf8(b64_decode(&c)?).ok()?;
                (id.contains('@') && !id.contains(char::is_whitespace)).then_some(c)
            })
            .or_else(|| param("src").filter(|s| s.contains('@')).map(|s| b64_encode(s.as_bytes())));
        if let Some(id) = id_b64 {
            let u = acct.map(|n| format!("u/{n}/")).unwrap_or_default();
            return Link::Share(format!("https://calendar.google.com/calendar/{u}r/settings/calendar/{id}"));
        }
    }
    if is_feed_url(u) {
        Link::Feed
    } else {
        Link::Other
    }
}

/// Stricter than `is_feed_url`: what's worth offering when copied anywhere.
fn looks_like_feed(u: &str) -> bool {
    let l = u.trim().to_ascii_lowercase();
    let path = l.split(['?', '#']).next().unwrap_or("");
    is_feed_url(&l) && ((l.contains("calendar.google.com/calendar/ical/") && l.contains("/private-")) || path.ends_with(".ics") || l.starts_with("webcal://"))
}

/// Subscribe to a feed (UI thread). False if it was already there.
pub fn add_feed(url: String) -> bool {
    if settings().calendars.contains(&url) {
        return false;
    }
    let host = feed_label(&url);
    theme::update(move |s| s.calendars.push(url));
    let view = toast(Icon::Glyph("\u{E787}", palette().accent), "Calendar added", &format!("{host} \u{00B7} syncing"));
    island::show(Activity { key: "calendar-offer".into(), priority: 60, view, expanded: None, duration: Some(2.4), on_click: None });
    true
}

/// A calendar link was just copied somewhere: offer to add it. True = offered (the clipboard
/// skips its own "Copied" toast).
pub fn offer_feed(text: &str) -> bool {
    let url = text.trim().to_string();
    if !looks_like_feed(&url) || settings().calendars.contains(&url) {
        return false;
    }
    let view = toast(Icon::Glyph("\u{E787}", palette().accent), "Add this calendar to LumiBar?", &feed_label(&url));
    let click: Rc<dyn Fn()> = Rc::new(move || {
        add_feed(url.clone());
    });
    island::show(Activity { key: "calendar-offer".into(), priority: 70, view, expanded: None, duration: Some(12.0), on_click: Some(click) });
    true
}

// ───────────────────────────── plugin ─────────────────────────────

struct Cal {
    feeds: Vec<String>,
    reminders: (bool, u32),
}

impl Plugin for Cal {
    fn name(&self) -> &'static str {
        "calendar"
    }

    fn init(&mut self) {
        let st = settings();
        (self.feeds, self.reminders) = (st.calendars, (st.meeting_reminders, st.reminder_minutes));
        *FEEDS.lock().unwrap() = read_json("calendar-cache.json");
        *FEED_URLS.lock().unwrap() = self.feeds.clone();
        refresh(true);
        win::set_timer(TIMER_REFRESH, 15 * 60 * 1000);
        reschedule();
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Timer(TIMER_REFRESH) => refresh(true),
            // (Display is also "back from sleep": the timer stood still meanwhile.)
            Event::Timer(TIMER_REMIND) | Event::Display => fire_due(),
            Event::Timer(TIMER_TICK) => {
                if SHEETS.with(|c| c.get()) > 0 {
                    MINUTE.with(|m| m.set(m.get() + 1));
                    motion::request_frame();
                } else {
                    win::kill_timer(TIMER_TICK);
                }
            }
            Event::ThemeChanged => {
                let st = settings();
                if st.calendars != self.feeds {
                    self.feeds = st.calendars;
                    refresh(true);
                }
                if (st.meeting_reminders, st.reminder_minutes) != self.reminders {
                    self.reminders = (st.meeting_reminders, st.reminder_minutes);
                    reschedule();
                }
            }
            Event::Timer(TIMER_PREVIEW_TRAY) => {
                // On tomorrow, so the preview shows both the today ring and a selected day.
                if !sheet::is_open("tray") {
                    PENDING_SEL.with(|c| c.set(Some(utc_to_local(now()).div_euclid(DAY) + 1)));
                }
                if let Some(f) = OPENER.with(|o| o.borrow().clone()) {
                    f();
                }
            }
            Event::Timer(TIMER_PREVIEW_ADD) => open_compose(utc_to_local(now()).div_euclid(DAY), ""),
            Event::Timer(TIMER_PREVIEW_ADD_TYPED) => open_compose(utc_to_local(now()).div_euclid(DAY), "Lunch with Sam tomorrow 1pm"),
            _ => {}
        }
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Cal { feeds: Vec::new(), reminders: (true, 5) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(t: i64, _: &str) -> i64 {
        t
    }
    const ID: &dyn Fn(i64, &str) -> i64 = &id;

    fn at(y: i64, m: u32, d: u32, h: i64, mi: i64) -> i64 {
        days_from_civil(y, m, d) * DAY + h * 3600 + mi * 60
    }

    #[test]
    fn calendar_math() {
        assert_eq!(weekday(2026, 11, 17), 2); // Tuesday
        assert_eq!(weekday(2000, 1, 1), 6); // Saturday
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2100, 2), 28);
        assert_eq!(days_in_month(2026, 4), 30);
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        for d in [-1000, 0, 19_000, 20_775, 60_000] {
            let (y, m, dd) = civil_from_days(d);
            assert_eq!(days_from_civil(y, m, dd), d);
        }
        assert_eq!(weeks(2026, 11), 5); // Sun 1st, 30 days
        assert_eq!(weeks(2026, 8), 6); // Sat 1st, 31 days
        assert_eq!(weeks(2026, 2), 4); // Sun 1st, 28 days
    }

    #[test]
    fn parses_events() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nDTSTART:20261118T093000Z\r\nDTEND:20261118T100000Z\r\nSUMMARY:Design review\\, part 2\r\nDESCRIPTION:Join: https://meet.goo\r\n gle.com/abc-defg-hij\\nThanks\r\nBEGIN:VALARM\r\nDESCRIPTION:ignored\r\nEND:VALARM\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nDTSTART;VALUE=DATE:20261119\r\nDTEND;VALUE=DATE:20261121\r\nSUMMARY:Offsite\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nDTSTART;TZID=Asia/Kolkata:20261120T140000\r\nDURATION:PT45M\r\nSUMMARY:Sync\r\nLOCATION:<https://teams.microsoft.com/l/meetup-join/19%3a>\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nDTSTART:20261120T140000Z\r\nSUMMARY:Gone\r\nSTATUS:CANCELLED\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nDTSTART:20300101T000000Z\r\nSUMMARY:Far away\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let from = at(2026, 11, 17, 0, 0);
        // Local = UTC+5:30 for TZID times.
        let ist = |t: i64, _: &str| t - 5 * 3600 - 1800;
        let v = parse_ics(ics, from, from + 46 * DAY, &ist);
        assert_eq!(v.len(), 3, "{v:?}");
        assert_eq!(v[0].title, "Design review, part 2");
        assert_eq!((v[0].start, v[0].end), (at(2026, 11, 18, 9, 30), at(2026, 11, 18, 10, 0)));
        assert_eq!(v[0].link, "https://meet.google.com/abc-defg-hij");
        assert!(v[1].all_day);
        assert_eq!(v[1].end - v[1].start, 2 * DAY);
        assert_eq!(v[2].start, at(2026, 11, 20, 8, 30));
        assert_eq!(v[2].end - v[2].start, 45 * 60);
        assert_eq!(v[2].link, "https://teams.microsoft.com/l/meetup-join/19%3a");
    }

    #[test]
    fn expands_recurrence() {
        let from = at(2026, 11, 16, 0, 0); // Monday
        let to = from + 14 * DAY;
        let ev = |rule: &str, extra: &str| format!("BEGIN:VEVENT\nUID:s1\nDTSTART;TZID=X:20261102T093000\nDTEND;TZID=X:20261102T094500\nSUMMARY:Standup\nRRULE:{rule}\n{extra}END:VEVENT\n");
        let days = |ics: &str| parse_ics(ics, from, to, ID).iter().map(|a| civil_from_days(a.start.div_euclid(DAY)).2).collect::<Vec<_>>();
        // Weekdays, every week, one skipped day and one moved instance.
        let moved = "BEGIN:VEVENT\nUID:s1\nRECURRENCE-ID;TZID=X:20261118T093000\nDTSTART;TZID=X:20261118T110000\nSUMMARY:Standup (moved)\nEND:VEVENT\n";
        let ics = ev("FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR", "EXDATE;TZID=X:20261120T093000\n") + moved;
        let v = parse_ics(&ics, from, to, ID);
        assert_eq!(v.iter().filter(|a| a.title == "Standup").map(|a| civil_from_days(a.start.div_euclid(DAY)).2).collect::<Vec<_>>(), [16, 17, 19, 23, 24, 25, 26, 27]);
        assert_eq!(v.iter().filter(|a| a.title == "Standup (moved)").count(), 1);
        assert_eq!(v[0].start % DAY, 9 * 3600 + 1800);
        // COUNT counts from DTSTART (Nov 2): 10 weekdays end on Nov 13.
        assert!(days(&ev("FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR;COUNT=10", "")).is_empty());
        assert_eq!(days(&ev("FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR;COUNT=12", "")), [16, 17]);
        // Every other Monday from Nov 2 → Nov 16, Nov 30 (outside), UNTIL cuts.
        assert_eq!(days(&ev("FREQ=WEEKLY;INTERVAL=2", "")), [16]);
        assert_eq!(days(&ev("FREQ=DAILY;UNTIL=20261118T235959Z", "")), [16, 17, 18]);
        assert_eq!(days(&ev("FREQ=DAILY;INTERVAL=3;UNTIL=20261121", "")), [17, 20]);
        // Monthly: second Tuesday, last Friday, same day of month; yearly.
        let wide = |rule: &str| parse_ics(&ev(rule, ""), from, from + 60 * DAY, ID).iter().map(|a| civil_from_days(a.start.div_euclid(DAY))).map(|(_, m, d)| (m, d)).collect::<Vec<_>>();
        assert_eq!(wide("FREQ=MONTHLY;BYDAY=2TU"), [(12, 8), (1, 12)]);
        assert_eq!(wide("FREQ=MONTHLY;BYDAY=-1FR"), [(11, 27), (12, 25)]);
        assert_eq!(wide("FREQ=MONTHLY"), [(12, 2), (1, 2)]);
        assert!(wide("FREQ=YEARLY").is_empty());
        assert_eq!(wide("FREQ=MONTHLY;BYMONTHDAY=-1"), [(11, 30), (12, 31)]);
    }

    /// New York in 2026: summer time from Mar 8 to Nov 1 (2 AM); anything else = India.
    fn ny_or_india(t: i64, tz: &str) -> i64 {
        match tz {
            "America/New_York" if t >= at(2026, 3, 8, 2, 0) && t < at(2026, 11, 1, 2, 0) => t + 4 * 3600,
            "America/New_York" => t + 5 * 3600,
            _ => t - 5 * 3600 - 1800,
        }
    }

    #[test]
    fn events_keep_their_own_time_zone() {
        let from = at(2026, 10, 25, 0, 0);
        let ny = |rule: &str, extra: &str| {
            let ics = format!("BEGIN:VEVENT\nUID:n\nDTSTART;TZID=America/New_York:20261005T090000\nDTEND;TZID=America/New_York:20261005T093000\nSUMMARY:NY\nRRULE:{rule}\n{extra}END:VEVENT\n");
            let ist = |t: i64| { let l = t + 5 * 3600 + 1800; let (_, m, d) = civil_from_days(l.div_euclid(DAY)); (m, d, l.rem_euclid(DAY) / 60) };
            parse_ics(&ics, from, from + 21 * DAY, &ny_or_india).iter().map(|a| { assert_eq!(a.end - a.start, 1800); ist(a.start) }).collect::<Vec<_>>()
        };
        // Mondays 9:00 in New York: 6:30 PM in India, 7:30 PM once summer time is over.
        let (summer, winter) = (18 * 60 + 30, 19 * 60 + 30);
        assert_eq!(ny("FREQ=WEEKLY", ""), [(10, 26, summer), (11, 2, winter), (11, 9, winter)]);
        // UNTIL in UTC: Nov 2 9:00 is 14:00Z, so it is the last one; a second less and it isn't.
        assert_eq!(ny("FREQ=WEEKLY;UNTIL=20261102T140000Z", "").len(), 2);
        assert_eq!(ny("FREQ=WEEKLY;UNTIL=20261102T135959Z", "").len(), 1);
        // EXDATE and RECURRENCE-ID in UTC, on both sides of the change.
        assert_eq!(ny("FREQ=WEEKLY", "EXDATE:20261026T130000Z,20261102T140000Z\n"), [(11, 9, winter)]);
        let moved = "END:VEVENT\nBEGIN:VEVENT\nUID:n\nRECURRENCE-ID:20261102T140000Z\nDTSTART:20261103T140000Z\nDTEND:20261103T143000Z\nSUMMARY:NY\n";
        assert_eq!(ny("FREQ=WEEKLY", moved), [(10, 26, summer), (11, 9, winter), (11, 3, winter)]);
        // Ends in another zone (a flight): 14:00Z to 05:30Z the next day.
        let v = parse_ics("BEGIN:VEVENT\nDTSTART;TZID=America/New_York:20261102T090000\nDTEND;TZID=Asia/Kolkata:20261103T110000\nEND:VEVENT\n", from, from + 21 * DAY, &ny_or_india);
        assert_eq!((v[0].start, v[0].end), (at(2026, 11, 2, 14, 0), at(2026, 11, 3, 5, 30)));
    }

    #[test]
    fn zone_names_from_google_and_outlook() {
        let z = Zones::default();
        for ny in ["America/New_York", "Eastern Standard Time"] {
            assert_eq!(z.to_utc(at(2026, 10, 26, 9, 0), ny), at(2026, 10, 26, 13, 0), "{ny} summer");
            assert_eq!(z.to_utc(at(2026, 11, 2, 9, 0), ny), at(2026, 11, 2, 14, 0), "{ny} winter");
        }
        for india in ["Asia/Kolkata", "India Standard Time"] {
            assert_eq!(z.to_utc(at(2026, 11, 2, 9, 0), india), at(2026, 11, 2, 3, 30), "{india}");
        }
        assert_eq!(z.to_utc(at(2026, 11, 2, 9, 0), "UTC"), at(2026, 11, 2, 9, 0));
        assert_eq!(z.to_utc(at(2026, 7, 2, 9, 0), "No/Such Zone"), local_to_utc(at(2026, 7, 2, 9, 0)));
    }

    #[test]
    fn rules_with_months_and_positions() {
        let days = |start: i64, rule: &str, to: i64| recur(start, rule, to, &|t| t).iter().map(|t| civil_from_days(t.div_euclid(DAY))).collect::<Vec<_>>();
        // Last working day of the month; Thanksgiving; Friday the 13th.
        assert_eq!(days(at(2026, 10, 30, 9, 0), "FREQ=MONTHLY;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=-1", at(2027, 1, 31, 0, 0)), [(2026, 10, 30), (2026, 11, 30), (2026, 12, 31), (2027, 1, 29)]);
        assert_eq!(days(at(2026, 11, 26, 9, 0), "FREQ=YEARLY;BYMONTH=11;BYDAY=4TH", at(2028, 12, 1, 0, 0)), [(2026, 11, 26), (2027, 11, 25), (2028, 11, 23)]);
        assert_eq!(days(at(2026, 2, 13, 9, 0), "FREQ=MONTHLY;BYDAY=FR;BYMONTHDAY=13", at(2026, 12, 1, 0, 0)), [(2026, 2, 13), (2026, 3, 13), (2026, 11, 13)]);
        // Every other week, weeks starting on Sunday: Nov 1 (Sun) and 2 (Mon) are the same week.
        assert_eq!(days(at(2026, 11, 1, 9, 0), "FREQ=WEEKLY;INTERVAL=2;WKST=SU;BYDAY=SU,MO", at(2026, 11, 17, 0, 0)), [(2026, 11, 1), (2026, 11, 2), (2026, 11, 15), (2026, 11, 16)]);
        // Not understood: only the first one, never wrong days.
        assert_eq!(days(at(2026, 11, 2, 9, 0), "FREQ=YEARLY;BYWEEKNO=20", at(2030, 1, 1, 0, 0)).len(), 1);
    }

    #[test]
    fn durations() {
        assert_eq!(duration("PT1H30M"), Some(5400));
        assert_eq!(duration("-PT15M"), Some(-900));
        assert_eq!(duration("P1W2D"), Some(9 * DAY));
        assert_eq!(duration("P99999999999999999999D"), None); // hostile feed: no overflow
    }

    #[test]
    fn failed_feed_keeps_its_own_cache() {
        let ev = |src, title: &str| Appt { src, title: title.into(), ..Default::default() };
        let old = [ev(1, "store"), ev(2, "A"), ev(3, "B")];
        let urls = ["a".to_string(), "b".to_string()];
        // A was removed: B is now index 0 (src 2) and must not inherit A's events.
        assert_eq!(cached(&old, &urls, "b", 2), [ev(2, "B")]);
        assert!(cached(&old, &urls, "new", 3).is_empty());
    }

    #[test]
    fn feed_links() {
        assert!(is_feed_url("https://calendar.google.com/calendar/ical/abc%40group/private-123/basic.ics"));
        assert!(is_feed_url("webcal://outlook.live.com/owa/calendar/x/reachcalendar.ics"));
        assert!(!is_feed_url("https://example.com/page.html"));
        assert!(!is_feed_url("not a link .ics"));
        assert_eq!(feed_label("https://calendar.google.com/calendar/ical/secret/basic.ics"), "calendar.google.com");
        assert_eq!(meeting_link(&["", "dial https://zoom.us/j/123?pwd=x."]), "https://zoom.us/j/123?pwd=x");
        assert_eq!(meeting_link(&["https://example.com/a"]), "");
    }

    #[test]
    fn every_month_takes_the_same_space() {
        // Feb 2026 has 4 weeks, Dec 2026 5, Aug 2026 6: none may spill out of the grid.
        for (y, m) in [(2026, 2), (2026, 12), (2026, 8)] {
            assert!(cell_h(y, m) * weeks(y, m) as f32 <= s(GRID_H) + 0.01, "{y}-{m}");
        }
        assert_eq!(weeks(2026, 8), 6);
    }

    #[test]
    fn agenda_glides_smoothly() {
        // At 60 fps it covers part of the way each frame, never overshooting.
        let mut y = 0.0;
        let mut steps = 0;
        while (100.0 - y) > 0.5 {
            let next = glide(y, 100.0, 1.0 / 60.0);
            assert!(next > y && next <= 100.0);
            y = next;
            steps += 1;
        }
        assert!((15..60).contains(&steps), "eases in about a quarter to half a second, took {steps} frames");
        // Same distance per second at 30 fps as at 120 fps.
        let at = |fps: f32| (0..(fps as usize / 4)).fold(0.0, |y, _| glide(y, 100.0, 1.0 / fps));
        assert!((at(40.0) - at(120.0)).abs() < 0.5);
    }

    #[test]
    fn google_ids_for_cancel() {
        assert_eq!(google_id("7kq1abc2def3@google.com", false), "7kq1abc2def3");
        assert_eq!(google_id("7kq1abc2def3@google.com", true), "", "never a whole recurring series");
        assert_eq!(google_id("040000008200E00074C5@outlook.com", false), "");
        assert_eq!(google_id("weird/id@google.com", false), "");
        let mine = Appt { src: 0, ..Default::default() };
        let google = Appt { src: 2, gid: "abc".into(), ..Default::default() };
        let other = Appt { src: 2, ..Default::default() };
        let task = Appt { src: 0, task: true, ..Default::default() };
        assert!(can_cancel(&mine) && can_cancel(&google));
        assert!(!can_cancel(&other) && !can_cancel(&task));
    }

    #[test]
    fn event_kinds_by_words() {
        assert_eq!(kind_of("DAA viva", "", false), Kind::Exam);
        assert_eq!(kind_of("Case submission due", "", true), Kind::Exam);
        assert_eq!(kind_of("ERP demo with Acme", "", false), Kind::Call);
        assert_eq!(kind_of("Weekly sync", "https://meet.google.com/abc-defg-hij", false), Kind::Call);
        assert_eq!(kind_of("DBMS lecture", "", false), Kind::Class);
        assert_eq!(kind_of("Pay rent", "", true), Kind::Task);
        assert_eq!(kind_of("Mom's birthday", "", false), Kind::Special);
        assert_eq!(kind_of("Lunch with Sam", "", false), Kind::Other);
        assert!(Kind::Exam > Kind::Call && Kind::Call > Kind::Class, "a day's dot shows its most important event");
    }

    #[test]
    fn meeting_sentences() {
        let now = at(2026, 11, 18, 10, 0); // Wednesday 10:00
        let p = |q: &str| parse_meeting(q, now, true);
        let d = p("meeting today 5pm with Raj about ERP").unwrap();
        assert_eq!((d.title.as_str(), d.start, d.end), ("Meeting with Raj about ERP", at(2026, 11, 18, 17, 0), at(2026, 11, 18, 18, 0)));
        let d = p("call Acme tomorrow 11am for 30 min").unwrap();
        assert_eq!((d.title.as_str(), d.start, d.end), ("Call Acme", at(2026, 11, 19, 11, 0), at(2026, 11, 19, 11, 30)));
        assert!(p("meet IEEE team fri 6pm").is_some());
        // Natural phrasings (typed or dictated).
        for q in ["meeting at 5 pm today with Raj", "meeting tomorrow at 5:30pm about ERP", "meeting with Raj tomorrow 10am", "Meeting today 5 PM with Raj.", "meeting at 17:00 with the IEEE team", "call with client tomorrow at 11"] {
            let d = p(q).unwrap_or_else(|| panic!("not understood: {q}"));
            assert!(!d.title.to_lowercase().contains(" at"), "time words left in the title: {q} -> {}", d.title);
        }
        assert!(p("meeting notes for ERP").is_none(), "no time: not an event");
        assert!(p("meet.google.com/abc-defg-hij").is_none());
        assert!(p("lunch tomorrow 1pm").is_none(), "only meeting / meet / call");
    }

    #[test]
    fn quick_add() {
        let now = at(2026, 11, 18, 10, 0); // Wednesday 10:00
        let p = |q: &str| parse_quick(q, now, true);
        let d = p("add Lunch with Sam tomorrow 1pm").unwrap();
        assert_eq!((d.title.as_str(), d.start, d.end, d.all_day, d.task), ("Lunch with Sam", at(2026, 11, 19, 13, 0), at(2026, 11, 19, 14, 0), false, false));
        assert_eq!(describe(&d, now), "Tomorrow 1:00 PM");
        let d = p("add dentist fri 4:30pm for 1.5h").unwrap();
        assert_eq!((d.title.as_str(), d.start, d.end - d.start), ("Dentist", at(2026, 11, 20, 16, 30), 5400));
        assert_eq!(describe(&d, now), "Friday 4:30 PM \u{00B7} 1 h 30 min");
        assert_eq!(p("add call mom at 18:00").unwrap().start, at(2026, 11, 18, 18, 0));
        assert_eq!(p("add call mom at 9am").unwrap().start, at(2026, 11, 19, 9, 0), "past time today → tomorrow");
        assert_eq!(p("add standup at 5").unwrap().start, at(2026, 11, 18, 17, 0));
        assert_eq!(p("add review 9.30 am wed").unwrap().start, at(2026, 11, 18, 9, 30));
        let t = p("add task buy milk").unwrap();
        assert_eq!((t.title.as_str(), t.task, t.all_day, t.start), ("Buy milk", true, true, at(2026, 11, 18, 0, 0)));
        assert_eq!(describe(&t, now), "Today \u{00B7} Task");
        let t = p("todo pay rent friday").unwrap();
        assert_eq!((t.title.as_str(), t.task, t.start), ("Pay rent", true, at(2026, 11, 20, 0, 0)));
        let t = p("remind me to stretch in 30 min").unwrap();
        assert_eq!((t.title.as_str(), t.task, t.all_day, t.start), ("Stretch", true, false, at(2026, 11, 18, 10, 30)));
        assert_eq!(p("add focus block in 2 hours").unwrap().start, at(2026, 11, 18, 12, 0));
        assert_eq!(p("add 1:1 next mon 3pm").unwrap().start, at(2026, 11, 23, 15, 0));
        assert_eq!(p("add retro wednesday").unwrap().start, at(2026, 11, 18, 0, 0), "plain weekday can be today");
        assert_eq!(p("add retro next wed").unwrap().start, at(2026, 11, 25, 0, 0));
        assert_eq!(p("add party dec 3").unwrap().start, at(2026, 12, 3, 0, 0));
        assert_eq!(p("add party 3rd december 8pm").unwrap().start, at(2026, 12, 3, 20, 0));
        assert_eq!(p("add trip 3/12").unwrap().start, at(2026, 12, 3, 0, 0), "d/m");
        assert_eq!(parse_quick("add trip 3/12", now, false).unwrap().start, at(2027, 3, 12, 0, 0), "m/d, past → next year");
        assert_eq!(p("add jan 5 kickoff").unwrap().start, at(2027, 1, 5, 0, 0));
        assert_eq!(p("add noon walk").unwrap().start, at(2026, 11, 18, 12, 0));
        let d = p("add dinner in town tonight 8pm").unwrap();
        assert_eq!((d.title.as_str(), d.start), ("Dinner in town", at(2026, 11, 18, 20, 0)));
        assert!(p("add").is_none() && p("add tomorrow 3pm").is_none(), "needs a title");
        assert!(p("task manager").is_none() && p("adder").is_none());
        assert!(describe(&p("add x dec 3").unwrap(), now).starts_with("Thu, Dec 3"));
        // The add card's title: date/time words picked out, the rest is the title.
        let today = now.div_euclid(DAY);
        let sc = scan_text("lunch with sam tomorrow 1pm", today, true);
        assert_eq!((sc.title.as_str(), sc.date, sc.time), ("Lunch with sam", Some(today + 1), Some(13 * 3600)));
        let sc = scan_text("tomorrow", today, true);
        assert_eq!((sc.title.as_str(), sc.date), ("", Some(today + 1)));
        assert_eq!(scan_text("", today, true), Scan::default());
    }

    #[test]
    fn share_links_lead_to_the_secret_address() {
        // A Google "share" link carries the calendar id (an email) in base64; it has no events.
        let id = "someone.test@gmail.com";
        let cid = b64_encode(id.as_bytes());
        assert_eq!(String::from_utf8(b64_decode(&cid).unwrap()).unwrap(), id);
        assert_eq!(b64_decode("c29tZW9uZQ==").unwrap(), b"someone", "padding is fine");
        assert_eq!(b64_encode(b"ab"), "YWI");
        let page = |n: &str| format!("https://calendar.google.com/calendar/{n}r/settings/calendar/{cid}");
        assert_eq!(classify(&format!("https://calendar.google.com/calendar/u/2?cid={cid}")), Link::Share(page("u/2/")), "keeps the signed-in account");
        assert_eq!(classify(&format!("https://calendar.google.com/calendar/u/0?cid={cid}%3D%3D")), Link::Share(page("u/0/")));
        assert_eq!(classify(&format!("https://calendar.google.com/calendar/r?cid={cid}")), Link::Share(page("")));
        assert_eq!(classify("https://calendar.google.com/calendar/embed?src=someone.test%40gmail.com&ctz=Asia%2FKolkata"), Link::Share(page("")));
        // Real feeds are feeds; junk is neither.
        assert_eq!(classify("https://calendar.google.com/calendar/ical/someone%40gmail.com/private-abc123/basic.ics"), Link::Feed);
        assert_eq!(classify("https://calendar.google.com/calendar/u/0?cid=bm90IGFuIGVtYWls"), Link::Other, "cid that isn't a calendar id");
        assert_eq!(classify("hello"), Link::Other);
        // Copying one of these anywhere offers it; ordinary links don't.
        assert!(looks_like_feed("https://calendar.google.com/calendar/ical/x%40gmail.com/private-abc/basic.ics"));
        assert!(looks_like_feed("https://outlook.office365.com/owa/calendar/abc/def/calendar.ics"));
        assert!(!looks_like_feed("https://example.com/musical-notes"));
        assert!(!looks_like_feed("https://calendar.google.com/calendar/ical/x%40gmail.com/public/basic"));
    }

    /// Real HTTP + parse against a public Google feed: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn fetches_public_feed() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let text = fetch("webcal://calendar.google.com/calendar/ical/en.usa%23holiday%40group.v.calendar.google.com/public/basic.ics").expect("fetch");
        assert_eq!(fetch("https://calendar.google.com/calendar/ical/nobody-zz-nexus%40gmail.com/public/basic.ics").err(), Some(404));
        let t = now();
        let v = parse_ics(&text, t - 400 * DAY, t + 400 * DAY, &|t, _| local_to_utc(t));
        assert!(v.len() > 10 && v.iter().all(|a| a.all_day), "{}", v.len());
        assert!(read_store(t, 30).iter().all(|a| a.src == 1));
    }

    #[test]
    fn day_list_and_reminders() {
        let a = Appt { start: 100, end: 100, all_day: false, task: true, ..Default::default() };
        assert!(overlaps(&a, (50, 101)) && !overlaps(&a, (101, 200)));
        assert_eq!(remind_at(&a, 300), Some(100));
        assert_eq!(remind_at(&Appt { start: 1000, end: 2000, ..Default::default() }, 600), Some(400));
        assert_eq!(remind_at(&Appt { all_day: true, ..Default::default() }, 300), None);
        assert_eq!(remind_at(&Appt { task: true, done: true, ..Default::default() }, 300), None);
        assert_eq!(ago(30), "just now");
        assert_eq!(ago(5 * 60 + 10), "5 min ago");
        assert_eq!(clock_text(at(2026, 1, 1, 0, 5)), "12:05 AM");
        assert_eq!(clock_text(at(2026, 1, 1, 12, 0)), "12:00 PM");
        assert_eq!(dur_text(12 * 60), "12 min");
        assert_eq!(dur_text(3600), "1 h");
    }
}

#[cfg(test)]
mod message_tests {
    use super::*;

    #[test]
    fn a_time_in_a_message_becomes_an_event() {
        // Monday 2026-12-07, 10:00 local.
        let now = 20_429 * DAY + 10 * 3600;
        let (d, _) = from_message_at("Mom", "Dinner at 8 pm tomorrow?", now, true).expect("a time");
        assert_eq!(d.start, (20_429 + 1) * DAY + 20 * 3600, "tomorrow 8 PM");
        assert!(d.title.starts_with("Mom: Dinner"), "{}", d.title);
        assert!(from_message_at("Raj", "call me at 5:30 pm", now, true).is_some());
        assert!(from_message_at("Raj", "ok see you", now, true).is_none());
        assert!(from_message_at("Raj", "I owe you 500 rupees", now, true).is_none());
        assert!(from_message_at("Raj", "see you tomorrow", now, true).is_none(), "a day alone is too vague");
    }
}
