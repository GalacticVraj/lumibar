//! LumiBar Search — Win+Space. The dock grows upward into a search sheet; recent apps fan
//! in, results stream in row by row, a single highlight glides between them.
//!
//! Index: shell Apps folder (all desktop + Store apps) on a background STA thread, plus a
//! lean file/folder index of the user's libraries built on a worker thread.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

use windows::core::{HSTRING, PWSTR};
use windows::Foundation::TimeSpan;
use windows::Win32::Graphics::Imaging::IWICBitmapSource;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL};
use windows::Win32::UI::Shell::*;
use windows::UI::Composition::{AnimationIterationBehavior, ContainerVisual, Visual};

use super::Plugin;
use crate::event::{self, Action, Btn, Event, Hotkey, MouseEv, MouseKind};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion::{self, Rect, Spring, SpringRect};
use crate::sheet::{self, Anchor};
use crate::theme::{palette, settings};
use crate::ui::{self, Fill, Img, Label, View};
use crate::{apps, shell, win};

// ───────────────────────────── index ─────────────────────────────

struct AppEntry {
    name: String,
    lower: String,
    initials: String,
    target: String,
}

struct FileEntry {
    lower: Box<str>,
    path: Box<str>,
    dir: bool,
}

#[derive(Default)]
struct Index {
    apps: Vec<AppEntry>,
    files: Vec<FileEntry>,
    files_at: Option<Instant>,
    walking: bool,
}

type Shared = Arc<Mutex<Index>>;

const FILE_CAP: usize = 60_000;

fn initials(name: &str) -> String {
    name.split(|c: char| !c.is_alphanumeric()).filter_map(|w| w.chars().next()).flat_map(char::to_lowercase).collect()
}

unsafe fn take(p: windows::core::Result<PWSTR>) -> String {
    match p {
        Ok(p) => {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as _));
            s
        }
        Err(_) => String::new(),
    }
}

/// Every launchable app (desktop + Store) from the shell Apps folder.
unsafe fn enum_apps() -> windows::core::Result<Vec<AppEntry>> {
    let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
    let en: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
    let mut out: Vec<AppEntry> = Vec::new();
    loop {
        let mut buf = [None];
        let mut n = 0u32;
        if en.Next(&mut buf, Some(&mut n)).is_err() || n == 0 {
            break;
        }
        let Some(item) = buf[0].take() else { break };
        let name = take(item.GetDisplayName(SIGDN_NORMALDISPLAY));
        let id = take(item.GetDisplayName(SIGDN_PARENTRELATIVEPARSING));
        let lower = name.to_lowercase();
        if name.is_empty() || id.is_empty() || lower.contains("uninstall") || out.iter().any(|a| a.lower == lower) {
            continue;
        }
        out.push(AppEntry { initials: initials(&name), lower, target: format!("shell:AppsFolder\\{id}"), name });
    }
    Ok(out)
}

unsafe fn known_folder(id: &windows::core::GUID) -> Option<String> {
    let s = take(SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None));
    (!s.is_empty()).then_some(s)
}

fn walk(dir: &std::path::Path, depth: u32, out: &mut Vec<FileEntry>) {
    use std::os::windows::fs::MetadataExt;
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        if out.len() >= FILE_CAP {
            return;
        }
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name.starts_with('$') || matches!(name.as_str(), "node_modules" | "desktop.ini" | "target" | "__pycache__") {
            continue;
        }
        let Ok(md) = e.metadata() else { continue };
        if md.file_attributes() & 0x6 != 0 {
            continue; // hidden | system
        }
        let dir = md.is_dir();
        let path = e.path();
        out.push(FileEntry { lower: name.to_lowercase().into(), path: path.to_string_lossy().into(), dir });
        if dir && depth < 5 {
            walk(&path, depth + 1, out);
        }
    }
}

/// Installed apps and files, again at most every 10 minutes.
fn refresh_files(idx: &Shared) {
    {
        let mut i = idx.lock().unwrap();
        let fresh = i.files_at.map(|t| t.elapsed().as_secs() < 600).unwrap_or(false);
        if fresh || i.walking {
            return;
        }
        i.walking = true;
    }
    let idx = idx.clone();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            if let Ok(apps) = enum_apps() {
                idx.lock().unwrap().apps = apps;
            }
            for id in [FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Pictures, FOLDERID_Music, FOLDERID_Videos] {
                if let Some(p) = known_folder(&id) {
                    walk(std::path::Path::new(&p), 0, &mut out);
                }
            }
        }
        let mut i = idx.lock().unwrap();
        i.files = out;
        i.files_at = Some(Instant::now());
        i.walking = false;
    });
}

// ───────────────────────────── scoring ─────────────────────────────

/// 0 = no match. exact > prefix > word-start > initials > substring > subsequence.
fn score(q: &str, lower: &str, initials: &str, fuzzy: bool) -> u32 {
    // Every match below except initials / subsequence contains `q`: one fast substring scan
    // rejects most of a 20k-file index (the word-start split is the expensive part).
    if !fuzzy && initials.is_empty() && !lower.contains(q) {
        return 0;
    }
    if lower == q {
        return 1000;
    }
    if lower.starts_with(q) {
        return 900 - (lower.len() - q.len()).min(100) as u32;
    }
    if lower.split(|c: char| !c.is_alphanumeric()).any(|w| w.starts_with(q)) {
        return 700;
    }
    if q.len() >= 2 && initials.starts_with(q) {
        return 650;
    }
    if let Some(i) = lower.find(q) {
        return 500 - i.min(100) as u32;
    }
    if !fuzzy || q.len() < 2 {
        return 0;
    }
    let mut it = lower.chars().enumerate();
    let (mut gaps, mut last) = (0usize, None::<usize>);
    for qc in q.chars() {
        match it.find(|(_, c)| *c == qc) {
            Some((i, _)) => {
                if let Some(l) = last {
                    gaps += i - l - 1;
                }
                last = Some(i);
            }
            None => return 0,
        }
    }
    300u32.saturating_sub(gaps.min(250) as u32)
}

// ───────────────────────────── answers: calculator ─────────────────────────────

/// Safe arithmetic: recursive descent over + - * / ^ %, parentheses, unary minus, functions
/// and constants. Returns None unless the whole input parses and actually computes something
/// (a lone number is not an answer).
/// The calculator's answer for `src` as display text (None unless it's real arithmetic).
pub(crate) fn calculate(src: &str) -> Option<String> {
    calc(src).map(|v| plain(v, 10))
}

fn calc(src: &str) -> Option<f64> {
    // The parser recurses per "(" / unary sign: selected text (up to 2000 chars) like "((((…"
    // would overflow the UI thread's stack. No real expression is this long.
    if src.len() > 256 {
        return None;
    }
    let s: Vec<char> = src.to_lowercase().replace(" of ", " * ").replace('×', "*").replace('÷', "/").chars().filter(|c| !c.is_whitespace()).collect();
    let mut p = Calc { s: &s, i: 0, ops: 0 };
    let v = p.expr()?;
    (p.i == s.len() && p.ops > 0 && v.is_finite()).then_some(v)
}

struct Calc<'a> {
    s: &'a [char],
    i: usize,
    /// Operators / functions / constants seen — distinguishes `2+2` from a plain `42`.
    ops: u32,
}

impl Calc<'_> {
    fn peek(&self) -> Option<char> {
        self.s.get(self.i).copied()
    }
    fn eat(&mut self, c: char) -> bool {
        let hit = self.peek() == Some(c);
        if hit {
            self.i += 1;
        }
        hit
    }
    fn expr(&mut self) -> Option<f64> {
        let mut v = self.term()?;
        loop {
            if self.eat('+') {
                v += self.term()?;
            } else if self.eat('-') {
                v -= self.term()?;
            } else {
                break;
            }
            self.ops += 1;
        }
        Some(v)
    }
    fn term(&mut self) -> Option<f64> {
        let mut v = self.unary()?;
        loop {
            if self.eat('*') {
                v *= self.unary()?;
            } else if self.eat('/') {
                v /= self.unary()?;
            } else if self.peek() == Some('%') && matches!(self.s.get(self.i + 1), Some(c) if c.is_ascii_digit() || *c == '(' || *c == '.') {
                self.i += 1; // binary % = modulo (a postfix % is handled in `postfix`)
                v %= self.unary()?;
            } else {
                break;
            }
            self.ops += 1;
        }
        Some(v)
    }
    /// Unary minus binds looser than ^, so -2^2 = -4 (math convention).
    fn unary(&mut self) -> Option<f64> {
        if self.eat('-') {
            self.ops += 1;
            return Some(-self.unary()?);
        }
        if self.eat('+') {
            return self.unary();
        }
        self.power()
    }
    fn power(&mut self) -> Option<f64> {
        let b = self.postfix()?;
        if self.eat('^') {
            self.ops += 1;
            return Some(b.powf(self.unary()?)); // right-associative via unary → power
        }
        Some(b)
    }
    fn postfix(&mut self) -> Option<f64> {
        let mut v = self.primary()?;
        while self.peek() == Some('%') && !matches!(self.s.get(self.i + 1), Some(c) if c.is_ascii_digit() || *c == '(' || *c == '.') {
            self.i += 1;
            self.ops += 1;
            v /= 100.0;
        }
        Some(v)
    }
    fn primary(&mut self) -> Option<f64> {
        if self.eat('(') {
            self.ops += 1;
            let v = self.expr()?;
            return self.eat(')').then_some(v);
        }
        let start = self.i;
        if matches!(self.peek(), Some(c) if c.is_ascii_digit() || c == '.') {
            while matches!(self.peek(), Some(c) if c.is_ascii_digit() || c == '.' || c == ',') {
                self.i += 1;
            }
            return self.s[start..self.i].iter().filter(|c| **c != ',').collect::<String>().parse().ok();
        }
        while matches!(self.peek(), Some(c) if c.is_alphabetic()) {
            self.i += 1;
        }
        let name: String = self.s[start..self.i].iter().collect();
        self.ops += 1;
        match name.as_str() {
            "pi" | "π" => return Some(std::f64::consts::PI),
            "e" => return Some(std::f64::consts::E),
            _ => {}
        }
        let f: fn(f64) -> f64 = match name.as_str() {
            "sqrt" => f64::sqrt,
            "sin" => f64::sin,
            "cos" => f64::cos,
            "tan" => f64::tan,
            "ln" => f64::ln,
            "log" => f64::log10,
            "abs" => f64::abs,
            "round" => f64::round,
            "floor" => f64::floor,
            "ceil" => f64::ceil,
            _ => return None,
        };
        let arg = if self.eat('(') {
            let v = self.expr()?;
            self.eat(')').then_some(v)?
        } else {
            self.power()?
        };
        Some(f(arg))
    }
}

// ───────────────────────────── answers: units & currency ─────────────────────────────

#[derive(Clone, Copy, PartialEq, Debug)]
enum Dim {
    Len,
    Mass,
    Temp,
    Data,
    Time,
    Speed,
    Area,
    Vol,
}

/// (alias, dimension, factor to the dimension's base unit, display name). Temperature factors
/// are unused (handled by `to_kelvin` / `from_kelvin`).
const UNITS: &[(&str, Dim, f64, &str)] = &[
    ("mm", Dim::Len, 0.001, "mm"),
    ("cm", Dim::Len, 0.01, "cm"),
    ("m", Dim::Len, 1.0, "m"),
    ("meter", Dim::Len, 1.0, "m"),
    ("metre", Dim::Len, 1.0, "m"),
    ("km", Dim::Len, 1000.0, "km"),
    ("kilometer", Dim::Len, 1000.0, "km"),
    ("in", Dim::Len, 0.0254, "in"),
    ("inch", Dim::Len, 0.0254, "in"),
    ("inches", Dim::Len, 0.0254, "in"),
    ("ft", Dim::Len, 0.3048, "ft"),
    ("foot", Dim::Len, 0.3048, "ft"),
    ("feet", Dim::Len, 0.3048, "ft"),
    ("yd", Dim::Len, 0.9144, "yd"),
    ("yard", Dim::Len, 0.9144, "yd"),
    ("mi", Dim::Len, 1609.344, "mi"),
    ("mile", Dim::Len, 1609.344, "mi"),
    ("mg", Dim::Mass, 1e-6, "mg"),
    ("g", Dim::Mass, 0.001, "g"),
    ("gram", Dim::Mass, 0.001, "g"),
    ("kg", Dim::Mass, 1.0, "kg"),
    ("kilogram", Dim::Mass, 1.0, "kg"),
    ("t", Dim::Mass, 1000.0, "t"),
    ("ton", Dim::Mass, 1000.0, "t"),
    ("tonne", Dim::Mass, 1000.0, "t"),
    ("oz", Dim::Mass, 0.028349523125, "oz"),
    ("ounce", Dim::Mass, 0.028349523125, "oz"),
    ("lb", Dim::Mass, 0.45359237, "lb"),
    ("lbs", Dim::Mass, 0.45359237, "lb"),
    ("pound", Dim::Mass, 0.45359237, "lb"),
    ("c", Dim::Temp, 1.0, "°C"),
    ("celsius", Dim::Temp, 1.0, "°C"),
    ("f", Dim::Temp, 1.0, "°F"),
    ("fahrenheit", Dim::Temp, 1.0, "°F"),
    ("k", Dim::Temp, 1.0, "K"),
    ("kelvin", Dim::Temp, 1.0, "K"),
    ("b", Dim::Data, 1.0, "B"),
    ("byte", Dim::Data, 1.0, "B"),
    ("kb", Dim::Data, 1e3, "KB"),
    ("mb", Dim::Data, 1e6, "MB"),
    ("gb", Dim::Data, 1e9, "GB"),
    ("tb", Dim::Data, 1e12, "TB"),
    ("kib", Dim::Data, 1024.0, "KiB"),
    ("mib", Dim::Data, 1048576.0, "MiB"),
    ("gib", Dim::Data, 1073741824.0, "GiB"),
    ("tib", Dim::Data, 1099511627776.0, "TiB"),
    ("ms", Dim::Time, 0.001, "ms"),
    ("s", Dim::Time, 1.0, "s"),
    ("sec", Dim::Time, 1.0, "s"),
    ("second", Dim::Time, 1.0, "s"),
    ("min", Dim::Time, 60.0, "min"),
    ("minute", Dim::Time, 60.0, "min"),
    ("h", Dim::Time, 3600.0, "h"),
    ("hr", Dim::Time, 3600.0, "h"),
    ("hour", Dim::Time, 3600.0, "h"),
    ("d", Dim::Time, 86400.0, "d"),
    ("day", Dim::Time, 86400.0, "d"),
    ("wk", Dim::Time, 604800.0, "wk"),
    ("week", Dim::Time, 604800.0, "wk"),
    ("yr", Dim::Time, 31536000.0, "yr"),
    ("year", Dim::Time, 31536000.0, "yr"),
    ("m/s", Dim::Speed, 1.0, "m/s"),
    ("mps", Dim::Speed, 1.0, "m/s"),
    ("km/h", Dim::Speed, 1.0 / 3.6, "km/h"),
    ("kmh", Dim::Speed, 1.0 / 3.6, "km/h"),
    ("kph", Dim::Speed, 1.0 / 3.6, "km/h"),
    ("mph", Dim::Speed, 0.44704, "mph"),
    ("knot", Dim::Speed, 0.514444, "kn"),
    ("kn", Dim::Speed, 0.514444, "kn"),
    ("m2", Dim::Area, 1.0, "m²"),
    ("sqm", Dim::Area, 1.0, "m²"),
    ("km2", Dim::Area, 1e6, "km²"),
    ("sqkm", Dim::Area, 1e6, "km²"),
    ("ft2", Dim::Area, 0.09290304, "ft²"),
    ("sqft", Dim::Area, 0.09290304, "ft²"),
    ("acre", Dim::Area, 4046.8564224, "acres"),
    ("ha", Dim::Area, 10000.0, "ha"),
    ("hectare", Dim::Area, 10000.0, "ha"),
    ("ml", Dim::Vol, 0.001, "mL"),
    ("l", Dim::Vol, 1.0, "L"),
    ("liter", Dim::Vol, 1.0, "L"),
    ("litre", Dim::Vol, 1.0, "L"),
    ("m3", Dim::Vol, 1000.0, "m³"),
    ("gal", Dim::Vol, 3.785411784, "gal"),
    ("gallon", Dim::Vol, 3.785411784, "gal"),
    ("cup", Dim::Vol, 0.2365882365, "cups"),
];

fn unit(name: &str) -> Option<(Dim, f64, &'static str, &'static str)> {
    let n: String = name.chars().filter(|c| !c.is_whitespace() && *c != '°' && *c != '.').collect();
    let find = |k: &str| UNITS.iter().find(|u| u.0 == k).map(|u| (u.1, u.2, u.3, u.0));
    find(&n).or_else(|| n.strip_suffix('s').filter(|b| b.len() > 1).and_then(find))
}

fn to_kelvin(v: f64, u: &str) -> f64 {
    match u {
        "°C" => v + 273.15,
        "°F" => (v - 32.0) * 5.0 / 9.0 + 273.15,
        _ => v,
    }
}
fn from_kelvin(k: f64, u: &str) -> f64 {
    match u {
        "°C" => k - 273.15,
        "°F" => (k - 273.15) * 9.0 / 5.0 + 32.0,
        _ => k,
    }
}

/// "10 km to mi" → (10, "km", "mi"). Accepts to / in / as / -> / = and a leading or trailing
/// currency symbol on the amount ("₹500 to $").
fn split_conversion(q: &str) -> Option<(f64, String, String)> {
    let q = q.trim().to_lowercase();
    let (left, right) = [" to ", " -> ", " in ", " as ", " = "].iter().find_map(|sep| q.split_once(sep))?;
    let left = left.trim();
    let num_start = left.find(|c: char| c.is_ascii_digit() || c == '.')?;
    let num_end = left[num_start..].find(|c: char| !(c.is_ascii_digit() || c == '.' || c == ',')).map(|i| i + num_start).unwrap_or(left.len());
    let amount: f64 = left[num_start..num_end].replace(',', "").parse().ok()?;
    let mut from = format!("{}{}", &left[..num_start], &left[num_end..]).trim().to_string();
    if from.is_empty() {
        return None;
    }
    if let Some(x) = from.strip_prefix('-') {
        from = x.trim().to_string(); // "-5 c to f"
        return Some((-amount, from, right.trim().to_string()));
    }
    Some((amount, from, right.trim().to_string()))
}

fn convert_units(q: &str) -> Option<(f64, &'static str, f64, &'static str)> {
    let (v, from, to) = split_conversion(q)?;
    let (d1, f1, n1, _) = unit(&from)?;
    let (d2, f2, n2, _) = unit(&to)?;
    if d1 != d2 {
        return None;
    }
    let out = if d1 == Dim::Temp { from_kelvin(to_kelvin(v, n1), n2) } else { v * f1 / f2 };
    Some((v, n1, out, n2))
}

const CURRENCIES: &[&str] = &[
    "USD", "EUR", "GBP", "INR", "JPY", "CNY", "AUD", "CAD", "CHF", "SGD", "HKD", "NZD", "SEK", "NOK", "DKK", "KRW", "RUB", "BRL", "MXN", "ZAR", "AED", "SAR", "TRY", "THB", "IDR", "MYR", "PHP", "PKR", "BDT", "LKR", "NPR", "PLN", "ILS", "EGP", "NGN", "VND",
];

fn currency(name: &str) -> Option<String> {
    let n = name.trim();
    let sym = match n {
        "$" | "dollar" | "dollars" | "usd$" => Some("USD"),
        "€" | "euro" | "euros" => Some("EUR"),
        "£" | "gbp£" => Some("GBP"),
        "₹" | "rs" | "rupee" | "rupees" => Some("INR"),
        "¥" | "yen" => Some("JPY"),
        "₩" | "won" => Some("KRW"),
        "₽" => Some("RUB"),
        _ => None,
    };
    if let Some(c) = sym {
        return Some(c.into());
    }
    let up = n.to_uppercase();
    let known = CURRENCIES.contains(&up.as_str()) || RATES.lock().unwrap().rates.as_ref().is_some_and(|r| r.contains_key(&up));
    (up.len() == 3 && up.chars().all(|c| c.is_ascii_alphabetic()) && known).then_some(up)
}

struct RateState {
    rates: Option<HashMap<String, f64>>,
    fetched: Option<SystemTime>,
    fetching: bool,
    failed: bool,
    /// Last try: offline, not again on every keystroke.
    tried: Option<Instant>,
    cache_loaded: bool,
}

static RATES: Mutex<RateState> = Mutex::new(RateState { rates: None, fetched: None, fetching: false, failed: false, tried: None, cache_loaded: false });

thread_local! {
    /// New rates arrived: the open search view re-runs its query.
    static RATES_DIRTY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn rates_path() -> std::path::PathBuf {
    crate::install::data_root("APPDATA").map(std::path::PathBuf::from).unwrap_or_default().join(crate::DATA_DIR).join("rates.json")
}

fn parse_rates(json: &str) -> Option<HashMap<String, f64>> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    if v.get("result")?.as_str()? != "success" {
        return None;
    }
    let m: HashMap<String, f64> = v.get("rates")?.as_object()?.iter().filter_map(|(k, x)| Some((k.clone(), x.as_f64()?))).collect();
    (!m.is_empty()).then_some(m)
}

/// Rates (USD base): cached on disk, refreshed in the background at most every 12 h.
fn ensure_rates() {
    let mut st = RATES.lock().unwrap();
    if !st.cache_loaded {
        st.cache_loaded = true;
        let p = rates_path();
        if let (Ok(txt), Ok(md)) = (std::fs::read_to_string(&p), std::fs::metadata(&p)) {
            st.rates = parse_rates(&txt);
            st.fetched = md.modified().ok();
        }
    }
    let stale = st.fetched.map(|t| t.elapsed().map(|e| e.as_secs() > 12 * 3600).unwrap_or(true)).unwrap_or(true);
    if !stale || st.fetching || st.tried.is_some_and(|t| t.elapsed().as_secs() < 60) {
        return;
    }
    st.tried = Some(Instant::now());
    st.fetching = true;
    std::thread::spawn(|| {
        use std::os::windows::process::CommandExt;
        // curl ships with Windows; no request data beyond the public endpoint itself.
        let out = std::process::Command::new("curl.exe").args(["-s", "--max-time", "8", "https://open.er-api.com/v6/latest/USD"]).creation_flags(0x0800_0000).output();
        let body = out.ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
        let parsed = parse_rates(&body);
        {
            let mut st = RATES.lock().unwrap();
            st.fetching = false;
            match parsed {
                Some(r) => {
                    st.rates = Some(r);
                    st.fetched = Some(SystemTime::now());
                    st.failed = false;
                    let p = rates_path();
                    let _ = std::fs::create_dir_all(p.parent().unwrap());
                    let _ = std::fs::write(p, &body);
                }
                None => st.failed = st.rates.is_none(),
            }
        }
        event::run_on_ui(|| {
            RATES_DIRTY.with(|d| d.set(true));
            motion::request_frame();
        });
    });
}

/// Plain text for copying: up to `dec` decimals, trailing zeros trimmed.
fn plain(v: f64, dec: usize) -> String {
    if v != 0.0 && (v.abs() >= 1e15 || v.abs() < 1e-6) {
        return format!("{v:e}");
    }
    let s = format!("{v:.dec$}");
    let s = if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s };
    if s == "-0" { "0".into() } else { s }
}

/// Display text: thousands separators on the integer part.
fn grouped(plain: &str) -> String {
    if plain.contains('e') {
        return plain.into();
    }
    let (neg, body) = plain.strip_prefix('-').map_or((false, plain), |b| (true, b));
    let (int, frac) = body.split_once('.').map_or((body, None), |(a, b)| (a, Some(b)));
    let mut out = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    format!("{}{}{}", if neg { "-" } else { "" }, out, frac.map(|f| format!(".{f}")).unwrap_or_default())
}

/// The instant answer for a query, if any: (display, copy text, detail, selectable).
fn answer(q: &str) -> Option<(String, String, String, bool)> {
    if let Some((v, from, out, to)) = convert_units(q) {
        let p = plain(out, 6);
        return Some((format!("{} {to}", grouped(&p)), p, format!("{} {from}", grouped(&plain(v, 6))), true));
    }
    if let Some((amt, from, to)) = split_conversion(q) {
        if let (Some(a), Some(b)) = (currency(&from), currency(&to)) {
            ensure_rates();
            let st = RATES.lock().unwrap();
            let src = format!("{} {a}", grouped(&plain(amt, 2)));
            return Some(match st.rates.as_ref().and_then(|r| Some((r.get(&a)?, r.get(&b)?))) {
                Some((ra, rb)) => {
                    let p = plain(amt / ra * rb, 2);
                    (format!("{} {b}", grouped(&p)), p, src, true)
                }
                None if st.failed => ("Rates unavailable".into(), String::new(), src, false),
                None => ("Fetching rates\u{2026}".into(), String::new(), src, false),
            });
        }
    }
    let v = calc(q)?;
    let p = plain(v, 10);
    Some((grouped(&p), p, format!("= {}", q.trim()), true))
}

pub(crate) fn copy_text(text: &str) -> bool {
    use windows::Win32::Foundation::{HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    unsafe {
        if OpenClipboard(win::msg_hwnd()).is_err() {
            return false;
        }
        let ok = (|| -> Option<()> {
            EmptyClipboard().ok()?;
            let h: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2).ok()?;
            let p = GlobalLock(h) as *mut u16;
            if p.is_null() {
                return None;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
            let _ = GlobalUnlock(h);
            SetClipboardData(13, HANDLE(h.0)).ok()?; // CF_UNICODETEXT; the clipboard owns h now
            Some(())
        })()
        .is_some();
        let _ = CloseClipboard();
        ok
    }
}

/// Island toast: "Copied 6.21 mi".
struct Copied {
    root: ContainerVisual,
    glyph: Label,
    text: Label,
}

impl Copied {
    fn new(what: &str) -> Copied {
        let p = palette();
        let root = container();
        let glyph = Label::new("\u{E8C8}", Font::icon(14.0), p.accent, 60.0);
        let text = Label::new(&format!("Copied {what}"), Font::text(13.0), p.text, s(260.0));
        add(&root, &glyph.visual);
        add(&root, &text.visual);
        let h = island::content_height();
        glyph.pos(0.0, (h - glyph.h) / 2.0);
        text.pos(glyph.w + s(8.0), (h - text.h) / 2.0);
        Copied { root, glyph, text }
    }
}

impl View for Copied {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.glyph.w + s(8.0) + self.text.w, island::content_height())
    }
}

// ───────────────────────────── view model ─────────────────────────────

#[derive(Clone, PartialEq)]
enum Act {
    Launch(String),
    Activate(isize),
    /// Copy an instant answer to the clipboard.
    Copy(String),
    Workspace(String),
    Cmd(Cmd),
    /// Close each window politely.
    Quit(Vec<isize>),
    /// TerminateProcess (confirmed twice).
    Kill(Vec<u32>),
    /// Save a calendar event / task typed as "add …".
    AddEvent(super::calendar::Draft),
    /// "topic ERP demo for Acme": what the share wallpaper says in this call.
    ShareTopic(String),
    /// "my name Priya": save something about you in Settings.
    Me(Me),
    /// "meeting today 5pm with Raj": create it in Google Calendar with a Meet link.
    GoogleMeet(super::calendar::Draft),
}

/// What "my name / birthday / greeting …" sets (an empty value clears it).
#[derive(Clone, Debug, PartialEq)]
enum Me {
    Name(String),
    Birthday(String),
    Greeting(String),
}

/// "my name Priya", "my birthday 21 july 2006", "my greeting Namaste"; "none" clears.
fn about_me(q: &str) -> Option<Me> {
    let mut w = q.split_whitespace();
    if !w.next()?.eq_ignore_ascii_case("my") {
        return None;
    }
    let what = w.next()?.to_lowercase();
    let mut v = w.collect::<Vec<_>>().join(" ");
    if v.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("is ")) {
        v = v[3..].to_string();
    }
    if v.is_empty() {
        return None;
    }
    let v: String = if v.eq_ignore_ascii_case("none") { String::new() } else { v.chars().take(40).collect() };
    match what.as_str() {
        "name" => Some(Me::Name(v)),
        "greeting" => Some(Me::Greeting(v)),
        "birthday" if v.is_empty() => Some(Me::Birthday(v)),
        "birthday" => birthday(&v, super::calendar::dmy()).map(Me::Birthday),
        _ => None,
    }
}

/// "21 july 2006", "july 21", "2006-07-21", "07-21", or "21/7/2006" in Windows' own order
/// (`dmy`; the other one when that is no date) -> what Settings.birthday holds.
fn birthday(v: &str, dmy: bool) -> Option<String> {
    const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let s = if v.contains(['-', '/', '.']) {
        let n: Vec<u16> = v.split(['-', '/', '.']).map(|p| p.trim().parse().ok()).collect::<Option<_>>()?;
        let (y, a, b, dmy) = match n[..] {
            [y @ 1900..=2100, m, d] => (Some(y), m, d, false),
            [a, b, y @ 1900..=2100] => (Some(y), a, b, dmy),
            [a, b] => (None, a, b, dmy && !v.contains('-')), // "07-21" is how it is saved
            _ => return None,
        };
        let (m, d) = if (dmy && b <= 12) || a > 12 { (b, a) } else { (a, b) };
        format!("{}{m:02}-{d:02}", y.map(|y| format!("{y}-")).unwrap_or_default())
    } else {
        let (mut d, mut m, mut y) = (None, None, None);
        for w in v.to_lowercase().split([' ', ',']).filter(|w| !w.is_empty()) {
            if let Some(i) = w.get(..3).and_then(|p| MONTHS.iter().position(|x| *x == p)) {
                m = Some(i + 1);
            } else {
                match w.trim_end_matches(|c: char| c.is_ascii_alphabetic()).parse::<u16>().ok()? {
                    n @ 1..=31 => d = Some(n),
                    n @ 1900..=2100 => y = Some(n),
                    _ => return None,
                }
            }
        }
        format!("{}{:02}-{:02}", y.map(|y| format!("{y}-")).unwrap_or_default(), m?, d?)
    };
    super::fun::parse_birthday(&s).map(|_| s)
}

impl Act {
    fn needs_confirm(&self) -> bool {
        matches!(self, Act::Cmd(Cmd::Restart | Cmd::Shutdown | Cmd::SignOut) | Act::Kill(_))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    Header,
    Tile,
    Row,
    /// Instant answer: big result, dim source line.
    Answer,
}

#[derive(Clone)]
enum Icon {
    None,
    App(String),
    File(String, bool),
    Glyph(&'static str),
}

#[derive(Clone)]
struct Spec {
    key: String,
    shape: Shape,
    title: String,
    detail: String,
    icon: Icon,
    act: Option<Act>,
}

fn header(t: &str) -> Spec {
    Spec { key: format!("h:{t}"), shape: Shape::Header, title: t.into(), detail: String::new(), icon: Icon::None, act: None }
}

// ───────────────────────────── command palette ─────────────────────────────

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Cmd {
    Lock,
    Sleep,
    Restart,
    Shutdown,
    SignOut,
    /// true = light.
    Theme(bool),
    EmptyBin,
    ShowDesktop,
    /// ms-settings: page, shell folder or other URI.
    Open(&'static str),
    NexusSettings,
    /// LumiBar's own file manager.
    Files,
    Ocr,
    Clipboard,
    TaskView,
    Focus(u32),
    /// Phone Drop: true = pick files to send, false = receive only.
    Phone(bool),
    Presenter,
    Remote,
    Snippets,
    HeavyApps,
    CleanUp,
    News,
    /// The full LumiBar guide (every feature and setting), opened in the browser.
    Guide,
    /// The animated tour.
    Tour,
    /// The meeting-keys card.
    MeetKeys,
    /// Google sign-in: use it (false), or change the saved login (true).
    GoogleLogin(bool),
    /// Save the login of the Wi-Fi you're on (its sign-in page).
    WifiLogin,
    /// Your own lists (custom.json) in Notepad.
    Customize,
}

/// The module a command belongs to: hidden while that module is off.
fn cmd_module(c: Cmd) -> &'static str {
    match c {
        Cmd::Ocr => "ocr",
        Cmd::Clipboard => "clipboard",
        Cmd::Phone(_) | Cmd::Presenter | Cmd::Remote => "phonedrop",
        Cmd::News => "news",
        Cmd::MeetKeys => "meetkeys",
        Cmd::GoogleLogin(_) => "signin",
        _ => "",
    }
}

const CMD_DETAIL: &str = "Command";
/// UI-thread time per keystroke / frame spent building new result rows.
const BUILD_BUDGET: f64 = 0.004;
/// Hidden rows kept for reuse.
const DEAD_KEEP: usize = 48;
pub(crate) const CONFIRM_SECS: f64 = 3.0;

/// (title, comma-separated lower-case aliases, Segoe Fluent glyph, command).
const COMMANDS: &[(&str, &str, &str, Cmd)] = &[
    ("Take the tour", "tour, take the tour, intro, introduction, tutorial, show me around, what can lumibar do", "\u{E768}", Cmd::Tour),
    ("LumiBar guide", "guide, help, set up, setup, set up lumibar, getting started, connect google, cheat sheet, cheatsheet, shortcuts, keyboard shortcuts, features, how to, manual", "\u{E897}", Cmd::Guide),
    ("Meeting keys", "meeting keys, call shortcuts, meeting shortcuts, meet keys, mute key, notes key", "\u{E8D6}", Cmd::MeetKeys),
    ("Google login", "google login, gmail login, sign in to google, college login, college gmail", "\u{E928}", Cmd::GoogleLogin(false)),
    ("Change Google login", "change google login, google password, change gmail login, change college login", "\u{E928}", Cmd::GoogleLogin(true)),
    ("Save Wi-Fi login", "save wi-fi login, save wifi login, wifi login, campus wifi, change wifi login, wifi password", "\u{E701}", Cmd::WifiLogin),
    ("Customize lists", "customize, customise, custom, change news, news sources, study words, distractions", "\u{E70F}", Cmd::Customize),
    ("Lock", "lock screen, lock pc, away", "\u{E72E}", Cmd::Lock),
    ("Sleep", "suspend, standby", "\u{E708}", Cmd::Sleep),
    ("Restart", "reboot, restart pc", "\u{E777}", Cmd::Restart),
    ("Shut down", "shutdown, power off, turn off", "\u{E7E8}", Cmd::Shutdown),
    ("Sign out", "log out, logout, log off, sign off", "\u{E748}", Cmd::SignOut),
    ("Dark mode", "dark theme, theme dark", "\u{E708}", Cmd::Theme(false)),
    ("Light mode", "light theme, theme light", "\u{E706}", Cmd::Theme(true)),
    ("Night light settings", "night light, blue light, warm", "\u{E706}", Cmd::Open("ms-settings:nightlight")),
    ("Empty Recycle Bin", "empty trash, recycle bin, clear bin", "\u{E74D}", Cmd::EmptyBin),
    ("Open Downloads", "downloads", "\u{E896}", Cmd::Open("shell:Downloads")),
    ("Open Documents", "documents, my documents", "\u{E8A5}", Cmd::Open("shell:Personal")),
    ("Open Desktop folder", "desktop folder", "\u{E8B7}", Cmd::Open("shell:Desktop")),
    ("Show desktop", "minimize all, hide windows", "\u{E7F4}", Cmd::ShowDesktop),
    ("Screenshot", "snip, screen capture, print screen, snipping", "\u{E924}", Cmd::Open("ms-screenclip:")),
    ("Copy text from screen", "ocr, extract text, text grab", "\u{E8C8}", Cmd::Ocr),
    ("Clipboard history", "clipboard, paste history", "\u{E77F}", Cmd::Clipboard),
    ("Text snippets", "snippets, text expander, abbreviations, shortcuts", "\u{E8C8}", Cmd::Snippets),
    ("Heavy apps", "what's slowing my pc, slow pc, task manager, memory, ram, cpu, background apps, close apps", "\u{E9D9}", Cmd::HeavyApps),
    ("Clean up", "clean, free space, junk, temp, ram, memory, storage, disk cleanup, cache", "\u{E74D}", Cmd::CleanUp),
    ("Business news", "news, headlines, business brief, gd, current affairs, economic times, mint, businessline", "\u{E8A5}", Cmd::News),
    ("Send to phone\u{2026}", "phone drop, airdrop, share to phone, send file to phone", "\u{E8EA}", Cmd::Phone(true)),
    ("Receive from phone", "phone drop, airdrop, get photos from phone, phone to pc", "\u{E8EA}", Cmd::Phone(false)),
    ("Presenter remote", "powerpoint, slides, slideshow, presentation, clicker, control slides from phone, laser pointer", "\u{E8EA}", Cmd::Presenter),
    ("Phone remote", "remote, control from phone, remote desktop, trackpad, see pc on phone, mouse from phone", "\u{E8AF}", Cmd::Remote),
    ("Task view", "all windows, overview, mission control", "\u{E7C4}", Cmd::TaskView),
    ("Start focus 25 min", "focus, pomodoro, focus 25", "\u{E916}", Cmd::Focus(25)),
    ("Start focus 35 min", "focus 35", "\u{E916}", Cmd::Focus(35)),
    ("Start focus 50 min", "focus 50, deep work", "\u{E916}", Cmd::Focus(50)),
    ("Lumi Files", "file manager, files, folders, browse files", "\u{E8B7}", Cmd::Files),
    ("LumiBar settings", "nexus, dock settings, customize dock", "\u{E771}", Cmd::NexusSettings),
    ("Settings", "windows settings, control panel, preferences", "\u{E713}", Cmd::Open("ms-settings:")),
    ("Wi-Fi settings", "wifi, wireless, network, internet", "\u{E701}", Cmd::Open("ms-settings:network-wifi")),
    ("Bluetooth settings", "bluetooth, devices, pair", "\u{E702}", Cmd::Open("ms-settings:bluetooth")),
    ("Sound settings", "sound, audio, volume, speakers, microphone", "\u{E767}", Cmd::Open("ms-settings:sound")),
    ("Display settings", "display, screen, resolution, brightness, scale", "\u{E7F4}", Cmd::Open("ms-settings:display")),
    ("Battery settings", "battery, power, power mode, energy saver", "\u{E83F}", Cmd::Open("ms-settings:batterysaver")),
    ("Personalization", "wallpaper, background, colors, themes", "\u{E771}", Cmd::Open("ms-settings:personalization")),
    ("Notification settings", "notifications, do not disturb", "\u{EA8F}", Cmd::Open("ms-settings:notifications")),
    ("Installed apps", "uninstall, apps and features, remove app", "\u{E71D}", Cmd::Open("ms-settings:appsfeatures")),
    ("Default apps", "default browser, open with", "\u{E71D}", Cmd::Open("ms-settings:defaultapps")),
    ("Storage settings", "storage, disk space, cleanup", "\u{EDA2}", Cmd::Open("ms-settings:storagesense")),
    ("Windows Update", "update, updates, check for updates", "\u{E895}", Cmd::Open("ms-settings:windowsupdate")),
    ("Privacy settings", "privacy, permissions, camera access", "\u{E72E}", Cmd::Open("ms-settings:privacy")),
];

fn cmd_score(q: &str, title: &str, aliases: &str, fuzzy: bool) -> u32 {
    let mut best = score(q, &title.to_lowercase(), &initials(title), fuzzy);
    for a in aliases.split(',') {
        best = best.max(score(q, a.trim(), "", fuzzy).saturating_sub(50));
    }
    best
}

/// "quit chrome" → (false, "chrome"); "force quit x" → (true, "x"); a bare verb → rest "".
fn app_verb(q: &str) -> Option<(bool, &str)> {
    for (v, force) in [("force quit", true), ("force close", true), ("kill", true), ("quit", false), ("close", false), ("exit", false)] {
        if let Some(rest) = q.strip_prefix(v).filter(|r| r.is_empty() || r.starts_with(' ')) {
            return Some((force, rest.trim()));
        }
    }
    None
}

/// Matching commands, best first. `palette` (">" prefix) lists everything on an empty query
/// and allows fuzzy matches; mixed search needs 2+ chars and a solid match.
fn command_rows(q: &str, palette: bool) -> Vec<(u32, Spec)> {
    let mut out = Vec::new();
    if let Some((force, rest)) = app_verb(q) {
        let wins = shell::windows();
        let me = std::process::id();
        for a in apps::build(&[], &wins, &[]).into_iter().filter(|a| !a.windows.is_empty()) {
            let s = if rest.is_empty() { 950 } else { score(rest, &a.name.to_lowercase(), &initials(&a.name), true) };
            if s == 0 {
                continue;
            }
            let (key, title, act) = if force {
                let mut pids: Vec<u32> = wins.iter().filter(|w| a.windows.contains(&w.hwnd) && w.pid != me).map(|w| w.pid).collect();
                pids.sort_unstable();
                pids.dedup();
                (format!("k:{}", a.id), format!("Force quit {}", a.name), Act::Kill(pids))
            } else {
                (format!("q:{}", a.id), format!("Quit {}", a.name), Act::Quit(a.windows.clone()))
            };
            out.push((s + 100, Spec { key, shape: Shape::Row, title, detail: CMD_DETAIL.into(), icon: Icon::App(a.icon_source()), act: Some(act) }));
        }
    }
    let n = q.chars().count();
    if palette || n >= 2 {
        let min = if palette { 1 } else if n < 3 { 800 } else { 650 };
        for (title, aliases, glyph, cmd) in COMMANDS.iter().filter(|c| super::on(cmd_module(c.3)) && !(crate::install::store() && matches!(c.3, Cmd::Theme(_)))) {
            let s = if q.is_empty() { 500 } else { cmd_score(q, title, aliases, palette) };
            if s >= min {
                out.push((s, Spec { key: format!("c:{title}"), shape: Shape::Row, title: title.to_string(), detail: CMD_DETAIL.into(), icon: Icon::Glyph(glyph), act: Some(Act::Cmd(*cmd)) }));
            }
        }
    }
    out.sort_by(|a, b| b.0.cmp(&a.0)); // stable: ties keep table order
    out
}

/// Confirm-twice guard: true when `key` was armed within the last few seconds (run it);
/// otherwise arms `key` and returns false.
pub(crate) fn confirm(armed: &mut Option<(String, Instant)>, key: &str, now: Instant) -> bool {
    if let Some((k, t)) = armed.take() {
        if k == key && now.duration_since(t).as_secs_f64() <= CONFIRM_SECS {
            return true;
        }
    }
    *armed = Some((key.to_string(), now));
    false
}

type Proc = unsafe extern "system" fn() -> isize;

fn proc_addr(dll: &str, name: &std::ffi::CStr) -> Option<Proc> {
    use windows::core::PCSTR;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    unsafe {
        let m = LoadLibraryW(&HSTRING::from(dll)).ok()?;
        GetProcAddress(m, PCSTR(name.as_ptr() as *const u8))
    }
}

fn shutdown_exe(args: &[&str]) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("shutdown.exe").args(args).creation_flags(0x0800_0000).spawn(); // CREATE_NO_WINDOW
}

fn set_theme(light: bool) {
    use windows::core::w;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::System::Registry::{RegSetKeyValueW, HKEY_CURRENT_USER, REG_DWORD};
    use windows::Win32::UI::WindowsAndMessaging::{SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE};
    // Broadcasting can stall on hung windows: keep it off the UI thread.
    std::thread::spawn(move || unsafe {
        let v = light as u32;
        for name in [w!("AppsUseLightTheme"), w!("SystemUsesLightTheme")] {
            let _ = RegSetKeyValueW(HKEY_CURRENT_USER, w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"), name, REG_DWORD.0, Some(&v as *const u32 as _), 4);
        }
        let mut r = 0usize;
        let _ = SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, WPARAM(0), LPARAM(w!("ImmersiveColorSet").as_ptr() as isize), SMTO_ABORTIFHUNG, 2000, Some(&mut r));
    });
}

/// Start a focus session (Obsidot when installed, else the built-in timer).
fn start_focus(min: u32) {
    crate::plugins::focus::command(Some(min));
}

pub(crate) fn run_cmd(cmd: Cmd) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{keybd_event, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VK_LWIN};
    match cmd {
        Cmd::Lock => {
            if let Some(f) = proc_addr("user32.dll", c"LockWorkStation") {
                unsafe { f() };
            }
        }
        Cmd::Sleep => {
            if let Some(f) = proc_addr("powrprof.dll", c"SetSuspendState") {
                // SetSuspendState(hibernate, force, wakeupEventsDisabled) blocks until resume.
                let f: unsafe extern "system" fn(u8, u8, u8) -> u8 = unsafe { std::mem::transmute(f) };
                std::thread::spawn(move || unsafe { f(0, 0, 0) });
            }
        }
        Cmd::Restart => shutdown_exe(&["/r", "/t", "0"]),
        Cmd::Shutdown => shutdown_exe(&["/s", "/t", "0"]),
        Cmd::SignOut => shutdown_exe(&["/l"]),
        Cmd::Theme(light) => set_theme(light),
        // Windows shows its own "permanently delete" confirmation (modal, so off the UI thread).
        Cmd::EmptyBin => {
            std::thread::spawn(|| unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                let _ = SHEmptyRecycleBinW(None, windows::core::PCWSTR::null(), 0);
            });
        }
        Cmd::ShowDesktop => unsafe {
            keybd_event(VK_LWIN.0 as u8, 0, KEYBD_EVENT_FLAGS(0), crate::input::NEXUS_TAG);
            keybd_event(b'D', 0, KEYBD_EVENT_FLAGS(0), crate::input::NEXUS_TAG);
            keybd_event(b'D', 0, KEYEVENTF_KEYUP, crate::input::NEXUS_TAG);
            keybd_event(VK_LWIN.0 as u8, 0, KEYEVENTF_KEYUP, crate::input::NEXUS_TAG);
        },
        Cmd::Open(uri) => {
            apps::launch(uri);
        }
        Cmd::Files => crate::plugins::files::host::open(None),
        Cmd::NexusSettings => event::action(Action::OpenSettings),
        Cmd::Ocr => event::post(Event::Hotkey(Hotkey::Ocr)),
        Cmd::Clipboard => event::post(Event::Hotkey(Hotkey::ClipboardHistory)),
        Cmd::TaskView => event::post(Event::Hotkey(Hotkey::WinTab)),
        Cmd::Focus(m) => start_focus(m),
        Cmd::Phone(true) => super::phonedrop::pick_and_share(),
        Cmd::Phone(false) => super::phonedrop::share(Vec::new()),
        Cmd::Presenter => super::presenter::open(),
        Cmd::Remote => super::remote::open(),
        Cmd::Snippets => super::snippets::open_sheet(),
        Cmd::HeavyApps => super::drain::open_heavy(),
        Cmd::News => super::news::show_now(),
        Cmd::CleanUp => super::cleanup::open(),
        Cmd::Guide => super::guide::open(),
        Cmd::Tour => crate::event::post(Event::Timer(super::fun::TIMER_DEMO + super::fun::DEMOS.len() - 1)),
        Cmd::MeetKeys => event::post(Event::Hotkey(Hotkey::MeetKeys)),
        Cmd::GoogleLogin(false) => event::post(Event::Hotkey(Hotkey::SignIn)),
        Cmd::GoogleLogin(true) => super::signin::change(),
        Cmd::WifiLogin => super::signin::save_wifi(),
        Cmd::Customize => crate::custom::open(),
    }
}

fn kill(pids: &[u32]) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    for &pid in pids {
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) {
                let _ = TerminateProcess(h, 1);
                let _ = CloseHandle(h);
            }
        }
    }
}

thread_local! {
    /// Icons decoded for the search view: "ext:<ext>" (64px type icons), "path:<file>" (exe / lnk
    /// …, unique per file), "attr:<ext>" (no-disk type icons) and app sources (256px).
    static ICONS: RefCell<HashMap<String, Option<IWICBitmapSource>>> = RefCell::new(HashMap::new());
    /// Keys queued on the icon worker.
    static ICON_PENDING: RefCell<std::collections::HashSet<String>> = RefCell::new(Default::default());
    /// Bumps when an icon arrives: the open palette swaps them in.
    static ICON_GEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Forget the search view's icons (loaded again when next shown).
pub(crate) fn drop_icons() {
    ICONS.with(|c| c.borrow_mut().clear());
}

/// Icon arrival counter: a view re-checks its pending icons when this changes.
pub(crate) fn icon_gen() -> u64 {
    ICON_GEN.with(|g| g.get())
}

/// (cache key, shell parsing name, px) of an icon the worker extracts.
type IconReq = (String, String, i32);

/// Shell icon extraction takes 10–300 ms per cold icon: never on the UI thread. One STA
/// worker, newest request first (what's on screen now beats what was typed past).
fn request_icon(req: IconReq) {
    use std::sync::mpsc::{channel, Sender};
    static TX: Mutex<Option<Sender<IconReq>>> = Mutex::new(None);
    if !ICON_PENDING.with(|p| p.borrow_mut().insert(req.0.clone())) {
        return;
    }
    let mut tx = TX.lock().unwrap();
    let tx = tx.get_or_insert_with(|| {
        let (tx, rx) = channel::<IconReq>();
        std::thread::spawn(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let mut stack = Vec::new();
            loop {
                stack.extend(rx.try_iter());
                let Some((key, src, px)) = stack.pop() else {
                    match rx.recv() {
                        Ok(r) => stack.push(r),
                        Err(_) => return,
                    }
                    continue;
                };
                // attr:<ext> → type icon by extension (HICON), else the item's own image (HBITMAP).
                let raw = match key.strip_prefix("attr:") {
                    Some(ext) => ext_hicon(ext).map(|h| (h, true)),
                    None => apps::icon_hbitmap(&src, px, true).map(|h| (h, false)),
                };
                event::run_on_ui(move || {
                    let v = raw.and_then(|(h, is_icon)| if is_icon { wic_from_hicon(h) } else { apps::icon_from_hbitmap(h) });
                    if px == 256 {
                        apps::cache_icon(&src, &v); // the dock shares app icons
                    }
                    ICONS.with(|c| c.borrow_mut().insert(key.clone(), v));
                    ICON_PENDING.with(|p| p.borrow_mut().remove(&key));
                    ICON_GEN.with(|g| g.set(g.get() + 1));
                    motion::request_frame();
                });
            }
        });
        tx
    });
    let _ = tx.send(req);
}

/// The icon if it's ready now; otherwise the request to load it off-thread.
fn icon_now(icon: &Icon) -> Result<Option<IWICBitmapSource>, IconReq> {
    let req = match icon {
        Icon::None | Icon::Glyph(_) => return Ok(None),
        Icon::App(src) => {
            if let Some(v) = apps::icon_cached(src) {
                return Ok(v);
            }
            (src.clone(), src.clone(), 256)
        }
        Icon::File(path, dir) => (file_icon_key(path, *dir), path.clone(), 64),
    };
    match ICONS.with(|c| c.borrow().get(&req.0).cloned()) {
        Some(v) => Ok(v),
        None => Err(req),
    }
}

/// Cache key of a file's icon: "attr:<ext>" (type icon, no disk access), "path:<file>"
/// (exe / lnk … carry their own icon) or "ext:<ext>" (one per type).
fn file_icon_key(path: &str, dir: bool) -> String {
    let lower = path.to_lowercase();
    // Recent-items shortcuts are named "<target name>.lnk": iconify by the target's type
    // without resolving the link (the target may sit on an offline share).
    if lower.contains(r"\microsoft\windows\recent\") && lower.ends_with(".lnk") {
        let inner = &lower[..lower.len() - 4];
        let ext = std::path::Path::new(inner).extension().map(|e| e.to_string_lossy().to_string());
        return format!("attr:{}", ext.as_deref().unwrap_or("<dir>"));
    }
    let ext = if dir { "<dir>".to_string() } else { std::path::Path::new(&lower).extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_default() };
    if slow_path(&lower) {
        return format!("attr:{ext}");
    }
    if matches!(ext.as_str(), "exe" | "lnk" | "url" | "ico" | "appref-ms") { format!("path:{path}") } else { format!("ext:{ext}") }
}

/// Network / removable locations can block the shell for seconds.
fn slow_path(lower: &str) -> bool {
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    if lower.starts_with(r"\\") {
        return true;
    }
    let root: Vec<u16> = lower.chars().take(3).collect::<String>().encode_utf16().chain(Some(0)).collect();
    unsafe { GetDriveTypeW(windows::core::PCWSTR(root.as_ptr())) != 3 } // 3 = DRIVE_FIXED
}

/// Type icon by extension only (SHGFI_USEFILEATTRIBUTES: no disk access at all). Worker
/// thread; returns a raw HICON for `wic_from_hicon`.
fn ext_hicon(ext: &str) -> Option<isize> {
    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
    use windows::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_USEFILEATTRIBUTES};
    let (name, attr) = if ext == "<dir>" { ("folder".to_string(), FILE_ATTRIBUTE_DIRECTORY) } else { (format!("file.{ext}"), FILE_ATTRIBUTE_NORMAL) };
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let mut fi = SHFILEINFOW::default();
        let r = SHGetFileInfoW(windows::core::PCWSTR(wide.as_ptr()), attr, Some(&mut fi), std::mem::size_of::<SHFILEINFOW>() as u32, SHGFI_ICON | SHGFI_LARGEICON | SHGFI_USEFILEATTRIBUTES);
        (r != 0 && !fi.hIcon.is_invalid()).then_some(fi.hIcon.0 as isize)
    }
}

/// UI thread: HICON → WIC bitmap. Consumes (destroys) the icon.
fn wic_from_hicon(h: isize) -> Option<IWICBitmapSource> {
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, HICON};
    let h = HICON(h as _);
    unsafe {
        let b = gfx().wic.CreateBitmapFromHICON(h);
        let _ = DestroyIcon(h);
        b.ok().and_then(|b| windows::core::Interface::cast(&b).ok())
    }
}

struct Item {
    key: String,
    shape: Shape,
    act: Option<Act>,
    root: ContainerVisual,
    img: Option<Img>,
    /// Icon cache key still loading on the worker; swapped in (faded) when it lands.
    icon_wait: Option<String>,
    _glyph: Option<Label>,
    title: Label,
    detail: Option<Label>,
    rect: Rect,
    icon: Rect,
    y: Spring,
    appear: Spring,
    delay: f64,
    leaving: bool,
}

struct SearchView {
    idx: Shared,
    root: ContainerVisual,
    content: ContainerVisual,
    query: String,
    q_label: Label,
    placeholder: Label,
    caret: Fill,
    rule: Fill,
    glyph: Label,
    items: Vec<Item>,
    /// New rows not built yet (spec, slot, appear delay); see `build_queued`.
    queue: Vec<(Spec, Rect, f64)>,
    selectable: Vec<String>,
    sel: Option<usize>,
    hl: Fill,
    hl_rect: SpringRect,
    hl_o: Spring,
    height: Spring,
    empty: Vec<Spec>,
    recent_files: Vec<(String, String)>,
    /// Destructive command waiting for its second Enter.
    armed: Option<(String, Instant)>,
    w: f64,
    /// `icon_gen` when pending icons were last checked.
    icon_gen: u64,
    /// Text cursor: byte index into `query` (on a char boundary).
    cur: usize,
    /// Ctrl+A: the whole query is selected (typing / paste replaces it).
    all: bool,
}

/// Longest query (a dictated sentence fits).
const MAX_QUERY: usize = 200;

// ── text-field editing at a cursor (byte index on a char boundary); pure ──

fn prev_boundary(t: &str, i: usize) -> usize {
    t[..i].char_indices().next_back().map(|(j, _)| j).unwrap_or(0)
}
fn next_boundary(t: &str, i: usize) -> usize {
    t[i..].chars().next().map(|c| i + c.len_utf8()).unwrap_or(i)
}
fn word_left(t: &str, i: usize) -> usize {
    let b = t[..i].trim_end_matches(' ').len();
    t[..b].rfind(' ').map(|j| j + 1).unwrap_or(0)
}
fn word_right(t: &str, i: usize) -> usize {
    let rest = &t[i..];
    let skip = rest.len() - rest.trim_start_matches(' ').len();
    let r = &rest[skip..];
    i + skip + r.find(' ').unwrap_or(r.len())
}
/// Pasted / dictated text for a one-line field: line breaks and tabs become spaces.
fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl SearchView {
    fn new(idx: Shared, query: &str) -> SearchView {
        let p = palette();
        let w = sd(600.0);
        let root = container();
        let glyph = Label::new("\u{E721}", Font::icon(18.0), p.subtext, 100.0);
        let q_label = Label::new("", Font::display(20.0, 400), p.text, (w - sd(96.0)) as f32);
        let placeholder = Label::new("Search apps, files and folders", Font::display(20.0, 400), p.subtext, (w - sd(96.0)) as f32);
        let caret = Fill::new(p.accent);
        let rule = Fill::new(with_alpha(p.text, 0.08));
        let content = container();
        let hl = Fill::new(p.inner_hover);
        hl.visual.opacity(0.0);
        add(&content, &hl.visual);
        for v in [&glyph.visual, &placeholder.visual, &q_label.visual, &caret.visual, &rule.visual] {
            add(&root, v);
        }
        add(&root, &content);
        let mut v = SearchView {
            idx,
            root,
            content,
            query: query.to_string(),
            q_label,
            placeholder,
            caret,
            rule,
            glyph,
            items: Vec::new(),
            queue: Vec::new(),
            selectable: Vec::new(),
            sel: None,
            hl,
            hl_rect: SpringRect::new(Rect::default(), motion::SNAPPY),
            hl_o: Spring::new(0.0, motion::SNAPPY),
            height: Spring::px(0.0, motion::MORPH),
            empty: Vec::new(),
            recent_files: recent_files(),
            armed: None,
            w,
            icon_gen: icon_gen(),
            cur: query.len(),
            all: false,
        };
        v.empty = v.empty_specs();
        v.q_label.set_text(&v.query);
        v.layout_field();
        v.blink();
        v.requery();
        v.height.snap(v.height.target);
        v
    }

    fn pad(&self) -> f64 {
        sd(16.0)
    }
    fn field_h(&self) -> f64 {
        sd(52.0)
    }

    fn layout_field(&mut self) {
        let (pad, fh) = (self.pad(), self.field_h());
        let cy = pad + fh / 2.0;
        self.glyph.pos((pad + sd(6.0)) as f32, (cy - self.glyph.h as f64 / 2.0) as f32);
        let tx = pad + sd(40.0);
        self.q_label.pos(tx as f32, (cy - self.q_label.h.max(self.placeholder.h) as f64 / 2.0) as f32);
        self.placeholder.pos(tx as f32, (cy - self.placeholder.h as f64 / 2.0) as f32);
        self.placeholder.visual.opacity(if self.query.is_empty() { 1.0 } else { 0.0 });
        let ch = sd(24.0);
        // Caret at the cursor ("x" keeps trailing spaces in the measured width).
        let font = Font::display(20.0, 400);
        let max = (self.w - sd(96.0)) as f32;
        let before = measure(&format!("{}x", &self.query[..self.cur.min(self.query.len())]), &font, max).0 - measure("x", &font, max).0;
        let cx = tx + if self.query.is_empty() { 0.0 } else { (before.min(self.q_label.w) as f64) + sd(1.0) };
        self.q_label.set_color(if self.all { palette().accent } else { palette().text });
        self.caret.frame(cx as f32, (cy - ch / 2.0) as f32, s(2.0).max(1.0), ch as f32, s(1.0));
        self.rule.frame(pad as f32, (pad + fh + sd(4.0)) as f32, (self.w - pad * 2.0) as f32, 1.0, 0.5);
    }

    fn blink(&self) {
        caret_blink(&self.caret.visual);
    }

    fn empty_specs(&self) -> Vec<Spec> {
        let st = settings();
        let mru = shell::mru();
        let mut list = apps::build(&st.pinned, &mru, &[]);
        let rank = |a: &apps::DockApp| a.windows.iter().filter_map(|h| mru.iter().position(|w| w.hwnd == *h)).min().unwrap_or(usize::MAX);
        list.sort_by_key(rank);
        let mut out = vec![header("Recent")];
        for a in list.into_iter().take(8) {
            let act = match a.windows.first() {
                Some(&h) => Act::Activate(h),
                None => Act::Launch(a.id.clone()),
            };
            out.push(Spec { key: format!("t:{}", a.id), shape: Shape::Tile, title: a.name.clone(), detail: String::new(), icon: Icon::App(a.icon_source()), act: Some(act) });
        }
        if !self.recent_files.is_empty() {
            out.push(header("Recent files"));
            for (name, lnk) in self.recent_files.iter().take(5) {
                out.push(Spec { key: format!("r:{lnk}"), shape: Shape::Row, title: name.clone(), detail: "Recently opened".into(), icon: Icon::File(lnk.clone(), false), act: Some(Act::Launch(lnk.clone())) });
            }
        }
        out
    }

}

/// Rows for a non-empty, lower-cased query. Pure CPU over the in-memory index (no I/O).
fn result_specs(idx: &Index, recent: &[(String, String)], q: &str) -> Vec<Spec> {
    if let Some(rest) = q.strip_prefix('>') {
        let rows = command_rows(rest.trim(), true);
        let mut out = vec![header(if rows.is_empty() { "No matching commands" } else { "Commands" })];
        out.extend(rows.into_iter().take(8).map(|r| r.1));
        return out;
    }
    let cmds = command_rows(q, false);
    let push_cmds = |out: &mut Vec<Spec>| {
        if !cmds.is_empty() {
            out.push(header("Commands"));
            out.extend(cmds.iter().take(4).map(|r| r.1.clone()));
        }
    };
    let mut apps: Vec<(u32, &AppEntry)> = idx.apps.iter().filter_map(|a| Some((score(q, &a.lower, &a.initials, true), a)).filter(|(s, _)| *s > 0)).collect();
    apps.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.name.len().cmp(&b.1.name.len())));
    let min_file = if q.chars().count() < 2 { 800 } else { 400 };
    let mut files: Vec<(u32, &str, bool)> = Vec::new();
    for f in &idx.files {
        let s = score(q, &f.lower, "", false);
        if s >= min_file {
            files.push((s, &f.path, f.dir));
        }
    }
    for (name, lnk) in recent {
        let s = score(q, &name.to_lowercase(), "", false);
        if s < min_file {
            continue;
        }
        // Already indexed under its real path: boost that row instead of listing the file twice.
        match files.iter_mut().find(|f| f.1.rsplit('\\').next().is_some_and(|n| n.eq_ignore_ascii_case(name))) {
            Some(f) => f.0 = f.0.max(s + 60),
            None => files.push((s + 60, lnk, false)),
        }
    }
    files.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.len().cmp(&b.1.len())));
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    let pretty = |p: &str| {
        if p.to_lowercase().contains(r"\microsoft\windows\recent\") {
            return "Recently opened".to_string(); // not the Recent folder's own path
        }
        let parent = std::path::Path::new(p).parent().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
        if !home.is_empty() && parent.strip_prefix(&home).is_some_and(|r| r.is_empty() || r.starts_with('\\')) { format!("~{}", &parent[home.len()..]) } else { parent }
    };
    let name_of = |p: &str| {
        let n = std::path::Path::new(p).file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_else(|| p.to_string());
        n.strip_suffix(".lnk").map(String::from).unwrap_or(n)
    };
    let mut out = Vec::new();
    if let Some((display, copy, detail, live)) = answer(q) {
        let icon = if detail.starts_with('=') { "\u{E8EF}" } else { "\u{E8AB}" };
        out.push(Spec { key: "ans".into(), shape: Shape::Answer, title: display, detail, icon: Icon::Glyph(icon), act: live.then_some(Act::Copy(copy)) });
    }
    let ws: Vec<_> = settings().workspaces.into_iter().filter(|w| score(q, &w.name.to_lowercase(), &initials(&w.name), true) > 0).take(3).collect();
    if !ws.is_empty() {
        out.push(header("Workspaces"));
        for w in ws {
            let n = w.apps.len();
            out.push(Spec { key: format!("w:{}", w.name), shape: Shape::Row, title: w.name.clone(), detail: format!("Workspace \u{00B7} {n} app{}", if n == 1 { "" } else { "s" }), icon: Icon::Glyph("\u{E8A9}"), act: Some(Act::Workspace(w.name)) });
        }
    }
    // Commands outrank apps unless an app matches at least as well (e.g. exact name).
    let cmds_first = cmds.first().map(|c| c.0).unwrap_or(0) > apps.first().map(|a| a.0).unwrap_or(0);
    if cmds_first {
        push_cmds(&mut out);
    }
    if !apps.is_empty() {
        out.push(header("Apps"));
        for (_, a) in apps.iter().take(5) {
            out.push(Spec { key: format!("a:{}", a.target), shape: Shape::Row, title: a.name.clone(), detail: "Application".into(), icon: Icon::App(a.target.clone()), act: Some(Act::Launch(a.target.clone())) });
        }
    }
    if !cmds_first {
        push_cmds(&mut out);
    }
    let fs: Vec<_> = files.iter().filter(|f| !f.2).take(4).collect();
    if !fs.is_empty() {
        out.push(header("Files"));
        for (_, p, _) in fs {
            out.push(Spec { key: format!("f:{p}"), shape: Shape::Row, title: name_of(p), detail: pretty(p), icon: Icon::File(p.to_string(), false), act: Some(Act::Launch(p.to_string())) });
        }
    }
    let ds: Vec<_> = files.iter().filter(|f| f.2).take(3).collect();
    if !ds.is_empty() {
        out.push(header("Folders"));
        for (_, p, _) in ds {
            out.push(Spec { key: format!("d:{p}"), shape: Shape::Row, title: name_of(p), detail: pretty(p), icon: Icon::File(p.to_string(), true), act: Some(Act::Launch(p.to_string())) });
        }
    }
    // Always offer the web last.
    let url = format!("https://www.google.com/search?q={}", url_encode(q));
    out.push(Spec { key: "web".into(), shape: Shape::Row, title: format!("Search the web for \u{201C}{q}\u{201D}"), detail: "Google".into(), icon: Icon::Glyph("\u{E774}"), act: Some(Act::Launch(url)) });
    out
}

impl SearchView {

    fn requery(&mut self) {
        let q = self.query.trim().to_lowercase();
        let mut specs = if q.is_empty() { self.empty.clone() } else { result_specs(&self.idx.lock().unwrap(), &self.recent_files, &q) };
        // "add lunch tomorrow 1pm" / "todo pay rent": a live preview of the event, first so Enter saves it.
        if let Some((d, when)) = super::calendar::quick(self.query.trim()) {
            let row = Spec { key: "cal".into(), shape: Shape::Row, title: d.title.clone(), detail: when, icon: Icon::Glyph(if d.task { "\u{E73E}" } else { "\u{E787}" }), act: Some(Act::AddEvent(d)) };
            specs.splice(0..0, [header("Add to calendar"), row]);
        }
        if let Some((d, when)) = super::calendar::quick_meeting(self.query.trim()) {
            let how = if super::gcal::connected() { "Google Calendar + Meet link, link copied" } else { "Google Calendar + Meet link (signs in to Google the first time)" };
            let row = Spec { key: "gmeet".into(), shape: Shape::Row, title: d.title.clone(), detail: format!("{when} \u{00B7} {how}"), icon: Icon::Glyph("\u{E714}"), act: Some(Act::GoogleMeet(d)) };
            specs.splice(0..0, [header("New meeting"), row]);
        }
        if let Some(t) = share_topic(&self.query) {
            let row = Spec { key: "topic".into(), shape: Shape::Row, title: t.clone(), detail: "Shown on your wallpaper when you share your screen in this call".into(), icon: Icon::Glyph("\u{E8B9}"), act: Some(Act::ShareTopic(t)) };
            specs.splice(0..0, [header("Meeting topic"), row]);
        }
        if let Some(me) = about_me(&self.query) {
            let (title, detail) = match &me {
                Me::Name(v) => (v.clone(), "Your name: for the greeting, your birthday and calls"),
                Me::Birthday(v) => (v.clone(), "Your birthday"),
                Me::Greeting(v) => (v.clone(), "Your own words for the startup greeting"),
            };
            let title = if title.is_empty() { "Clear it".into() } else { title };
            specs.splice(0..0, [header("About you"), Spec { key: "me".into(), shape: Shape::Row, title, detail: detail.into(), icon: Icon::Glyph("\u{E77B}"), act: Some(Act::Me(me)) }]);
        }
        self.apply(specs);
    }

    fn build_item(&self, sp: &Spec, rect: Rect) -> (Item, Rect) {
        let p = palette();
        let root = container();
        let (w, h) = (rect.w, rect.h);
        let mut img = None;
        let mut detail = None;
        let title;
        let mut icon = Rect::default();
        match sp.shape {
            Shape::Header => {
                title = Label::new(&sp.title, Font::semibold(12.0), p.subtext, w as f32);
                title.pos(sd(4.0) as f32, (h as f32 - title.h) / 2.0);
                add(&root, &title.visual);
            }
            Shape::Tile => {
                let isz = sd(44.0);
                icon = Rect::new((w - isz) / 2.0, sd(8.0), isz, isz);
                title = Label::new(&sp.title, Font::text(11.5), p.text, (w - sd(6.0)) as f32);
                title.pos(((w - title.w as f64) / 2.0) as f32, (icon.bottom() + sd(6.0)) as f32);
                add(&root, &title.visual);
            }
            Shape::Row => {
                let isz = sd(28.0);
                icon = Rect::new(sd(10.0), (h - isz) / 2.0, isz, isz);
                title = Label::new(&sp.title, Font::text(14.0), p.text, (w - sd(64.0)) as f32);
                let d = (!sp.detail.is_empty()).then(|| Label::new(&sp.detail, Font::text(11.5), p.subtext, (w - sd(64.0)) as f32));
                let th = title.h + d.as_ref().map(|d| d.h).unwrap_or(0.0);
                let ty = (h as f32 - th) / 2.0;
                title.pos(sd(50.0) as f32, ty);
                add(&root, &title.visual);
                if let Some(d) = &d {
                    d.pos(sd(50.0) as f32, ty + title.h);
                    add(&root, &d.visual);
                }
                detail = d;
            }
            Shape::Answer => {
                let isz = sd(32.0);
                icon = Rect::new(sd(10.0), (h - isz) / 2.0, isz, isz);
                title = Label::new(&sp.title, Font::display(22.0, 600), p.text, (w - sd(64.0)) as f32);
                let d = Label::new(&sp.detail, Font::text(12.0), p.subtext, (w - sd(64.0)) as f32);
                let ty = (h as f32 - title.h - d.h) / 2.0;
                title.pos(sd(52.0) as f32, ty);
                d.pos(sd(52.0) as f32, ty + title.h);
                add(&root, &title.visual);
                add(&root, &d.visual);
                detail = Some(d);
            }
        }
        let mut glyph = None;
        let mut icon_wait = None;
        if let (Icon::Glyph(g), true) = (&sp.icon, icon.w > 0.0) {
            let l = Label::new(g, Font::icon(if sp.shape == Shape::Answer { 20.0 } else { 16.0 }), p.accent, icon.w as f32);
            l.pos((icon.cx() - l.w as f64 / 2.0) as f32, (icon.cy() - l.h as f64 / 2.0) as f32);
            add(&root, &l.visual);
            glyph = Some(l);
        } else if icon.w > 0.0 {
            let src = icon_now(&sp.icon).unwrap_or_else(|req| {
                icon_wait = Some(req.0.clone());
                request_icon(req);
                None
            });
            let mut i = Img::new();
            let px = icon.w as f32;
            i.set_image(src.as_ref(), px, px);
            i.frame(icon.x as f32, icon.y as f32, px, px, 0.0);
            add(&root, &i.visual);
            img = Some(i);
        }
        add(&self.content, &root);
        let item = Item {
            key: sp.key.clone(),
            shape: sp.shape,
            act: sp.act.clone(),
            root,
            img,
            icon_wait,
            _glyph: glyph,
            title,
            detail,
            rect,
            icon,
            y: Spring::px(rect.y, motion::SMOOTH),
            appear: Spring::new(0.0, motion::BOUNCY),
            delay: 0.0,
            leaving: false,
        };
        (item, icon)
    }

    /// Reconcile the visible items with `specs`: keep matches (they glide to new slots),
    /// stream new ones in with a stagger, fade departed ones out.
    fn apply(&mut self, specs: Vec<Spec>) {
        let t0 = Instant::now();
        let pad = self.pad();
        let inner = self.w - pad * 2.0;
        let tile_w = inner / 8.0;
        let mut y = pad + self.field_h() + sd(12.0);
        let mut x = pad;
        let mut rects = Vec::with_capacity(specs.len());
        let mut prev = Shape::Header;
        for sp in &specs {
            if prev == Shape::Tile && sp.shape != Shape::Tile {
                y += sd(84.0) + sd(6.0);
                x = pad;
            }
            let r = match sp.shape {
                Shape::Header => {
                    let r = Rect::new(pad, y, inner, sd(28.0));
                    y += r.h;
                    r
                }
                Shape::Tile => {
                    let r = Rect::new(x, y, tile_w, sd(84.0));
                    x += tile_w;
                    r
                }
                Shape::Row => {
                    let r = Rect::new(pad, y, inner, sd(46.0));
                    y += r.h;
                    r
                }
                Shape::Answer => {
                    let r = Rect::new(pad, y, inner, sd(64.0));
                    y += r.h + sd(4.0);
                    r
                }
            };
            prev = sp.shape;
            rects.push(r);
        }
        if prev == Shape::Tile {
            y += sd(84.0);
        }
        for it in &mut self.items {
            if !specs.iter().any(|s| s.key == it.key) && !it.leaving {
                it.leaving = true;
                it.appear.set_with(0.0, motion::SNAPPY);
                it.delay = 0.0;
            }
        }
        self.queue.clear();
        // Rows stream in one by one when the sheet opens; while typing they land at once.
        let step = if self.items.is_empty() { 0.018 } else { 0.0 };
        let mut stagger = 0.0;
        for (sp, r) in specs.iter().zip(rects) {
            // Prefer a live item; else revive one still fading out (backspace / retype).
            let found = self.items.iter().position(|i| i.key == sp.key && !i.leaving).or_else(|| self.items.iter().position(|i| i.key == sp.key));
            if let Some(it) = found.map(|i| &mut self.items[i]) {
                if it.leaving {
                    it.leaving = false;
                    it.appear.set_with(1.0, motion::BOUNCY);
                    if it.appear.value < 0.05 {
                        it.y.snap(r.y); // fully gone: reappear in place, don't glide across
                    }
                }
                it.rect = Rect::new(r.x, it.rect.y, r.w, r.h);
                it.y.set(r.y);
                // Same slot, new content (the answer row updates in place as you type).
                it.title.set_text(&sp.title);
                if let Some(d) = &mut it.detail {
                    d.set_text(&sp.detail);
                }
                it.act = sp.act.clone();
            } else {
                self.queue.push((sp.clone(), r, stagger));
                stagger += step;
            }
        }
        self.build_queued(t0, BUILD_BUDGET);
        self.selectable = specs.iter().filter(|s| s.act.is_some()).map(|s| s.key.clone()).collect();
        self.sel = if self.selectable.is_empty() { None } else { Some(0) };
        self.height.set(y + pad);
        motion::request_frame();
    }

    /// Build queued rows in order until `budget` is spent (always at least one): a keystroke
    /// shows its top results on the same frame, the rest land on the next frame or two.
    fn build_queued(&mut self, start: Instant, budget: f64) {
        let mut n = 0;
        while !self.queue.is_empty() && (n == 0 || start.elapsed().as_secs_f64() < budget) {
            let (sp, r, delay) = self.queue.remove(0);
            let (mut it, _) = self.build_item(&sp, r);
            it.y.snap(r.y);
            it.delay = delay;
            it.root.opacity(0.0);
            self.items.push(it);
            n += 1;
        }
    }

    fn item(&self, key: &str) -> Option<&Item> {
        self.items.iter().find(|i| i.key == key && !i.leaving)
    }

    fn move_sel(&mut self, d: i32) {
        if self.selectable.is_empty() {
            return;
        }
        let n = self.selectable.len() as i32;
        let cur = self.sel.map(|s| s as i32).unwrap_or(-1);
        self.sel = Some((cur + d).rem_euclid(n) as usize);
        motion::request_frame();
    }

    fn activate(&mut self, key: &str) {
        let Some(it) = self.item(key) else { return };
        let Some(act) = it.act.clone() else { return };
        let (ox, oy, sc) = sheet::view_screen_origin();
        let r = it.icon.offset(it.rect.x, it.y.target);
        let from = (ox + r.x * sc, oy + r.y * sc, r.w * sc, r.h * sc);
        if act.needs_confirm() && !confirm(&mut self.armed, key, Instant::now()) {
            if let Some(d) = self.items.iter_mut().find(|i| i.key == key && !i.leaving).and_then(|i| i.detail.as_mut()) {
                d.set_text("Press Enter again to confirm");
            }
            motion::request_frame();
            return;
        }
        match act {
            Act::Launch(target) => event::action(Action::Launch { target, from: Some(from) }),
            Act::Activate(h) => event::action(Action::Activate(h)),
            Act::Workspace(name) => event::action(Action::RestoreWorkspace(name)),
            Act::Copy(text) => {
                if copy_text(&text) {
                    island::show(Activity { key: "copied-answer".into(), priority: 50, view: ui::view(Copied::new(&text)), expanded: None, duration: Some(1.6), on_click: None });
                }
            }
            Act::Cmd(c) => run_cmd(c),
            Act::Quit(hs) => hs.into_iter().for_each(|h| event::action(Action::Close(h))),
            Act::Kill(pids) => kill(&pids),
            Act::AddEvent(d) => super::calendar::add_draft(d),
            Act::ShareTopic(t) => super::sharesafe::set_topic(t),
            Act::Me(me) => crate::theme::update(|s| match me {
                Me::Name(v) => s.your_name = v,
                Me::Birthday(v) => s.birthday = v,
                Me::Greeting(v) => s.greeting = v,
            }),
            Act::GoogleMeet(d) => super::gcal::create(d),
        }
        sheet::close(Some("search"));
    }

    /// Type / paste at the cursor (replacing everything after Ctrl+A).
    fn insert(&mut self, s: &str) {
        if self.all {
            self.query.clear();
            self.cur = 0;
            self.all = false;
        }
        let room = MAX_QUERY.saturating_sub(self.query.chars().count());
        let s: String = s.chars().take(room).collect();
        self.query.insert_str(self.cur, &s);
        self.cur += s.len();
        self.edited();
    }

    /// The cursor moved (no text change).
    fn moved(&mut self, to: usize) {
        self.cur = to;
        self.all = false;
        self.layout_field();
        self.blink();
    }

    fn edited(&mut self) {
        self.armed = None;
        self.all = false;
        self.cur = self.cur.min(self.query.len());
        self.q_label.set_text(&self.query);
        self.layout_field();
        self.blink();
        self.requery();
    }
}

impl View for SearchView {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w as f32, self.height.value.max(1.0) as f32)
    }

    fn key(&mut self, vk: u32, down: bool) -> bool {
        if !down {
            return vk != 0x1B;
        }
        let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
        let (q, c) = (&self.query, self.cur);
        match vk {
            // Ctrl+V: paste at the cursor (how Wispr Flow and other dictation tools type).
            0x56 if ctrl => {
                let t = one_line(&super::snippets::clipboard_text());
                self.insert(&t);
            }
            0x41 if ctrl => {
                self.all = !self.query.is_empty();
                self.layout_field();
            }
            0x08 => {
                if self.all {
                    self.query.clear();
                    self.cur = 0;
                } else {
                    let j = if ctrl { word_left(q, c) } else { prev_boundary(q, c) };
                    self.query.replace_range(j..c, "");
                    self.cur = j;
                }
                self.edited();
            }
            0x2E => {
                if self.all {
                    self.query.clear();
                    self.cur = 0;
                } else {
                    let j = if ctrl { word_right(q, c) } else { next_boundary(q, c) };
                    self.query.replace_range(c..j, "");
                }
                self.edited();
            }
            // ← → move the cursor in the text (Ctrl: by word); ↑ ↓ Tab move between results.
            0x25 => self.moved(if self.all { 0 } else if ctrl { word_left(q, c) } else { prev_boundary(q, c) }),
            0x27 => self.moved(if self.all { q.len() } else if ctrl { word_right(q, c) } else { next_boundary(q, c) }),
            0x24 => self.moved(0),
            0x23 => self.moved(q.len()),
            0x26 => self.move_sel(-1),
            0x28 | 0x09 => self.move_sel(1),
            0x0D => {
                if let Some(k) = self.sel.and_then(|i| self.selectable.get(i).cloned()) {
                    self.activate(&k);
                }
            }
            0x1B => return false,
            _ => return false,
        }
        true
    }

    fn char(&mut self, ch: char) -> bool {
        if (ch as u32) < 0x20 || ch == '\u{7f}' {
            return true; // control chars are handled as keys
        }
        self.insert(&ch.to_string());
        true
    }

    fn mouse(&mut self, ev: MouseEv) -> bool {
        let (x, y) = (ev.x as f64, ev.y as f64);
        let hit = self.items.iter().find(|i| !i.leaving && i.act.is_some() && Rect::new(i.rect.x, i.y.value, i.rect.w, i.rect.h).contains(x, y)).map(|i| i.key.clone());
        win::set_hand_cursor(hit.is_some());
        match ev.kind {
            MouseKind::Move => {
                if let Some(k) = &hit {
                    let idx = self.selectable.iter().position(|s| s == k);
                    if idx.is_some() && idx != self.sel {
                        self.sel = idx;
                        motion::request_frame();
                    }
                }
            }
            MouseKind::Up(Btn::Left) => {
                if let Some(k) = hit {
                    self.activate(&k);
                }
            }
            _ => {}
        }
        true
    }

    fn tick(&mut self, dt: f64) -> bool {
        let building = !self.queue.is_empty();
        self.build_queued(Instant::now(), BUILD_BUDGET);
        let fresh = RATES_DIRTY.with(|d| d.replace(false));
        if fresh && !self.query.trim().is_empty() {
            self.requery(); // currency rates just arrived
        }
        // An unconfirmed destructive command quietly disarms.
        if let Some((k, _)) = self.armed.as_ref().filter(|a| a.1.elapsed().as_secs_f64() > CONFIRM_SECS) {
            let k = k.clone();
            self.armed = None;
            if let Some(d) = self.items.iter_mut().find(|i| i.key == k && !i.leaving).and_then(|i| i.detail.as_mut()) {
                d.set_text(CMD_DETAIL);
            }
        }
        if self.icon_gen != icon_gen() {
            self.icon_gen = icon_gen();
            for it in &mut self.items {
                let Some(img) = it.img.as_mut() else { continue };
                let Some(v) = it.icon_wait.as_ref().and_then(|k| ICONS.with(|c| c.borrow().get(k).cloned())) else { continue };
                it.icon_wait = None;
                let px = it.icon.w as f32;
                img.set_image(v.as_ref(), px, px);
                fade_in(&img.visual);
            }
        }
        let mut moving = self.height.step(dt) | building;
        let lift = sd(8.0);
        for it in &mut self.items {
            if it.delay > 0.0 {
                it.delay -= dt;
                moving = true;
                continue;
            }
            if !it.leaving && it.appear.target < 1.0 {
                it.appear.set(1.0);
            }
            moving |= it.y.step(dt);
            moving |= it.appear.step(dt);
            let a = it.appear.value.max(0.0);
            it.root.pos(it.rect.x as f32, (it.y.value + (1.0 - a.min(1.0)) * lift) as f32);
            it.root.opacity(a.min(1.0) as f32);
            if it.shape == Shape::Tile {
                it.root.scale_about((0.85 + 0.15 * a) as f32, (it.rect.w / 2.0) as f32, (it.rect.h / 2.0) as f32);
            }
        }
        // Faded-out rows stay (invisible) so backspace / retyping revives them instead of
        // rebuilding; only the oldest beyond DEAD_KEEP are released.
        let content = self.content.clone();
        let is_dead = |it: &Item| it.leaving && it.appear.value < 0.01 && !it.appear.moving();
        let mut drop = self.items.iter().filter(|it| is_dead(it)).count().saturating_sub(DEAD_KEEP);
        self.items.retain(|it| {
            let gone = drop > 0 && is_dead(it);
            if gone {
                drop -= 1;
                remove(&content, &it.root);
            }
            !gone
        });
        // Highlight glides to the selected item.
        let target = self.sel.and_then(|i| self.selectable.get(i)).and_then(|k| self.item(k)).map(|it| Rect::new(it.rect.x, it.y.target, it.rect.w, it.rect.h));
        match target {
            Some(r) => {
                if self.hl_o.value < 0.02 {
                    self.hl_rect.snap(r);
                }
                self.hl_rect.set(r);
                self.hl_o.set(1.0);
            }
            None => self.hl_o.set(0.0),
        }
        moving |= self.hl_rect.step(dt);
        moving |= self.hl_o.step(dt);
        let r = self.hl_rect.get();
        self.hl.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32, s(10.0));
        self.hl.visual.opacity(self.hl_o.f());
        moving
    }

    fn theme_changed(&mut self) {
        let p = palette();
        self.q_label.set_color(p.text);
        self.placeholder.set_color(p.subtext);
        self.glyph.set_color(p.subtext);
        self.caret.set_color(p.accent);
        self.rule.set_color(with_alpha(p.text, 0.08));
        self.hl.set_color(p.inner_hover);
    }
}

/// Compositor-driven caret blink (no per-frame CPU). Restarting keeps it solid while typing.
pub(crate) fn caret_blink(caret: &windows::UI::Composition::SpriteVisual) {
    let Ok(a) = comp().CreateScalarKeyFrameAnimation() else { return };
    for (t, v) in [(0.0, 1.0), (0.5, 1.0), (0.56, 0.0), (0.94, 0.0), (1.0, 1.0)] {
        let _ = a.InsertKeyFrame(t, v);
    }
    let _ = a.SetDuration(TimeSpan { Duration: 10_600_000 });
    let _ = a.SetIterationBehavior(AnimationIterationBehavior::Forever);
    let _ = caret.StartAnimation(&HSTRING::from("Opacity"), &a);
}

/// A late icon fades in (compositor only).
fn fade_in(v: &windows::UI::Composition::SpriteVisual) {
    let Ok(a) = comp().CreateScalarKeyFrameAnimation() else { return };
    let _ = a.InsertKeyFrame(0.0, 0.0);
    let _ = a.InsertKeyFrame(1.0, 1.0);
    let _ = a.SetDuration(TimeSpan { Duration: 1_600_000 });
    let _ = v.StartAnimation(&HSTRING::from("Opacity"), &a);
}

/// Backspace in a one-line text field: Ctrl deletes the last word.
pub(crate) fn backspace(text: &mut String, ctrl: bool) {
    if ctrl {
        let t = text.trim_end().to_string();
        let cut = t.rfind(|c: char| c.is_whitespace() || c == '\\' || c == '.').map(|i| i + 1).unwrap_or(0);
        text.truncate(cut);
    } else {
        text.pop();
    }
}

pub(crate) fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            b' ' => "+".into(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Recently opened items (newest first): (display name, .lnk path).
fn recent_files() -> Vec<(String, String)> {
    recent_timed().into_iter().map(|(n, p, _)| (n, p)).collect()
}

/// Recently opened items, newest first: (display name, .lnk path, when).
pub(crate) fn recent_timed() -> Vec<(String, String, SystemTime)> {
    let Some(appdata) = std::env::var_os("APPDATA") else { return Vec::new() };
    let dir = std::path::PathBuf::from(appdata).join(r"Microsoft\Windows\Recent");
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut v: Vec<(SystemTime, String, String)> = rd
        .flatten()
        .filter(|e| e.path().extension().map(|x| x.eq_ignore_ascii_case("lnk")).unwrap_or(false))
        .filter_map(|e| {
            let t = e.metadata().ok()?.modified().ok()?;
            let name = e.path().file_stem()?.to_string_lossy().to_string();
            Some((t, name, e.path().to_string_lossy().to_string()))
        })
        .collect();
    v.sort_by(|a, b| b.0.cmp(&a.0));
    v.into_iter().take(40).map(|(t, n, p)| (n, p, t)).collect()
}

// ───────────────────────────── plugin ─────────────────────────────


struct Search {
    idx: Shared,
}

impl Plugin for Search {
    fn name(&self) -> &'static str {
        "search"
    }

    fn init(&mut self) {
        refresh_files(&self.idx);
    }

    fn event(&mut self, ev: &Event) {
        if let Event::Hotkey(Hotkey::WinSpace) = ev {
            refresh_files(&self.idx);
            let idx = self.idx.clone();
            let q = PREFILL.with(|p| p.take()).unwrap_or_default();
            let make = || ui::view(SearchView::new(idx, &q));
            sheet::toggle("search", make, Anchor::DockTop, true);
        }
    }
}

thread_local! {
    /// Text the next search opens with (`open_with`).
    static PREFILL: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Open search with `q` already typed (e.g. "topic " from the meeting pill). UI thread.
pub fn open_with(q: &str) {
    PREFILL.with(|p| *p.borrow_mut() = Some(q.to_string()));
    event::post(Event::Hotkey(Hotkey::WinSpace));
}

/// "topic ERP demo for Acme" -> the topic (needs some text after the word).
fn share_topic(q: &str) -> Option<String> {
    let rest = q.trim_start();
    let rest = rest.get(..6).filter(|p| p.eq_ignore_ascii_case("topic ")).map(|_| rest[6..].trim())?;
    (!rest.is_empty()).then(|| rest.chars().take(80).collect())
}

pub fn create() -> Box<dyn Plugin> {
    let idx: Shared = Arc::new(Mutex::new(Index::default()));
    Box::new(Search { idx })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranking_order() {
        let s = |q: &str, n: &str| score(q, &n.to_lowercase(), &initials(n), true);
        assert!(s("code", "Code") > s("code", "Code Writer"));
        assert!(s("vis", "Visual Studio Code") > s("stu", "Visual Studio Code"));
        assert!(s("vsc", "Visual Studio Code") > 0);
        assert!(s("udio", "Visual Studio Code") > s("vsd", "Visual Studio Code"));
        assert!(s("vsd", "Visual Studio Code") > 0, "subsequence");
        assert_eq!(s("xyz", "Visual Studio Code"), 0);
        assert_eq!(score("ab", "a_b", "", false), 0, "no fuzzy for files");
    }

    #[test]
    fn field_cursor_editing() {
        let t = "meeting today  5pm";
        assert_eq!(word_left(t, t.len()), 15);
        assert_eq!(word_left(t, 15), 8);
        assert_eq!(word_right(t, 0), 7);
        assert_eq!(word_right(t, 7), 13);
        let u = "añ😀";
        assert_eq!(next_boundary(u, 1), 3);
        assert_eq!(prev_boundary(u, u.len()), 3);
        assert_eq!(prev_boundary(u, 0), 0);
        assert_eq!(one_line("meeting today\r\n5pm\twith Raj "), "meeting today 5pm with Raj");
    }

    #[test]
    fn birthdays_typed_with_numbers() {
        for (typed, dmy, saved) in [
            ("21/7/2006", true, "2006-07-21"),
            ("21/7/2006", false, "2006-07-21"), // there is no month 21
            ("7/21/2006", true, "2006-07-21"),
            ("5/7/2006", true, "2006-07-05"),
            ("5/7/2006", false, "2006-05-07"),
            ("21.07.2006", true, "2006-07-21"),
            ("21-7-2006", true, "2006-07-21"),
            ("2006-07-21", true, "2006-07-21"),
            ("07-05", true, "07-05"),
            ("5/7", true, "07-05"),
        ] {
            assert_eq!(birthday(typed, dmy).as_deref(), Some(saved), "{typed} {dmy}");
        }
        for no in ["21/13/2006", "32/1/2006", "0/5", "5/7/06", "a/b"] {
            assert_eq!(birthday(no, true), None, "{no}");
        }
    }

    #[test]
    fn about_me_commands() {
        assert_eq!(about_me("my name is Priya Rao"), Some(Me::Name("Priya Rao".into())));
        assert_eq!(about_me("My name none"), Some(Me::Name(String::new())));
        for b in ["my birthday 21 july 2006", "my birthday July 21st, 2006", "my birthday 2006-07-21"] {
            assert_eq!(about_me(b), Some(Me::Birthday("2006-07-21".into())), "{b}");
        }
        assert_eq!(about_me("my birthday 21 jul"), Some(Me::Birthday("07-21".into())));
        for no in ["my name", "my birthday 45 july", "my birthday soon", "my notes", "mystery"] {
            assert_eq!(about_me(no), None, "{no}");
        }
    }

    #[test]
    fn share_topic_command() {
        assert_eq!(share_topic("topic ERP demo for Acme").as_deref(), Some("ERP demo for Acme"));
        assert_eq!(share_topic("Topic  Q3 review ").as_deref(), Some("Q3 review"));
        assert_eq!(share_topic("topic "), None);
        assert_eq!(share_topic("topics in dbms"), None);
    }

    #[test]
    fn calculator() {
        let c = |s: &str| calc(s).unwrap();
        assert_eq!(c("2+3*4"), 14.0);
        assert_eq!(c("(2+3)*4"), 20.0);
        assert_eq!(c("-2^2"), -4.0);
        assert_eq!(c("2^-1"), 0.5);
        assert_eq!(c("2^3^2"), 512.0);
        assert_eq!(c("2^10"), 1024.0);
        assert_eq!(c("15% of 80"), 12.0);
        assert_eq!(c("10 % 3"), 1.0);
        assert_eq!(c("50%"), 0.5);
        assert_eq!(c("sqrt(16) + abs(-2)"), 6.0);
        assert_eq!(c("floor(2.7) + ceil(2.1) + round(2.5)"), 8.0);
        assert!((c("2*pi") - std::f64::consts::TAU).abs() < 1e-12);
        assert!((c("log(1000)") - 3.0).abs() < 1e-12);
        assert_eq!(c("1,000 * 3"), 3000.0);
        assert!(calc("42").is_none(), "a lone number is not an answer");
        assert!(calc("2+").is_none());
        assert!(calc("hello").is_none());
        assert!(calc("1/0").is_none(), "non-finite");
        assert!(calc(&format!("{}1{}", "(".repeat(2000), ")".repeat(2000))).is_none(), "deep nesting is refused, not a stack overflow");
        assert!(calc(&"-".repeat(2000)).is_none());
    }

    #[test]
    fn conversions() {
        let u = |s: &str| convert_units(s).map(|r| r.2).unwrap();
        assert!((u("10 km to mi") - 6.213712).abs() < 1e-5);
        assert!((u("100 f to c") - 37.777777).abs() < 1e-5);
        assert!((u("-40 c in f") + 40.0).abs() < 1e-9);
        assert!((u("1.5 gb to mb") - 1500.0).abs() < 1e-9);
        assert!((u("90 min to h") - 1.5).abs() < 1e-9);
        assert!((u("5 kg in lbs") - 11.023113).abs() < 1e-5);
        assert!((u("100 km/h to mph") - 62.137119).abs() < 1e-5);
        assert!(convert_units("10 km to kg").is_none(), "different dimensions");
        assert_eq!(currency("₹").as_deref(), Some("INR"));
        assert_eq!(currency("usd").as_deref(), Some("USD"));
        assert_eq!(split_conversion("₹500 to $"), Some((500.0, "₹".into(), "$".into())));
        assert_eq!(grouped(&plain(1234567.891, 2)), "1,234,567.89");
        assert_eq!(plain(0.1 + 0.2, 10), "0.3");
    }

    #[test]
    fn command_palette() {
        let top = |q: &str| command_rows(q, false).first().map(|r| r.1.title.clone());
        assert_eq!(top("lock").as_deref(), Some("Lock"));
        assert_eq!(top("shutdown").as_deref(), Some("Shut down"));
        assert_eq!(top("shut").as_deref(), Some("Shut down"));
        assert_eq!(top("restart").as_deref(), Some("Restart"));
        assert_eq!(top("reboot").as_deref(), Some("Restart"));
        assert_eq!(top("dark").as_deref() == Some("Dark mode"), !crate::install::store());
        assert_eq!(top("wifi").as_deref(), Some("Wi-Fi settings"));
        assert_eq!(top("empty trash").as_deref(), Some("Empty Recycle Bin"));
        assert_eq!(top("lumi files").as_deref(), Some("Lumi Files"));
        assert_eq!(top("ocr").as_deref(), Some("Copy text from screen"));
        assert!(command_rows("c", false).is_empty(), "one char never shows commands in mixed search");
        assert!(command_rows("zqxj", false).is_empty());
        assert!(command_rows("dkmd", false).is_empty(), "no fuzzy outside the palette");
        assert_eq!(command_rows("dkmd", true).first().map(|r| r.1.title.as_str()) == Some("Dark mode"), !crate::install::store());
        assert_eq!(command_rows("", true).len(), COMMANDS.len() - if crate::install::store() { 2 } else { 0 }, "> alone lists every command");
        assert!(matches!(command_rows("lock", false)[0].1.act, Some(Act::Cmd(Cmd::Lock))));
        assert_eq!(app_verb("quit chrome"), Some((false, "chrome")));
        assert_eq!(app_verb("force quit  edge "), Some((true, "edge")));
        assert_eq!(app_verb("kill"), Some((true, "")));
        assert_eq!(app_verb("quitter"), None);
        assert_eq!(app_verb("closet"), None);
        assert!(Act::Cmd(Cmd::Shutdown).needs_confirm() && Act::Kill(vec![1]).needs_confirm());
        assert!(!Act::Cmd(Cmd::Lock).needs_confirm() && !Act::Quit(vec![1]).needs_confirm());
    }

    /// Typing must stay interactive on a big index: result_specs runs on the UI thread per key.
    #[test]
    fn result_specs_fast_on_big_index() {
        let words = ["report", "invoice", "photo", "chrome", "setup", "notes", "calendar", "budget", "draft", "final"];
        let exts = ["pdf", "docx", "jpg", "png", "txt", "xlsx", "mp4", "zip"];
        let mut idx = Index::default();
        for i in 0..20_000 {
            let name = format!("{} {} {i}.{}", words[i % 10], words[(i / 10) % 10], exts[i % 8]);
            idx.files.push(FileEntry { lower: name.to_lowercase().into(), path: format!(r"C:\Users\me\Documents\f{}\{name}", i % 50).into(), dir: i % 17 == 0 });
        }
        for i in 0..300 {
            let name = format!("{} App {i}", words[i % 10]);
            idx.apps.push(AppEntry { lower: name.to_lowercase(), initials: initials(&name), target: format!(r"shell:AppsFolder\app{i}"), name });
        }
        let recent: Vec<(String, String)> = (0..40).map(|i| (format!("{} {i}.pdf", words[i % 10]), format!(r"C:\Recent\{i}.lnk"))).collect();
        let _ = result_specs(&idx, &recent, "warm"); // settings / statics
        for q in ["c", "ch", "chrome", "set", "pdf", "cal", "2+2", "add lunch tomorrow", "re", "xq"] {
            let t = Instant::now();
            let rows = result_specs(&idx, &recent, q);
            let took = t.elapsed().as_secs_f64() * 1000.0;
            println!("result_specs({q:?}) on 20k files: {took:.2} ms, {} rows", rows.len());
            assert!(took < 40.0, "{q:?} took {took:.1} ms");
            assert_eq!(rows.last().map(|r| r.key.as_str()), Some("web"));
        }
    }

    #[test]
    fn confirm_twice() {
        use std::time::Duration;
        let t0 = Instant::now();
        let mut armed = None;
        assert!(!confirm(&mut armed, "c:Restart", t0), "first press arms");
        assert!(confirm(&mut armed, "c:Restart", t0 + Duration::from_millis(1500)), "second press within 3 s runs");
        assert!(armed.is_none());
        assert!(!confirm(&mut armed, "c:Restart", t0));
        assert!(!confirm(&mut armed, "c:Restart", t0 + Duration::from_secs(4)), "too late: re-arms");
        assert!(confirm(&mut armed, "c:Restart", t0 + Duration::from_secs(5)));
        assert!(!confirm(&mut armed, "c:Shut down", t0));
        assert!(!confirm(&mut armed, "c:Restart", t0 + Duration::from_secs(1)), "a different command doesn't confirm");
    }
}

#[cfg(test)]
mod probe {
    use super::*;
    use windows::Win32::System::WinRT::{CreateDispatcherQueueController, DispatcherQueueOptions, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT};

    fn ms(t: Instant) -> f64 {
        t.elapsed().as_secs_f64() * 1000.0
    }

    /// Real-data benchmark (cargo test --bin LumiBar probe -- --ignored --nocapture).
    #[test]
    #[ignore]
    fn probe_typing() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let _dq = unsafe { CreateDispatcherQueueController(DispatcherQueueOptions { dwSize: std::mem::size_of::<DispatcherQueueOptions>() as u32, threadType: DQTYPE_THREAD_CURRENT, apartmentType: DQTAT_COM_STA }) }.unwrap();
        crate::gfx::init().unwrap();
        let idx: Shared = Arc::new(Mutex::new(Index::default()));
        let t = Instant::now();
        let apps = unsafe { enum_apps() }.unwrap();
        println!("enum_apps: {} apps in {:.1} ms", apps.len(), ms(t));
        idx.lock().unwrap().apps = apps;
        let t = Instant::now();
        let mut files = Vec::new();
        unsafe {
            for id in [FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Pictures, FOLDERID_Music, FOLDERID_Videos] {
                if let Some(p) = known_folder(&id) {
                    walk(std::path::Path::new(&p), 0, &mut files);
                }
            }
        }
        println!("walk: {} files in {:.1} ms", files.len(), ms(t));
        idx.lock().unwrap().files = files;
        let t = Instant::now();
        let r = recent_files();
        println!("recent_files: {} in {:.1} ms", r.len(), ms(t));
        {
            let p = palette();
            let t = Instant::now();
            let ls: Vec<Label> = (0..50).map(|i| Label::new(&format!("Some file name {i}.pdf"), Font::text(14.0), p.text, 500.0)).collect();
            println!("Label::new avg {:.2} ms", ms(t) / 50.0);
            let t = Instant::now();
            let mut ls = ls;
            for (i, l) in ls.iter_mut().enumerate() {
                l.set_text(&format!("Other {i}"));
            }
            println!("Label::set_text avg {:.2} ms", ms(t) / 50.0);
            let ic = apps::icon(r"C:\Windows\explorer.exe");
            let t = Instant::now();
            for _ in 0..50 {
                let mut i = Img::new();
                i.set_image(ic.as_ref(), 28.0, 28.0);
            }
            println!("Img 256->28 avg {:.2} ms", ms(t) / 50.0);
            let t = Instant::now();
            for _ in 0..50 {
                let _ = Surface::new(1.0, 1.0);
            }
            println!("Surface::new avg {:.2} ms", ms(t) / 50.0);
            let mut worst = Vec::new();
            for i in 0..10 {
                std::thread::sleep(std::time::Duration::from_millis(30));
                let t = Instant::now();
                let _a = Label::new(&format!("Idle gap {i}"), Font::text(14.0), p.text, 500.0);
                let a = ms(t);
                let t = Instant::now();
                let _b = Label::new(&format!("Second {i}"), Font::text(14.0), p.text, 500.0);
                worst.push(format!("{a:.1}/{:.1}", ms(t)));
            }
            println!("Label::new after 30ms idle (first/second): {}", worst.join(" "));
            let mut ls2: Vec<Label> = (0..10).map(|i| Label::new(&format!("x{i}"), Font::text(14.0), p.text, 500.0)).collect();
            let mut worst = Vec::new();
            for (i, l) in ls2.iter_mut().enumerate() {
                std::thread::sleep(std::time::Duration::from_millis(30));
                let t = Instant::now();
                l.set_text(&format!("Idle gap set {i}"));
                worst.push(format!("{:.1}", ms(t)));
            }
            println!("set_text after idle: {}", worst.join(" "));
        }
        let t = Instant::now();
        let v = SearchView::new(idx.clone(), "");
        println!("SearchView::new (cold icons): {:.1} ms", ms(t));
        drop(v);
        for _ in 0..30 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            while let Some(ev) = event::pop() {
                if let Event::Run(f) = ev {
                    f();
                }
            }
        }
        let t = Instant::now();
        let mut v = SearchView::new(idx.clone(), "");
        println!("SearchView::new (warm): {:.1} ms", ms(t));
        let mut all = Vec::new();
        let frames = |v: &mut SearchView, n: usize| {
            let mut worst = 0.0f64;
            for _ in 0..n {
                std::thread::sleep(std::time::Duration::from_millis(4));
                let t = Instant::now();
                while let Some(ev) = event::pop() {
                    if let Event::Run(f) = ev {
                        f(); // icon arrivals
                    }
                }
                v.tick(1.0 / 60.0);
                worst = worst.max(ms(t));
            }
            worst
        };
        frames(&mut v, 60);
        for q in ["c", "ch", "chrome", "set", "pdf", "cal", "2+2", "add lunch tomorrow", "10 usd to inr", "quit chrome"] {
            let mut keys = Vec::new();
            let mut specs = Vec::new();
            let mut tick = 0.0f64;
            for ch in q.chars() {
                let t = Instant::now();
                v.char(ch);
                keys.push(ms(t));
                let qq = v.query.trim().to_lowercase();
                let t = Instant::now();
                let _ = result_specs(&v.idx.lock().unwrap(), &v.recent_files, &qq);
                specs.push(ms(t));
                tick = tick.max(frames(&mut v, 2));
            }
            let settle = frames(&mut v, 30);
            let mut back = Vec::new();
            for _ in q.chars() {
                let t = Instant::now();
                v.key(0x08, true);
                back.push(ms(t));
                tick = tick.max(frames(&mut v, 1));
            }
            frames(&mut v, 60);
            all.extend(keys.iter().chain(&back).copied());
            let f = |x: &[f64]| x.iter().map(|v| format!("{v:.1}")).collect::<Vec<_>>().join(" ");
            println!("{q:>20}: key [{}] specs [{}] back [{}] worst tick {tick:.1} settle-tick {settle:.1}", f(&keys), f(&specs), f(&back));
        }
        all.sort_by(|a, b| a.total_cmp(b));
        let pct = |p: f64| all[((all.len() - 1) as f64 * p) as usize];
        println!("keystrokes: n={} p50 {:.1} p90 {:.1} p99 {:.1} max {:.1} ms", all.len(), pct(0.5), pct(0.9), pct(0.99), all[all.len() - 1]);
    }
}
