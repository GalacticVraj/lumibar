//! Three-finger gesture engine: reads raw Precision Touchpad HID reports (usage page 0x0D,
//! usage 0x05), reassembles contact frames (parallel or hybrid reporting), and emits
//! `Event::Gesture` Start / Move / End with normalized travel and release velocity.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use windows::core::w;
use windows::Win32::Devices::HumanInterfaceDevice::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::UI::Input::*;

use super::Plugin;
use crate::event::{self, Event, Gesture};
use crate::theme::settings;

const PAGE_GENERIC: u16 = 0x01;
const PAGE_DIGITIZER: u16 = 0x0D;
const USAGE_X: u16 = 0x30;
const USAGE_Y: u16 = 0x31;
const USAGE_TIP: u16 = 0x42;
const USAGE_CONTACT_ID: u16 = 0x51;
const USAGE_CONTACT_COUNT: u16 = 0x54;

struct Device {
    /// u64 backing keeps the preparsed blob 8-byte aligned.
    pre: Vec<u64>,
    /// Finger link collections (those carrying X/Y).
    links: Vec<u16>,
    count_link: Option<u16>,
    range: (f64, f64),
}

impl Device {
    fn pp(&self) -> PHIDP_PREPARSED_DATA {
        PHIDP_PREPARSED_DATA(self.pre.as_ptr() as isize)
    }
}

#[derive(Default)]
struct State {
    devices: HashMap<isize, Option<Device>>,
    /// Contacts of the frame being assembled (hybrid mode spans several reports).
    pending: HashMap<u32, (f64, f64)>,
    remaining: u32,
    active: bool,
    armed: bool,
    start: (f64, f64),
    last: (f64, f64),
    samples: VecDeque<(Instant, f64, f64)>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State { armed: true, ..Default::default() });
    static ENABLED: Cell<bool> = const { Cell::new(true) };
}

fn load_device(h: HANDLE) -> Option<Device> {
    unsafe {
        let mut sz = 0u32;
        GetRawInputDeviceInfoW(h, RIDI_PREPARSEDDATA, None, &mut sz);
        if sz == 0 {
            return None;
        }
        let mut pre = vec![0u64; (sz as usize).div_ceil(8)];
        if GetRawInputDeviceInfoW(h, RIDI_PREPARSEDDATA, Some(pre.as_mut_ptr() as _), &mut sz) == u32::MAX {
            return None;
        }
        let pp = PHIDP_PREPARSED_DATA(pre.as_ptr() as isize);
        let mut caps = HIDP_CAPS::default();
        if HidP_GetCaps(pp, &mut caps) != HIDP_STATUS_SUCCESS {
            return None;
        }
        let mut n = caps.NumberInputValueCaps;
        let mut vcs = vec![HIDP_VALUE_CAPS::default(); n as usize];
        if n == 0 || HidP_GetValueCaps(HidP_Input, vcs.as_mut_ptr(), &mut n, pp) != HIDP_STATUS_SUCCESS {
            return None;
        }
        let (mut links, mut count_link, mut rx, mut ry) = (Vec::new(), None, 1.0f64, 1.0f64);
        for vc in &vcs[..n as usize] {
            let usage = if vc.IsRange.as_bool() { vc.Anonymous.Range.UsageMin } else { vc.Anonymous.NotRange.Usage };
            let span = (vc.LogicalMax - vc.LogicalMin).max(1) as f64;
            match (vc.UsagePage, usage) {
                (PAGE_GENERIC, USAGE_X) => {
                    if !links.contains(&vc.LinkCollection) {
                        links.push(vc.LinkCollection);
                    }
                    rx = span;
                }
                (PAGE_GENERIC, USAGE_Y) => ry = span,
                (PAGE_DIGITIZER, USAGE_CONTACT_COUNT) => count_link = Some(vc.LinkCollection),
                _ => {}
            }
        }
        (!links.is_empty()).then(|| Device { pre, links, count_link, range: (rx, ry) })
    }
}

fn value(d: &Device, page: u16, link: u16, usage: u16, report: &[u8]) -> Option<u32> {
    let mut v = 0u32;
    (unsafe { HidP_GetUsageValue(HidP_Input, page, link, usage, &mut v, d.pp(), report) } == HIDP_STATUS_SUCCESS).then_some(v)
}

fn tip(d: &Device, link: u16, report: &mut [u8]) -> bool {
    let mut list = [0u16; 16];
    let mut len = list.len() as u32;
    let ok = unsafe { HidP_GetUsages(HidP_Input, PAGE_DIGITIZER, link, list.as_mut_ptr(), &mut len, d.pp(), report) } == HIDP_STATUS_SUCCESS;
    ok && list[..len as usize].contains(&USAGE_TIP)
}

/// WM_INPUT handler (runs inside the message window's wndproc).
fn on_input(lp: LPARAM) {
    if !ENABLED.with(|e| e.get()) {
        return;
    }
    unsafe {
        let h = HRAWINPUT(lp.0 as *mut _);
        let hs = std::mem::size_of::<RAWINPUTHEADER>() as u32;
        let mut size = 0u32;
        GetRawInputData(h, RID_INPUT, None, &mut size, hs);
        if size == 0 {
            return;
        }
        let mut buf = vec![0u8; size as usize];
        if GetRawInputData(h, RID_INPUT, Some(buf.as_mut_ptr() as _), &mut size, hs) == u32::MAX {
            return;
        }
        let hdr: RAWINPUTHEADER = std::ptr::read_unaligned(buf.as_ptr() as *const RAWINPUTHEADER);
        if hdr.dwType != RIM_TYPEHID.0 {
            return;
        }
        let off = hs as usize;
        if buf.len() < off + 8 {
            return; // malformed report: never panic inside the wndproc (that aborts)
        }
        let size_hid = u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
        let count = u32::from_le_bytes(buf[off + 4..off + 8].try_into().unwrap()) as usize;
        let data = off + 8;
        ST.with(|st| {
            let mut st = st.borrow_mut();
            let key = hdr.hDevice.0 as isize;
            if !st.devices.contains_key(&key) {
                let d = load_device(hdr.hDevice);
                st.devices.insert(key, d);
            }
            for k in 0..count {
                let (a, b) = (data + k * size_hid, data + (k + 1) * size_hid);
                if b > buf.len() {
                    break;
                }
                let mut report = buf[a..b].to_vec();
                process(&mut st, key, &mut report);
            }
        });
    }
}

fn process(st: &mut State, key: isize, report: &mut [u8]) {
    let Some(Some(d)) = st.devices.get(&key) else { return };
    let n_links = d.links.len() as u32;
    let count = d.count_link.and_then(|l| value(d, PAGE_DIGITIZER, l, USAGE_CONTACT_COUNT, report)).unwrap_or(n_links);
    let mut contacts = Vec::new();
    for &link in &d.links {
        let id = value(d, PAGE_DIGITIZER, link, USAGE_CONTACT_ID, report).unwrap_or(link as u32);
        let x = value(d, PAGE_GENERIC, link, USAGE_X, report).unwrap_or(0) as f64 / d.range.0;
        let y = value(d, PAGE_GENERIC, link, USAGE_Y, report).unwrap_or(0) as f64 / d.range.1;
        contacts.push((id, x, y, tip(d, link, report)));
    }
    if count > 0 {
        // New frame (parallel mode: whole frame here; hybrid: first of several reports).
        st.pending.clear();
        st.remaining = count;
    }
    for (id, x, y, down) in contacts {
        if st.remaining == 0 {
            break;
        }
        if down {
            st.pending.insert(id, (x, y));
        }
        st.remaining -= 1;
    }
    if st.remaining == 0 {
        let pts: Vec<(f64, f64)> = st.pending.values().copied().collect();
        frame(st, &pts);
    }
}

fn frame(st: &mut State, pts: &[(f64, f64)]) {
    let n = pts.len();
    let c = if n == 0 { (0.0, 0.0) } else { (pts.iter().map(|p| p.0).sum::<f64>() / n as f64, pts.iter().map(|p| p.1).sum::<f64>() / n as f64) };
    let now = Instant::now();
    if !st.active {
        if n == 0 {
            st.armed = true;
        }
        if n == 3 && st.armed {
            // Windows still owns three-finger swipes: stay out of its way quietly (two switchers
            // fighting over the foreground is what feels broken; a nagging hint was worse).
            if windows_gestures_active() {
                st.armed = false;
                crate::dlog("gesture: Windows three-finger swipes are on; LumiBar stands down");
                return;
            }
            crate::dlog("gesture: start");
            st.active = true;
            st.armed = false;
            st.start = c;
            st.last = (0.0, 0.0);
            st.samples.clear();
            st.samples.push_back((now, 0.0, 0.0));
            event::post(Event::Gesture(Gesture::Start));
        }
        return;
    }
    if n >= 3 {
        let d = (c.0 - st.start.0, c.1 - st.start.1);
        if d != st.last {
            st.last = d;
            st.samples.push_back((now, d.0, d.1));
            while st.samples.len() > 2 && now.duration_since(st.samples[0].0).as_secs_f64() > 0.12 {
                st.samples.pop_front();
            }
            event::post(Event::Gesture(Gesture::Move { dx: d.0, dy: d.1 }));
        }
    } else {
        st.active = false;
        let (vx, vy) = velocity(&st.samples, now);
        crate::dlog(&format!("gesture: end dx={:.3} dy={:.3} vx={vx:.2} vy={vy:.2}", st.last.0, st.last.1));
        event::post(Event::Gesture(Gesture::End { dx: st.last.0, dy: st.last.1, vx, vy }));
    }
}

/// Release velocity (pad sizes / s): least-squares slope over the last ~80 ms of samples,
/// so one noisy report can't spike the flick. Fingers that stopped before lifting → ~0.
fn velocity(s: &VecDeque<(Instant, f64, f64)>, now: Instant) -> (f64, f64) {
    let Some(&(t_end, ..)) = s.back() else { return (0.0, 0.0) };
    if now.duration_since(t_end).as_secs_f64() > 0.1 {
        return (0.0, 0.0); // held still, then lifted
    }
    let pts: Vec<(f64, f64, f64)> = s.iter().filter(|(t, ..)| t_end.duration_since(*t).as_secs_f64() <= 0.08).map(|&(t, x, y)| (-t_end.duration_since(t).as_secs_f64(), x, y)).collect();
    if pts.len() < 2 {
        return (0.0, 0.0);
    }
    let n = pts.len() as f64;
    let (mt, mx, my) = pts.iter().fold((0.0, 0.0, 0.0), |a, p| (a.0 + p.0 / n, a.1 + p.1 / n, a.2 + p.2 / n));
    let var: f64 = pts.iter().map(|p| (p.0 - mt).powi(2)).sum();
    if var < 1e-9 {
        return (0.0, 0.0);
    }
    let cx: f64 = pts.iter().map(|p| (p.0 - mt) * (p.1 - mx)).sum();
    let cy: f64 = pts.iter().map(|p| (p.0 - mt) * (p.2 - my)).sum();
    (cx / var, cy / var)
}

// ───────────────────────────── plugin ─────────────────────────────

struct Gestures;

impl Plugin for Gestures {
    fn name(&self) -> &'static str {
        "gestures"
    }

    fn init(&mut self) {
        ENABLED.with(|e| e.set(settings().gestures));
        crate::win::set_raw_input_handler(on_input);
        let dev = RAWINPUTDEVICE { usUsagePage: PAGE_DIGITIZER, usUsage: 0x05, dwFlags: RIDEV_INPUTSINK, hwndTarget: crate::win::msg_hwnd() };
        let _ = unsafe { RegisterRawInputDevices(&[dev], std::mem::size_of::<RAWINPUTDEVICE>() as u32) };
    }

    fn event(&mut self, ev: &Event) {
        if let Event::ThemeChanged = ev {
            let on = settings().gestures;
            ENABLED.with(|e| e.set(on));
            // Switched off mid-swipe: resolve the gesture so listeners never wait forever.
            if !on {
                ST.with(|s| {
                    let mut st = s.borrow_mut();
                    if st.active {
                        st.active = false;
                        let (dx, dy) = st.last;
                        event::post(Event::Gesture(Gesture::End { dx, dy, vx: 0.0, vy: 0.0 }));
                    }
                });
            }
        }
    }
}

/// Windows' own three-finger swipes still configured? (Missing value = Windows default = on.)
fn windows_gestures_active() -> bool {
    if cfg!(test) {
        return false; // unit tests exercise the state machine, not this machine's settings
    }
    let mut v = 0u32;
    let mut sz = 4u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, w!(r"Software\Microsoft\Windows\CurrentVersion\PrecisionTouchPad"), w!("ThreeFingerSlideEnabled"), RRF_RT_REG_DWORD, None, Some(&mut v as *mut _ as _), Some(&mut sz))
    };
    r != ERROR_SUCCESS || v != 0
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Gestures)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_finger_swipe_emits_start_move_end() {
        let mut st = State { armed: true, ..Default::default() };
        frame(&mut st, &[(0.5, 0.5), (0.6, 0.5), (0.55, 0.6)]);
        assert!(st.active);
        frame(&mut st, &[(0.5, 0.3), (0.6, 0.3), (0.55, 0.4)]);
        assert!((st.last.1 + 0.2).abs() < 1e-9);
        frame(&mut st, &[(0.5, 0.3)]);
        assert!(!st.active && !st.armed);
        frame(&mut st, &[]);
        assert!(st.armed);
    }

    #[test]
    fn velocity_is_a_robust_slope() {
        let t0 = Instant::now();
        let ms = |m: u64| t0 + std::time::Duration::from_millis(m);
        // Steady 1 pad/s with one noisy report in the middle.
        let mut s: VecDeque<(Instant, f64, f64)> = (0..9).map(|i| (ms(i * 10), i as f64 * 0.01, 0.0)).collect();
        s[4].1 += 0.01;
        let (vx, vy) = velocity(&s, ms(80));
        assert!((vx - 1.0).abs() < 0.1, "{vx}");
        assert!(vy.abs() < 1e-9);
        // Fingers held still before lifting → no flick.
        assert_eq!(velocity(&s, ms(300)), (0.0, 0.0));
    }
}
