//! Cleanse: the Tune-up page's engine. Each tweak is a fixed set of registry values (or
//! SystemParametersInfo numbers) with the value that removes the noise. Applying one first saves
//! the original (value or "absent") to %APPDATA%\LumiBar\tune-backup.json, so turning it off or
//! "Restore Windows defaults" puts back exactly what was there. Startup apps are toggled through
//! the StartupApproved flags, the same way Task Manager does.
//!
//! Admin tweaks (HKLM, and HKCU\Software\Policies, which users can only read) go through
//! `LumiBar.exe --tune-admin <tokens>` started with "runas": one UAC prompt per batch. The helper
//! only knows the whitelisted knobs below and existing machine startup entries; it never writes
//! a key or value it was handed. `user:<sid>` first says whose per-user values they are.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::event::{self, Event};

/// Posted (as Event::Timer) when an elevated batch finished: Settings re-reads every state.
pub const TIMER_TUNE: usize = 0x7E5E;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Knob {
    /// A DWORD. `on` removes the noise; `off` is Windows' default (None = value absent), used
    /// when there is no saved original to put back.
    Reg { hklm: bool, path: &'static str, name: &'static str, on: u32, off: Option<u32> },
    /// A SystemParametersInfo number (read with `get`, written with `set`).
    Spi { get: u32, set: u32, on: u32, off: u32 },
}

pub struct Tweak {
    pub id: &'static str,
    pub knobs: &'static [Knob],
    /// Only takes effect after Explorer restarts.
    pub explorer: bool,
    /// Part of "Recommended cleanse" (never admin ones; those need the UAC step).
    pub recommended: bool,
}

const CDM: &str = r"Software\Microsoft\Windows\CurrentVersion\ContentDeliveryManager";
const ADV: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced";
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const SA: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved";

/// Per-user DWORD whose Windows default is 1 ("enabled").
const fn cu(path: &'static str, name: &'static str) -> Knob {
    Knob::Reg { hklm: false, path, name, on: 0, off: Some(1) }
}
/// A policy DWORD (absent by default).
const fn pol(hklm: bool, path: &'static str, name: &'static str, on: u32) -> Knob {
    Knob::Reg { hklm, path, name, on, off: None }
}
const fn tw(id: &'static str, knobs: &'static [Knob], explorer: bool, recommended: bool) -> Tweak {
    Tweak { id, knobs, explorer, recommended }
}

pub static TWEAKS: [Tweak; 22] = [
    // Ads & suggestions
    tw("start_suggestions", &[cu(CDM, "SystemPaneSuggestionsEnabled"), cu(CDM, "SubscribedContent-338388Enabled"), cu(ADV, "Start_IrisRecommendations")], false, true),
    tw("lock_tips", &[cu(CDM, "RotatingLockScreenOverlayEnabled"), cu(CDM, "SubscribedContent-338387Enabled")], false, true),
    tw("tips", &[cu(CDM, "SubscribedContent-338389Enabled"), cu(CDM, "SubscribedContent-310093Enabled")], false, true),
    tw("finish_setup", &[cu(r"Software\Microsoft\Windows\CurrentVersion\UserProfileEngagement", "ScoobeSystemSettingEnabled")], false, true),
    tw("settings_suggestions", &[cu(CDM, "SubscribedContent-338393Enabled"), cu(CDM, "SubscribedContent-353694Enabled"), cu(CDM, "SubscribedContent-353696Enabled")], false, true),
    tw("silent_installs", &[cu(CDM, "SilentInstalledAppsEnabled"), cu(CDM, "PreInstalledAppsEnabled"), cu(CDM, "OemPreInstalledAppsEnabled")], false, true),
    tw("sync_ads", &[cu(ADV, "ShowSyncProviderNotifications")], true, true),
    tw("ad_id", &[cu(r"Software\Microsoft\Windows\CurrentVersion\AdvertisingInfo", "Enabled")], false, true),
    tw("tailored", &[cu(r"Software\Microsoft\Windows\CurrentVersion\Privacy", "TailoredExperiencesWithDiagnosticDataEnabled")], false, true),
    // Search
    tw("search_highlights", &[cu(r"Software\Microsoft\Windows\CurrentVersion\SearchSettings", "IsDynamicSearchBoxEnabled")], true, true),
    // Snappiness
    tw("key_repeat", &[Knob::Spi { get: SPI_GETKEYBOARDDELAY.0, set: SPI_SETKEYBOARDDELAY.0, on: 0, off: 1 }, Knob::Spi { get: SPI_GETKEYBOARDSPEED.0, set: SPI_SETKEYBOARDSPEED.0, on: 31, off: 31 }], false, true),
    tw("menu_delay", &[Knob::Spi { get: SPI_GETMENUSHOWDELAY.0, set: SPI_SETMENUSHOWDELAY.0, on: 100, off: 400 }], false, true),
    tw("startup_delay", &[Knob::Reg { hklm: false, path: r"Software\Microsoft\Windows\CurrentVersion\Explorer\Serialize", name: "StartupDelayInMSec", on: 0, off: None }], false, true),
    tw("file_ext", &[cu(ADV, "HideFileExt")], true, false),
    tw("hidden_files", &[Knob::Reg { hklm: false, path: ADV, name: "Hidden", on: 1, off: Some(2) }], true, false),
    // Background (can silence Store-app notifications: never in Recommended)
    // Storage Sense on, every week (Windows' own default only runs it when the disk is nearly full,
    // so the Recycle Bin and temp files never clear). Downloads stay off: Storage Sense's own setting.
    tw("storage_weekly", &[Knob::Reg { hklm: false, path: r"Software\Microsoft\Windows\CurrentVersion\StorageSense\Parameters\StoragePolicy", name: "01", on: 1, off: None }, Knob::Reg { hklm: false, path: r"Software\Microsoft\Windows\CurrentVersion\StorageSense\Parameters\StoragePolicy", name: "2048", on: 7, off: None }], false, false),
    tw("background_apps", &[Knob::Reg { hklm: false, path: r"Software\Microsoft\Windows\CurrentVersion\BackgroundAccessApplications", name: "GlobalUserDisabled", on: 1, off: None }], false, false),
    // Needs admin
    tw("web_search", &[pol(false, r"Software\Policies\Microsoft\Windows\Explorer", "DisableSearchBoxSuggestions", 1), Knob::Reg { hklm: false, path: r"Software\Microsoft\Windows\CurrentVersion\Search", name: "BingSearchEnabled", on: 0, off: None }], true, false),
    tw("widgets", &[pol(true, r"SOFTWARE\Policies\Microsoft\Dsh", "AllowNewsAndInterests", 0)], true, false),
    tw("edge", &[pol(false, r"Software\Policies\Microsoft\Edge", "HideFirstRunExperience", 1), pol(false, r"Software\Policies\Microsoft\Edge", "ShowRecommendationsEnabled", 0), pol(false, r"Software\Policies\Microsoft\Edge", "PromotionalTabsEnabled", 0)], false, false),
    tw("telemetry", &[pol(true, r"SOFTWARE\Policies\Microsoft\Windows\DataCollection", "AllowTelemetry", 1)], false, false),
    tw("activity", &[pol(true, r"SOFTWARE\Policies\Microsoft\Windows\System", "PublishUserActivities", 0), pol(true, r"SOFTWARE\Policies\Microsoft\Windows\System", "UploadUserActivities", 0)], false, false),
];

pub fn find(id: &str) -> Option<&'static Tweak> {
    TWEAKS.iter().find(|t| t.id == id)
}

fn knob_admin(k: &Knob) -> bool {
    matches!(k, Knob::Reg { hklm, path, .. } if *hklm || path.starts_with(r"Software\Policies"))
}

pub fn needs_admin(t: &Tweak) -> bool {
    t.knobs.iter().any(knob_admin)
}

// ───────────────────────────── values & registry ─────────────────────────────

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Saved {
    Absent,
    Dword(u32),
    Sz(String),
    Binary(Vec<u8>),
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
enum At {
    Hkcu,
    Hklm,
    /// path = the SPI get action, name = the set action.
    Spi,
}

/// In the elevated helper: whose per-user values to write. Another account's password at the UAC
/// prompt makes HKEY_CURRENT_USER that account's, not the one LumiBar runs for.
static USER: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn root(hklm: bool, path: &str) -> (HKEY, HSTRING) {
    match USER.get() {
        _ if hklm => (HKEY_LOCAL_MACHINE, HSTRING::from(path)),
        Some(sid) => (HKEY_USERS, HSTRING::from(format!(r"{sid}\{path}"))),
        None => (HKEY_CURRENT_USER, HSTRING::from(path)),
    }
}

/// A normal account's SID (local / domain or Entra), never SYSTEM or a service.
fn valid_sid(s: &str) -> bool {
    s.len() < 185 && ["S-1-5-21-", "S-1-12-1-"].iter().any(|p| s.strip_prefix(p).is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit() || b == b'-')))
}

/// The SID of the account LumiBar runs as.
fn own_sid() -> Option<String> {
    use windows::Win32::Security::{GetSidIdentifierAuthority, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut buf = [0u64; 32]; // TOKEN_USER plus the SID behind it (68 bytes at most)
        let mut n = 0u32;
        let got = GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr() as _), std::mem::size_of_val(&buf) as u32, &mut n);
        let _ = CloseHandle(token);
        got.ok()?;
        let sid = (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid;
        let auth = (*GetSidIdentifierAuthority(sid)).Value.iter().fold(0u64, |a, b| a << 8 | *b as u64);
        let mut s = format!("S-1-{auth}");
        for i in 0..*GetSidSubAuthorityCount(sid) {
            s += &format!("-{}", *GetSidSubAuthority(sid, i as u32));
        }
        Some(s).filter(|s| valid_sid(s))
    }
}

pub(super) fn reg_read(hklm: bool, path: &str, name: &str) -> Saved {
    unsafe {
        let ((root, p), n) = (root(hklm, path), HSTRING::from(name));
        let flags = RRF_RT_ANY | RRF_NOEXPAND;
        let (mut ty, mut len) = (REG_VALUE_TYPE(0), 0u32);
        if RegGetValueW(root, &p, &n, flags, Some(&mut ty), None, Some(&mut len)).is_err() {
            return Saved::Absent;
        }
        let mut buf = vec![0u8; len as usize + 2];
        len = buf.len() as u32;
        if RegGetValueW(root, &p, &n, flags, Some(&mut ty), Some(buf.as_mut_ptr() as _), Some(&mut len)).is_err() {
            return Saved::Absent;
        }
        buf.truncate(len as usize);
        match ty {
            REG_DWORD if buf.len() >= 4 => Saved::Dword(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]])),
            REG_SZ | REG_EXPAND_SZ => {
                let w: Vec<u16> = buf.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                Saved::Sz(String::from_utf16_lossy(&w).trim_end_matches('\0').to_string())
            }
            _ => Saved::Binary(buf),
        }
    }
}

/// Write (or delete, for Absent) one value. True on success.
fn reg_write(hklm: bool, path: &str, name: &str, v: &Saved) -> bool {
    unsafe {
        let ((root, p), n) = (root(hklm, path), HSTRING::from(name));
        let mut hk = HKEY::default();
        if *v == Saved::Absent {
            let r = RegOpenKeyExW(root, &p, 0, KEY_SET_VALUE, &mut hk);
            if r == ERROR_FILE_NOT_FOUND {
                return true; // no key: already absent
            }
            if r.is_err() {
                return false;
            }
            let r = RegDeleteValueW(hk, &n);
            let _ = RegCloseKey(hk);
            return r.is_ok() || r == ERROR_FILE_NOT_FOUND;
        }
        if RegCreateKeyExW(root, &p, 0, None, REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, None, &mut hk, None).is_err() {
            return false;
        }
        let (ty, bytes) = match v {
            Saved::Dword(d) => (REG_DWORD, d.to_le_bytes().to_vec()),
            Saved::Sz(s) => (REG_SZ, s.encode_utf16().chain(Some(0)).flat_map(|c| c.to_le_bytes()).collect()),
            Saved::Binary(b) => (REG_BINARY, b.clone()),
            Saved::Absent => unreachable!(),
        };
        let r = RegSetValueExW(hk, &n, 0, ty, Some(&bytes));
        let _ = RegCloseKey(hk);
        r.is_ok()
    }
}

/// Names of every value under a key.
fn reg_names(hklm: bool, path: &str) -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let mut hk = HKEY::default();
        let (root, p) = root(hklm, path);
        if RegOpenKeyExW(root, &p, 0, KEY_READ, &mut hk).is_err() {
            return out;
        }
        let mut buf = vec![0u16; 16384];
        for i in 0.. {
            let mut n = buf.len() as u32;
            if RegEnumValueW(hk, i, windows::core::PWSTR(buf.as_mut_ptr()), &mut n, None, None, None, None).is_err() {
                break;
            }
            out.push(String::from_utf16_lossy(&buf[..n as usize]));
        }
        let _ = RegCloseKey(hk);
    }
    out
}

fn spi_get(get: u32) -> u32 {
    let mut v = 0u32;
    unsafe {
        let _ = SystemParametersInfoW(SYSTEM_PARAMETERS_INFO_ACTION(get), 0, Some(&mut v as *mut _ as _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
    }
    v
}

fn spi_set(set: u32, v: u32) -> bool {
    unsafe { SystemParametersInfoW(SYSTEM_PARAMETERS_INFO_ACTION(set), v, None, SPIF_UPDATEINIFILE | SPIF_SENDCHANGE).is_ok() }
}

fn read_at(at: At, path: &str, name: &str) -> Saved {
    match at {
        At::Spi => Saved::Dword(spi_get(path.parse().unwrap_or(0))),
        _ => reg_read(at == At::Hklm, path, name),
    }
}

fn write_at(at: At, path: &str, name: &str, v: &Saved) -> bool {
    match (at, v) {
        (At::Spi, Saved::Dword(d)) => spi_set(name.parse().unwrap_or(0), *d),
        (At::Spi, _) => false,
        _ => reg_write(at == At::Hklm, path, name, v),
    }
}

fn knob_loc(k: &Knob) -> (At, String, String) {
    match *k {
        Knob::Reg { hklm, path, name, .. } => (if hklm { At::Hklm } else { At::Hkcu }, path.into(), name.into()),
        Knob::Spi { get, set, .. } => (At::Spi, get.to_string(), set.to_string()),
    }
}

fn knob_on(k: &Knob) -> Saved {
    match *k {
        Knob::Reg { on, .. } | Knob::Spi { on, .. } => Saved::Dword(on),
    }
}

fn knob_default(k: &Knob) -> Saved {
    match *k {
        Knob::Reg { off, .. } => off.map_or(Saved::Absent, Saved::Dword),
        Knob::Spi { off, .. } => Saved::Dword(off),
    }
}

fn read_knob(k: &Knob) -> Saved {
    let (at, p, n) = knob_loc(k);
    read_at(at, &p, &n)
}

fn write_knob(k: &Knob, v: &Saved) -> bool {
    let (at, p, n) = knob_loc(k);
    write_at(at, &p, &n, v)
}

/// The tweak is in effect: every knob holds its "on" value.
pub fn is_on(id: &str) -> bool {
    find(id).is_some_and(|t| t.knobs.iter().all(|k| read_knob(k) == knob_on(k)))
}

// ───────────────────────────── backup ─────────────────────────────

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Entry {
    at: At,
    path: String,
    name: String,
    saved: Saved,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct Backup {
    /// The original of every value LumiBar changed (first change wins).
    entries: Vec<Entry>,
    /// Tweak ids the last "Recommended cleanse" turned on (its Undo).
    last_cleanse: Vec<String>,
}

impl Backup {
    fn pos(&self, at: At, path: &str, name: &str) -> Option<usize> {
        self.entries.iter().position(|e| e.at == at && e.path.eq_ignore_ascii_case(path) && e.name.eq_ignore_ascii_case(name))
    }
    /// Save the current value of a location unless an original is already saved.
    fn remember(&mut self, at: At, path: &str, name: &str) {
        if self.pos(at, path, name).is_none() {
            let saved = read_at(at, path, name);
            self.entries.push(Entry { at, path: path.into(), name: name.into(), saved });
        }
    }
    fn remember_knob(&mut self, k: &Knob) {
        let (at, p, n) = knob_loc(k);
        self.remember(at, &p, &n);
    }
    fn has_knob(&self, k: &Knob) -> bool {
        let (at, p, n) = knob_loc(k);
        self.pos(at, &p, &n).is_some()
    }
    /// What turning a knob back off should write: the saved original, else Windows' default.
    fn original(&self, k: &Knob) -> Saved {
        let (at, p, n) = knob_loc(k);
        self.pos(at, &p, &n).map_or_else(|| knob_default(k), |i| self.entries[i].saved.clone())
    }
    /// Drop originals that already match the live value (nothing left to restore), and those of
    /// startup apps that are gone.
    fn prune(&mut self) {
        self.entries.retain(|e| !settled(e, &read_at(e.at, &e.path, &e.name)) && !startup_gone(e));
    }
}

/// The live value is the original again. For a startup flag on / off is what counts: turning one
/// off stamps it with the current time, so the bytes never match again.
fn settled(e: &Entry, live: &Saved) -> bool {
    *live == e.saved || (e.path.starts_with(SA) && approved_on(live) == approved_on(&e.saved))
}

fn startup_gone(e: &Entry) -> bool {
    let Some(sa) = e.path.strip_prefix(SA) else { return false };
    let Some(s) = SRCS.iter().find(|s| s.hklm == (e.at == At::Hklm) && s.sa == sa.trim_start_matches('\\')) else { return false };
    !src_entries(s).iter().any(|(n, _)| *n == e.name)
}

/// Turn knobs on (saving originals first). If Windows refuses or reverts a write, everything is
/// put back and false is returned.
fn apply_knobs(b: &mut Backup, knobs: &[Knob]) -> bool {
    for k in knobs {
        b.remember_knob(k);
    }
    let ok = knobs.iter().all(|k| write_knob(k, &knob_on(k))) && knobs.iter().all(|k| read_knob(k) == knob_on(k));
    if !ok {
        restore_knobs(b, knobs);
    }
    ok
}

/// Put knobs back to their saved originals (or Windows' defaults). True if all went back.
fn restore_knobs(b: &mut Backup, knobs: &[Knob]) -> bool {
    let mut ok = true;
    for k in knobs {
        if write_knob(k, &b.original(k)) {
            let (at, p, n) = knob_loc(k);
            if let Some(i) = b.pos(at, &p, &n) {
                b.entries.remove(i);
            }
        } else {
            ok = false;
        }
    }
    ok
}

fn backup_path() -> Option<std::path::PathBuf> {
    crate::install::data_root("APPDATA").map(|a| std::path::PathBuf::from(a).join(crate::DATA_DIR).join("tune-backup.json"))
}

thread_local! {
    static BACKUP: RefCell<Option<Backup>> = const { RefCell::new(None) };
    /// Tweaks Windows refused this session.
    static BLOCKED: RefCell<HashSet<&'static str>> = RefCell::new(HashSet::new());
    /// Explorer-only tweaks changed since Explorer last restarted.
    static PENDING: RefCell<HashSet<&'static str>> = RefCell::new(HashSet::new());
    /// Outcome of the last elevated batch, when it didn't go through.
    static ADMIN_NOTE: Cell<&'static str> = const { Cell::new("") };
}

/// Load (cached), change and save the backup file.
fn with_backup<R>(f: impl FnOnce(&mut Backup) -> R) -> R {
    BACKUP.with(|c| {
        let mut c = c.borrow_mut();
        let b = c.get_or_insert_with(|| {
            let text = backup_path().and_then(|p| super::snippets::read_or_aside(&p, |t| serde_json::from_str::<Backup>(t).is_ok()));
            text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
        });
        let before = b.clone();
        let r = f(b);
        if *b != before {
            if let Some(p) = backup_path() {
                if b.entries.is_empty() && b.last_cleanse.is_empty() {
                    let _ = std::fs::remove_file(p);
                } else if let Ok(json) = serde_json::to_string_pretty(&*b) {
                    let _ = crate::theme::write_atomic(&p, json.as_bytes());
                }
            }
        }
        r
    })
}

// ───────────────────────────── actions (UI thread) ─────────────────────────────

fn mark_pending(t: &'static Tweak) {
    if t.explorer {
        PENDING.with(|p| p.borrow_mut().insert(t.id));
    }
}

/// Turn a tweak on or off. Admin tweaks start the elevated helper (Settings refreshes when it's done).
pub fn toggle(id: &str, on: bool) {
    // The Store edition leaves Windows' settings alone; these two are what Lumi Files itself shows.
    if crate::install::store() && !matches!(id, "hidden_files" | "file_ext") {
        return;
    }
    let Some(t) = find(id) else { return };
    BLOCKED.with(|b| b.borrow_mut().remove(t.id));
    mark_pending(t);
    if needs_admin(t) {
        let tokens = with_backup(|b| helper_tokens(b, t, on));
        elevate(tokens, if on { vec![t.id] } else { Vec::new() });
        return;
    }
    with_backup(|b| {
        if on {
            if !apply_knobs(b, t.knobs) {
                BLOCKED.with(|bl| bl.borrow_mut().insert(t.id));
            }
        } else {
            restore_knobs(b, t.knobs);
            b.last_cleanse.retain(|x| x != t.id);
        }
    });
}

/// Helper tokens that turn an admin tweak on (saving originals first) or back to its originals.
/// The helper writes all of its knobs, so a cancelled prompt leaves nothing half-done.
fn helper_tokens(b: &mut Backup, t: &Tweak, on: bool) -> Vec<String> {
    t.knobs
        .iter()
        .enumerate()
        .filter_map(|(i, k)| {
            if on {
                b.remember_knob(k);
            }
            let v = if on { knob_on(k) } else { b.original(k) };
            Some(format!("{}:{i}={}", t.id, token_value(&v)?))
        })
        .collect()
}

/// Every Recommended tweak that isn't on yet. Returns how many changed.
pub fn cleanse() -> usize {
    if crate::install::store() {
        return 0;
    }
    let todo: Vec<&'static Tweak> = TWEAKS.iter().filter(|t| t.recommended && !needs_admin(t) && !is_on(t.id)).collect();
    with_backup(|b| {
        let mut done = Vec::new();
        for t in todo {
            mark_pending(t);
            if apply_knobs(b, t.knobs) {
                done.push(t.id.to_string());
            } else {
                BLOCKED.with(|bl| bl.borrow_mut().insert(t.id));
            }
        }
        let n = done.len();
        if n > 0 {
            b.last_cleanse = done;
        }
        n
    })
}

/// How many things the last cleanse changed (0 = nothing to undo).
pub fn cleansed() -> usize {
    with_backup(|b| b.last_cleanse.len())
}

pub fn undo_cleanse() {
    let ids = with_backup(|b| std::mem::take(&mut b.last_cleanse));
    for id in ids {
        toggle(&id, false);
    }
}

/// Recommended tweaks still to do (without admin).
pub fn to_cleanse() -> usize {
    TWEAKS.iter().filter(|t| t.recommended && !needs_admin(t) && !is_on(t.id)).count()
}

/// Admin tweaks that are off.
pub fn admin_todo() -> Vec<&'static str> {
    TWEAKS.iter().filter(|t| needs_admin(t) && !is_on(t.id)).map(|t| t.id).collect()
}

/// Turn every admin tweak on with one UAC prompt.
pub fn admin_all() {
    if crate::install::store() {
        return;
    }
    let ids = admin_todo();
    let tokens = with_backup(|b| {
        ids.iter().flat_map(|id| {
            let t = find(id).unwrap();
            mark_pending(t);
            helper_tokens(b, t, true)
        })
        .collect()
    });
    elevate(tokens, ids);
}

/// Put back every saved original (per-user directly; machine ones in one elevated batch).
pub fn restore_all() {
    let tokens = with_backup(|b| {
        b.last_cleanse.clear();
        b.prune();
        let mut tokens = Vec::new();
        b.entries.retain(|e| {
            if let Some(tok) = admin_token(e) {
                tokens.push(tok);
                return true; // dropped by prune() once the helper has written it
            }
            !write_at(e.at, &e.path, &e.name, &e.saved)
        });
        tokens
    });
    for t in TWEAKS.iter().filter(|t| t.explorer) {
        PENDING.with(|p| p.borrow_mut().insert(t.id));
    }
    BLOCKED.with(|b| b.borrow_mut().clear());
    elevate(tokens, Vec::new());
}

/// Short status for a tweak's card ("" when there's nothing to say).
pub fn note(id: &str) -> &'static str {
    let Some(t) = find(id) else { return "" };
    let on = is_on(id);
    if BLOCKED.with(|b| b.borrow().contains(id)) {
        "Windows blocks this change on this PC."
    } else if !on && with_backup(|b| t.knobs.iter().any(|k| b.has_knob(k))) && !needs_admin(t) {
        "Windows undid this change."
    } else if PENDING.with(|p| p.borrow().contains(id)) {
        "Applies after Explorer restarts."
    } else if needs_admin(t) {
        "Needs admin."
    } else {
        ""
    }
}

pub fn explorer_pending() -> bool {
    PENDING.with(|p| !p.borrow().is_empty())
}

pub fn admin_note() -> &'static str {
    ADMIN_NOTE.with(|n| n.get())
}

// ───────────────────────────── startup apps ─────────────────────────────

/// Where a startup entry lives and the StartupApproved key that switches it.
struct Src {
    tag: &'static str,
    hklm: bool,
    /// The Run key, or "" for a Startup folder.
    run: &'static str,
    /// Subkey of StartupApproved.
    sa: &'static str,
}

static SRCS: [Src; 5] = [
    Src { tag: "u", hklm: false, run: RUN, sa: "Run" },
    Src { tag: "uf", hklm: false, run: "", sa: "StartupFolder" },
    Src { tag: "m", hklm: true, run: RUN, sa: "Run" },
    Src { tag: "m32", hklm: true, run: r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Run", sa: "Run32" },
    Src { tag: "mf", hklm: true, run: "", sa: "StartupFolder" },
];

fn src(tag: &str) -> Option<&'static Src> {
    SRCS.iter().find(|s| s.tag == tag)
}

fn startup_folder(hklm: bool) -> std::path::PathBuf {
    let (var, rest) = if hklm { ("ProgramData", r"Microsoft\Windows\Start Menu\Programs\StartUp") } else { ("APPDATA", r"Microsoft\Windows\Start Menu\Programs\Startup") };
    std::env::var_os(var).map(std::path::PathBuf::from).unwrap_or_default().join(rest)
}

/// (entry name, command line or file path) of every entry in a source.
fn src_entries(s: &Src) -> Vec<(String, String)> {
    if s.run.is_empty() {
        let Ok(rd) = std::fs::read_dir(startup_folder(s.hklm)) else { return Vec::new() };
        rd.flatten()
            .filter(|e| e.file_type().is_ok_and(|t| !t.is_dir()))
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path().to_string_lossy().into_owned()))
            .filter(|(n, _)| !n.eq_ignore_ascii_case("desktop.ini"))
            .collect()
    } else {
        reg_names(s.hklm, s.run)
            .into_iter()
            .filter_map(|n| match reg_read(s.hklm, s.run, &n) {
                Saved::Sz(cmd) if !n.is_empty() => Some((n, cmd)),
                _ => None,
            })
            .collect()
    }
}

/// The program a Run command line starts.
pub fn exe_of(cmd: &str) -> String {
    let c = crate::apps::expand_env(cmd.trim());
    if let Some(rest) = c.strip_prefix('"') {
        return rest.split('"').next().unwrap_or("").to_string();
    }
    match c.to_ascii_lowercase().find(".exe") {
        Some(i) => c[..i + 4].to_string(),
        None => c.split_whitespace().next().unwrap_or("").to_string(),
    }
}

/// StartupApproved flag → enabled? (Absent = enabled; an odd first byte = disabled.)
pub fn approved_on(flag: &Saved) -> bool {
    match flag {
        Saved::Binary(b) => b.first().map_or(true, |x| x & 1 == 0),
        _ => true,
    }
}

/// The 12-byte StartupApproved flag Task Manager writes: 02 (or 06) = enabled, 03 (or 07) =
/// disabled followed by the FILETIME it was disabled.
pub fn approved_bytes(prev: &Saved, on: bool, now: u64) -> Vec<u8> {
    let base = match prev {
        Saved::Binary(b) if b.first().is_some_and(|x| x & !1 != 0) => b[0] & !1,
        _ => 2,
    };
    let mut out = vec![0u8; 12];
    out[0] = if on { base } else { base | 1 };
    if !on {
        out[4..12].copy_from_slice(&now.to_le_bytes());
    }
    out
}

fn filetime_now() -> u64 {
    let ft = unsafe { windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime() };
    (ft.dwHighDateTime as u64) << 32 | ft.dwLowDateTime as u64
}

pub struct StartupApp {
    /// "<source tag>:<entry name>"
    pub key: String,
    pub name: String,
    pub publisher: String,
    /// Icon source for apps::icon (exe or shortcut).
    pub icon: String,
    pub on: bool,
    /// All-users entry: switching it needs admin.
    pub machine: bool,
}

/// (FileDescription, CompanyName) from an exe's version resource.
pub(crate) fn version_strings(path: &str) -> (String, String) {
    use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
    unsafe {
        let p = HSTRING::from(path);
        let n = GetFileVersionInfoSizeW(&p, None);
        if n == 0 {
            return Default::default();
        }
        let mut buf = vec![0u8; n as usize];
        if GetFileVersionInfoW(&p, 0, n, buf.as_mut_ptr() as _).is_err() {
            return Default::default();
        }
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        let lang = if VerQueryValueW(buf.as_ptr() as _, w!("\\VarFileInfo\\Translation"), &mut ptr, &mut len).as_bool() && len >= 4 {
            let t = ptr as *const u16;
            format!("{:04x}{:04x}", *t, *t.add(1))
        } else {
            "040904b0".into()
        };
        let q = |key: &str| -> String {
            let (mut ptr, mut len) = (std::ptr::null_mut(), 0u32);
            let sub = HSTRING::from(format!("\\StringFileInfo\\{lang}\\{key}"));
            if VerQueryValueW(buf.as_ptr() as _, &sub, &mut ptr, &mut len).as_bool() && len > 0 {
                let s = std::slice::from_raw_parts(ptr as *const u16, len as usize);
                String::from_utf16_lossy(s).trim_end_matches('\0').trim().to_string()
            } else {
                String::new()
            }
        };
        (q("FileDescription"), q("CompanyName"))
    }
}

/// Every startup entry (per-user and all-users Run keys and Startup folders), like Task Manager.
pub fn startup_apps() -> Vec<StartupApp> {
    let mut out = Vec::new();
    for s in &SRCS {
        for (name, cmd) in src_entries(s) {
            // LumiBar's own entry follows Settings → Start with Windows.
            if !s.hklm && !s.run.is_empty() && name == "LumiBar" {
                continue;
            }
            let file = if s.run.is_empty() { cmd.clone() } else { exe_of(&cmd) };
            let target = if file.to_ascii_lowercase().ends_with(".lnk") { crate::apps::link_target(&file).unwrap_or_default() } else { file.clone() };
            let (desc, company) = version_strings(&target);
            let stem = std::path::Path::new(&name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or(name.clone());
            let display = if s.run.is_empty() || desc.is_empty() { stem } else { desc };
            let flag = reg_read(s.hklm, &format!(r"{SA}\{}", s.sa), &name);
            out.push(StartupApp { key: format!("{}:{name}", s.tag), name: display, publisher: company, icon: file, on: approved_on(&flag), machine: s.hklm });
        }
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}

pub fn startup_on(key: &str) -> bool {
    let Some((tag, name)) = key.split_once(':') else { return true };
    let Some(s) = src(tag) else { return true };
    approved_on(&reg_read(s.hklm, &format!(r"{SA}\{}", s.sa), name))
}

/// Enable or disable a startup entry (all-users ones through the elevated helper).
pub fn set_startup(key: &str, on: bool) {
    if crate::install::store() {
        return;
    }
    let Some((tag, name)) = key.split_once(':') else { return };
    let Some(s) = src(tag) else { return };
    let path = format!(r"{SA}\{}", s.sa);
    let at = if s.hklm { At::Hklm } else { At::Hkcu };
    with_backup(|b| b.remember(at, &path, name));
    if s.hklm {
        elevate(vec![format!("su:{tag}:{}={}", hex(name), if on { "on" } else { "off" })], Vec::new());
    } else {
        let v = Saved::Binary(approved_bytes(&reg_read(false, &path, name), on, filetime_now()));
        reg_write(false, &path, name, &v);
        with_backup(|b| b.prune());
    }
}

// ───────────────────────────── elevated helper ─────────────────────────────

fn hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<String> {
    if s.len() % 2 != 0 {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect();
    String::from_utf8(bytes?).ok()
}

/// A token's value part for a saved DWORD / absent value (others can't go through the helper).
fn token_value(v: &Saved) -> Option<String> {
    match v {
        Saved::Absent => Some("absent".into()),
        Saved::Dword(d) => Some(d.to_string()),
        _ => None,
    }
}

/// The helper token that restores an entry needing admin (None = write it directly).
fn admin_token(e: &Entry) -> Option<String> {
    for t in &TWEAKS {
        for (i, k) in t.knobs.iter().enumerate() {
            if needs_admin(t) && knob_loc(k) == (e.at, e.path.clone(), e.name.clone()) {
                return Some(format!("{}:{i}={}", t.id, token_value(&e.saved)?));
            }
        }
    }
    if e.at == At::Hklm {
        let sa = e.path.strip_prefix(SA)?.trim_start_matches('\\');
        let s = SRCS.iter().find(|s| s.hklm && s.sa == sa)?;
        let state = match &e.saved {
            Saved::Absent => "absent",
            v if approved_on(v) => "on",
            _ => "off",
        };
        return Some(format!("su:{}:{}={state}", s.tag, hex(&e.name)));
    }
    None
}

#[derive(Debug, PartialEq)]
enum AdminCmd {
    /// Write a whitelisted knob.
    Knob(&'static Knob, Saved),
    /// Switch an existing all-users startup entry: Some(on) or None = remove the flag.
    Startup(&'static Src, String, Option<bool>),
}

impl PartialEq for Src {
    fn eq(&self, o: &Src) -> bool {
        self.tag == o.tag
    }
}
impl std::fmt::Debug for Src {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(self.tag)
    }
}

/// Parse `--tune-admin` tokens. Any unknown or malformed token rejects the whole batch.
///   `<tweak>:<knob>=<absent|u32>`  an admin knob of a known tweak
///   `su:<m|m32|mf>:<hex name>=<on|off|absent>`  an all-users startup entry
fn parse_admin(args: &[String]) -> Result<Vec<AdminCmd>, String> {
    if args.is_empty() || args.len() > 64 {
        return Err("no tokens".into());
    }
    args.iter()
        .map(|a| {
            let (lhs, val) = a.split_once('=').ok_or_else(|| format!("bad token {a}"))?;
            if let Some(rest) = lhs.strip_prefix("su:") {
                let (tag, name) = rest.split_once(':').ok_or("bad startup token")?;
                let s = SRCS.iter().find(|s| s.hklm && s.tag == tag).ok_or("bad startup source")?;
                let name = unhex(name).filter(|n| !n.is_empty() && n.len() < 260).ok_or("bad startup name")?;
                let state = match val {
                    "on" => Some(true),
                    "off" => Some(false),
                    "absent" => None,
                    _ => return Err("bad startup state".into()),
                };
                return Ok(AdminCmd::Startup(s, name, state));
            }
            let (id, i) = lhs.split_once(':').ok_or("bad knob token")?;
            let t = find(id).filter(|t| needs_admin(t)).ok_or("unknown tweak")?;
            let k = i.parse::<usize>().ok().and_then(|i| t.knobs.get(i)).ok_or("unknown knob")?;
            let v = if val == "absent" { Saved::Absent } else { Saved::Dword(val.parse().map_err(|_| "bad value")?) };
            Ok(AdminCmd::Knob(k, v))
        })
        .collect()
}

/// The leading `user:<sid>` (whose per-user values to write) and the tokens after it.
fn split_user(args: &[String]) -> Result<(Option<&str>, &[String]), ()> {
    match args.first().and_then(|a| a.strip_prefix("user:")) {
        Some(sid) if valid_sid(sid) => Ok((Some(sid), &args[1..])),
        Some(_) => Err(()),
        None => Ok((None, args)),
    }
}

/// `LumiBar.exe --tune-admin [user:<sid>] <tokens>` (elevated). Exit code 0 = everything written.
pub fn admin_main(args: &[String]) -> i32 {
    let Ok((user, args)) = split_user(args) else { return 2 };
    let Ok(cmds) = parse_admin(args) else { return 2 };
    if let Some(sid) = user {
        let _ = USER.set(sid.to_string());
    }
    let mut ok = true;
    for c in cmds {
        ok &= match c {
            AdminCmd::Knob(k, v) => write_knob(k, &v),
            AdminCmd::Startup(s, name, state) => {
                // Only entries that really exist in that source can be switched.
                if !src_entries(s).iter().any(|(n, _)| *n == name) {
                    false
                } else {
                    let path = format!(r"{SA}\{}", s.sa);
                    let v = match state {
                        Some(on) => Saved::Binary(approved_bytes(&reg_read(true, &path, &name), on, filetime_now())),
                        None => Saved::Absent,
                    };
                    reg_write(true, &path, &name, &v)
                }
            }
        };
    }
    // Policies: tell running apps to re-read them.
    unsafe {
        let _ = SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, WPARAM(0), LPARAM(w!("Policy").as_ptr() as isize), SMTO_ABORTIFHUNG, 2000, None);
    }
    if ok {
        0
    } else {
        1
    }
}

static BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Run the helper elevated (one UAC prompt) on a worker; afterwards check which of `applied`
/// really took effect and ask Settings to refresh.
fn elevate(tokens: Vec<String>, applied: Vec<&'static str>) {
    use std::sync::atomic::Ordering;
    if tokens.is_empty() {
        event::post(Event::Timer(TIMER_TUNE));
        return;
    }
    if BUSY.swap(true, Ordering::AcqRel) {
        // One prompt at a time: re-sync the page so the clicked switch shows the real state.
        event::post(Event::Timer(TIMER_TUNE));
        return;
    }
    std::thread::spawn(move || {
        let note = run_elevated(&tokens);
        event::run_on_ui(move || {
            BUSY.store(false, Ordering::Release);
            ADMIN_NOTE.with(|n| n.set(note));
            with_backup(|b| b.prune());
            if note.is_empty() {
                for id in applied {
                    if !is_on(id) {
                        BLOCKED.with(|b| b.borrow_mut().insert(id));
                    }
                }
            }
            event::post(Event::Timer(TIMER_TUNE));
        });
    });
}

/// "" on success, else what went wrong.
fn run_elevated(tokens: &[String]) -> &'static str {
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    let Ok(exe) = std::env::current_exe() else { return "LumiBar couldn't find itself." };
    let exe = HSTRING::from(exe.as_os_str());
    let user = own_sid().map(|s| format!("user:{s} ")).unwrap_or_default();
    let params = HSTRING::from(format!("--tune-admin {user}{}", tokens.join(" ")));
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            lpVerb: w!("runas"),
            lpFile: PCWSTR(exe.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        if let Err(e) = ShellExecuteExW(&mut sei) {
            return if e.code() == ERROR_CANCELLED.to_hresult() { "Cancelled \u{2014} nothing changed." } else { "Couldn't start the admin step." };
        }
        let mut code = 1u32;
        if !sei.hProcess.is_invalid() {
            WaitForSingleObject(sei.hProcess, 60_000);
            let _ = GetExitCodeProcess(sei.hProcess, &mut code);
            let _ = CloseHandle(sei.hProcess);
        }
        if code == 0 {
            ""
        } else {
            "Windows refused some admin changes."
        }
    }
}

// ───────────────────────────── Explorer ─────────────────────────────

/// Restart Explorer (taskbar, Start, File Explorer) so Explorer-only tweaks apply. LumiBar sees
/// TaskbarCreated afterwards and hides the new taskbar again.
pub fn restart_explorer() {
    if crate::install::store() {
        return;
    }
    PENDING.with(|p| p.borrow_mut().clear());
    std::thread::spawn(|| unsafe {
        let shell_up = || !GetShellWindow().is_invalid() || FindWindowW(w!("Shell_TrayWnd"), None).is_ok();
        // Ask nicely first: the taskbar's own "Exit Explorer" command.
        if let Ok(tray) = FindWindowW(w!("Shell_TrayWnd"), None) {
            let _ = PostMessageW(tray, WM_USER + 436, WPARAM(0), LPARAM(0));
        }
        let wait = |up: bool, tries: u32| (0..tries).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            shell_up() == up
        });
        if !wait(false, 60) {
            use std::os::windows::process::CommandExt;
            let _ = std::process::Command::new("taskkill").args(["/f", "/im", "explorer.exe"]).creation_flags(0x0800_0000).status();
            wait(false, 30);
        }
        // Windows restarts a killed shell by itself; start it only if nobody did.
        std::thread::sleep(std::time::Duration::from_millis(800));
        if !wait(true, 30) {
            let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
            let _ = std::process::Command::new(format!(r"{windir}\explorer.exe")).spawn();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_KEY: &str = r"Software\LumiBarTest\tune";

    fn cleanup() {
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(TEST_KEY));
            let _ = RegDeleteKeyW(HKEY_CURRENT_USER, w!(r"Software\LumiBarTest")); // only if empty
        }
    }

    #[test]
    fn startup_flags_match_task_manager() {
        // Absent or 02/06 = enabled; 03/07 = disabled.
        assert!(approved_on(&Saved::Absent));
        assert!(approved_on(&Saved::Binary(vec![2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])));
        assert!(approved_on(&Saved::Binary(vec![6, 0, 0, 0])));
        assert!(!approved_on(&Saved::Binary(vec![3, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8])));
        assert!(!approved_on(&Saved::Binary(vec![7, 0, 0, 0])));
        let off = approved_bytes(&Saved::Absent, false, 0x01DD_4E83_B505_5B43);
        assert_eq!(off, vec![3, 0, 0, 0, 0x43, 0x5B, 0x05, 0xB5, 0x83, 0x4E, 0xDD, 0x01]);
        assert!(!approved_on(&Saved::Binary(off.clone())));
        // Enabling clears the timestamp and keeps the 0x04 variant bit.
        assert_eq!(approved_bytes(&Saved::Binary(vec![7, 0, 0, 0, 9, 9, 9, 9, 9, 9, 9, 9]), true, 5), vec![6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(approved_bytes(&Saved::Binary(vec![2; 12]), false, 0)[0], 3);
        assert_eq!(approved_bytes(&Saved::Binary(off), true, 0), vec![2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn run_commands_name_their_program() {
        assert_eq!(exe_of(r#""C:\Program Files\Microsoft OneDrive\OneDrive.exe" /background"#), r"C:\Program Files\Microsoft OneDrive\OneDrive.exe");
        assert_eq!(exe_of(r"C:\WINDOWS\system32\SecurityHealthSystray.exe"), r"C:\WINDOWS\system32\SecurityHealthSystray.exe");
        assert_eq!(exe_of(r"C:\Tools\app.EXE -silent"), r"C:\Tools\app.EXE");
        assert_eq!(exe_of(r"rundll32 shell32.dll,Foo"), "rundll32");
        let windir = std::env::var("WINDIR").unwrap();
        assert_eq!(exe_of(r"%WINDIR%\x.exe /a").to_lowercase(), format!(r"{windir}\x.exe").to_lowercase());
    }

    #[test]
    fn backup_round_trip_restores_exactly() {
        cleanup();
        // A present DWORD, an absent value and a string that the knob overwrites with a DWORD.
        assert!(reg_write(false, TEST_KEY, "Present", &Saved::Dword(7)));
        assert!(reg_write(false, TEST_KEY, "Str", &Saved::Sz("hello".into())));
        const KNOBS: [Knob; 3] = [
            Knob::Reg { hklm: false, path: TEST_KEY, name: "Present", on: 0, off: Some(1) },
            Knob::Reg { hklm: false, path: TEST_KEY, name: "Absent", on: 0, off: Some(1) },
            Knob::Reg { hklm: false, path: TEST_KEY, name: "Str", on: 0, off: None },
        ];
        let mut b = Backup::default();
        assert!(apply_knobs(&mut b, &KNOBS));
        assert!(KNOBS.iter().all(|k| read_knob(k) == Saved::Dword(0)));
        assert_eq!(b.entries.len(), 3);
        // Applying again keeps the first originals.
        assert!(apply_knobs(&mut b, &KNOBS));
        assert_eq!(b.entries[0].saved, Saved::Dword(7));
        // The file format survives a round trip.
        let json = serde_json::to_string(&b).unwrap();
        let mut b: Backup = serde_json::from_str(&json).unwrap();
        assert!(restore_knobs(&mut b, &KNOBS));
        assert_eq!(reg_read(false, TEST_KEY, "Present"), Saved::Dword(7));
        assert_eq!(reg_read(false, TEST_KEY, "Absent"), Saved::Absent);
        assert_eq!(reg_read(false, TEST_KEY, "Str"), Saved::Sz("hello".into()));
        assert!(b.entries.is_empty());
        // No original saved: turning off writes Windows' default.
        assert!(restore_knobs(&mut b, &KNOBS[1..2]));
        assert_eq!(reg_read(false, TEST_KEY, "Absent"), Saved::Dword(1));
        // Binary values come back byte for byte.
        let flag = Saved::Binary(vec![3, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert!(reg_write(false, TEST_KEY, "Flag", &flag));
        assert_eq!(reg_read(false, TEST_KEY, "Flag"), flag);
        assert!(reg_write(false, TEST_KEY, "Flag", &Saved::Absent));
        assert!(reg_write(false, r"Software\LumiBarTest\nope", "X", &Saved::Absent)); // no key = absent
        cleanup();
        assert_eq!(reg_read(false, TEST_KEY, "Present"), Saved::Absent);
    }

    #[test]
    fn admin_tokens_are_whitelisted() {
        let a = |v: &[&str]| parse_admin(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let ok = a(&["telemetry:0=1", "activity:1=absent", "edge:2=0", &format!("su:m:{}=off", hex("RtkAudUService")), "web_search:1=0"]).unwrap();
        assert_eq!(ok.len(), 5);
        assert!(matches!(&ok[0], AdminCmd::Knob(Knob::Reg { name: "AllowTelemetry", hklm: true, .. }, Saved::Dword(1))));
        assert!(matches!(&ok[1], AdminCmd::Knob(Knob::Reg { name: "UploadUserActivities", .. }, Saved::Absent)));
        assert!(matches!(&ok[3], AdminCmd::Startup(s, n, Some(false)) if s.tag == "m" && n == "RtkAudUService"));
        // Anything off the list rejects the whole batch.
        for bad in [
            "telemetry:5=1",       // no such knob
            "tips:0=0",            // per-user tweak: never via the helper
            "nope:0=1",            // unknown tweak
            "telemetry:0=-1",      // not a DWORD
            "telemetry:0",         // no value
            "su:u:41=off",         // per-user source
            "su:m:zz=off",         // not hex
            "su:m:41=maybe",       // bad state
            r"HKLM\SOFTWARE\X=1",  // raw paths are never accepted
        ] {
            assert!(a(&["telemetry:0=1", bad]).is_err(), "{bad}");
        }
        assert!(a(&[]).is_err());
        assert_eq!(unhex(&hex("Wispr Flow.lnk")).as_deref(), Some("Wispr Flow.lnk"));
    }

    #[test]
    fn restore_tokens_round_trip_through_the_parser() {
        let e = Entry { at: At::Hklm, path: r"SOFTWARE\Policies\Microsoft\Windows\DataCollection".into(), name: "AllowTelemetry".into(), saved: Saved::Absent };
        assert_eq!(admin_token(&e).as_deref(), Some("telemetry:0=absent"));
        let e = Entry { at: At::Hklm, path: format!(r"{SA}\Run32"), name: "Foo".into(), saved: Saved::Binary(vec![7, 0, 0, 0]) };
        let tok = admin_token(&e).unwrap();
        assert!(matches!(&parse_admin(&[tok]).unwrap()[0], AdminCmd::Startup(s, n, Some(false)) if s.tag == "m32" && n == "Foo"));
        let e = Entry { at: At::Hkcu, path: CDM.into(), name: "SystemPaneSuggestionsEnabled".into(), saved: Saved::Dword(1) };
        assert_eq!(admin_token(&e), None); // per-user: restored directly
    }

    #[test]
    fn helper_knows_whose_values_to_write() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let a = v(&["user:S-1-5-21-1-2-3-1001", "edge:0=1"]);
        assert_eq!(split_user(&a), Ok((Some("S-1-5-21-1-2-3-1001"), &a[1..])));
        let a = v(&["edge:0=1"]);
        assert_eq!(split_user(&a), Ok((None, &a[..])));
        for bad in ["user:", "user:S-1-5-18", "user:.DEFAULT", r"user:S-1-5-21-1\Software"] {
            assert!(split_user(&v(&[bad, "edge:0=1"])).is_err(), "{bad}");
        }
        assert!(own_sid().is_none_or(|s| valid_sid(&s)));
    }

    #[test]
    fn startup_originals_compare_by_on_or_off() {
        let e = |saved| Entry { at: At::Hklm, path: format!(r"{SA}\Run"), name: "Foo".into(), saved };
        let off = |t: u8| Saved::Binary(vec![3, 0, 0, 0, t, 0, 0, 0, 0, 0, 0, 0]);
        assert!(settled(&e(off(1)), &off(9))); // off again, only the time differs
        assert!(!settled(&e(off(1)), &Saved::Absent));
        assert!(settled(&e(Saved::Absent), &Saved::Absent));
        let knob = Entry { at: At::Hkcu, path: CDM.into(), name: "X".into(), saved: Saved::Binary(vec![1]) };
        assert!(!settled(&knob, &Saved::Binary(vec![3]))); // everything else: exact
        assert!(!startup_gone(&knob));
    }

    #[test]
    fn tweak_table_is_sane() {
        let mut ids = HashSet::new();
        for t in &TWEAKS {
            assert!(ids.insert(t.id), "duplicate {}", t.id);
            assert!(!(t.recommended && needs_admin(t)), "{}: Recommended never needs admin", t.id);
            assert!(!t.knobs.is_empty());
        }
        assert!(!find("background_apps").unwrap().recommended);
        assert!(!find("file_ext").unwrap().recommended);
        assert!(needs_admin(find("telemetry").unwrap()) && needs_admin(find("web_search").unwrap()));
    }

    /// Read-only: prints the live state of every tweak and startup entry (writes nothing).
    /// cargo test --bin LumiBar probe -- --ignored --nocapture
    #[test]
    #[ignore]
    fn probe() {
        for t in &TWEAKS {
            let vals: Vec<String> = t.knobs.iter().map(|k| format!("{}={:?}", knob_loc(k).2, read_knob(k))).collect();
            println!("{:<22} on={:<5} admin={:<5} {}", t.id, is_on(t.id), needs_admin(t), vals.join("  "));
        }
        for a in startup_apps() {
            println!("startup {:<28} on={:<5} machine={:<5} {:<30} {}", a.name, a.on, a.machine, a.publisher, a.key);
        }
    }
}
