//! Modernized system tray: a compact glyph cluster living in the dock (Wi-Fi, volume,
//! battery) that grows into a glass control sheet — quick tiles, volume, battery, calendar.
//!
//! Threading: WinRT async work and system callbacks run off the UI thread and only write
//! plain data into `STATUS`, then nudge the UI thread. The plugin diffs `STATUS` on tick
//! and pushes changes into whatever views are alive.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::atomic::Ordering;
use std::sync::{LazyLock, Mutex};

use windows::core::{GUID, HSTRING};
use windows::Devices::Power::Battery;
use windows::Devices::Radios::{Radio, RadioKind, RadioState};
use windows::Networking::Connectivity::{NetworkConnectivityLevel, NetworkInformation, NetworkStatusChangedEventHandler};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::UI::Composition::{ContainerVisual, Visual};

use super::calendar::Calendar;
use super::Plugin;
use crate::event::{self, Action, Btn, Event, MouseEv, MouseKind};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion::{self, Rect, Spring};
use crate::sheet::{self, Anchor};
use crate::theme::palette;
use crate::ui::{Button, Content, Fill, Label, Slider, View, ViewRc};

pub const TIMER_TRAY: usize = 0x7EA1;
/// Wi-Fi rescan while the Wi-Fi sheet is open.
pub const TIMER_WIFI: usize = 0x7EA2;
/// Re-probe every 3 s after "Sign in" was clicked (up to 3 min).
const TIMER_PORTAL: usize = 0x7EA3;
/// Earbuds battery poll (60 s, only while one is connected; quicker right after a connect).
const TIMER_BUDS: usize = 0x7EA4;
/// Previews (posted via WM_APP+4): fake captive portal; fake earbuds + open the tray sheet;
/// earbuds drop to 20 %; open the Wi-Fi sheet.
pub const TIMER_PREVIEW_PORTAL: usize = 0x7EA5;
pub const TIMER_PREVIEW_BUDS: usize = 0x7EA6;
pub const TIMER_PREVIEW_BUDS_LOW: usize = 0x7EA7;
pub const TIMER_PREVIEW_WIFI: usize = 0x7EA8;
/// Previews: "Signing in to CAMPUS-WIFI…" → Connected / → failed (no network, no credentials).
pub const TIMER_PREVIEW_AUTO: usize = 0x7EA9;
pub const TIMER_PREVIEW_AUTO_FAIL: usize = 0x7EAA;

// ───────────────────────────── shared status ─────────────────────────────

#[derive(Clone, Debug, Default, PartialEq)]
struct Status {
    vol: f32,
    muted: bool,
    mic_muted: bool,
    has_mic: bool,
    wifi_on: Option<bool>,
    bt_on: Option<bool>,
    wlan: bool,
    ssid: String,
    bars: u8,
    online: bool,
    /// (percent, charging, seconds left)
    battery: Option<(u8, bool, Option<u32>)>,
    camera: bool,
    /// Friendly name of the default output device.
    out_name: String,
    /// Captive-portal sign-in page while the Wi-Fi network needs sign-in.
    portal: Option<String>,
    /// Connected Bluetooth devices reporting a battery: (name, %). None = not scanned yet.
    buds: Option<Vec<(String, u8)>>,
}

static STATUS: LazyLock<Mutex<Status>> = LazyLock::new(|| Mutex::new(Status::default()));

/// Write status from any thread and wake the UI thread (which diffs on its next tick).
fn update(f: impl FnOnce(&mut Status)) {
    f(&mut STATUS.lock().unwrap());
    event::run_on_ui(|| {});
}
/// The first connected headset with a battery level: (name, percent).
pub(crate) fn buds() -> Option<(String, u8)> {
    snapshot().buds.and_then(|b| b.into_iter().next())
}

/// The dashboard's Bluetooth lever (any thread: the switch runs on a worker).
pub(crate) fn board_bluetooth(on: bool) {
    set_radio(RadioKind::Bluetooth, on);
}

fn snapshot() -> Status {
    STATUS.lock().unwrap().clone()
}

/// The connected Wi-Fi network's name (None when not on Wi-Fi).
pub(crate) fn wifi_ssid() -> Option<String> {
    let s = STATUS.lock().unwrap();
    (s.wlan && !s.ssid.is_empty()).then(|| s.ssid.clone())
}

/// The board's `battery`, `wifi`, `bluetooth` and `buds` (any thread). Unknowns stay null.
pub(crate) fn board_json() -> serde_json::Value {
    use serde_json::json;
    let s = snapshot();
    let saved = super::portal::saved().map(|(ssid, _)| ssid);
    json!({
        "battery": s.battery.map(|(pct, charging, secs)| json!({ "pct": pct, "charging": charging, "secs_left": secs })),
        "wifi": {
            "on": s.wifi_on,
            "ssid": s.wlan.then_some(&s.ssid),
            "online": s.online,
            "portal": s.portal.is_some(),
            // The saved sign-in that "Forget" removes (network name only; the password is never read here).
            "saved_signin": saved.is_some(),
            "saved_ssid": saved,
            "bars": s.wlan.then_some(s.bars),
        },
        "bluetooth": { "on": s.bt_on },
        "buds": s.buds.map(|b| b.into_iter().map(|(name, pct)| json!({ "name": name, "pct": pct })).collect::<Vec<_>>()),
    })
}

/// The sign-in page of the Wi-Fi we're on, while it asks for one.
pub(super) fn portal_url() -> Option<String> {
    snapshot().portal
}

/// Clears a "busy" flag when dropped, so a worker that panics doesn't block the next one.
pub(super) struct Free(pub &'static std::sync::atomic::AtomicBool);

impl Drop for Free {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The board's "Sign in" (UI thread): the saved sign-in when there is one, else the portal page.
pub(crate) fn board_sign_in() -> Result<&'static str, &'static str> {
    let s = snapshot();
    let Some(url) = s.portal else { return Err("This network doesn't need a sign-in") };
    if auto_sign_in(&s.ssid, &url) {
        Ok("Signing in with the saved sign-in")
    } else {
        sign_in();
        Ok("Opened the sign-in page")
    }
}

fn worker(f: impl FnOnce() + Send + 'static) {
    std::thread::spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        f();
    });
}

fn read_network() {
    let (mut wlan, mut ssid, mut bars, mut online) = (false, String::new(), 0u8, false);
    if let Ok(p) = NetworkInformation::GetInternetConnectionProfile() {
        online = p.GetNetworkConnectivityLevel().map(|l| l == NetworkConnectivityLevel::InternetAccess).unwrap_or(false);
        wlan = p.IsWlanConnectionProfile().unwrap_or(false);
        if wlan {
            ssid = p.WlanConnectionProfileDetails().and_then(|d| d.GetConnectedSsid()).map(|h| h.to_string()).unwrap_or_default();
        }
        bars = p.GetSignalBars().and_then(|r| r.Value()).unwrap_or(if online { 4 } else { 0 });
    }
    update(|s| {
        s.wlan = wlan;
        s.ssid = ssid;
        s.bars = bars;
        s.online = online;
        if !wlan {
            s.portal = None;
        }
    });
    if wlan {
        // Wi-Fi without internet (NLM says constrained/local): probe on every check (10 s
        // timer + network events). Online: re-probe at most once a minute, which catches
        // portals that log you out after N hours.
        check_portal(!online);
    }
}

// ───────────────────────────── captive portal ─────────────────────────────

#[derive(Debug, PartialEq)]
enum Probe {
    Online,
    /// Sign-in page to open.
    Portal(String),
    /// No answer: not a portal, and we don't diagnose (never nag).
    Offline,
}

/// The standard Windows connectivity probe (what NCSI itself fetches).
const PROBE_HOST: &str = "www.msftconnecttest.com";
/// Opened when a portal intercepts without saying where it lives: the portal redirects it.
const PORTAL_FALLBACK: &str = "http://www.msftconnecttest.com/redirect";

/// Classify the raw HTTP reply to GET /connecttest.txt (redirects are never followed).
fn classify(resp: &str) -> Probe {
    let (head, body) = resp.split_once("\r\n\r\n").unwrap_or((resp, ""));
    let mut lines = head.lines();
    let Some(code) = lines.next().and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse::<u16>().ok()) else { return Probe::Offline };
    // Only ever hand http(s) to the shell: the Location comes from whoever runs the network.
    let web = |u: &String| {
        let l = u.to_ascii_lowercase();
        u.len() < 2048 && (l.starts_with("http://") || l.starts_with("https://"))
    };
    let location = lines.find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("location")).map(|(_, v)| v.trim().to_string()));
    match code {
        200 if body.contains("Microsoft Connect Test") => Probe::Online,
        300..=399 => Probe::Portal(location.filter(web).unwrap_or_else(|| PORTAL_FALLBACK.into())),
        // A page that isn't ours (or RFC 6585 "Network Authentication Required").
        200 | 511 => Probe::Portal(PORTAL_FALLBACK.into()),
        _ => Probe::Offline,
    }
}

/// Blocking HTTP probe with hard timeouts (worker threads only). Plain HTTP on purpose: a
/// portal can only intercept unencrypted traffic. Sends nothing but the request line + Host.
fn probe() -> Probe {
    use std::io::{Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};
    let t = std::time::Duration::from_secs(4);
    let conn = (PROBE_HOST, 80).to_socket_addrs().ok().and_then(|mut a| a.find_map(|a| TcpStream::connect_timeout(&a, t).ok()));
    let Some(mut c) = conn else { return Probe::Offline };
    let _ = c.set_read_timeout(Some(t));
    let _ = c.set_write_timeout(Some(t));
    if c.write_all(format!("GET /connecttest.txt HTTP/1.0\r\nHost: {PROBE_HOST}\r\nConnection: close\r\n\r\n").as_bytes()).is_err() {
        return Probe::Offline;
    }
    let mut buf = Vec::new();
    let _ = c.take(16 * 1024).read_to_end(&mut buf); // a timeout keeps what arrived
    classify(&String::from_utf8_lossy(&buf))
}

/// Probe off-thread, one at a time; unless `force`d, at most once a minute.
fn check_portal(force: bool) {
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;
    static BUSY: AtomicBool = AtomicBool::new(false);
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap();
        if (!force && last.is_some_and(|t| t.elapsed().as_secs() < 55)) || BUSY.swap(true, Ordering::AcqRel) {
            return;
        }
        *last = Some(Instant::now());
    }
    std::thread::spawn(|| {
        let _free = Free(&BUSY);
        let r = probe();
        update(|s| match r {
            Probe::Portal(url) if s.wlan => s.portal = Some(url),
            Probe::Online => {
                s.portal = None;
                s.online = true;
            }
            _ => {}
        });
    });
}

static SIGNIN_POLLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Open the portal's sign-in page in the default browser, then watch for it to let us through.
fn sign_in() {
    if let Some(url) = snapshot().portal {
        crate::apps::launch(&url);
        SIGNIN_POLLS.store(60, Ordering::Release);
        crate::win::set_timer(TIMER_PORTAL, 3000);
    }
}

fn show_portal(ssid: &str) {
    let title = if ssid.is_empty() { "Wi-Fi needs sign-in".to_string() } else { format!("{ssid} needs sign-in") };
    let mut choices: Vec<(&'static str, &str, bool, Rc<dyn Fn()>)> = vec![("\u{E701}", "Sign in", true, Rc::new(sign_in))];
    if !ssid.is_empty() {
        choices.push(("\u{E74E}", "Save login", false, Rc::new(super::signin::save_wifi)));
    }
    super::notify::ask("wifi-portal", 70, 12.0, &title, choices);
}

/// The saved login would go to an address not approved for this network: it's the user's call.
fn show_approve(ssid: &str, url: &str, origin: &str) {
    let title = format!("Send your Wi-Fi login to {}?", super::portal::host_name(origin));
    let (ssid, url, origin) = (ssid.to_string(), url.to_string(), origin.to_string());
    let yes: Rc<dyn Fn()> = Rc::new(move || {
        super::portal::approve(&ssid, &origin);
        auto_sign_in(&ssid, &url);
    });
    super::notify::ask("wifi-portal", 70, 30.0, &title, vec![("\u{E701}", "Sign in", true, yes), ("\u{E774}", "Open page", false, Rc::new(sign_in))]);
}

fn show_connected(ssid: &str) {
    let v = super::notify::toast(super::notify::Icon::Glyph("\u{E701}", super::notify::GREEN), "Connected", ssid);
    super::notify::transient("wifi-portal", 50, 3.0, v, None);
}

fn show_signing(ssid: &str) {
    let v = super::notify::toast(super::notify::Icon::Glyph("\u{E701}", super::notify::ORANGE), &format!("Signing in to {ssid}\u{2026}"), "");
    super::notify::transient("wifi-portal", 70, 45.0, v, Some(Rc::new(sign_in)));
}

fn show_signin_failed(ssid: &str) {
    let v = super::notify::toast(super::notify::Icon::Glyph("\u{E701}", super::notify::ORANGE), &format!("{ssid} sign-in failed"), "Click to sign in manually");
    super::notify::transient("wifi-portal", 70, 12.0, v, Some(Rc::new(sign_in)));
}

/// A portal appeared: sign in by itself when this SSID has saved credentials (Credential
/// Manager "LumiBar/wifi/<SSID>"). False = nothing saved, ask the user as before.
pub(super) fn auto_sign_in(ssid: &str, url: &str) -> bool {
    use std::sync::atomic::AtomicBool;
    static BUSY: AtomicBool = AtomicBool::new(false);
    if super::portal::user(ssid).is_none() {
        return false;
    }
    if BUSY.swap(true, Ordering::AcqRel) {
        return true;
    }
    show_signing(ssid);
    let (ssid, url) = (ssid.to_string(), url.to_string());
    worker(move || {
        let r = {
            let _free = Free(&BUSY);
            auto_attempts(&ssid, &url)
        };
        let s = snapshot();
        if s.portal.is_none() || s.ssid != ssid {
            return;
        }
        match r {
            Ok(true) => {}
            Ok(false) => event::run_on_ui(move || show_signin_failed(&ssid)),
            Err(origin) => event::run_on_ui(move || show_approve(&ssid, &url, &origin)),
        }
    });
    true
}

/// Up to 3 tries per portal episode (backing off 5 s, then 15 s), each judged by re-probing;
/// a refusal (bad password, login limit) ends it. Ok(true) = online; Err = the address the login
/// would go to, not approved yet.
fn auto_attempts(ssid: &str, url: &str) -> Result<bool, String> {
    use super::portal::{self, Login};
    let mut dumped = false;
    for wait in [0u64, 5, 15] {
        std::thread::sleep(std::time::Duration::from_secs(wait));
        let s = snapshot();
        if s.portal.is_none() {
            return Ok(s.online); // signed in some other way meanwhile
        }
        if s.ssid != ssid {
            return Ok(false);
        }
        let Some((user, pass)) = portal::creds(ssid) else { return Ok(false) };
        let a = portal::sign_in(ssid, url, &user, &pass);
        if let Some(origin) = a.ask.clone() {
            return Err(origin);
        }
        for _ in 0..4 {
            if probe() == Probe::Online {
                update(|s| {
                    s.portal = None;
                    s.online = true;
                });
                if let Some(k) = a.keep {
                    keep_alive(ssid.to_string(), k);
                }
                return Ok(true);
            }
            std::thread::sleep(std::time::Duration::from_millis(1500));
        }
        if !dumped {
            dumped = true;
            portal::save_debug(&a, &user, &pass);
        }
        if a.login == Login::Denied {
            return Ok(false);
        }
    }
    Ok(false)
}

/// Portals that sign idle users out (Cyberoam, FortiGate): ping while on this network; when
/// the portal says we're out, re-probe (a portal found again signs in again).
fn keep_alive(ssid: String, k: super::portal::Keep) {
    use std::sync::atomic::AtomicU32;
    static GEN: AtomicU32 = AtomicU32::new(0);
    let g = GEN.fetch_add(1, Ordering::AcqRel) + 1;
    std::thread::spawn(move || loop {
        std::thread::sleep(k.every());
        if GEN.load(Ordering::Acquire) != g || snapshot().ssid != ssid {
            return;
        }
        if k.ping() == Some(false) {
            check_portal(true);
        }
    });
}

// ───────────────────────────── Bluetooth earbuds battery ─────────────────────────────

/// One PnP node of a Bluetooth device: (container id, name, battery %, "connected" flag).
type BtNode = (GUID, String, Option<u8>, Option<bool>);

/// A headset shows up as several PnP nodes (device, hands-free, A2DP, AVRCP…) sharing a
/// container id: one entry per connected container with a battery → (shortest name, max %).
fn group_buds(nodes: &[BtNode]) -> Vec<(String, u8)> {
    let mut groups: Vec<(GUID, String, Option<u8>, bool)> = Vec::new();
    for (c, name, bat, con) in nodes {
        let i = groups.iter().position(|g| g.0 == *c).unwrap_or_else(|| {
            groups.push((*c, String::new(), None, false));
            groups.len() - 1
        });
        let g = &mut groups[i];
        if !name.is_empty() && (g.1.is_empty() || name.len() < g.1.len()) {
            g.1 = name.clone();
        }
        g.2 = g.2.max(*bat);
        g.3 |= *con == Some(true);
    }
    groups.into_iter().filter_map(|(_, n, b, con)| Some((n, b.filter(|_| con)?.min(100)))).collect()
}

fn read_buds() {
    let buds = scan_buds();
    update(|s| s.buds = Some(buds));
}

/// Scan Bluetooth PnP nodes for DEVPKEY_Bluetooth_Battery (worker thread; ~ms, no radio traffic).
fn scan_buds() -> Vec<(String, u8)> {
    use windows::Win32::Devices::DeviceAndDriverInstallation::*;
    use windows::Win32::Devices::Properties::*;
    const BATTERY: DEVPROPKEY = DEVPROPKEY { fmtid: GUID::from_u128(0x104ea319_6ee2_4701_bd47_8ddbf425bbe5), pid: 2 };
    const CONNECTED: DEVPROPKEY = DEVPROPKEY { fmtid: GUID::from_u128(0x83da6326_97a6_4088_9453_a1923f573b29), pid: 15 };
    let mut nodes: Vec<BtNode> = Vec::new();
    unsafe {
        for e in ["BTHENUM", "BTHLE", "BTHLEDEVICE", "BTHHFENUM"] {
            let Ok(set) = SetupDiGetClassDevsW(None, &HSTRING::from(e), windows::Win32::Foundation::HWND::default(), DIGCF_ALLCLASSES | DIGCF_PRESENT) else { continue };
            let mut info = SP_DEVINFO_DATA { cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
            let mut i = 0;
            while SetupDiEnumDeviceInfo(set, i, &mut info).is_ok() {
                i += 1;
                let mut b = [0u8; 512];
                let mut prop = |key: &DEVPROPKEY, want: DEVPROPTYPE| -> Option<([u8; 512], usize)> {
                    let (mut ty, mut n) = (DEVPROPTYPE(0), 0u32);
                    SetupDiGetDevicePropertyW(set, &info, key, &mut ty, Some(&mut b), Some(&mut n), 0).ok()?;
                    (ty == want).then_some((b, n as usize))
                };
                let bat = prop(&BATTERY, DEVPROP_TYPE_BYTE).map(|(b, _)| b[0]);
                let con = prop(&CONNECTED, DEVPROP_TYPE_BOOLEAN).map(|(b, _)| b[0] != 0);
                if bat.is_none() && con != Some(true) {
                    continue;
                }
                let Some(cid) = prop(&DEVPKEY_Device_ContainerId, DEVPROP_TYPE_GUID).map(|(b, _)| std::ptr::read_unaligned(b.as_ptr() as *const GUID)) else { continue };
                let name = prop(&DEVPKEY_Device_FriendlyName, DEVPROP_TYPE_STRING)
                    .map(|(b, n)| String::from_utf16_lossy(&b[..n.min(512)].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()).trim_end_matches('\0').to_string())
                    .unwrap_or_default();
                nodes.push((cid, name, bat, con));
            }
            let _ = SetupDiDestroyDeviceInfoList(set);
        }
    }
    group_buds(&nodes)
}

/// Quick scans left after a connect/disconnect (the battery value lands a few seconds late).
static BUDS_QUICK: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// A Bluetooth device (dis)connected: rescan soon (UI thread).
pub(super) fn buds_kick() {
    BUDS_QUICK.store(5, Ordering::Release);
    crate::win::set_timer(TIMER_BUDS, 2000);
}

/// Segoe battery glyphs Battery0…Battery10.
fn batt_glyph(pct: u8) -> &'static str {
    const G: [&str; 11] = ["\u{E850}", "\u{E851}", "\u{E852}", "\u{E853}", "\u{E854}", "\u{E855}", "\u{E856}", "\u{E857}", "\u{E858}", "\u{E859}", "\u{E83F}"];
    G[(pct.min(100) as usize + 5) / 10]
}

/// Earbuds islands: battery on connect, a warning on crossing 20 % / 10 %.
fn buds_changed(old: &[(String, u8)], new: &[(String, u8)]) {
    use super::notify::{toast, transient, Icon, GREEN, RED};
    for (name, pct) in new {
        let c = if *pct <= 20 { RED } else { GREEN };
        match old.iter().find(|(n, _)| n == name) {
            None => transient("bluetooth", 50, 4.0, toast(Icon::Glyph(batt_glyph(*pct), c), name, &format!("Connected \u{00B7} {pct}%")), None),
            Some((_, was)) => {
                if [20, 10].iter().any(|l| was > l && pct <= l) {
                    transient("bluetooth", 80, 6.0, toast(Icon::Glyph(batt_glyph(*pct), RED), name, &format!("{pct}% \u{00B7} charge soon")), None);
                }
            }
        }
    }
}

/// `notify::wait` for actions (no result): poll with a deadline, never `.get()` (it can hang
/// forever on these MTA worker threads and wedge the feature).
fn wait_action(op: &windows::Foundation::IAsyncAction, ms: u128) -> bool {
    use windows::Foundation::AsyncStatus;
    let t = std::time::Instant::now();
    loop {
        match op.Status() {
            Ok(AsyncStatus::Completed) => return true,
            Ok(AsyncStatus::Started) if t.elapsed().as_millis() < ms => std::thread::sleep(std::time::Duration::from_millis(40)),
            _ => {
                let _ = op.Cancel();
                return false;
            }
        }
    }
}

fn read_radios() {
    use super::notify::wait;
    let _ = Radio::RequestAccessAsync().ok().and_then(|o| wait(&o, 5000));
    let (mut wifi, mut bt) = (None, None);
    if let Some(list) = Radio::GetRadiosAsync().ok().and_then(|o| wait(&o, 5000)) {
        for i in 0..list.Size().unwrap_or(0) {
            let Ok(r) = list.GetAt(i) else { continue };
            let on = r.State().map(|st| st == RadioState::On).unwrap_or(false);
            match r.Kind() {
                Ok(RadioKind::WiFi) => wifi = Some(on),
                Ok(RadioKind::Bluetooth) => bt = Some(on),
                _ => {}
            }
        }
    }
    update(|s| {
        s.wifi_on = wifi;
        s.bt_on = bt;
    });
}

fn set_radio(kind: RadioKind, on: bool) {
    worker(move || {
        use super::notify::wait;
        if let Some(list) = Radio::GetRadiosAsync().ok().and_then(|o| wait(&o, 5000)) {
            for i in 0..list.Size().unwrap_or(0) {
                if let Ok(r) = list.GetAt(i) {
                    if r.Kind().ok() == Some(kind) {
                        let _ = r.SetStateAsync(if on { RadioState::On } else { RadioState::Off }).ok().and_then(|o| wait(&o, 10_000));
                    }
                }
            }
        }
        read_radios();
        read_network();
    });
}

fn read_battery() {
    let mut ps = SYSTEM_POWER_STATUS::default();
    let b = unsafe { GetSystemPowerStatus(&mut ps) }.ok().and_then(|_| {
        // 128 = no system battery, 255 = unknown.
        (ps.BatteryFlag & 128 == 0 && ps.BatteryFlag != 255 && ps.BatteryLifePercent <= 100)
            .then(|| (ps.BatteryLifePercent, ps.ACLineStatus == 1, (ps.BatteryLifeTime != u32::MAX).then_some(ps.BatteryLifeTime)))
    });
    update(|s| s.battery = b);
}

fn read_camera() {
    worker(|| {
        // Same rule as the island's privacy dot: a crashed app's leftover "in use" record
        // doesn't count (it would keep the Camera tile lit forever).
        let cam = super::notify::in_use("webcam").is_some();
        update(|s| s.camera = cam);
    });
}

// ───────────────────────────── Core Audio ─────────────────────────────

pub(crate) mod audio {
    use std::ffi::c_void;

    use windows::core::{implement, Result, GUID, HRESULT, HSTRING, PCWSTR};
    use windows::Win32::Media::Audio::Endpoints::*;
    use windows::Win32::Media::Audio::*;
    use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, STGM_READ};
    use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

    pub struct Endpoint {
        vol: IAudioEndpointVolume,
        cb: IAudioEndpointVolumeCallback,
    }

    impl Endpoint {
        pub fn open(capture: bool) -> Option<Endpoint> {
            unsafe {
                let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
                let dev = en.GetDefaultAudioEndpoint(if capture { eCapture } else { eRender }, eConsole).ok()?;
                let vol: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).ok()?;
                let cb: IAudioEndpointVolumeCallback = Cb { capture }.into();
                vol.RegisterControlChangeNotify(&cb).ok()?;
                Some(Endpoint { vol, cb })
            }
        }
        pub fn level(&self) -> f32 {
            unsafe { self.vol.GetMasterVolumeLevelScalar().unwrap_or(0.0) }
        }
        pub fn muted(&self) -> bool {
            unsafe { self.vol.GetMute().map(|b| b.as_bool()).unwrap_or(false) }
        }
        pub fn set_level(&self, v: f32) {
            unsafe {
                let _ = self.vol.SetMasterVolumeLevelScalar(v.clamp(0.0, 1.0), std::ptr::null());
                if v > 0.0 && self.muted() {
                    let _ = self.vol.SetMute(false, std::ptr::null());
                }
            }
        }
        pub fn set_mute(&self, m: bool) {
            unsafe {
                let _ = self.vol.SetMute(m, std::ptr::null());
            }
        }
    }

    impl Drop for Endpoint {
        fn drop(&mut self) {
            unsafe {
                let _ = self.vol.UnregisterControlChangeNotify(&self.cb);
            }
        }
    }

    /// Set when the default device changed (by us or anyone): the UI thread re-opens endpoints.
    pub static REBIND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    const PKEY_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0), pid: 14 };

    fn enumerator() -> Option<IMMDeviceEnumerator> {
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok() }
    }

    fn id_of(d: &IMMDevice) -> Option<String> {
        unsafe {
            let p = d.GetId().ok()?;
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as _));
            s
        }
    }

    fn name_of(d: &IMMDevice) -> String {
        unsafe { d.OpenPropertyStore(STGM_READ).ok().and_then(|ps| crate::shell::read_string_prop(&ps, &PKEY_FRIENDLY_NAME)).unwrap_or_default() }
    }

    /// Active devices as (id, name) plus the default device id.
    pub fn devices(capture: bool) -> (Vec<(String, String)>, Option<String>) {
        let flow = if capture { eCapture } else { eRender };
        let Some(en) = enumerator() else { return (Vec::new(), None) };
        unsafe {
            let def = en.GetDefaultAudioEndpoint(flow, eConsole).ok().and_then(|d| id_of(&d));
            let mut out = Vec::new();
            if let Ok(col) = en.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) {
                for i in 0..col.GetCount().unwrap_or(0) {
                    if let Ok(d) = col.Item(i) {
                        if let Some(id) = id_of(&d) {
                            out.push((id, name_of(&d)));
                        }
                    }
                }
            }
            (out, def)
        }
    }

    pub fn default_name(capture: bool) -> String {
        let Some(en) = enumerator() else { return String::new() };
        unsafe { en.GetDefaultAudioEndpoint(if capture { eCapture } else { eRender }, eConsole).map(|d| name_of(&d)).unwrap_or_default() }
    }

    /// Undocumented-but-stable policy interface every sound switcher uses to set the default
    /// endpoint (there is no public API for it). Only SetDefaultEndpoint is called.
    #[allow(non_snake_case, dead_code)]
    mod policy {
        use super::*;
        #[windows::core::interface("F8679F50-850A-41CF-9C72-430F290290C8")]
        pub unsafe trait IPolicyConfig: windows::core::IUnknown {
        fn GetMixFormat(&self, id: PCWSTR, fmt: *mut *mut c_void) -> HRESULT;
        fn GetDeviceFormat(&self, id: PCWSTR, default: i32, fmt: *mut *mut c_void) -> HRESULT;
        fn ResetDeviceFormat(&self, id: PCWSTR) -> HRESULT;
        fn SetDeviceFormat(&self, id: PCWSTR, a: *mut c_void, b: *mut c_void) -> HRESULT;
        fn GetProcessingPeriod(&self, id: PCWSTR, default: i32, a: *mut i64, b: *mut i64) -> HRESULT;
        fn SetProcessingPeriod(&self, id: PCWSTR, a: *mut i64) -> HRESULT;
        fn GetShareMode(&self, id: PCWSTR, mode: *mut c_void) -> HRESULT;
        fn SetShareMode(&self, id: PCWSTR, mode: *mut c_void) -> HRESULT;
        fn GetPropertyValue(&self, id: PCWSTR, key: *const c_void, v: *mut c_void) -> HRESULT;
        fn SetPropertyValue(&self, id: PCWSTR, key: *const c_void, v: *mut c_void) -> HRESULT;
        fn SetDefaultEndpoint(&self, id: PCWSTR, role: ERole) -> HRESULT;
        fn SetEndpointVisibility(&self, id: PCWSTR, visible: i32) -> HRESULT;
        }

        pub fn set_default_endpoint(pc: &IPolicyConfig, id: PCWSTR, role: ERole) -> bool {
            unsafe { pc.SetDefaultEndpoint(id, role).is_ok() }
        }
    }
    use policy::IPolicyConfig;

    const CLSID_POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

    /// Make `id` the default device for every role.
    pub fn set_default(id: &str) -> bool {
        unsafe {
            let Ok(pc) = CoCreateInstance::<_, IPolicyConfig>(&CLSID_POLICY_CONFIG, None, CLSCTX_ALL) else { return false };
            let w = HSTRING::from(id);
            let mut ok = true;
            for role in [eConsole, eMultimedia, eCommunications] {
                ok &= policy::set_default_endpoint(&pc, PCWSTR(w.as_ptr()), role);
            }
            REBIND.store(true, std::sync::atomic::Ordering::Release);
            ok
        }
    }

    #[implement(IMMNotificationClient)]
    struct Notify;

    impl IMMNotificationClient_Impl for Notify_Impl {
        fn OnDeviceStateChanged(&self, _id: &PCWSTR, _state: DEVICE_STATE) -> Result<()> {
            Ok(())
        }
        fn OnDeviceAdded(&self, _id: &PCWSTR) -> Result<()> {
            Ok(())
        }
        fn OnDeviceRemoved(&self, _id: &PCWSTR) -> Result<()> {
            Ok(())
        }
        fn OnDefaultDeviceChanged(&self, _flow: EDataFlow, role: ERole, _id: &PCWSTR) -> Result<()> {
            if role == eConsole {
                REBIND.store(true, std::sync::atomic::Ordering::Release);
                super::update(|_| {});
            }
            Ok(())
        }
        fn OnPropertyValueChanged(&self, _id: &PCWSTR, _key: &PROPERTYKEY) -> Result<()> {
            Ok(())
        }
    }

    /// A Bluetooth headset or speaker's name from its endpoints' ("Headphones (Buds T310)",
    /// "Headset (Buds T310 Hands-Free)"): one device, several endpoints.
    pub(super) fn bt_name(endpoint: &str) -> String {
        let n = endpoint.split_once('(').and_then(|(_, r)| r.rsplit_once(')')).map_or(endpoint, |(n, _)| n).trim();
        let n = n.split(" Hands-Free").next().unwrap_or(n).trim();
        // Windows numbers a device it has seen before: "2- Buds T310".
        match n.split_once("- ") {
            Some((k, rest)) if !k.is_empty() && k.bytes().all(|b| b.is_ascii_digit()) => rest.to_string(),
            _ => n.to_string(),
        }
    }

    /// The drivers behind the Bluetooth audio endpoints there are now, by device name (adds the
    /// hands-free one, whose path has no address).
    fn bt_endpoints() -> Vec<(String, IMMDevice)> {
        let mut out = Vec::new();
        let Some(en) = enumerator() else { return out };
        unsafe {
            let Ok(col) = en.EnumAudioEndpoints(eAll, DEVICE_STATE(DEVICE_STATE_ACTIVE.0 | DEVICE_STATE_UNPLUGGED.0)) else { return out };
            for d in (0..col.GetCount().unwrap_or(0)).filter_map(|i| col.Item(i).ok()) {
                let driver = (|| {
                    let p = d.Activate::<IDeviceTopology>(CLSCTX_ALL, None).ok()?.GetConnector(0).ok()?.GetDeviceIdConnectedTo().ok()?;
                    let id = p.to_string().ok();
                    CoTaskMemFree(Some(p.0 as _));
                    id.filter(|i| i.to_ascii_lowercase().contains(r"\\?\bth")).and_then(|i| en.GetDevice(&HSTRING::from(i)).ok())
                })();
                if let Some(driver) = driver {
                    out.push((bt_name(&name_of(&d)), driver));
                }
            }
        }
        out
    }

    /// The Bluetooth address in an audio driver's path ("…&0&880E859185CB_C00000000#…").
    pub(super) fn bt_address(path: &str) -> Option<u64> {
        path.split(['#', '&']).filter_map(|p| p.split_once('_')).map(|(a, _)| a).find(|a| a.len() == 12).and_then(|a| u64::from_str_radix(a, 16).ok())
    }

    /// The audio drivers of Bluetooth devices, by address. Also the ones not running: Windows may
    /// take a device's down while it's away (and its audio endpoints with it).
    fn bt_drivers() -> Vec<(u64, IMMDevice)> {
        use windows::Win32::Devices::DeviceAndDriverInstallation::*;
        const AUDIO: GUID = GUID::from_u128(0x6994ad04_93ef_11d0_a3cc_00a0c9223196); // KSCATEGORY_AUDIO
        let Some(en) = enumerator() else { return Vec::new() };
        unsafe {
            let mut n = 0u32;
            if CM_Get_Device_Interface_List_SizeW(&mut n, &AUDIO, PCWSTR::null(), CM_GET_DEVICE_INTERFACE_LIST_ALL_DEVICES) != CR_SUCCESS || n == 0 {
                return Vec::new();
            }
            let mut buf = vec![0u16; n as usize];
            if CM_Get_Device_Interface_ListW(&AUDIO, PCWSTR::null(), &mut buf, CM_GET_DEVICE_INTERFACE_LIST_ALL_DEVICES) != CR_SUCCESS {
                return Vec::new();
            }
            buf.split(|&c| c == 0)
                .map(String::from_utf16_lossy)
                .filter(|p| p.to_ascii_lowercase().contains("bthenum"))
                .filter_map(|p| Some((bt_address(&p)?, en.GetDevice(&HSTRING::from(format!("{{2}}.{p}"))).ok()?)))
                .collect()
        }
    }

    /// Every paired Bluetooth device, connected ones first. Worker threads.
    pub fn bt_devices() -> Vec<super::BtDev> {
        use super::super::notify::wait;
        use windows::Devices::Bluetooth::{BluetoothConnectionStatus, BluetoothDevice, BluetoothLEDevice};
        use windows::Devices::Enumeration::DeviceInformation;
        let drivers: Vec<u64> = bt_drivers().into_iter().map(|(a, _)| a).collect();
        let ids = |query: Result<HSTRING>| -> Vec<HSTRING> {
            let list = query.and_then(|q| DeviceInformation::FindAllAsyncAqsFilter(&q)).ok().and_then(|o| wait(&o, 5000));
            list.map(|l| (0..l.Size().unwrap_or(0)).filter_map(|i| l.GetAt(i).ok()?.Id().ok()).collect()).unwrap_or_default()
        };
        let mut out: Vec<super::BtDev> = Vec::new();
        let mut add = |name: Result<HSTRING>, address: Result<u64>, st: Result<BluetoothConnectionStatus>| {
            let (Ok(name), Ok(address)) = (name, address) else { return };
            let (name, on) = (name.to_string(), st.is_ok_and(|s| s == BluetoothConnectionStatus::Connected));
            // Earbuds are often there twice, as a classic and as a low-energy device.
            match out.iter_mut().find(|d| d.address == address || d.name == name) {
                Some(d) => d.on |= on && d.address == address,
                None => out.push(super::BtDev { audio: drivers.contains(&address), name, address, on }),
            }
        };
        for id in ids(BluetoothDevice::GetDeviceSelectorFromPairingState(true)) {
            if let Some(d) = BluetoothDevice::FromIdAsync(&id).ok().and_then(|o| wait(&o, 3000)) {
                add(d.Name(), d.BluetoothAddress(), d.ConnectionStatus());
            }
        }
        for id in ids(BluetoothLEDevice::GetDeviceSelectorFromPairingState(true)) {
            if let Some(d) = BluetoothLEDevice::FromIdAsync(&id).ok().and_then(|o| wait(&o, 3000)) {
                add(d.Name(), d.BluetoothAddress(), d.ConnectionStatus());
            }
        }
        out.sort_by_key(|d| (!d.on, !d.audio, d.name.to_lowercase()));
        // ponytail: sheets don't scroll (as in the Wi-Fi one); more than this is in Windows' page.
        out.truncate(7);
        out
    }

    /// Ask Windows to connect or disconnect one (what Settings' own button does). True = asked;
    /// it takes a few seconds. Worker threads.
    pub fn bt_connect(name: &str, address: u64, on: bool) -> bool {
        use windows::Win32::Media::KernelStreaming::{IKsControl, KSIDENTIFIER, KSIDENTIFIER_0, KSIDENTIFIER_0_0};
        // KSPROPSETID_BtAudio: ONESHOT_RECONNECT 0, ONESHOT_DISCONNECT 1; KSPROPERTY_TYPE_GET 1.
        let set = GUID::from_u128(0x7fa06c40_b8f6_4c7e_8556_e8c33a12e54d);
        let prop = KSIDENTIFIER { Anonymous: KSIDENTIFIER_0 { Anonymous: KSIDENTIFIER_0_0 { Set: set, Id: if on { 0 } else { 1 }, Flags: 1 } } };
        let ask = || {
            let by_address = bt_drivers().into_iter().filter(|(a, _)| *a == address).map(|(_, d)| d);
            let mut ok = false;
            for driver in by_address.chain(bt_endpoints().into_iter().filter(|(n, _)| n == name).map(|(_, d)| d)) {
                let mut n = 0u32;
                ok |= unsafe { driver.Activate::<IKsControl>(CLSCTX_ALL, None).and_then(|k| k.KsProperty(&prop, std::mem::size_of::<KSIDENTIFIER>() as u32, std::ptr::null_mut(), 0, &mut n)) }.is_ok();
            }
            ok
        };
        // Driver down: reaching the device (asking it what it offers) brings it up.
        ask() || on && bt_reach(address) && ask()
    }

    /// Ask the device itself, not Windows' memory of it, which services it has. False = no answer.
    fn bt_reach(address: u64) -> bool {
        use super::super::notify::wait;
        use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothDevice, BluetoothError};
        (|| {
            let d = wait(&BluetoothDevice::FromBluetoothAddressAsync(address).ok()?, 3000)?;
            let r = wait(&d.GetRfcommServicesWithCacheModeAsync(BluetoothCacheMode::Uncached).ok()?, 12_000)?;
            Some(r.Error().ok()? == BluetoothError::Success)
        })()
        .unwrap_or(false)
    }

    /// Keep the returned pair alive to keep receiving default-device changes.
    pub fn watch_defaults() -> Option<(IMMDeviceEnumerator, IMMNotificationClient)> {
        let en = enumerator()?;
        let cb: IMMNotificationClient = Notify.into();
        unsafe { en.RegisterEndpointNotificationCallback(&cb).ok()? };
        Some((en, cb))
    }

    #[implement(IAudioEndpointVolumeCallback)]
    struct Cb {
        capture: bool,
    }

    impl IAudioEndpointVolumeCallback_Impl for Cb_Impl {
        fn OnNotify(&self, p: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> Result<()> {
            if let Some(d) = unsafe { p.as_ref() } {
                let (v, m, cap) = (d.fMasterVolume, d.bMuted.as_bool(), self.capture);
                super::update(move |s| {
                    if cap {
                        s.mic_muted = m;
                    } else {
                        s.vol = v;
                        s.muted = m;
                    }
                });
            }
            Ok(())
        }
    }
}

// ───────────────────────────── glyphs ─────────────────────────────

fn wifi_glyph(s: &Status) -> &'static str {
    if s.wlan {
        match s.bars {
            0 | 1 => "\u{E872}",
            2 => "\u{E873}",
            3 => "\u{E874}",
            _ => "\u{E701}",
        }
    } else if s.online {
        "\u{E839}"
    } else {
        "\u{E701}"
    }
}
fn vol_glyph(s: &Status) -> &'static str {
    match s.vol {
        _ if s.muted => "\u{E74F}",
        v if v <= 0.001 => "\u{E992}",
        v if v < 0.34 => "\u{E993}",
        v if v < 0.67 => "\u{E994}",
        _ => "\u{E995}",
    }
}
fn set_glyph(b: &mut Button, g: &str) {
    if let Content::Glyph(l) = &mut b.content {
        if l.text() != g {
            l.set_text(g);
            b.set_rect(b.rect, b.radius);
        }
    }
}

fn clicked(b: &mut Button, ev: MouseEv) -> bool {
    b.mouse(ev) && matches!(ev.kind, MouseKind::Up(Btn::Left))
}

// ───────────────────────────── shared plugin state ─────────────────────────────

struct Shared {
    render: Option<audio::Endpoint>,
    capture: Option<audio::Endpoint>,
    status: Status,
    sheet: Weak<RefCell<TraySheet>>,
    wifi: Weak<RefCell<WifiSheet>>,
    sound: Weak<RefCell<SoundSheet>>,
    battery: Weak<RefCell<BatterySheet>>,
    hud: Rc<RefCell<Hud>>,
}
type SharedRc = Rc<RefCell<Shared>>;

fn nudge_volume(shared: &SharedRc, delta: f32) {
    let sh = shared.borrow();
    let Some(ep) = &sh.render else { return };
    let v = (ep.level() + delta).clamp(0.0, 1.0);
    ep.set_level(v);
    show_hud(shared, v, false);
}

fn show_hud(shared: &SharedRc, v: f32, muted: bool) {
    let sh = shared.borrow();
    sh.hud.borrow_mut().set(v, muted);
    let view: ViewRc = sh.hud.clone();
    island::show(Activity { key: "volume".into(), priority: 60, view, expanded: None, duration: Some(1.6), on_click: None });
}

fn open_sheet(shared: &SharedRc) {
    let sh2 = shared.clone();
    sheet::toggle(
        "tray",
        move || {
            read_camera();
            worker(read_radios);
            let s = Rc::new(RefCell::new(TraySheet::new(sh2.clone())));
            sh2.borrow_mut().sheet = Rc::downgrade(&s);
            s
        },
        Anchor::Tray,
        false,
    );
}

/// The Wi-Fi sheet; with `settings`, on the settings of the network you're on.
fn open_wifi(shared: &SharedRc, settings: bool) {
    let sh2 = shared.clone();
    sheet::toggle(
        "wifi",
        move || {
            wifi_scan();
            crate::win::set_timer(TIMER_WIFI, 10_000);
            let mut w = WifiSheet::new(sh2.clone());
            if let Some(i) = w.rows.iter().position(|r| settings && Some(&r.net.ssid) == w.connected().as_ref()) {
                w.toggle_row(i);
            }
            let s = Rc::new(RefCell::new(w));
            sh2.borrow_mut().wifi = Rc::downgrade(&s);
            s
        },
        Anchor::Tray,
        true, // typing a password needs keyboard focus
    );
}

fn open_sound(shared: &SharedRc) {
    let sh2 = shared.clone();
    sheet::toggle(
        "sound",
        move || {
            let s = Rc::new(RefCell::new(SoundSheet::new(sh2.clone())));
            sh2.borrow_mut().sound = Rc::downgrade(&s);
            s
        },
        Anchor::Tray,
        false,
    );
}

fn open_battery(shared: &SharedRc) {
    let sh2 = shared.clone();
    sheet::toggle(
        "battery",
        move || {
            read_battery();
            let s = Rc::new(RefCell::new(BatterySheet::new(sh2.clone())));
            sh2.borrow_mut().battery = Rc::downgrade(&s);
            s
        },
        Anchor::Tray,
        false,
    );
}

// ───────────────────────────── right-click options ─────────────────────────────

type Entry = (String, Rc<dyn Fn()>);

fn entry(text: impl Into<String>, f: impl Fn() + 'static) -> Entry {
    (text.into(), Rc::new(f))
}
/// Opens a Windows page (or app).
fn page(text: &str, uri: &'static str) -> Entry {
    entry(text, move || {
        crate::apps::launch(uri);
        sheet::close(Some("tray-menu")); // and the panel it's in: the page is elsewhere
    })
}
/// One of several choices, ticked when it's the current one.
fn choice(text: &str, on: bool, f: impl Fn() + 'static) -> Entry {
    entry(if on { format!("{text}  \u{2713}") } else { text.to_string() }, f)
}
/// An entry that opens another LumiBar sheet: after the menu has closed itself.
fn opens(text: &str, f: impl Fn() + Clone + 'static) -> Entry {
    let from = sheet::origin();
    entry(text, move || {
        let f = f.clone();
        crate::later(move || match from {
            Some(r) => sheet::within(r, f),
            None => f(),
        })
    })
}
fn open_menu(items: Vec<Entry>) {
    sheet::open("tray-menu", crate::ui::view(crate::dock::Menu::new(items)), Anchor::Tray, false);
}

/// The devices of one kind, the one in use ticked; picking one switches to it.
fn device_entries(capture: bool) -> Vec<Entry> {
    let (list, def) = audio::devices(capture);
    list.into_iter()
        .map(|(id, name)| {
            let on = def.as_deref() == Some(id.as_str());
            choice(&name, on, move || {
                audio::set_default(&id);
            })
        })
        .collect()
}

fn sound_menu(shared: &SharedRc) {
    let st = snapshot();
    let mut v = Vec::new();
    if shared.borrow().render.is_some() {
        let sh = shared.clone();
        v.push(entry(if st.muted { "Unmute" } else { "Mute" }, move || {
            if let Some(r) = &sh.borrow().render {
                r.set_mute(!st.muted);
            }
        }));
    }
    v.extend(device_entries(false));
    v.push(page("Sound settings", "ms-settings:sound"));
    open_menu(v);
}

fn mic_menu(shared: &SharedRc) {
    let st = snapshot();
    let mut v = Vec::new();
    if shared.borrow().capture.is_some() {
        let sh = shared.clone();
        v.push(entry(if st.mic_muted { "Unmute microphone" } else { "Mute microphone" }, move || {
            if let Some(c) = &sh.borrow().capture {
                c.set_mute(!st.mic_muted);
            }
        }));
    }
    v.extend(device_entries(true));
    v.push(page("Apps that can use it", "ms-settings:privacy-microphone"));
    v.push(page("Sound settings", "ms-settings:sound"));
    open_menu(v);
}

fn camera_menu() {
    open_menu(vec![page("Open Camera", "microsoft.windows.camera:"), page("Apps that can use it", "ms-settings:privacy-webcam"), page("Camera settings", "ms-settings:camera")]);
}

fn power_menu() {
    let now = power_mode();
    let mut v: Vec<Entry> = Vec::new();
    if now.is_some() {
        v.extend(MODE_NAMES.iter().enumerate().map(|(i, n)| {
            choice(n, now == Some(i), move || {
                set_power_mode(i);
            })
        }));
    }
    v.push(page("Power & battery settings", "ms-settings:batterysaver"));
    open_menu(v);
}

fn notif_menu() {
    let quiet = crate::theme::settings().quiet;
    open_menu(vec![
        opens("Show notifications", || super::notify::open_list(Anchor::Tray)),
        entry(if quiet { "Turn Quiet off" } else { "Quiet: hold notifications" }, move || crate::theme::update(move |s| s.quiet = !quiet)),
        page("Notification settings", "ms-settings:notifications"),
    ]);
}

fn settings_menu() {
    open_menu(vec![entry("LumiBar settings", || { event::action(Action::OpenSettings); sheet::close(Some("tray-menu")) }), entry("LumiBar guide", || { super::guide::open(); sheet::close(Some("tray-menu")) }), page("Windows settings", "ms-settings:"), entry("Restart LumiBar", || event::action(Action::Restart))]);
}

// ───────────────────────────── volume HUD (island) ─────────────────────────────

struct Hud {
    root: ContainerVisual,
    glyph: Label,
    track: Fill,
    fill: Fill,
    level: Spring,
}

impl Hud {
    fn new() -> Hud {
        let p = palette();
        let root = container();
        let glyph = Label::new("\u{E995}", Font::icon(15.0), p.text, 100.0);
        let track = Fill::new(p.inner_hover);
        let fill = Fill::new(p.text);
        add(&root, &glyph.visual);
        add(&root, &track.visual);
        add(&root, &fill.visual);
        let h = Hud { root, glyph, track, fill, level: Spring::new(0.0, motion::SNAPPY) };
        h.layout();
        h
    }
    fn set(&mut self, v: f32, muted: bool) {
        let st = Status { vol: v, muted, ..Default::default() };
        self.glyph.set_text(vol_glyph(&st));
        self.level.set(if muted { 0.0 } else { v as f64 });
    }
    fn layout(&self) {
        let (w, h) = self.size();
        self.glyph.pos(0.0, (h - self.glyph.h) / 2.0);
        let x = self.glyph.w + s(10.0);
        let th = s(5.0);
        let tw = w - x;
        self.track.frame(x, (h - th) / 2.0, tw, th, th / 2.0);
        self.fill.frame(x, (h - th) / 2.0, (tw * self.level.f()).max(th), th, th / 2.0);
    }
}

impl View for Hud {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (s(150.0), island::content_height())
    }
    fn tick(&mut self, dt: f64) -> bool {
        let m = self.level.step(dt);
        self.layout();
        m
    }
    fn theme_changed(&mut self) {
        let p = palette();
        self.glyph.set_color(p.text);
        self.track.set_color(p.inner_hover);
        self.fill.set_color(p.text);
    }
}

// ───────────────────────────── dock cluster ─────────────────────────────

struct Cluster {
    root: ContainerVisual,
    wifi: Button,
    vol: Button,
    bat: Button,
    batt: BatteryIcon,
    bell: Button,
    has_battery: bool,
    shared: SharedRc,
    /// Index of the glyph under the pointer (for the hover hint).
    hover: Option<usize>,
}

impl Cluster {
    fn new(shared: SharedRc) -> Cluster {
        let root = container();
        let mk = |g: &str| {
            let b = Button::glyph(g, 15.0);
            add(&root, &b.root);
            b
        };
        let (wifi, vol, mut bat, bell) = (mk("\u{E701}"), mk("\u{E995}"), mk("\u{E83F}"), mk("\u{EA8F}"));
        // The battery is drawn, not a font glyph: its level glides instead of stepping.
        set_glyph(&mut bat, "");
        let batt = BatteryIcon::new();
        add(&bat.root, &batt.root);
        let mut c = Cluster { root, wifi, vol, bat, batt, bell, has_battery: false, shared, hover: None };
        let st = c.shared.borrow().status.clone();
        c.apply(&st);
        c
    }
    fn bw() -> f32 {
        s(32.0)
    }
    fn apply(&mut self, st: &Status) {
        set_glyph(&mut self.wifi, wifi_glyph(st));
        self.wifi.theme_changed();
        set_glyph(&mut self.vol, vol_glyph(st));
        self.has_battery = st.battery.is_some();
        if let Some((pct, ch, _)) = st.battery {
            self.batt.set(pct, ch);
        }
        self.bat.root.visible(self.has_battery);
        let (bw, h) = (Self::bw() as f64, island::content_height() as f64);
        let mut row: Vec<&mut Button> = vec![&mut self.wifi, &mut self.vol];
        if self.has_battery {
            row.push(&mut self.bat);
        }
        row.push(&mut self.bell);
        for (i, b) in row.into_iter().enumerate() {
            b.set_rect(Rect::new(i as f64 * bw, 0.0, bw, h), (bw.min(h) / 2.0) as f32);
        }
        self.batt.place((bw / 2.0) as f32, (h / 2.0) as f32);
        motion::request_frame();
    }
}

impl View for Cluster {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        let n = if self.has_battery { 4.0 } else { 3.0 };
        (Self::bw() * n, island::content_height())
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let (w, h) = self.size();
        let inside = ev.kind != MouseKind::Leave && ev.x >= 0.0 && ev.y >= -s(6.0) && ev.x < w && ev.y < h + s(6.0);
        let n_glyphs = if self.has_battery { 4 } else { 3 };
        self.hover = inside.then(|| ((ev.x / Self::bw()).max(0.0) as usize).min(n_glyphs - 1));
        // Every glyph opens its own LumiBar sheet, and its options on right-click; the bell opens
        // quick settings either way.
        let wf = clicked(&mut self.wifi, ev);
        let v = clicked(&mut self.vol, ev);
        let b = self.has_battery && clicked(&mut self.bat, ev);
        let n = clicked(&mut self.bell, ev);
        match ev.kind {
            MouseKind::Wheel(d) if inside => nudge_volume(&self.shared, d * 0.02),
            MouseKind::Up(Btn::Left) if wf => open_wifi(&self.shared, false),
            MouseKind::Up(Btn::Left) if v => open_sound(&self.shared),
            MouseKind::Up(Btn::Left) if b => open_battery(&self.shared),
            MouseKind::Up(Btn::Left) if n => open_sheet(&self.shared),
            MouseKind::Up(Btn::Right) if self.hover == Some(0) => open_wifi(&self.shared, true),
            MouseKind::Up(Btn::Right) if self.hover == Some(1) => sound_menu(&self.shared),
            MouseKind::Up(Btn::Right) if self.has_battery && self.hover == Some(2) => power_menu(),
            MouseKind::Up(Btn::Right) if inside => open_sheet(&self.shared),
            _ => {}
        }
        crate::win::set_hand_cursor(inside);
        inside
    }
    fn tick(&mut self, dt: f64) -> bool {
        self.wifi.tick(dt) | self.vol.tick(dt) | self.bat.tick(dt) | self.bell.tick(dt) | self.batt.tick(dt)
    }
    fn tip(&self) -> Option<(String, f32)> {
        let i = self.hover?;
        let st = &self.shared.borrow().status;
        // Glyph order: Wi-Fi, volume, [battery], bell.
        let kind = if !self.has_battery && i >= 2 { 3 } else { i };
        let text = match kind {
            0 => match st.wifi_on {
                Some(false) => "Wi-Fi off".to_string(),
                _ if st.wlan && !st.ssid.is_empty() => format!("{} \u{00B7} {}", st.ssid, if st.online { "Connected" } else { "No internet" }),
                _ if st.online => "Ethernet \u{00B7} Connected".to_string(),
                _ => "Not connected".to_string(),
            },
            1 => {
                let level = if st.muted { "Muted".to_string() } else { format!("{}%", (st.vol * 100.0).round() as i32) };
                if st.out_name.is_empty() { level } else { format!("{} \u{00B7} {level}", st.out_name) }
            }
            2 => st.battery.map(|(p, c, t)| battery_text(p, c, t)).unwrap_or_default(),
            _ => "Quick settings & calendar".to_string(),
        };
        Some((text, (i as f32 + 0.5) * Self::bw()))
    }
    fn theme_changed(&mut self) {
        self.wifi.theme_changed();
        self.vol.theme_changed();
        self.bat.theme_changed();
        self.bell.theme_changed();
        self.batt.theme_changed();
    }
}

// ───────────────────────────── quick tile ─────────────────────────────

const TILE_SUB: Font = Font::text(11.0).wrapped();

/// One line of a tile's subtitle (px).
fn tile_line() -> f32 {
    measure("Ag", &TILE_SUB, 1000.0).1
}

struct Tile {
    root: ContainerVisual,
    bg: Fill,
    glyph: Label,
    label: Label,
    sub: Label,
    /// The full subtitle (`sub` may show it shortened).
    text: String,
    rect: Rect,
    hover: Spring,
    press: Spring,
    act: Spring,
    inside: bool,
    down: bool,
}

impl Tile {
    fn new(parent: &ContainerVisual, glyph: &str, label: &str) -> Tile {
        let p = palette();
        let root = container();
        let bg = Fill::new(p.inner);
        let glyph = Label::new(glyph, Font::icon(17.0), p.text, 100.0);
        let label = Label::new(label, Font::semibold(12.5), p.text, 200.0);
        let sub = Label::new("", TILE_SUB, p.subtext, 200.0);
        for v in [&bg.visual, &glyph.visual, &label.visual, &sub.visual] {
            add(&root, v);
        }
        add(parent, &root);
        Tile {
            root,
            bg,
            glyph,
            label,
            sub,
            text: String::new(),
            rect: Rect::default(),
            hover: Spring::new(0.0, motion::SNAPPY),
            press: Spring::new(1.0, motion::PRESS),
            act: Spring::new(0.0, motion::SMOOTH),
            inside: false,
            down: false,
        }
    }
    fn place(&mut self, r: Rect) {
        self.rect = r;
        let (w, h) = (r.w as f32, r.h as f32);
        self.root.frame(r.x as f32, r.y as f32, w, h);
        self.bg.frame(0.0, 0.0, w, h, s(16.0));
        let (pad, vpad) = (s(12.0), s(9.0));
        self.glyph.pos(pad, vpad);
        self.sub.set_max_w(w - pad * 2.0);
        if self.sub.h > tile_line() * 1.5 {
            // A long subtitle (a Wi-Fi name) takes two lines: the name moves up beside the glyph.
            let gx = pad + self.glyph.w + s(6.0);
            self.label.set_max_w(w - pad - gx);
            self.label.pos(gx, vpad + (self.glyph.h - self.label.h) / 2.0);
        } else {
            self.label.set_max_w(w - pad * 2.0);
            self.label.pos(pad, h - vpad - self.sub.h - self.label.h);
        }
        self.sub.pos(pad, h - vpad - self.sub.h);
        self.paint();
    }
    fn set(&mut self, active: bool, sub: &str) {
        self.act.set(if active { 1.0 } else { 0.0 });
        if sub != self.text {
            self.text = sub.to_string();
            self.sub.set_text(sub);
            // Two lines at most; only a name longer than that ends in an ellipsis.
            let mut t: Vec<char> = sub.chars().collect();
            while self.sub.h > tile_line() * 2.5 && t.len() > 1 {
                t.pop();
                self.sub.set_text(&format!("{}\u{2026}", t.iter().collect::<String>().trim_end()));
            }
            if self.rect.w > 0.0 {
                self.place(self.rect);
            }
        }
        self.paint();
    }
    fn paint(&mut self) {
        let p = palette();
        let a = self.act.get().clamp(0.0, 1.0);
        self.bg.set_color(mix(mix(p.inner, p.inner_hover, self.hover.get()), p.accent, a));
        // Text snaps at the midpoint: color-animating text would redraw surfaces every frame.
        let on = a > 0.5;
        let fg = if on { p.on_accent } else { p.text };
        self.glyph.set_color(fg);
        self.label.set_color(fg);
        self.sub.set_color(if on { with_alpha(p.on_accent, 0.75) } else { p.subtext });
        let sc = self.press.f();
        self.root.scale_about(sc, self.rect.w as f32 / 2.0, self.rect.h as f32 / 2.0);
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let inside = ev.kind != MouseKind::Leave && self.rect.contains(ev.x as f64, ev.y as f64);
        if inside != self.inside {
            self.inside = inside;
            self.hover.set(inside as i32 as f64);
        }
        match ev.kind {
            MouseKind::Down(Btn::Left) if inside => {
                self.down = true;
                self.press.set_with(0.93, motion::PRESS);
                false
            }
            MouseKind::Up(Btn::Left) if self.down => {
                self.down = false;
                self.press.set_with(1.0, motion::BOUNCY);
                inside
            }
            MouseKind::Leave if self.down => {
                self.down = false;
                self.press.set_with(1.0, motion::BOUNCY);
                false
            }
            _ => false,
        }
    }
    fn tick(&mut self, dt: f64) -> bool {
        let m = self.hover.step(dt) | self.press.step(dt) | self.act.step(dt);
        if m {
            self.paint();
        }
        m
    }
}

// ───────────────────────────── tray sheet ─────────────────────────────

const T_WIFI: usize = 0;
const T_BT: usize = 1;
const T_MIC: usize = 2;
const T_CAM: usize = 3;
const T_NOTIF: usize = 4;
const T_SETTINGS: usize = 5;

struct TraySheet {
    root: ContainerVisual,
    shared: SharedRc,
    tiles: Vec<Tile>,
    mute: Button,
    slider: Slider,
    /// "Sign in" on the Wi-Fi tile while a captive portal is in the way.
    signin: Button,
    battery: Label,
    /// Top of the battery row (the calendar follows).
    rows_y: f32,
    cal: Calendar,
    quit: Button,
    w: f32,
    h: f32,
}

impl TraySheet {
    fn new(shared: SharedRc) -> TraySheet {
        let p = palette();
        let root = container();
        let w = s(380.0);
        let pad = s(16.0);
        let gap = s(8.0);
        let inner = w - pad * 2.0;

        let mut tiles = Vec::new();
        for (g, l) in [("\u{E701}", "Wi-Fi"), ("\u{E702}", "Bluetooth"), ("\u{E720}", "Microphone"), ("\u{E714}", "Camera"), ("\u{EA8F}", "Notifications"), ("\u{E713}", "Settings")] {
            tiles.push(Tile::new(&root, g, l));
        }
        let tw = (inner - gap * 2.0) / 3.0;
        let th = s(72.0);
        for (i, t) in tiles.iter_mut().enumerate() {
            let (c, r) = ((i % 3) as f32, (i / 3) as f32);
            t.place(Rect::new((pad + c * (tw + gap)) as f64, (pad + r * (th + gap)) as f64, tw as f64, th as f64));
        }
        let mut y = pad + th * 2.0 + gap + s(10.0);

        // Volume row.
        let mut mute = Button::glyph("\u{E995}", 16.0);
        let bsz = s(36.0);
        mute.set_rect(Rect::new(pad as f64, y as f64, bsz as f64, bsz as f64), bsz / 2.0);
        add(&root, &mute.root);
        let mut slider = Slider::new(0.0, None);
        let sx = pad + bsz + s(10.0);
        let sh = s(16.0);
        slider.set_rect(Rect::new(sx as f64, (y + (bsz - sh) / 2.0) as f64, (w - pad - sx) as f64, sh as f64));
        add(&root, &slider.root);
        y += bsz + s(8.0);

        let mut signin = Button::text("Sign in", Font::semibold(11.5));
        signin.solid = true;
        add(&root, &signin.root);
        let lw = match &signin.content {
            Content::Text(l) | Content::Glyph(l) => l.w,
        };
        let (bw, bh) = (lw + s(18.0), s(24.0));
        signin.set_rect(Rect::new((pad + tw - s(8.0) - bw) as f64, (pad + s(8.0)) as f64, bw as f64, bh as f64), bh / 2.0);

        // (The earbuds' battery is on the Bluetooth tile.)
        let battery = Label::new("", Font::text(12.5), p.subtext, inner);
        add(&root, &battery.visual);
        let cal = Calendar::new(w);
        add(&root, &cal.root());
        // Quit shares the battery row (right side) instead of taking a row of its own.
        let mut quit = Button::text("Quit LumiBar", Font::text(12.0));
        add(&root, &quit.root);
        let (qw, qh) = (s(104.0), s(26.0));
        quit.set_rect(Rect::new((w - pad - qw) as f64, (y - s(4.0)) as f64, qw as f64, qh as f64), qh / 2.0);

        let mut sheet = TraySheet { root, shared, tiles, mute, slider, signin, battery, rows_y: y, cal, quit, w, h: 0.0 };
        let st = sheet.shared.borrow().status.clone();
        sheet.apply(&st);
        sheet
    }

    fn apply(&mut self, st: &Status) {
        let wifi_sub = match st.wifi_on {
            Some(false) => "Off".to_string(),
            _ if st.wlan && !st.ssid.is_empty() => st.ssid.clone(),
            _ if st.online => "Ethernet".to_string(),
            None => "Unavailable".to_string(),
            _ => "Not connected".to_string(),
        };
        self.tiles[T_WIFI].set(st.wifi_on.unwrap_or(st.wlan), &wifi_sub);
        let bt_sub = match (st.bt_on, st.buds.as_deref().and_then(|b| b.first())) {
            (Some(true), Some((_, pct))) => format!("Buds {pct}%"),
            (Some(true), None) => "On".into(),
            (Some(false), _) => "Off".into(),
            (None, _) => "Unavailable".into(),
        };
        self.tiles[T_BT].set(st.bt_on == Some(true), &bt_sub);
        self.tiles[T_MIC].set(st.has_mic && !st.mic_muted, if !st.has_mic { "No device" } else if st.mic_muted { "Muted" } else { "On" });
        self.tiles[T_CAM].set(st.camera, if st.camera { "In use" } else { "Off" });
        let n = super::notify::unread();
        self.tiles[T_NOTIF].set(n > 0, &if n > 0 { format!("{n} new") } else { "Caught up".to_string() });
        self.tiles[T_SETTINGS].set(false, "LumiBar");
        set_glyph(&mut self.mute, vol_glyph(st));
        // No output device: mute would be a no-op.
        self.mute.enabled = self.shared.borrow().render.is_some();
        self.mute.theme_changed();
        self.slider.set_value(if st.muted { 0.0 } else { st.vol as f64 });
        if let Some((pct, ch, secs)) = st.battery {
            let mut t = format!("Battery {pct}%");
            if ch {
                t.push_str(if pct >= 100 { " \u{00B7} Fully charged" } else { " \u{00B7} Charging" });
            } else if let Some(sec) = secs {
                t.push_str(&format!(" \u{00B7} {} h {:02} min left", sec / 3600, (sec % 3600) / 60));
            }
            self.battery.set_text(&t);
        }
        self.signin.root.visible(st.portal.is_some());
        let (x, y) = (s(20.0), self.rows_y);
        self.battery.visual.visible(st.battery.is_some());
        if st.battery.is_some() {
            self.battery.pos(x, y);
        }
        // Always there (Quit shares it), so nothing below moves.
        self.cal.at = (0.0, y + s(26.0));
        self.cal.root().pos(0.0, self.cal.at.1);
        self.h = self.cal.at.1 + self.cal.size().1;
        motion::request_frame();
    }

    /// Right-click: the options of what's under the pointer, next to it.
    fn options(&self, x: f64, y: f64) {
        let tile = self.tiles.iter().position(|t| t.rect.contains(x, y));
        let row = |v: Option<Rect>| v.is_some_and(|r| r.contains(x, y));
        let wide = |y0: f32, h: f32| Rect::new(0.0, y0 as f64, self.w as f64, h as f64);
        let has = |b: bool, r: Rect| b.then_some(r);
        let st = snapshot();
        let bat_h = if st.battery.is_some() { s(26.0) } else { 0.0 };
        match tile {
            Some(i) => sheet::within(self.tiles[i].rect, || match i {
                T_WIFI => open_wifi(&self.shared, true),
                T_BT => open_bt(&self.shared),
                T_MIC => mic_menu(&self.shared),
                T_CAM => camera_menu(),
                T_NOTIF => notif_menu(),
                _ => settings_menu(),
            }),
            _ if row(Some(wide(self.mute.rect.y as f32, self.mute.rect.h as f32))) => sheet::within(self.mute.rect, || sound_menu(&self.shared)),
            _ if row(has(st.battery.is_some(), wide(self.rows_y, bat_h))) => sheet::within(Rect::new(0.0, self.rows_y as f64, s(160.0) as f64, bat_h as f64), power_menu),
            _ => {}
        }
    }

    fn tile_action(&mut self, i: usize) {
        // Each tile opens its own card next to it (the switches are in there); this panel stays.
        sheet::within(self.tiles[i].rect, || match i {
            T_WIFI => open_wifi(&self.shared, false),
            T_BT => open_bt(&self.shared),
            T_MIC => open_sound(&self.shared),
            T_CAM => camera_menu(),
            T_NOTIF => super::notify::open_list(Anchor::Tray),
            T_SETTINGS => {
                sheet::close(Some("tray"));
                event::action(Action::OpenSettings);
            }
            _ => {}
        })
    }
}

impl View for TraySheet {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        if matches!(ev.kind, MouseKind::Up(Btn::Right)) {
            self.options(ev.x as f64, ev.y as f64);
            return true;
        }
        // The button sits on the Wi-Fi tile: it wins over the tile's toggle.
        let sign = self.shared.borrow().status.portal.is_some() && clicked(&mut self.signin, ev);
        let mut fire = None;
        for (i, t) in self.tiles.iter_mut().enumerate() {
            if t.mouse(ev) {
                fire = Some(i);
            }
        }
        if sign {
            sheet::close(Some("tray"));
            let _ = board_sign_in();
        } else if let Some(i) = fire {
            self.tile_action(i);
        }
        if clicked(&mut self.mute, ev) {
            let st = snapshot();
            if let Some(r) = &self.shared.borrow().render {
                r.set_mute(!st.muted);
            }
        }
        if let Some(v) = self.slider.mouse(ev) {
            if let Some(r) = &self.shared.borrow().render {
                r.set_level(v as f32);
            }
        }
        self.cal.mouse(ev.local(self.cal.at.0, self.cal.at.1));
        if clicked(&mut self.quit, ev) {
            event::action(Action::Quit);
        }
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        let mut m = false;
        for t in &mut self.tiles {
            m |= t.tick(dt);
        }
        m |= self.mute.tick(dt);
        m |= self.slider.tick(dt);
        m |= self.signin.tick(dt);
        m |= self.cal.tick(dt);
        m |= self.quit.tick(dt);
        m
    }
    fn theme_changed(&mut self) {
        for t in &mut self.tiles {
            t.paint();
        }
        self.mute.theme_changed();
        self.slider.theme_changed();
        self.signin.theme_changed();
        self.battery.set_color(palette().subtext);
        self.cal.theme_changed();
        self.quit.theme_changed();
    }
}

// ───────────────────────────── sheet building blocks ─────────────────────────────

fn sheet_w() -> f32 {
    s(360.0)
}

fn heading(parent: &ContainerVisual, text: &str, font: Font, color: windows::UI::Color) -> Label {
    let l = Label::new(text, font, color, sheet_w());
    add(parent, &l.visual);
    l
}

fn link(parent: &ContainerVisual, text: &str) -> Button {
    let b = Button::text(text, Font::text(12.5));
    add(parent, &b.root);
    b
}

/// Size a text button to its label at (x, y); returns its width.
fn place_text_button(b: &mut Button, x: f32, y: f32) -> f32 {
    let lw = match &b.content {
        Content::Text(l) | Content::Glyph(l) => l.w,
    };
    let (w, h) = (lw + s(26.0), s(32.0));
    b.set_rect(Rect::new(x as f64, y as f64, w as f64, h as f64), h / 2.0);
    w
}

fn set_button_text(b: &mut Button, t: &str) {
    if let Content::Text(l) = &mut b.content {
        l.set_text(t);
    }
}

fn fmt_secs(sec: u32) -> String {
    let (h, m) = (sec / 3600, (sec % 3600) / 60);
    if h > 0 { format!("{h} h {m:02} min") } else { format!("{m} min") }
}

fn battery_text(pct: u8, charging: bool, secs: Option<u32>) -> String {
    match (charging, secs) {
        (true, _) if pct >= 100 => format!("{pct}% \u{00B7} Fully charged"),
        (true, _) => format!("{pct}% \u{00B7} Charging"),
        (false, Some(t)) => format!("{pct}% \u{00B7} {} left", fmt_secs(t)),
        (false, None) => format!("{pct}% \u{00B7} On battery"),
    }
}

/// iOS-style switch: the knob slides and the track fills with the accent on a spring.
struct Switch {
    root: ContainerVisual,
    track: Fill,
    knob: Fill,
    rect: Rect,
    on: bool,
    t: Spring,
    down: bool,
}

impl Switch {
    fn new(parent: &ContainerVisual, on: bool) -> Switch {
        let p = palette();
        let root = container();
        let track = Fill::new(p.inner_hover);
        let knob = Fill::new(rgba(255, 255, 255, 255));
        add(&root, &track.visual);
        add(&root, &knob.visual);
        add(parent, &root);
        Switch { root, track, knob, rect: Rect::default(), on, t: Spring::new(on as i32 as f64, motion::SNAPPY), down: false }
    }
    fn place(&mut self, x: f32, y: f32) {
        self.rect = Rect::new(x as f64, y as f64, s(42.0) as f64, s(24.0) as f64);
        self.root.frame(x, y, s(42.0), s(24.0));
        self.paint();
    }
    fn set(&mut self, on: bool) {
        if on != self.on {
            self.on = on;
            self.t.set(on as i32 as f64);
        }
    }
    fn paint(&mut self) {
        let p = palette();
        let t = self.t.value.clamp(0.0, 1.0);
        let (w, h) = (self.rect.w as f32, self.rect.h as f32);
        self.track.set_color(mix(p.inner_hover, p.accent, t));
        self.track.frame(0.0, 0.0, w, h, h / 2.0);
        let k = h - s(6.0);
        self.knob.frame(s(3.0) + (w - k - s(6.0)) * t as f32, s(3.0), k, k, k / 2.0);
    }
    /// True when toggled by this event.
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let inside = self.rect.inflate(4.0, 4.0).contains(ev.x as f64, ev.y as f64);
        match ev.kind {
            MouseKind::Down(Btn::Left) if inside => {
                self.down = true;
                false
            }
            MouseKind::Up(Btn::Left) if self.down => {
                self.down = false;
                if inside {
                    self.set(!self.on);
                }
                inside
            }
            MouseKind::Leave => {
                self.down = false;
                false
            }
            _ => false,
        }
    }
    fn tick(&mut self, dt: f64) -> bool {
        let m = self.t.step(dt);
        if m {
            self.paint();
        }
        m
    }
}

/// A list row (network, audio device…): hover glow, press compress, staggered entrance,
/// and an optional "selected" fill for expanded rows. Only the top `base_h` is clickable.
struct Row {
    root: ContainerVisual,
    bg: Fill,
    glyph: Label,
    title: Label,
    sub: Label,
    trail: Label,
    rect: Rect,
    hover: Spring,
    press: Spring,
    appear: Spring,
    sel: Spring,
    delay: f64,
    inside: bool,
    down: bool,
}

impl Row {
    fn base_h() -> f32 {
        s(52.0)
    }
    fn new(parent: &ContainerVisual, glyph: &str, title: &str, sub: &str, trail: &str, delay: f64) -> Row {
        let p = palette();
        let root = container();
        let bg = Fill::new(windows::UI::Color::default());
        let glyph = Label::new(glyph, Font::icon(16.0), p.text, 60.0);
        let title = Label::new(title, Font::semibold(13.0), p.text, sheet_w());
        let sub = Label::new(sub, Font::text(11.5), p.subtext, sheet_w());
        let trail = Label::new(trail, Font::icon(13.0), p.subtext, 60.0);
        for v in [&bg.visual, &glyph.visual, &title.visual, &sub.visual, &trail.visual] {
            add(&root, v);
        }
        root.opacity(0.0);
        add(parent, &root);
        let mut appear = Spring::new(0.0, motion::SMOOTH);
        if delay <= 0.0 {
            appear.set(1.0);
        }
        Row { root, bg, glyph, title, sub, trail, rect: Rect::default(), hover: Spring::new(0.0, motion::SNAPPY), press: Spring::new(1.0, motion::PRESS), appear, sel: Spring::new(0.0, motion::SMOOTH), delay, inside: false, down: false }
    }
    fn set_text(&mut self, glyph: &str, title: &str, sub: &str, trail: &str) {
        self.glyph.set_text(glyph);
        self.title.set_text(title);
        self.sub.set_text(sub);
        self.trail.set_text(trail);
        self.place(self.rect);
    }
    fn place(&mut self, r: Rect) {
        self.rect = r;
        let (w, h) = (r.w as f32, r.h as f32);
        self.bg.frame(0.0, 0.0, w, h, s(14.0));
        let bh = Self::base_h();
        self.glyph.pos(s(14.0), (bh - self.glyph.h) / 2.0);
        self.trail.pos(w - s(16.0) - self.trail.w, (bh - self.trail.h) / 2.0);
        let tx = s(46.0);
        let maxw = (w - tx - s(24.0) - self.trail.w).max(s(40.0));
        self.title.set_max_w(maxw);
        self.sub.set_max_w(maxw);
        let has_sub = !self.sub.text().is_empty();
        let th = self.title.h + if has_sub { self.sub.h + s(1.0) } else { 0.0 };
        let ty = (bh - th) / 2.0;
        self.title.pos(tx, ty);
        self.sub.pos(tx, ty + self.title.h + s(1.0));
        self.paint();
    }
    fn paint(&mut self) {
        let p = palette();
        let hv = with_alpha(p.inner_hover, self.hover.get() * p.inner_hover.A as f64 / 255.0);
        self.bg.set_color(mix(hv, p.inner, self.sel.get().clamp(0.0, 1.0)));
        let a = self.appear.f().clamp(0.0, 1.0);
        self.root.frame(self.rect.x as f32, self.rect.y as f32 + (1.0 - a) * s(10.0), self.rect.w as f32, self.rect.h as f32);
        self.root.opacity(a);
        self.root.scale_about(self.press.f(), self.rect.w as f32 / 2.0, Self::base_h() / 2.0);
    }
    /// True on click (release over the row's top area after a press there).
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let top = Rect::new(self.rect.x, self.rect.y, self.rect.w, Self::base_h() as f64);
        let inside = ev.kind != MouseKind::Leave && top.contains(ev.x as f64, ev.y as f64);
        if inside != self.inside {
            self.inside = inside;
            self.hover.set(inside as i32 as f64);
        }
        match ev.kind {
            MouseKind::Down(Btn::Left) if inside => {
                self.down = true;
                self.press.set_with(0.97, motion::PRESS);
                false
            }
            MouseKind::Up(Btn::Left) if self.down => {
                self.down = false;
                self.press.set_with(1.0, motion::BOUNCY);
                inside
            }
            MouseKind::Leave if self.down => {
                self.down = false;
                self.press.set_with(1.0, motion::BOUNCY);
                false
            }
            _ => false,
        }
    }
    fn tick(&mut self, dt: f64) -> bool {
        if self.delay > 0.0 {
            self.delay -= dt;
            if self.delay <= 0.0 {
                self.appear.set(1.0);
            }
            return true;
        }
        let m = self.hover.step(dt) | self.press.step(dt) | self.appear.step(dt) | self.sel.step(dt);
        if m {
            self.paint();
        }
        m
    }
    fn theme_changed(&mut self) {
        let p = palette();
        self.glyph.set_color(p.text);
        self.title.set_color(p.text);
        self.sub.set_color(p.subtext);
        self.trail.set_color(p.subtext);
        self.paint();
    }
}

/// Three pulsing dots, animated entirely by the compositor (zero CPU on our side).
fn spinner() -> ContainerVisual {
    use windows::Foundation::TimeSpan;
    use windows::UI::Composition::AnimationIterationBehavior;
    let root = container();
    let d = s(5.0);
    for i in 0..3 {
        let f = Fill::new(palette().text);
        f.frame(i as f32 * s(8.0), 0.0, d, d, d / 2.0);
        if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
            let _ = a.InsertKeyFrame(0.0, 0.25);
            let _ = a.InsertKeyFrame(0.5, 1.0);
            let _ = a.InsertKeyFrame(1.0, 0.25);
            let _ = a.SetDuration(TimeSpan { Duration: 9_000_000 });
            let _ = a.SetIterationBehavior(AnimationIterationBehavior::Forever);
            let _ = a.SetDelayTime(TimeSpan { Duration: i as i64 * 1_500_000 });
            let _ = f.visual.StartAnimation(&HSTRING::from("Opacity"), &a);
        }
        add(&root, &f.visual);
    }
    root
}

// ───────────────────────────── Wi-Fi ─────────────────────────────

#[derive(Clone, Debug, Default, PartialEq)]
struct Net {
    ssid: String,
    bars: u8,
    secured: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
enum Conn {
    #[default]
    Idle,
    Connecting(String),
    NeedPassword(String),
    Done(String, &'static str),
}

#[derive(Clone, Debug, Default)]
struct WifiData {
    ver: u64,
    nets: Vec<Net>,
    scanning: bool,
    denied: bool,
    no_adapter: bool,
    conn: Conn,
}

static WIFI: LazyLock<Mutex<WifiData>> = LazyLock::new(|| Mutex::new(WifiData::default()));

fn wifi_set(f: impl FnOnce(&mut WifiData)) {
    {
        let mut w = WIFI.lock().unwrap();
        f(&mut w);
        w.ver += 1;
    }
    event::run_on_ui(|| {});
}

/// Worker-thread only (blocks on WinRT async).
fn wifi_adapter() -> Option<windows::Devices::WiFi::WiFiAdapter> {
    use super::notify::wait;
    use windows::Devices::WiFi::{WiFiAccessStatus, WiFiAdapter};
    let access = wait(&WiFiAdapter::RequestAccessAsync().ok()?, 5000)?;
    if access != WiFiAccessStatus::Allowed {
        // Windows 11 gates Wi-Fi scanning behind location access.
        wifi_set(|w| w.denied = true);
        return None;
    }
    let list = wait(&WiFiAdapter::FindAllAdaptersAsync().ok()?, 5000)?;
    if list.Size().unwrap_or(0) == 0 {
        wifi_set(|w| w.no_adapter = true);
        return None;
    }
    list.GetAt(0).ok()
}

fn wifi_networks(a: &windows::Devices::WiFi::WiFiAdapter) -> Vec<Net> {
    use windows::Networking::Connectivity::NetworkAuthenticationType;
    let mut out: Vec<Net> = Vec::new();
    let Ok(list) = a.NetworkReport().and_then(|r| r.AvailableNetworks()) else { return out };
    for i in 0..list.Size().unwrap_or(0) {
        let Ok(n) = list.GetAt(i) else { continue };
        let ssid = n.Ssid().map(|h| h.to_string()).unwrap_or_default();
        if ssid.is_empty() {
            continue;
        }
        let bars = n.SignalBars().unwrap_or(0);
        let auth = n.SecuritySettings().and_then(|s| s.NetworkAuthenticationType()).unwrap_or(NetworkAuthenticationType::None);
        let secured = !(auth == NetworkAuthenticationType::Open80211 || auth == NetworkAuthenticationType::None);
        match out.iter_mut().find(|o| o.ssid == ssid) {
            Some(o) => o.bars = o.bars.max(bars),
            None => out.push(Net { ssid, bars, secured }),
        }
    }
    out.sort_by(|a, b| b.bars.cmp(&a.bars));
    out
}

fn wifi_scan() {
    worker(|| {
        wifi_set(|w| w.scanning = true);
        let nets = wifi_adapter().map(|a| {
            let _ = a.ScanAsync().map(|o| wait_action(&o, 10_000));
            wifi_networks(&a)
        });
        wifi_set(|w| {
            w.scanning = false;
            if let Some(n) = nets {
                w.nets = n;
                w.denied = false;
                w.no_adapter = false;
            }
        });
    });
}

fn wifi_connect(ssid: String, password: Option<String>) {
    use windows::Devices::WiFi::{WiFiConnectionStatus, WiFiReconnectionKind};
    worker(move || {
        wifi_set(|w| w.conn = Conn::Connecting(ssid.clone()));
        let status = (|| {
            let a = wifi_adapter()?;
            let find = |a: &windows::Devices::WiFi::WiFiAdapter| {
                let list = a.NetworkReport().ok()?.AvailableNetworks().ok()?;
                (0..list.Size().unwrap_or(0)).filter_map(|i| list.GetAt(i).ok()).find(|n| n.Ssid().map(|h| h.to_string() == ssid).unwrap_or(false))
            };
            let net = match find(&a) {
                Some(n) => n,
                None => {
                    let _ = a.ScanAsync().map(|o| wait_action(&o, 10_000));
                    find(&a)?
                }
            };
            let r = match &password {
                Some(p) => {
                    let c = windows::Security::Credentials::PasswordCredential::new().ok()?;
                    c.SetPassword(&HSTRING::from(p.as_str())).ok()?;
                    super::notify::wait(&a.ConnectWithPasswordCredentialAsync(&net, WiFiReconnectionKind::Automatic, &c).ok()?, 30_000)?
                }
                None => super::notify::wait(&a.ConnectAsync(&net, WiFiReconnectionKind::Automatic).ok()?, 30_000)?,
            };
            r.ConnectionStatus().ok()
        })();
        let conn = match status {
            Some(WiFiConnectionStatus::Success) => Conn::Done(ssid.clone(), "Connected"),
            Some(WiFiConnectionStatus::InvalidCredential) if password.is_none() => Conn::NeedPassword(ssid.clone()),
            Some(WiFiConnectionStatus::InvalidCredential) => Conn::Done(ssid.clone(), "Wrong password"),
            _ => Conn::Done(ssid.clone(), "Couldn't connect"),
        };
        wifi_set(|w| w.conn = conn);
        read_network();
    });
}

fn wifi_disconnect() {
    worker(|| {
        if let Some(a) = wifi_adapter() {
            let _ = a.Disconnect();
        }
        wifi_set(|w| w.conn = Conn::Idle);
        read_network();
    });
}

fn bars_glyph(bars: u8) -> &'static str {
    match bars {
        0 | 1 => "\u{E872}",
        2 => "\u{E873}",
        3 => "\u{E874}",
        _ => "\u{E701}",
    }
}

struct WRow {
    row: Row,
    net: Net,
    ex: Spring,
}

struct WifiSheet {
    root: ContainerVisual,
    rows_host: ContainerVisual,
    shared: SharedRc,
    title: Label,
    switch: Switch,
    msg: Label,
    rows: Vec<WRow>,
    leaving: Vec<Row>,
    expanded: Option<String>,
    pw: String,
    want_pw: bool,
    pw_bg: Fill,
    pw_label: Label,
    act: Button,
    /// On the network you're on: the power mode it puts back each time you join it.
    modes_h: Label,
    modes: Option<ModePicker>,
    status: Label,
    spin: Option<ContainerVisual>,
    signin: Button,
    more: Button,
    data: WifiData,
    ver: u64,
    h: Spring,
    w: f32,
}

impl WifiSheet {
    fn new(shared: SharedRc) -> WifiSheet {
        let p = palette();
        let root = container();
        let title = heading(&root, "Wi-Fi", Font::semibold(15.0), p.text);
        let on = shared.borrow().status.wifi_on != Some(false);
        let switch = Switch::new(&root, on);
        let msg = heading(&root, "", Font::text(12.5), p.subtext);
        let rows_host = container();
        add(&root, &rows_host);
        let pw_bg = Fill::new(p.inner_hover);
        add(&root, &pw_bg.visual);
        let pw_label = heading(&root, "Password", Font::text(13.0), p.subtext);
        let mut act = Button::text("Connect", Font::semibold(12.5));
        act.solid = true;
        add(&root, &act.root);
        let modes_h = heading(&root, "POWER MODE ON THIS WI-FI", Font::semibold(11.5), p.subtext);
        let modes = power_mode().map(|m| {
            let here = shared.borrow().status.ssid.clone();
            let saved = crate::theme::settings().places.iter().find(|x| x.ssid == here).and_then(|x| x.power);
            ModePicker::new(&root, saved.unwrap_or(m).min(2))
        });
        let status = heading(&root, "", Font::text(12.0), p.subtext);
        let mut signin = Button::text("Sign in", Font::semibold(12.5));
        signin.solid = true;
        add(&root, &signin.root);
        let more = link(&root, "More Wi-Fi settings");
        let mut sheet = WifiSheet {
            root,
            rows_host,
            shared,
            title,
            switch,
            msg,
            rows: Vec::new(),
            leaving: Vec::new(),
            expanded: None,
            pw: String::new(),
            want_pw: false,
            pw_bg,
            pw_label,
            act,
            modes_h,
            modes,
            status,
            spin: None,
            signin,
            more,
            data: WifiData::default(),
            ver: u64::MAX,
            h: Spring::px(s(200.0) as f64, motion::MORPH),
            w: sheet_w(),
        };
        sheet.sync();
        let h = sheet.layout();
        sheet.h.snap(h as f64);
        sheet
    }

    fn connected(&self) -> Option<String> {
        let st = &self.shared.borrow().status;
        (st.wlan && !st.ssid.is_empty()).then(|| st.ssid.clone())
    }

    fn show_pw(&self, n: &Net) -> bool {
        n.secured && self.connected().as_ref() != Some(&n.ssid) && self.expanded.as_deref() == Some(n.ssid.as_str()) && (self.want_pw || !self.pw.is_empty())
    }

    /// Pull the latest scan/connection data and reconcile rows.
    fn sync(&mut self) {
        let d = WIFI.lock().unwrap().clone();
        if d.ver == self.ver {
            return;
        }
        self.ver = d.ver;
        let connected = self.connected();
        let mut nets = d.nets.clone();
        if let Some(c) = &connected {
            if !nets.iter().any(|n| &n.ssid == c) {
                let bars = self.shared.borrow().status.bars;
                nets.insert(0, Net { ssid: c.clone(), bars, secured: true });
            }
        }
        nets.sort_by_key(|n| (Some(&n.ssid) != connected.as_ref(), std::cmp::Reverse(n.bars)));
        // ponytail: sheets don't scroll, so only the strongest few are listed (a busy block can
        // see 30+ networks and the sheet would run off the screen); add scrolling if it matters.
        nets.truncate(7);
        let mut old = std::mem::take(&mut self.rows);
        for (i, n) in nets.into_iter().enumerate() {
            let is_conn = Some(&n.ssid) == connected.as_ref();
            let sub = match (is_conn, n.secured) {
                (true, true) => "Connected, secured",
                (true, false) => "Connected",
                (false, true) => "Secured",
                (false, false) => "Open",
            };
            // The network you're on opens its settings.
            let trail = if is_conn { "\u{E713}" } else if n.secured { "\u{E72E}" } else { "" };
            match old.iter().position(|r| r.net.ssid == n.ssid) {
                Some(pos) => {
                    let mut r = old.remove(pos);
                    r.row.set_text(bars_glyph(n.bars), &n.ssid, sub, trail);
                    r.net = n;
                    self.rows.push(r);
                }
                None => {
                    let row = Row::new(&self.rows_host, bars_glyph(n.bars), &n.ssid, sub, trail, i as f64 * 0.025);
                    self.rows.push(WRow { row, net: n, ex: Spring::new(0.0, motion::SMOOTH) });
                }
            }
        }
        for mut r in old {
            r.row.appear.set(0.0);
            self.leaving.push(r.row);
        }
        // Connection progress for the expanded network.
        let exp = self.expanded.clone().unwrap_or_default();
        let signs_in = connected.as_deref().filter(|c| *c == exp).and_then(super::portal::user).map(|_| "Signs in by itself");
        let text = match &d.conn {
            Conn::Connecting(s) if *s == exp => "Connecting",
            Conn::NeedPassword(s) if *s == exp => {
                self.want_pw = true;
                "Enter the network password"
            }
            Conn::Done(s, m) if *s == exp && signs_in.is_none() => m,
            _ => signs_in.unwrap_or(""),
        };
        self.status.set_text(text);
        let connecting = matches!(&d.conn, Conn::Connecting(s) if *s == exp);
        match (connecting, &self.spin) {
            (true, None) => {
                let sp = spinner();
                add(&self.root, &sp);
                self.spin = Some(sp);
            }
            (false, Some(sp)) => {
                remove(&self.root, sp);
                self.spin = None;
            }
            _ => {}
        }
        self.data = d;
        motion::request_frame();
    }

    /// Positions everything; returns the content height.
    fn layout(&mut self) -> f32 {
        let pad = s(16.0);
        let w = self.w;
        let inner = w - pad * 2.0;
        let mut y = pad;
        self.title.pos(pad + s(4.0), y + (s(28.0) - self.title.h) / 2.0);
        self.switch.place(w - pad - s(42.0), y + s(2.0));
        self.switch.root.opacity(if self.shared.borrow().status.wifi_on.is_some() { 1.0 } else { 0.35 });
        y += s(42.0);
        let on = self.shared.borrow().status.wifi_on != Some(false);
        let msg = if !on {
            "Wi-Fi is turned off"
        } else if self.data.denied {
            "Allow location access so LumiBar can list networks"
        } else if self.data.no_adapter {
            "No Wi-Fi adapter found"
        } else if self.rows.is_empty() {
            "Looking for networks\u{2026}"
        } else {
            ""
        };
        let portal = on && msg.is_empty() && self.shared.borrow().status.portal.is_some();
        let msg = if portal { "This network needs sign-in" } else { msg };
        if self.msg.text() != msg {
            self.msg.set_text(msg);
        }
        self.signin.root.visible(portal);
        if portal {
            let bw = place_text_button(&mut self.signin, 0.0, y);
            place_text_button(&mut self.signin, w - pad - bw, y);
            self.msg.pos(pad + s(4.0), y + (s(32.0) - self.msg.h) / 2.0);
            y += s(42.0);
        } else if !msg.is_empty() {
            self.msg.pos(pad + s(4.0), y);
            y += self.msg.h + s(12.0);
        }
        self.rows_host.visible(on);
        let connected = self.connected();
        let mut ctl: Option<(f32, f32, bool, bool)> = None; // (y0, opacity, show_pw, is_connected)
        if on {
            for i in 0..self.rows.len() {
                let n = self.rows[i].net.clone();
                let is_conn = Some(&n.ssid) == connected.as_ref();
                let spw = self.show_pw(&n);
                let modes = is_conn && self.modes.is_some();
                let extra = if modes { s(116.0) } else if spw { s(96.0) } else { s(50.0) };
                let ex = self.rows[i].ex.f().clamp(0.0, 1.0);
                let h = Row::base_h() + extra * ex;
                let r = &mut self.rows[i];
                r.row.place(Rect::new(pad as f64, y as f64, inner as f64, h as f64));
                if self.expanded.as_deref() == Some(n.ssid.as_str()) {
                    ctl = Some((y + Row::base_h(), ex, spw, is_conn));
                }
                y += h + s(4.0);
            }
        }
        for r in &mut self.leaving {
            let rr = r.rect;
            r.place(rr);
        }
        // Expanded-row controls.
        match ctl {
            Some((y0, o, spw, is_conn)) => {
                let mut cy = y0;
                self.modes_h.visual.opacity(if is_conn && self.modes.is_some() { o } else { 0.0 });
                if let Some(k) = &mut self.modes {
                    k.root.opacity(if is_conn { o } else { 0.0 });
                    if is_conn {
                        self.modes_h.pos(pad + s(16.0), cy);
                        k.place(pad + s(12.0), cy + s(20.0), inner - s(24.0));
                        cy += s(20.0) + ModePicker::height() + s(8.0);
                    } else {
                        k.rect = Rect::default();
                    }
                }
                self.pw_bg.visual.opacity(if spw { o } else { 0.0 });
                self.pw_label.visual.opacity(if spw { o } else { 0.0 });
                if spw {
                    let fh = s(36.0);
                    self.pw_bg.frame(pad + s(12.0), cy, inner - s(24.0), fh, s(10.0));
                    let p = palette();
                    self.pw_label.set_max_w(inner - s(48.0)); // a long password stays inside the field
                    if self.pw.is_empty() {
                        self.pw_label.set_text("Password");
                        self.pw_label.set_color(p.subtext);
                    } else {
                        self.pw_label.set_text(&"\u{2022}".repeat(self.pw.chars().count()));
                        self.pw_label.set_color(p.text);
                    }
                    self.pw_label.pos(pad + s(24.0), cy + (fh - self.pw_label.h) / 2.0);
                    cy += fh + s(8.0);
                }
                set_button_text(&mut self.act, if is_conn { "Disconnect" } else { "Connect" });
                let bw = match &self.act.content {
                    Content::Text(l) | Content::Glyph(l) => l.w,
                } + s(28.0);
                self.act.set_rect(Rect::new((pad + inner - s(12.0) - bw) as f64, cy as f64, bw as f64, s(34.0) as f64), s(17.0));
                self.act.root.opacity(o);
                self.status.pos(pad + s(16.0), cy + (s(34.0) - self.status.h) / 2.0);
                self.status.visual.opacity(o);
                if let Some(sp) = &self.spin {
                    sp.pos(pad + s(16.0) + self.status.w + s(8.0), cy + s(15.0));
                }
            }
            None => {
                self.modes_h.visual.opacity(0.0);
                if let Some(k) = &mut self.modes {
                    k.root.opacity(0.0);
                    k.rect = Rect::default(); // nothing to click
                }
                self.pw_bg.visual.opacity(0.0);
                self.pw_label.visual.opacity(0.0);
                self.status.visual.opacity(0.0);
                self.act.root.opacity(0.0);
                self.act.set_rect(Rect::new(-10_000.0, 0.0, 1.0, 1.0), 0.0);
            }
        }
        y += s(4.0);
        place_text_button(&mut self.more, pad, y);
        y + s(32.0) + pad
    }

    fn toggle_row(&mut self, i: usize) {
        let ssid = self.rows[i].net.ssid.clone();
        let collapse = self.expanded.as_deref() == Some(ssid.as_str());
        for r in &mut self.rows {
            r.ex.set(0.0);
            r.row.sel.set(0.0);
        }
        self.pw.clear();
        self.want_pw = false;
        self.status.set_text("");
        // A finished attempt's "Wrong password" / "Couldn't connect" must not come back the next
        // time this network is expanded (it outlives the sheet in WIFI).
        wifi_set(|w| {
            if matches!(w.conn, Conn::Done(..) | Conn::NeedPassword(_)) {
                w.conn = Conn::Idle;
            }
        });
        if collapse {
            self.expanded = None;
        } else {
            self.expanded = Some(ssid);
            self.rows[i].ex.set(1.0);
            self.rows[i].row.sel.set(1.0);
        }
    }

    fn act(&mut self) {
        let Some(ssid) = self.expanded.clone() else { return };
        if self.connected().as_deref() == Some(ssid.as_str()) {
            wifi_disconnect();
        } else {
            let pw = (!self.pw.is_empty()).then(|| self.pw.clone());
            wifi_connect(ssid, pw);
        }
    }
}

impl View for WifiSheet {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h.f())
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        // No Wi-Fi radio (status None): the switch can't do anything, so it's dimmed and inert.
        let has_radio = self.shared.borrow().status.wifi_on.is_some();
        if has_radio && self.switch.mouse(ev) {
            let on = self.switch.on;
            update(|s| s.wifi_on = Some(on));
            set_radio(RadioKind::WiFi, on);
            if on {
                wifi_scan();
            }
        }
        if let Some(i) = self.modes.as_mut().and_then(|k| k.mouse(ev)).filter(|&i| set_power_mode(i)) {
            if let (Some(k), Some(ssid)) = (&mut self.modes, self.shared.borrow().status.wlan.then(|| self.shared.borrow().status.ssid.clone())) {
                k.set(i);
                super::places::remember_power(&ssid, i);
            }
            return true;
        }
        if self.expanded.is_some() && clicked(&mut self.act, ev) {
            self.act();
            return true;
        }
        if self.shared.borrow().status.portal.is_some() && clicked(&mut self.signin, ev) {
            sheet::close(Some("wifi"));
            let _ = board_sign_in(); // the saved sign-in when there is one, else the browser
            return true;
        }
        if clicked(&mut self.more, ev) {
            crate::apps::launch(if self.data.denied { "ms-settings:privacy-location" } else { "ms-settings:network-wifi" });
            sheet::close(Some("wifi"));
            return true;
        }
        let mut hit = None;
        for (i, r) in self.rows.iter_mut().enumerate() {
            if r.row.mouse(ev) {
                hit = Some(i);
            }
        }
        if let Some(i) = hit {
            self.toggle_row(i);
        }
        true
    }
    fn char(&mut self, ch: char) -> bool {
        let Some(ssid) = self.expanded.clone() else { return false };
        let Some(n) = self.rows.iter().find(|r| r.net.ssid == ssid).map(|r| r.net.clone()) else { return false };
        match ch {
            '\r' => self.act(),
            '\u{8}' => {
                self.pw.pop();
            }
            c if !c.is_control() && n.secured && self.pw.chars().count() < 63 => {
                self.pw.push(c);
            }
            _ => return false,
        }
        motion::request_frame();
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        self.sync();
        let mut m = self.switch.tick(dt) | self.act.tick(dt) | self.signin.tick(dt) | self.more.tick(dt) | self.modes.as_mut().is_some_and(|k| k.tick(dt));
        for r in &mut self.rows {
            m |= r.row.tick(dt) | r.ex.step(dt);
        }
        let host = self.rows_host.clone();
        self.leaving.retain_mut(|r| {
            let alive = r.tick(dt) || r.appear.value > 0.02;
            if !alive {
                remove(&host, &r.root);
            }
            m |= alive;
            alive
        });
        let h = self.layout();
        self.h.set(h as f64);
        m |= self.h.step(dt);
        m
    }
    fn theme_changed(&mut self) {
        let p = palette();
        self.title.set_color(p.text);
        self.msg.set_color(p.subtext);
        self.status.set_color(p.subtext);
        self.pw_bg.set_color(p.inner_hover);
        for r in &mut self.rows {
            r.row.theme_changed();
        }
        self.act.theme_changed();
        self.modes_h.set_color(p.subtext);
        if let Some(k) = &mut self.modes {
            k.theme_changed();
        }
        self.signin.theme_changed();
        self.more.theme_changed();
        self.switch.paint();
    }
}

// ───────────────────────────── Bluetooth ─────────────────────────────

/// Re-read the devices while the Bluetooth sheet is open.
const TIMER_BT: usize = 0x7EAB;
/// Preview (posted via WM_APP+4): open the Bluetooth sheet.
pub const TIMER_PREVIEW_BT: usize = 0x7EAC;

/// A paired Bluetooth device.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BtDev {
    name: String,
    address: u64,
    on: bool,
    /// A headset or speaker: LumiBar can connect it and send sound to it. (Mice, keyboards and
    /// phones connect from their own side.)
    audio: bool,
}

#[derive(Clone, Debug, Default)]
struct BtData {
    ver: u64,
    devs: Vec<BtDev>,
    loaded: bool,
    /// Being connected or disconnected.
    busy: Option<u64>,
}

static BT: LazyLock<Mutex<BtData>> = LazyLock::new(|| Mutex::new(BtData::default()));

fn bt_set(f: impl FnOnce(&mut BtData)) {
    {
        let mut b = BT.lock().unwrap();
        f(&mut b);
        b.ver += 1;
    }
    event::run_on_ui(|| {});
}

fn bt_scan() {
    worker(|| {
        let devs = audio::bt_devices();
        bt_set(|b| {
            b.devs = devs;
            b.loaded = true;
        });
    });
}

/// Connect or disconnect a headset or speaker, and say how it went.
fn bt_switch(d: BtDev) {
    use super::notify::{toast, transient, Icon, GREEN, ORANGE};
    if BT.lock().unwrap().busy.is_some() {
        return;
    }
    bt_set(|b| b.busy = Some(d.address));
    worker(move || {
        let on = !d.on;
        let asked = audio::bt_connect(&d.name, d.address, on);
        // It takes a few seconds.
        let t = std::time::Instant::now();
        let mut devs = audio::bt_devices();
        let there = |v: &[BtDev]| v.iter().any(|x| x.address == d.address && x.on == on);
        while asked && !there(&devs) && t.elapsed().as_secs() < 12 {
            std::thread::sleep(std::time::Duration::from_millis(500));
            devs = audio::bt_devices();
        }
        let done = there(&devs);
        bt_set(|b| {
            b.devs = devs;
            b.busy = None;
        });
        event::run_on_ui(move || {
            let (title, sub) = match (done, on) {
                (true, true) => (d.name, "Connected"),
                (true, false) => (d.name, "Disconnected"),
                (false, true) => (format!("Couldn't connect {}", d.name), "Is it on and close by? Click for settings"),
                (false, false) => (format!("Couldn't disconnect {}", d.name), "Click for Bluetooth settings"),
            };
            let click: Option<Rc<dyn Fn()>> = (!done).then(|| Rc::new(|| { crate::apps::launch("ms-settings:bluetooth"); }) as _);
            transient("bluetooth", 60, if done { 3.0 } else { 6.0 }, toast(Icon::Glyph("\u{E702}", if done { GREEN } else { ORANGE }), &title, sub), click);
        });
        read_buds();
    });
}

fn open_bt(shared: &SharedRc) {
    let sh2 = shared.clone();
    sheet::toggle(
        "bt",
        move || {
            bt_scan();
            crate::win::set_timer(TIMER_BT, 5_000);
            crate::ui::view(BtSheet::new(sh2))
        },
        Anchor::Tray,
        false,
    );
}

/// What a device's row says under its name.
fn bt_line(d: &BtDev, busy: bool, battery: Option<u8>, playing: bool) -> String {
    if busy {
        return if d.on { "Disconnecting\u{2026}" } else { "Connecting\u{2026}" }.into();
    }
    if !d.on {
        return "Not connected".into();
    }
    let mut t = String::from(if playing { "Playing sound" } else { "Connected" });
    if let Some(p) = battery {
        t += &format!(" \u{00B7} {p}%");
    }
    t
}

/// Bluetooth on/off, every paired device (click one to connect it or send sound to it), adding a
/// device, and sending or receiving files.
struct BtSheet {
    root: ContainerVisual,
    shared: SharedRc,
    title: Label,
    switch: Switch,
    msg: Label,
    rows: Vec<(Row, BtDev, Spring)>,
    expanded: Option<u64>,
    /// The expanded device's buttons.
    connect: Button,
    play: Button,
    /// Add a device, Send a file, Receive a file, More Bluetooth settings.
    links: Vec<Button>,
    /// Name of the sound output in use.
    output: String,
    seen: (u64, Status),
    h: Spring,
    w: f32,
}

impl BtSheet {
    fn new(shared: SharedRc) -> BtSheet {
        let p = palette();
        let root = container();
        let title = heading(&root, "Bluetooth", Font::semibold(15.0), p.text);
        let st = shared.borrow().status.clone();
        let switch = Switch::new(&root, st.bt_on == Some(true));
        let msg = heading(&root, "", Font::text(12.5), p.subtext);
        let button = |t: &str| {
            let b = Button::text(t, Font::semibold(12.5));
            add(&root, &b.root);
            b
        };
        let (mut connect, play) = (button("Connect"), button("Play sound here"));
        connect.solid = true;
        let links = ["Add a device", "Send a file", "Receive a file", "More Bluetooth settings"].map(|t| link(&root, t)).into();
        let mut v = BtSheet { root, shared, title, switch, msg, rows: Vec::new(), expanded: None, connect, play, links, output: String::new(), seen: (u64::MAX, st), h: Spring::px(s(200.0) as f64, motion::MORPH), w: sheet_w() };
        v.sync();
        let h = v.layout();
        v.h.snap(h as f64);
        v
    }

    fn sync(&mut self) {
        let d = BT.lock().unwrap().clone();
        let st = self.shared.borrow().status.clone();
        if self.seen == (d.ver, st.clone()) {
            return;
        }
        self.switch.set(st.bt_on == Some(true));
        self.output = audio::bt_name(&audio::default_name(false));
        let mut old = std::mem::take(&mut self.rows);
        for (i, dev) in d.devs.iter().enumerate() {
            let pct = st.buds.iter().flatten().find(|(n, _)| n.contains(&dev.name) || dev.name.contains(n.as_str())).map(|b| b.1);
            let sub = bt_line(dev, d.busy == Some(dev.address), pct, dev.on && dev.audio && dev.name == self.output);
            let glyph = if dev.audio { "\u{E7F6}" } else { "\u{E702}" };
            let (mut row, ex) = match old.iter().position(|r| r.1.address == dev.address) {
                Some(k) => {
                    let (r, _, ex) = old.remove(k);
                    (r, ex)
                }
                None => (Row::new(&self.root, glyph, &dev.name, &sub, "", i as f64 * 0.025), Spring::new(0.0, motion::SMOOTH)),
            };
            row.set_text(glyph, &dev.name, &sub, if dev.on { CHECK } else { "" });
            self.rows.push((row, dev.clone(), ex));
        }
        for (r, ..) in old {
            remove(&self.root, &r.root);
        }
        self.seen = (d.ver, st);
        motion::request_frame();
    }

    /// Positions everything; returns the content height.
    fn layout(&mut self) -> f32 {
        let pad = s(16.0);
        let inner = self.w - pad * 2.0;
        let mut y = pad;
        self.title.pos(pad + s(4.0), y + (s(28.0) - self.title.h) / 2.0);
        self.switch.place(self.w - pad - s(42.0), y + s(2.0));
        let on = self.seen.1.bt_on;
        self.switch.root.opacity(if on.is_some() { 1.0 } else { 0.35 });
        y += s(42.0);
        let (loaded, busy) = {
            let b = BT.lock().unwrap();
            (b.loaded, b.busy.is_some())
        };
        let msg = match on {
            None => "This PC has no Bluetooth",
            Some(false) => "Bluetooth is turned off",
            _ if !self.rows.is_empty() => "",
            _ if loaded => "No paired devices yet",
            _ => "Looking for your devices\u{2026}",
        };
        if self.msg.text() != msg {
            self.msg.set_text(msg);
        }
        if !msg.is_empty() {
            self.msg.pos(pad + s(4.0), y);
            y += self.msg.h + s(12.0);
        }
        let on = on == Some(true);
        let away = Rect::new(-10_000.0, 0.0, 1.0, 1.0);
        let mut open = false;
        for (row, dev, ex) in &mut self.rows {
            row.root.visible(on);
            if !on {
                row.place(away);
                continue;
            }
            let o = ex.f().clamp(0.0, 1.0);
            let h = Row::base_h() + s(46.0) * o;
            row.place(Rect::new(pad as f64, y as f64, inner as f64, h as f64));
            if self.expanded == Some(dev.address) {
                open = true;
                let by = y + Row::base_h();
                set_button_text(&mut self.connect, if dev.on { "Disconnect" } else { "Connect" });
                self.connect.enabled = !busy;
                let cw = place_text_button(&mut self.connect, 0.0, by);
                let cx = pad + inner - s(12.0) - cw;
                place_text_button(&mut self.connect, cx, by);
                let playable = dev.on && dev.name != self.output;
                if playable {
                    let pw = place_text_button(&mut self.play, 0.0, by);
                    place_text_button(&mut self.play, cx - s(6.0) - pw, by);
                } else {
                    self.play.set_rect(away, 0.0);
                }
                self.connect.root.opacity(o);
                self.play.root.opacity(if playable { o } else { 0.0 });
            }
            y += h + s(4.0);
        }
        if !open {
            for b in [&mut self.connect, &mut self.play] {
                b.root.opacity(0.0);
                b.set_rect(away, 0.0);
            }
        }
        // Pairing and files need Bluetooth on; Windows' settings page is always there.
        y += s(4.0);
        let mut x = pad;
        for b in &mut self.links[..3] {
            b.root.visible(on);
            if on {
                x += place_text_button(b, x, y);
            } else {
                b.set_rect(away, 0.0);
            }
        }
        if on {
            y += s(34.0);
        }
        place_text_button(&mut self.links[3], pad, y);
        y + s(32.0) + pad
    }
}

impl View for BtSheet {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h.f())
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        if self.seen.1.bt_on.is_some() && self.switch.mouse(ev) {
            let on = self.switch.on;
            update(|s| s.bt_on = Some(on));
            set_radio(RadioKind::Bluetooth, on);
        }
        let dev = self.rows.iter().map(|r| &r.1).find(|d| self.expanded == Some(d.address)).cloned();
        if let Some(d) = dev {
            if clicked(&mut self.connect, ev) && self.connect.enabled {
                bt_switch(d);
                return true;
            }
            if clicked(&mut self.play, ev) {
                let (outs, _) = audio::devices(false);
                // "Headphones (…)" plays music in stereo; "Headset (… Hands-Free)" is for calls.
                let mine = || outs.iter().filter(|(_, n)| audio::bt_name(n) == d.name);
                if let Some((id, _)) = mine().find(|(_, n)| !n.contains("Hands-Free")).or_else(|| mine().next()) {
                    audio::set_default(id);
                    self.seen.0 = u64::MAX; // say so
                }
                return true;
            }
        }
        match self.links.iter_mut().map(|b| clicked(b, ev)).collect::<Vec<_>>().iter().position(|&c| c) {
            Some(0) => _ = crate::apps::launch("DevicePairingWizard.exe"),
            Some(1) => _ = crate::apps::launch_with("fsquirt.exe", "-send"),
            Some(2) => _ = crate::apps::launch_with("fsquirt.exe", "-receive"),
            Some(_) => _ = crate::apps::launch("ms-settings:bluetooth"),
            None => {
                let mut hit = None;
                for (row, d, _) in &mut self.rows {
                    if row.mouse(ev) && d.audio {
                        hit = Some(d.address);
                    }
                }
                if let Some(a) = hit {
                    self.expanded = (self.expanded != Some(a)).then_some(a);
                    for (row, d, ex) in &mut self.rows {
                        let open = if self.expanded == Some(d.address) { 1.0 } else { 0.0 };
                        ex.set(open);
                        row.sel.set(open);
                    }
                    motion::request_frame();
                }
                return true;
            }
        }
        sheet::close(Some("bt"));
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        self.sync();
        let mut m = self.switch.tick(dt) | self.connect.tick(dt) | self.play.tick(dt);
        for b in &mut self.links {
            m |= b.tick(dt);
        }
        for (row, _, ex) in &mut self.rows {
            m |= row.tick(dt) | ex.step(dt);
        }
        let h = self.layout();
        self.h.set(h as f64);
        m | self.h.step(dt)
    }
    fn theme_changed(&mut self) {
        let p = palette();
        self.title.set_color(p.text);
        self.msg.set_color(p.subtext);
        self.switch.paint();
        for (row, ..) in &mut self.rows {
            row.theme_changed();
        }
        for b in self.links.iter_mut().chain([&mut self.connect, &mut self.play]) {
            b.theme_changed();
        }
    }
}

// ───────────────────────────── Sound ─────────────────────────────

const CHECK: &str = "\u{E73E}";

struct SoundSheet {
    root: ContainerVisual,
    shared: SharedRc,
    labels: Vec<Label>,
    mute: Button,
    slider: Slider,
    outs: Vec<(Row, String)>,
    mic: Row,
    ins: Vec<(Row, String)>,
    more: Button,
    w: f32,
    h: f32,
}

impl SoundSheet {
    fn new(shared: SharedRc) -> SoundSheet {
        let p = palette();
        let root = container();
        let w = sheet_w();
        let pad = s(16.0);
        let inner = w - pad * 2.0;
        let mut labels = Vec::new();
        let mut y = pad;
        let t = heading(&root, "Sound", Font::semibold(15.0), p.text);
        t.pos(pad + s(4.0), y + (s(28.0) - t.h) / 2.0);
        labels.push(t);
        y += s(42.0);
        let section = |root: &ContainerVisual, labels: &mut Vec<Label>, text: &str, y: &mut f32| {
            let l = heading(root, text, Font::semibold(11.5), p.subtext);
            l.pos(pad + s(6.0), *y);
            *y += l.h + s(8.0);
            labels.push(l);
        };
        section(&root, &mut labels, "OUTPUT", &mut y);
        let mut mute = Button::glyph("\u{E995}", 16.0);
        let bsz = s(36.0);
        mute.set_rect(Rect::new(pad as f64, y as f64, bsz as f64, bsz as f64), bsz / 2.0);
        add(&root, &mute.root);
        let mut slider = Slider::new(0.0, None);
        let sx = pad + bsz + s(10.0);
        slider.set_rect(Rect::new(sx as f64, (y + (bsz - s(16.0)) / 2.0) as f64, (w - pad - sx) as f64, s(16.0) as f64));
        add(&root, &slider.root);
        y += bsz + s(10.0);
        let mut k = 0.0;
        let rows = |root: &ContainerVisual, capture: bool, y: &mut f32, k: &mut f64| {
            let (list, def) = audio::devices(capture);
            let glyph = if capture { "\u{E720}" } else { "\u{E7F5}" };
            list.into_iter()
                .map(|(id, name)| {
                    let mut r = Row::new(root, glyph, &name, "", if def.as_deref() == Some(id.as_str()) { CHECK } else { "" }, *k);
                    *k += 0.025;
                    r.place(Rect::new(pad as f64, *y as f64, inner as f64, Row::base_h() as f64));
                    *y += Row::base_h() + s(4.0);
                    (r, id)
                })
                .collect::<Vec<_>>()
        };
        let outs = rows(&root, false, &mut y, &mut k);
        y += s(10.0);
        section(&root, &mut labels, "INPUT", &mut y);
        let mut mic = Row::new(&root, "\u{E720}", "Microphone", "", "", k);
        mic.place(Rect::new(pad as f64, y as f64, inner as f64, Row::base_h() as f64));
        y += Row::base_h() + s(4.0);
        let ins = rows(&root, true, &mut y, &mut k);
        y += s(6.0);
        let mut more = link(&root, "Sound settings");
        place_text_button(&mut more, pad, y);
        let h = y + s(32.0) + pad;
        let mut sheet = SoundSheet { root, shared, labels, mute, slider, outs, mic, ins, more, w, h };
        let st = sheet.shared.borrow().status.clone();
        sheet.apply(&st);
        sheet
    }

    fn apply(&mut self, st: &Status) {
        set_glyph(&mut self.mute, vol_glyph(st));
        // No output device: mute would be a no-op.
        self.mute.enabled = self.shared.borrow().render.is_some();
        self.mute.theme_changed();
        self.slider.set_value(if st.muted { 0.0 } else { st.vol as f64 });
        let (g, sub) = if !st.has_mic {
            ("\u{E720}", "No microphone")
        } else if st.mic_muted {
            ("\u{EC54}", "Muted \u{00B7} click to unmute")
        } else {
            ("\u{E720}", "On \u{00B7} click to mute")
        };
        self.mic.set_text(g, "Microphone", sub, "");
        // The headset's output rows show its battery.
        let buds = st.buds.clone().unwrap_or_default();
        for (r, _) in self.outs.iter_mut() {
            let title = r.title.text().to_string();
            let sub = buds.iter().find(|(n, _)| title.contains(n.as_str())).map(|(_, pct)| format!("Battery {pct}%")).unwrap_or_default();
            if r.sub.text() != sub {
                let (g, tr) = (r.glyph.text().to_string(), r.trail.text().to_string());
                r.set_text(&g, &title, &sub, &tr);
            }
        }
        motion::request_frame();
    }

    /// Default device changed: move the checkmarks.
    fn refresh_marks(&mut self) {
        for (rows, capture) in [(&mut self.outs, false), (&mut self.ins, true)] {
            let (_, def) = audio::devices(capture);
            for (r, id) in rows.iter_mut() {
                let t = if def.as_deref() == Some(id.as_str()) { CHECK } else { "" };
                if r.trail.text() != t {
                    let (g, n, sub) = (r.glyph.text().to_string(), r.title.text().to_string(), r.sub.text().to_string());
                    r.set_text(&g, &n, &sub, t);
                }
            }
        }
    }
}

impl View for SoundSheet {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        if clicked(&mut self.mute, ev) {
            let st = snapshot();
            if let Some(r) = &self.shared.borrow().render {
                r.set_mute(!st.muted);
            }
        }
        if let Some(v) = self.slider.mouse(ev) {
            if let Some(r) = &self.shared.borrow().render {
                r.set_level(v as f32);
            }
        }
        if self.mic.mouse(ev) {
            let st = snapshot();
            if let Some(c) = &self.shared.borrow().capture {
                c.set_mute(!st.mic_muted);
            } else {
                // "No microphone": the row leads to the Windows page where one is set up.
                crate::apps::launch("ms-settings:sound");
                sheet::close(Some("sound"));
            }
        }
        let mut pick = None;
        for (r, id) in self.outs.iter_mut().chain(self.ins.iter_mut()) {
            if r.mouse(ev) {
                pick = Some(id.clone());
            }
        }
        if let Some(id) = pick {
            audio::set_default(&id);
            self.refresh_marks();
        }
        if clicked(&mut self.more, ev) {
            crate::apps::launch("ms-settings:sound");
            sheet::close(Some("sound"));
        }
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        let mut m = self.mute.tick(dt) | self.slider.tick(dt) | self.mic.tick(dt) | self.more.tick(dt);
        for (r, _) in self.outs.iter_mut().chain(self.ins.iter_mut()) {
            m |= r.tick(dt);
        }
        m
    }
    fn theme_changed(&mut self) {
        let p = palette();
        for (i, l) in self.labels.iter_mut().enumerate() {
            l.set_color(if i == 0 { p.text } else { p.subtext });
        }
        self.mute.theme_changed();
        self.slider.theme_changed();
        self.mic.theme_changed();
        for (r, _) in self.outs.iter_mut().chain(self.ins.iter_mut()) {
            r.theme_changed();
        }
        self.more.theme_changed();
    }
}

// ───────────────────────────── Battery ─────────────────────────────

/// Windows power-mode overlay schemes: efficiency, balanced (nil GUID), performance.
const MODES: [GUID; 3] = [GUID::from_u128(0x961cc777_2547_4f9d_8174_7d86181b8a7a), GUID::from_u128(0), GUID::from_u128(0xded574b5_45a0_4f42_8737_46345c09c238)];
pub(crate) const MODE_NAMES: [&str; 3] = ["Efficiency", "Balanced", "Performance"];

fn powrprof(name: &[u8]) -> Option<unsafe extern "system" fn() -> isize> {
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    unsafe {
        let m = LoadLibraryW(windows::core::w!("powrprof.dll")).ok()?;
        GetProcAddress(m, windows::core::PCSTR(name.as_ptr()))
    }
}

/// Current power mode index (undocumented-but-stable powrprof exports, like Windows' own UI).
pub(crate) fn power_mode() -> Option<usize> {
    type GetFn = unsafe extern "system" fn(*mut GUID) -> u32;
    let f: GetFn = unsafe { std::mem::transmute(powrprof(b"PowerGetEffectiveOverlayScheme\0")?) };
    let mut g = GUID::from_u128(0);
    (unsafe { f(&mut g) } == 0).then(|| MODES.iter().position(|m| *m == g).unwrap_or(1))
}

pub(crate) fn set_power_mode(i: usize) -> bool {
    type SetFn = unsafe extern "system" fn(GUID) -> u32;
    let Some(p) = powrprof(b"PowerSetActiveOverlayScheme\0") else { return false };
    let f: SetFn = unsafe { std::mem::transmute(p) };
    unsafe { f(MODES[i]) == 0 }
}

/// Efficiency / Balanced / Performance, side by side with a sliding highlight.
struct ModePicker {
    root: ContainerVisual,
    bg: Fill,
    sel: Fill,
    names: Vec<Label>,
    x: Spring,
    rect: Rect,
}

impl ModePicker {
    fn height() -> f32 {
        s(38.0)
    }
    fn new(parent: &ContainerVisual, mode: usize) -> ModePicker {
        let p = palette();
        let root = container();
        let (bg, sel) = (Fill::new(p.inner), Fill::new(p.accent));
        add(&root, &bg.visual);
        add(&root, &sel.visual);
        let names = MODE_NAMES.iter().map(|n| heading(&root, n, Font::semibold(12.0), p.text)).collect();
        add(parent, &root);
        ModePicker { root, bg, sel, names, x: Spring::new(mode as f64, motion::SNAPPY), rect: Rect::default() }
    }
    fn place(&mut self, x: f32, y: f32, w: f32) {
        let h = Self::height();
        self.rect = Rect::new(x as f64, y as f64, w as f64, h as f64);
        self.root.frame(x, y, w, h);
        self.bg.frame(0.0, 0.0, w, h, h / 2.0);
        let cw = w / 3.0;
        for (i, l) in self.names.iter().enumerate() {
            l.pos(cw * i as f32 + (cw - l.w) / 2.0, (h - l.h) / 2.0);
        }
        self.paint();
    }
    fn paint(&mut self) {
        let p = palette();
        let (cw, ins) = (self.rect.w as f32 / 3.0, s(3.0));
        let h = self.rect.h as f32 - ins * 2.0;
        self.sel.frame(cw * self.x.f() + ins, ins, cw - ins * 2.0, h, h / 2.0);
        let on = self.x.value.round() as usize;
        for (i, l) in self.names.iter_mut().enumerate() {
            l.set_color(if i == on { p.on_accent } else { p.text });
        }
    }
    /// The mode clicked by this event, if any.
    fn mouse(&mut self, ev: MouseEv) -> Option<usize> {
        let hit = matches!(ev.kind, MouseKind::Up(Btn::Left)) && self.rect.contains(ev.x as f64, ev.y as f64);
        hit.then(|| (((ev.x as f64 - self.rect.x) / (self.rect.w / 3.0)) as usize).min(2))
    }
    fn set(&mut self, mode: usize) {
        self.x.set(mode as f64);
    }
    fn tick(&mut self, dt: f64) -> bool {
        let m = self.x.step(dt);
        if m {
            self.paint();
        }
        m
    }
    fn theme_changed(&mut self) {
        let p = palette();
        self.bg.set_color(p.inner);
        self.sel.set_color(p.accent);
        self.paint();
    }
}

struct BatterySheet {
    root: ContainerVisual,
    shared: SharedRc,
    title: Label,
    pct: Label,
    state: Label,
    track: Fill,
    fill: Fill,
    level: Spring,
    mode_h: Label,
    /// None where Windows has no power modes.
    modes: Option<ModePicker>,
    more: Button,
    bar: Rect,
    /// The memory line (click → Heavy apps).
    mem_rect: Rect,
    w: f32,
    h: f32,
}

impl BatterySheet {
    fn new(shared: SharedRc) -> BatterySheet {
        let p = palette();
        let root = container();
        let w = sheet_w();
        let pad = s(16.0);
        let inner = w - pad * 2.0;
        let mut y = pad;
        let title = heading(&root, "Battery", Font::semibold(15.0), p.text);
        title.pos(pad + s(4.0), y + (s(28.0) - title.h) / 2.0);
        y += s(40.0);
        let pct = heading(&root, "", Font::display(34.0, 600), p.text);
        let state = heading(&root, "", Font::text(12.5), p.subtext);
        pct.pos(pad + s(4.0), y);
        y += s(48.0);
        state.pos(pad + s(6.0), y);
        y += s(24.0);
        let track = Fill::new(p.inner_hover);
        let fill = Fill::new(p.accent);
        add(&root, &track.visual);
        add(&root, &fill.visual);
        let bar = Rect::new(pad as f64, y as f64, inner as f64, s(10.0) as f64);
        track.frame(bar.x as f32, bar.y as f32, bar.w as f32, bar.h as f32, (bar.h / 2.0) as f32);
        y += s(28.0);
        // Battery wear (read by the battery guard): "Battery health 91% · 312 cycles" + a bar.
        if let Some(hl) = super::battery::health() {
            let mut text = format!("Battery health {}%", hl.pct);
            if hl.cycles > 0 {
                text += &format!(" \u{00B7} {} cycles", hl.cycles);
            }
            if super::battery::charge_limited() {
                text += " \u{00B7} Charge limit detected";
            }
            let c = match hl.pct {
                80.. => rgba(48, 209, 88, 255),
                60..=79 => rgba(255, 159, 10, 255),
                _ => rgba(255, 69, 58, 255),
            };
            let line = heading(&root, &text, Font::text(12.5), p.subtext);
            line.pos(pad + s(6.0), y);
            y += s(22.0);
            // The visuals live in `root`; the Rust handles can go.
            let (ht, hf) = (Fill::new(p.inner_hover), Fill::new(c));
            add(&root, &ht.visual);
            add(&root, &hf.visual);
            let bh = s(4.0);
            ht.frame(pad, y, inner, bh, bh / 2.0);
            hf.frame(pad, y, inner * hl.pct as f32 / 100.0, bh, bh / 2.0);
            y += s(20.0);
        }
        // Memory, read once as the panel opens: "Memory 9.8 / 16 GB · 61%" + bar; click → Heavy apps.
        let mem_rect;
        {
            let (text, load) = super::drain::memory_line();
            let c = match super::drain::mem_level(load) {
                0 => rgba(48, 209, 88, 255),
                1 => rgba(255, 159, 10, 255),
                _ => rgba(255, 69, 58, 255),
            };
            let line = heading(&root, &format!("{text}  \u{203A}"), Font::text(12.5), p.subtext);
            line.pos(pad + s(6.0), y);
            mem_rect = Rect::new(pad as f64, (y - s(4.0)) as f64, inner as f64, s(34.0) as f64);
            y += s(22.0);
            let (mt, mf) = (Fill::new(p.inner_hover), Fill::new(c));
            add(&root, &mt.visual);
            add(&root, &mf.visual);
            let bh = s(4.0);
            mt.frame(pad, y, inner, bh, bh / 2.0);
            mf.frame(pad, y, inner * load.clamp(0.0, 1.0) as f32, bh, bh / 2.0);
            y += s(20.0);
        }
        // Earbuds battery (from the shared status, as the panel opens).
        let bud = shared.borrow().status.buds.as_deref().and_then(|b| b.first()).cloned();
        if let Some((name, bp)) = bud {
            let g = heading(&root, "\u{E7F6}", Font::icon(12.5), p.subtext);
            g.pos(pad + s(6.0), y + s(1.0));
            let text = heading(&root, &format!("{name} \u{00B7} {bp}%"), Font::text(12.5), p.subtext);
            text.pos(pad + s(6.0) + g.w + s(7.0), y);
            y += s(22.0);
            let (bt, bf) = (Fill::new(p.inner_hover), Fill::new(if bp <= 20 { BATT_RED } else { rgba(48, 209, 88, 255) }));
            add(&root, &bt.visual);
            add(&root, &bf.visual);
            let bh = s(4.0);
            bt.frame(pad, y, inner, bh, bh / 2.0);
            bf.frame(pad, y, inner * bp.min(100) as f32 / 100.0, bh, bh / 2.0);
            y += s(20.0);
        }
        let mode = power_mode();
        let mode_h = heading(&root, "POWER MODE", Font::semibold(11.5), p.subtext);
        let modes = mode.map(|m| {
            mode_h.pos(pad + s(6.0), y);
            let mut k = ModePicker::new(&root, m);
            k.place(pad, y + s(22.0), inner);
            y += s(22.0) + ModePicker::height() + s(16.0);
            k
        });
        mode_h.visual.visible(modes.is_some());
        let mut more = link(&root, "Power & battery settings");
        place_text_button(&mut more, pad, y);
        let h = y + s(32.0) + pad;
        let mut sheet = BatterySheet {
            root,
            shared,
            title,
            pct,
            state,
            track,
            fill,
            level: Spring::new(0.0, motion::SMOOTH),
            mode_h,
            modes,
            mem_rect,
            more,
            bar,
            w,
            h,
        };
        let st = sheet.shared.borrow().status.clone();
        sheet.apply(&st);
        sheet.paint();
        sheet
    }

    fn apply(&mut self, st: &Status) {
        let Some((pct, ch, secs)) = st.battery else { return };
        self.pct.set_text(&format!("{pct}%"));
        let state = match (ch, secs) {
            (true, _) if pct >= 100 => "Fully charged".to_string(),
            (true, _) => "Charging".to_string(),
            (false, Some(t)) => format!("On battery \u{00B7} {} left", fmt_secs(t)),
            (false, None) => "On battery".to_string(),
        };
        self.state.set_text(&state);
        self.level.set(pct as f64 / 100.0);
        let color = if ch {
            rgba(0x34, 0xC7, 0x59, 255)
        } else if pct < 20 {
            rgba(0xFF, 0x5F, 0x57, 255)
        } else {
            palette().accent
        };
        self.fill.set_color(color);
        motion::request_frame();
    }

    fn paint(&mut self) {
        let b = self.bar;
        let fw = (b.w * self.level.value.clamp(0.0, 1.0)).max(b.h);
        self.fill.frame(b.x as f32, b.y as f32, fw as f32, b.h as f32, (b.h / 2.0) as f32);
    }
}

impl View for BatterySheet {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        if let Some(k) = &mut self.modes {
            if let Some(i) = k.mouse(ev).filter(|&i| set_power_mode(i)) {
                k.set(i);
            }
        }
        if clicked(&mut self.more, ev) {
            crate::apps::launch("ms-settings:batterysaver");
            sheet::close(Some("battery"));
        }
        let on_mem = self.mem_rect.contains(ev.x as f64, ev.y as f64);
        // (Also over the settings link: a bare `on_mem` reset the cursor the link had just set.)
        crate::win::set_hand_cursor(on_mem || self.more.rect.contains(ev.x as f64, ev.y as f64));
        if on_mem && matches!(ev.kind, MouseKind::Up(Btn::Left)) {
            sheet::close(Some("battery"));
            super::drain::open_heavy();
        }
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        let m = self.level.step(dt);
        if m {
            self.paint();
        }
        m | self.modes.as_mut().is_some_and(|k| k.tick(dt)) | self.more.tick(dt)
    }
    fn theme_changed(&mut self) {
        let p = palette();
        self.title.set_color(p.text);
        self.pct.set_color(p.text);
        self.state.set_color(p.subtext);
        self.mode_h.set_color(p.subtext);
        self.track.set_color(p.inner_hover);
        if let Some(k) = &mut self.modes {
            k.theme_changed();
        }
        self.more.theme_changed();
        let st = self.shared.borrow().status.clone();
        self.apply(&st);
        self.paint();
    }
}

// ───────────────────────────── plugin ─────────────────────────────

struct Tray {
    shared: Option<SharedRc>,
    cluster: Option<Rc<RefCell<Cluster>>>,
    _battery: Option<Battery>,
    /// Default-audio-device change subscription (kept alive).
    _watch: Option<(windows::Win32::Media::Audio::IMMDeviceEnumerator, windows::Win32::Media::Audio::IMMNotificationClient)>,
}

impl Plugin for Tray {
    fn name(&self) -> &'static str {
        "tray"
    }

    fn init(&mut self) {
        let render = audio::Endpoint::open(false);
        let capture = audio::Endpoint::open(true);
        {
            let mut st = STATUS.lock().unwrap();
            if let Some(r) = &render {
                st.vol = r.level();
                st.muted = r.muted();
            }
            st.has_mic = capture.is_some();
            st.mic_muted = capture.as_ref().map(|c| c.muted()).unwrap_or(false);
            st.out_name = audio::default_name(false);
        }
        self._watch = audio::watch_defaults();
        read_battery();
        worker(read_network);
        worker(read_radios);
        worker(read_buds);
        read_camera();
        let _ = NetworkInformation::NetworkStatusChanged(&NetworkStatusChangedEventHandler::new(|_| {
            read_network();
            Ok(())
        }));
        self._battery = Battery::AggregateBattery().ok();
        if let Some(b) = &self._battery {
            let _ = b.ReportUpdated(&windows::Foundation::TypedEventHandler::new(|_, _| {
                read_battery();
                Ok(())
            }));
        }
        let shared = Rc::new(RefCell::new(Shared {
            render,
            capture,
            status: snapshot(),
            sheet: Weak::new(),
            wifi: Weak::new(),
            sound: Weak::new(),
            battery: Weak::new(),
            hud: Rc::new(RefCell::new(Hud::new())),
        }));
        let cluster = Rc::new(RefCell::new(Cluster::new(shared.clone())));
        crate::dock::set_tray(cluster.clone());
        let sh = shared.clone();
        super::calendar::set_opener(Rc::new(move || open_sheet(&sh)));
        crate::win::set_timer(TIMER_TRAY, 10_000);
        self.shared = Some(shared);
        self.cluster = Some(cluster);
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Timer(TIMER_TRAY) => {
                read_battery();
                worker(read_network);
                read_camera();
            }
            Event::Timer(TIMER_WIFI) => {
                let open = self.shared.as_ref().map(|s| s.borrow().wifi.upgrade().is_some()).unwrap_or(false);
                if open {
                    wifi_scan();
                } else {
                    crate::win::kill_timer(TIMER_WIFI);
                }
            }
            Event::Timer(TIMER_BT) => {
                if sheet::is_open("bt") {
                    bt_scan();
                } else {
                    crate::win::kill_timer(TIMER_BT);
                }
            }
            // The bell's panel, with the Bluetooth tile's card in it once the panel is up.
            Event::Timer(TIMER_PREVIEW_BT) => {
                if let Some(sh) = &self.shared {
                    let panel = sh.borrow().sheet.upgrade();
                    match panel {
                        Some(v) if sheet::is_open("tray") => v.borrow_mut().tile_action(T_BT),
                        _ => open_sheet(sh),
                    }
                }
            }
            Event::Timer(TIMER_PORTAL) => {
                let left = SIGNIN_POLLS.load(Ordering::Acquire);
                if left == 0 || snapshot().portal.is_none() {
                    crate::win::kill_timer(TIMER_PORTAL);
                } else {
                    SIGNIN_POLLS.store(left - 1, Ordering::Release);
                    check_portal(true);
                }
            }
            Event::Timer(TIMER_BUDS) => {
                worker(read_buds);
                let q = BUDS_QUICK.load(Ordering::Acquire);
                if q > 0 {
                    BUDS_QUICK.store(q - 1, Ordering::Release);
                } else if snapshot().buds.is_some_and(|b| !b.is_empty()) {
                    crate::win::set_timer(TIMER_BUDS, 60_000);
                } else {
                    crate::win::kill_timer(TIMER_BUDS);
                }
            }
            Event::Timer(TIMER_PREVIEW_PORTAL) => update(|s| {
                s.wlan = true;
                if s.ssid.is_empty() {
                    s.ssid = "Campus Wi-Fi".into();
                }
                s.portal = Some(PORTAL_FALLBACK.into());
            }),
            Event::Timer(t @ (TIMER_PREVIEW_AUTO | TIMER_PREVIEW_AUTO_FAIL)) => {
                let ok = *t == TIMER_PREVIEW_AUTO;
                show_signing("CAMPUS-WIFI");
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    event::run_on_ui(move || if ok { show_connected("CAMPUS-WIFI") } else { show_signin_failed("CAMPUS-WIFI") });
                });
            }
            Event::Timer(TIMER_PREVIEW_BUDS) => {
                update(|s| {
                    if s.buds.as_ref().map_or(true, |b| b.is_empty()) {
                        s.buds = Some(vec![("Wireless earbuds".into(), 80)]);
                    }
                });
                if let Some(sh) = &self.shared {
                    if !sheet::is_open("tray") {
                        open_sheet(sh);
                    }
                }
            }
            Event::Timer(TIMER_PREVIEW_BUDS_LOW) => update(|s| {
                if let Some(b) = s.buds.as_mut().and_then(|b| b.first_mut()) {
                    b.1 = 20;
                }
            }),
            Event::Timer(TIMER_PREVIEW_WIFI) => {
                if let Some(sh) = &self.shared {
                    if !sheet::is_open("wifi") {
                        open_wifi(sh, true);
                    }
                }
            }
            _ => {}
        }
    }

    fn tick(&mut self, _dt: f64) -> bool {
        let (Some(shared), Some(cluster)) = (&self.shared, &self.cluster) else { return false };
        // Default audio device changed (by LumiBar or anyone): follow it.
        if audio::REBIND.swap(false, Ordering::AcqRel) {
            let render = audio::Endpoint::open(false);
            let capture = audio::Endpoint::open(true);
            {
                let mut st = STATUS.lock().unwrap();
                if let Some(r) = &render {
                    st.vol = r.level();
                    st.muted = r.muted();
                }
                st.has_mic = capture.is_some();
                st.mic_muted = capture.as_ref().map(|c| c.muted()).unwrap_or(false);
                st.out_name = audio::default_name(false);
            }
            let mut sh = shared.borrow_mut();
            sh.render = render;
            sh.capture = capture;
            if let Some(snd) = sh.sound.upgrade() {
                snd.borrow_mut().refresh_marks();
            }
        }
        let st = snapshot();
        if st == shared.borrow().status {
            return false;
        }
        cluster.borrow_mut().apply(&st);
        let (sheet, wifi, sound, battery, prev) = {
            let sh = shared.borrow();
            (sh.sheet.upgrade(), sh.wifi.upgrade(), sh.sound.upgrade(), sh.battery.upgrade(), sh.status.clone())
        };
        match (&prev.portal, &st.portal) {
            (None, Some(url)) => {
                if !auto_sign_in(&st.ssid, url) {
                    show_portal(&st.ssid);
                }
            }
            // Same key: "needs sign-in" / "Signing in…" morphs into "Connected" in place.
            (Some(_), None) if st.wlan && st.online => show_connected(&st.ssid),
            (Some(_), None) => island::hide("wifi-portal"),
            _ => {}
        }
        if prev.buds != st.buds {
            if let (Some(old), Some(new)) = (&prev.buds, &st.buds) {
                buds_changed(old, new); // (first scan = baseline: no island)
            }
            if st.buds.as_ref().is_some_and(|b| !b.is_empty()) && BUDS_QUICK.load(Ordering::Acquire) == 0 {
                crate::win::set_timer(TIMER_BUDS, 60_000);
            }
        }
        shared.borrow_mut().status = st.clone();
        if let Some(v) = sheet {
            v.borrow_mut().apply(&st);
        }
        if let Some(v) = wifi {
            let mut v = v.borrow_mut();
            v.switch.set(st.wifi_on != Some(false));
            v.ver = u64::MAX; // re-derive "connected" labels on its next tick
        }
        if let Some(v) = sound {
            v.borrow_mut().apply(&st);
        }
        if let Some(v) = battery {
            v.borrow_mut().apply(&st);
        }
        motion::request_frame();
        false
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Tray { shared: None, cluster: None, _battery: None, _watch: None })
}

// ───────────────────────────── battery icon ─────────────────────────────

const BATT_GREEN: windows::UI::Color = rgba(52, 199, 89, 255);
const BATT_RED: windows::UI::Color = rgba(255, 69, 58, 255);

/// Hand-drawn battery: the outline + terminal nub are drawn once with Direct2D, the charge is
/// a separate fill whose width glides on a spring (no stepped glyphs), green while charging,
/// red when low, with a bolt that breathes via compositor keyframes (zero CPU).
struct BatteryIcon {
    root: ContainerVisual,
    shell: Surface,
    shell_v: windows::UI::Composition::SpriteVisual,
    fill: Fill,
    bolt: Label,
    level: Spring,
    charging: Option<bool>,
    pct: u8,
    center: (f32, f32),
}

impl BatteryIcon {
    /// (body width, body height, nub width) in px.
    fn dims() -> (f32, f32, f32) {
        (s(21.0), s(11.0), s(2.0))
    }
    fn size() -> (f32, f32) {
        let (bw, bh, nub) = Self::dims();
        (bw + nub + s(1.0), bh)
    }

    fn new() -> BatteryIcon {
        let root = container();
        let (w, h) = Self::size();
        let shell = Surface::new(w, h).expect("surface");
        let shell_v = shell.sprite();
        let fill = Fill::new(palette().text);
        let bolt = Label::new("\u{E945}", Font::icon(8.5), rgba(255, 255, 255, 255), 60.0);
        add(&root, &shell_v);
        add(&root, &fill.visual);
        add(&root, &bolt.visual);
        bolt.visual.opacity(0.0);
        let mut b = BatteryIcon { root, shell, shell_v, fill, bolt, level: Spring::new(0.0, motion::SMOOTH), charging: None, pct: 0, center: (0.0, 0.0) };
        b.draw_shell();
        b
    }

    fn draw_shell(&mut self) {
        use windows::Win32::Graphics::Direct2D::D2D1_ROUNDED_RECT;
        let (bw, bh, nub) = Self::dims();
        let (w, h) = Self::size();
        let c = with_alpha(palette().text, 0.88);
        let _ = self.shell.draw(w, h, |dc| unsafe {
            let st = s(1.25);
            let body = D2D1_ROUNDED_RECT { rect: rectf(st / 2.0, st / 2.0, bw - st, bh - st), radiusX: s(3.2), radiusY: s(3.2) };
            dc.DrawRoundedRectangle(&body, &brush(dc, c), st, None);
            let tip = D2D1_ROUNDED_RECT { rect: rectf(bw + s(0.7), bh * 0.32, nub, bh * 0.36), radiusX: nub / 2.0, radiusY: nub / 2.0 };
            dc.FillRoundedRectangle(&tip, &brush(dc, with_alpha(c, 0.6)));
        });
        self.shell_v.size(self.shell.w, self.shell.h);
    }

    fn color(&self) -> windows::UI::Color {
        match self.charging {
            Some(true) => BATT_GREEN,
            _ if self.pct <= 20 => BATT_RED,
            _ => palette().text,
        }
    }

    fn set(&mut self, pct: u8, charging: bool) {
        self.pct = pct;
        self.level.set(pct.min(100) as f64 / 100.0);
        if self.charging != Some(charging) {
            self.charging = Some(charging);
            self.breathe(charging);
        }
        self.fill.set_color(self.color());
        self.layout();
    }

    /// Charging: the bolt fades in and gently breathes (compositor-driven).
    fn breathe(&self, on: bool) {
        use windows::UI::Composition::AnimationIterationBehavior;
        let v = &self.bolt.visual;
        let prop = windows::core::HSTRING::from("Opacity");
        let _ = v.StopAnimation(&prop);
        if !on {
            v.opacity(0.0);
            return;
        }
        if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
            let _ = a.InsertKeyFrame(0.0, 1.0);
            let _ = a.InsertKeyFrame(0.5, 0.4);
            let _ = a.InsertKeyFrame(1.0, 1.0);
            let _ = a.SetDuration(windows::Foundation::TimeSpan { Duration: 1_800 * 10_000 });
            let _ = a.SetIterationBehavior(AnimationIterationBehavior::Forever);
            let _ = v.StartAnimation(&prop, &a);
        }
    }

    fn place(&mut self, cx: f32, cy: f32) {
        self.center = (cx, cy);
        self.layout();
    }

    fn layout(&self) {
        let (w, h) = Self::size();
        let (bw, bh, _) = Self::dims();
        let (ox, oy) = ((self.center.0 - w / 2.0).round(), (self.center.1 - h / 2.0).round());
        self.root.pos(ox, oy);
        let pad = s(2.5);
        let inner = bw - pad * 2.0;
        let fw = (inner * self.level.f().clamp(0.0, 1.0)).max(s(2.0));
        self.fill.frame(pad, pad, fw, bh - pad * 2.0, s(1.6));
        self.bolt.pos((bw - self.bolt.w) / 2.0, (bh - self.bolt.h) / 2.0);
    }

    fn tick(&mut self, dt: f64) -> bool {
        let m = self.level.step(dt);
        if m {
            self.layout();
        }
        m
    }

    fn theme_changed(&mut self) {
        self.draw_shell();
        self.fill.set_color(self.color());
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_probe_classification() {
        assert_eq!(classify("HTTP/1.1 200 OK\r\nContent-Length: 22\r\n\r\nMicrosoft Connect Test"), Probe::Online);
        assert_eq!(classify("HTTP/1.1 302 Found\r\nlocation: https://login.campus.edu/?mac=1\r\n\r\n"), Probe::Portal("https://login.campus.edu/?mac=1".into()));
        // Redirect without a usable Location / to a non-web scheme: open the probe URL instead.
        assert_eq!(classify("HTTP/1.1 307 Temporary Redirect\r\n\r\n"), Probe::Portal(PORTAL_FALLBACK.into()));
        assert_eq!(classify("HTTP/1.1 302 Found\r\nLocation: file:///C:/x\r\n\r\n"), Probe::Portal(PORTAL_FALLBACK.into()));
        // The portal served its own page in place of ours.
        assert_eq!(classify("HTTP/1.1 200 OK\r\n\r\n<html><meta http-equiv=refresh content=0;url=/login>"), Probe::Portal(PORTAL_FALLBACK.into()));
        assert_eq!(classify("HTTP/1.1 511 Network Authentication Required\r\n\r\n"), Probe::Portal(PORTAL_FALLBACK.into()));
        assert_eq!(classify("HTTP/1.1 503 Service Unavailable\r\n\r\n"), Probe::Offline);
        assert_eq!(classify(""), Probe::Offline);
    }

    #[test]
    fn buds_grouping() {
        let (a, b, c) = (GUID::from_u128(1), GUID::from_u128(2), GUID::from_u128(3));
        let n = |g, name: &str, bat, con| (g, name.to_string(), bat, con);
        let nodes = [
            n(a, "realme Buds T310 Avrcp Transport", None, Some(false)),
            n(a, "realme Buds T310 Hands-Free AG", Some(80), Some(false)),
            n(a, "realme Buds T310", None, Some(true)),
            n(a, "", Some(60), None),
            // Paired but disconnected: its stale battery value must not show.
            n(b, "Old Headset Hands-Free AG", Some(40), Some(false)),
            // Connected but no battery reported.
            n(c, "Mouse", None, Some(true)),
        ];
        assert_eq!(group_buds(&nodes), vec![("realme Buds T310".to_string(), 80)]);
        assert_eq!(batt_glyph(80), "\u{E858}");
        assert_eq!(batt_glyph(100), "\u{E83F}");
        assert_eq!(batt_glyph(3), "\u{E850}");
    }

    #[test]
    fn bluetooth_rows_say_where_things_stand() {
        let d = |on| BtDev { name: "Buds".into(), address: 1, on, audio: true };
        assert_eq!(bt_line(&d(false), false, Some(80), false), "Not connected");
        assert_eq!(bt_line(&d(false), true, None, false), "Connecting\u{2026}");
        assert_eq!(bt_line(&d(true), true, None, true), "Disconnecting\u{2026}");
        assert_eq!(bt_line(&d(true), false, Some(80), true), "Playing sound \u{00B7} 80%");
        assert_eq!(bt_line(&d(true), false, None, false), "Connected");
    }

    #[test]
    fn bluetooth_endpoints_name_their_device() {
        use audio::bt_name;
        for e in ["Headphones (realme Buds T310)", "Headset (realme Buds T310)", "Headset (realme Buds T310 Hands-Free)", "Headset (realme Buds T310 Hands-Free AG Audio)", "Headphones (2- realme Buds T310)"] {
            assert_eq!(bt_name(e), "realme Buds T310", "{e}");
        }
        assert_eq!(bt_name("Headphones (JBL (2))"), "JBL (2)");
        assert_eq!(bt_name("Speaker"), "Speaker");
        assert_eq!(audio::bt_address(r"\\?\BTHENUM#{0000110b-0000-1000-8000-00805f9b34fb}_LOCALMFG&0002#6&39472565&0&880E859185CB_C00000000#{6994ad04-93ef-11d0-a3cc-00a0c9223196}"), Some(0x880E859185CB));
        assert_eq!(audio::bt_address(r"\\?\USB#VID_0000&PID_0001#1"), None);
    }

    /// Live, changes nothing: the paired headsets and speakers, and that each accepts being
    /// asked for the state it's already in. `cargo test --bin LumiBar live_bluetooth -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_bluetooth_audio() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let t = std::time::Instant::now();
        let list = audio::bt_devices();
        println!("{} ms", t.elapsed().as_millis());
        for d in &list {
            println!("{}: connected {}, audio {}", d.name, d.on, d.audio);
            if d.audio && d.on {
                println!("  asked to connect again: accepted {}", audio::bt_connect(&d.name, d.address, true));
            }
        }
    }

    /// Live check on this PC (network + PnP): `cargo test --bin LumiBar live_ -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_connectivity_and_buds() {
        let t = std::time::Instant::now();
        let kind = match probe() {
            Probe::Online => "online",
            Probe::Portal(_) => "captive portal",
            Probe::Offline => "no answer",
        };
        println!("probe: {kind} ({} ms)", t.elapsed().as_millis());
        let t = std::time::Instant::now();
        println!("buds: {:?} ({} ms)", scan_buds(), t.elapsed().as_millis());
    }
}
