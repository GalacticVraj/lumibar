//! Battery health guard. While charging, a toast at 80% ("unplug to keep it healthy") and one at
//! 100% — at most once each per charge session, silent when a manufacturer charge limit holds
//! the level. Also reads battery wear (full-charge vs design capacity, cycle count) once a day
//! for the tray's battery sheet. One 30 s timer; nothing per frame.

use std::cell::Cell;
use std::time::Instant;

use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::UI::Composition::{ContainerVisual, Visual};

use super::Plugin;
use crate::event::{Event, MouseKind};
use crate::gfx::*;
use crate::theme::{palette, settings};
use crate::ui::{Label, View};
use crate::win;

/// Show the 80% toast now (preview; posted via win::WM_POKE_NEXUS).
pub const TIMER_PREVIEW: usize = 0xBA80;
const TIMER_POLL: usize = 0xBA81;
const TIMER_HIDE: usize = 0xBA82;
const GREEN: windows::UI::Color = rgba(48, 209, 88, 255);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Health {
    /// Full-charge capacity as % of design capacity (≤ 100).
    pub pct: u32,
    pub cycles: u32,
}

thread_local! {
    static HEALTH: Cell<Option<Health>> = const { Cell::new(None) };
    static LIMITED: Cell<bool> = const { Cell::new(false) };
}

/// Last battery wear reading (None: no battery, or the driver doesn't report capacities).
pub fn health() -> Option<Health> {
    HEALTH.with(|h| h.get())
}

/// A charge limit is holding the level below full (seen while plugged in).
pub fn charge_limited() -> bool {
    LIMITED.with(|l| l.get())
}

fn health_pct(full: u32, design: u32) -> Option<u32> {
    (design > 0 && full > 0).then(|| ((full as u64 * 100 / design as u64) as u32).min(100))
}

/// Design vs full-charge capacity and cycle count from the first battery's driver.
fn read_health() -> Option<Health> {
    use windows::core::PCWSTR;
    use windows::Win32::Devices::DeviceAndDriverInstallation::{SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W};
    use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE};
    use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
    use windows::Win32::System::Power::{BatteryInformation, BATTERY_INFORMATION, BATTERY_QUERY_INFORMATION, GUID_DEVICE_BATTERY, IOCTL_BATTERY_QUERY_INFORMATION, IOCTL_BATTERY_QUERY_TAG};
    use windows::Win32::System::IO::DeviceIoControl;
    unsafe {
        let set = SetupDiGetClassDevsW(Some(&GUID_DEVICE_BATTERY), PCWSTR::null(), None, DIGCF_PRESENT | DIGCF_DEVICEINTERFACE).ok()?;
        let mut idata = SP_DEVICE_INTERFACE_DATA { cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32, ..Default::default() };
        let found = SetupDiEnumDeviceInterfaces(set, None, &GUID_DEVICE_BATTERY, 0, &mut idata).is_ok();
        let mut path: Vec<u16> = Vec::new();
        if found {
            // The detail struct is variable-length: cbSize is the fixed part, the path follows.
            let mut buf = vec![0u64; 512];
            let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(set, &idata, Some(detail), (buf.len() * 8) as u32, None, None).is_ok() {
                let p = std::ptr::addr_of!((*detail).DevicePath) as *const u16;
                let mut n = 0;
                while *p.add(n) != 0 && n < 1500 {
                    n += 1;
                }
                path = std::slice::from_raw_parts(p, n).to_vec();
                path.push(0);
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(set);
        if path.is_empty() {
            return None;
        }
        let h = CreateFileW(PCWSTR(path.as_ptr()), (GENERIC_READ | GENERIC_WRITE).0, FILE_SHARE_READ | FILE_SHARE_WRITE, None, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, None).ok()?;
        let mut out = None;
        let (wait, mut tag, mut got) = (0u32, 0u32, 0u32);
        if DeviceIoControl(h, IOCTL_BATTERY_QUERY_TAG, Some(&wait as *const _ as _), 4, Some(&mut tag as *mut _ as _), 4, Some(&mut got), None).is_ok() && tag != 0 {
            let q = BATTERY_QUERY_INFORMATION { BatteryTag: tag, InformationLevel: BatteryInformation, AtRate: 0 };
            let mut bi = BATTERY_INFORMATION::default();
            if DeviceIoControl(h, IOCTL_BATTERY_QUERY_INFORMATION, Some(&q as *const _ as _), std::mem::size_of::<BATTERY_QUERY_INFORMATION>() as u32, Some(&mut bi as *mut _ as _), std::mem::size_of::<BATTERY_INFORMATION>() as u32, Some(&mut got), None).is_ok() {
                out = health_pct(bi.FullChargedCapacity, bi.DesignedCapacity).map(|pct| Health { pct, cycles: bi.CycleCount });
            }
        }
        let _ = CloseHandle(h);
        out
    }
}

#[derive(Debug, PartialEq)]
enum Say {
    Nothing,
    AtLimit,
    Full,
}

/// One charge session (plugged in → unplugged).
#[derive(Default)]
struct Session {
    plugged: bool,
    /// The session started below the limit (only then is "reached the limit" news).
    started_low: bool,
    warned_limit: bool,
    warned100: bool,
    /// Consecutive polls on AC, 75–99%, not charging: a charge limit is holding the level.
    held: u32,
    limited: bool,
}

impl Session {
    /// `limit` = the unplug reminder level (`battery_limit`); 100 means only the full one.
    fn step(&mut self, ac: bool, charging: bool, level: u8, limit: u8) -> Say {
        if !ac {
            *self = Session::default();
            return Say::Nothing;
        }
        if !self.plugged {
            self.plugged = true;
            self.started_low = level < limit;
        }
        if !charging && (75..100).contains(&level) {
            self.held += 1;
            if self.held >= 2 {
                self.limited = true;
            }
        } else if charging {
            self.held = 0;
        }
        if self.limited {
            return Say::Nothing;
        }
        if level >= 100 && !self.warned100 {
            self.warned100 = true;
            self.warned_limit = true;
            return Say::Full;
        }
        if limit < 100 && level >= limit && charging && self.started_low && !self.warned_limit {
            self.warned_limit = true;
            return Say::AtLimit;
        }
        Say::Nothing
    }
}

/// "▮ Battery at 80% · unplug to keep it healthy"
struct Card {
    root: ContainerVisual,
    label: Label,
    w: f32,
    h: f32,
}

impl Card {
    fn new(text: &str) -> Card {
        let p = palette();
        let root = container();
        let h = s(22.0);
        let glyph = Label::new("\u{E83F}", Font::icon(14.0), GREEN, 40.0);
        glyph.pos(0.0, ((h - glyph.h) / 2.0).round());
        let label = Label::new(text, Font::semibold(13.0), p.text, s(380.0));
        let lx = glyph.w + s(8.0);
        label.pos(lx, ((h - label.h) / 2.0).round());
        add(&root, &glyph.visual);
        add(&root, &label.visual);
        Card { root, w: lx + label.w + s(2.0), label, h }
    }
}

impl View for Card {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn theme_changed(&mut self) {
        self.label.set_color(palette().text);
    }
}

struct BatteryGuard {
    session: Session,
    toast: Option<crate::toast::Toast>,
    /// When wear was last read (re-read once a day).
    read_at: Option<Instant>,
}

impl BatteryGuard {
    fn say(&mut self, text: &str) {
        if self.toast.is_none() {
            self.toast = crate::toast::Toast::new().ok();
        }
        if let Some(t) = &mut self.toast {
            t.show(Box::new(Card::new(text)));
            win::set_timer(TIMER_HIDE, 12_000);
        }
    }

    fn hide(&mut self) {
        win::kill_timer(TIMER_HIDE);
        if let Some(t) = &mut self.toast {
            t.hide();
        }
    }

    fn poll(&mut self) {
        if self.read_at.map_or(true, |t| t.elapsed().as_secs() > 86_400) {
            self.read_at = Some(Instant::now());
            HEALTH.with(|h| h.set(read_health()));
        }
        let mut ps = SYSTEM_POWER_STATUS::default();
        if unsafe { GetSystemPowerStatus(&mut ps) }.is_err() || ps.BatteryFlag & 128 != 0 || ps.BatteryLifePercent > 100 {
            return;
        }
        let ac = ps.ACLineStatus == 1;
        let level = ps.BatteryLifePercent;
        let say = self.session.step(ac, ps.BatteryFlag & 8 != 0, level, limit());
        LIMITED.with(|l| l.set(self.session.limited));
        if !settings().battery_guard || super::eyecare::locked() {
            return;
        }
        match say {
            Say::AtLimit => self.say(&format!("Battery at {level}% \u{00B7} unplug to keep it healthy")),
            Say::Full => self.say("Fully charged \u{00B7} unplug to protect your battery"),
            Say::Nothing => {}
        }
    }
}

impl Plugin for BatteryGuard {
    fn name(&self) -> &'static str {
        "battery"
    }

    fn init(&mut self) {
        self.poll();
        win::set_timer(TIMER_POLL, 30_000);
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Timer(TIMER_POLL) => self.poll(),
            Event::Timer(TIMER_HIDE) => self.hide(),
            Event::Timer(TIMER_PREVIEW) => self.say(&format!("Battery at {}% \u{00B7} unplug to keep it healthy", limit())),
            Event::Mouse { win: id, ev } if self.toast.as_ref().is_some_and(|t| t.id() == *id) && matches!(ev.kind, MouseKind::Down(_)) => self.hide(),
            _ => {}
        }
    }
}

fn limit() -> u8 {
    settings().battery_limit.clamp(50, 100) as u8
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(BatteryGuard { session: Session::default(), toast: None, read_at: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warns_at_80_then_100_once_each() {
        let mut s = Session::default();
        assert_eq!(s.step(true, true, 60, 80), Say::Nothing);
        assert_eq!(s.step(true, true, 80, 80), Say::AtLimit);
        assert_eq!(s.step(true, true, 85, 80), Say::Nothing);
        assert_eq!(s.step(true, true, 99, 80), Say::Nothing);
        assert_eq!(s.step(true, false, 100, 80), Say::Full);
        assert_eq!(s.step(true, false, 100, 80), Say::Nothing);
    }

    #[test]
    fn unplug_resets_and_high_start_skips_80() {
        let mut s = Session::default();
        s.step(true, true, 70, 80);
        assert_eq!(s.step(true, true, 81, 80), Say::AtLimit);
        s.step(false, false, 81, 80); // unplugged
        assert_eq!(s.step(true, true, 85, 80), Say::Nothing); // plugged in above 80: no 80% nag
        assert_eq!(s.step(true, false, 100, 80), Say::Full);
    }

    #[test]
    fn charge_limit_stays_silent() {
        let mut s = Session::default();
        s.step(true, true, 70, 80);
        assert_eq!(s.step(true, false, 80, 80), Say::Nothing); // limit holds it (1st poll)
        assert_eq!(s.step(true, false, 80, 80), Say::Nothing);
        assert!(s.limited);
        assert_eq!(s.step(true, false, 80, 80), Say::Nothing);
    }

    #[test]
    fn custom_limit() {
        let mut s = Session::default();
        assert_eq!(s.step(true, true, 60, 70), Say::Nothing);
        assert_eq!(s.step(true, true, 70, 70), Say::AtLimit);
        let mut s = Session::default();
        s.step(true, true, 60, 100);
        assert_eq!(s.step(true, true, 99, 100), Say::Nothing); // 100: only the full reminder
        assert_eq!(s.step(true, false, 100, 100), Say::Full);
    }

    #[test]
    fn health_math() {
        assert_eq!(health_pct(45_500, 50_000), Some(91));
        assert_eq!(health_pct(52_000, 50_000), Some(100));
        assert_eq!(health_pct(0, 50_000), None);
        assert_eq!(health_pct(40_000, 0), None);
    }
}
