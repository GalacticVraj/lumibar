//! Wi-Fi places: set the PC up the way you like it on a network (power mode, volume, Quiet), click
//! "Remember" in Settings > System, and that setup comes back every time you join that Wi-Fi.
//! Applied once per connection, so changing things afterwards sticks until you reconnect.

use super::notify::{self, Icon};
use super::tray::{self, audio::Endpoint, MODE_NAMES};
use super::Plugin;
use crate::event::Event;
use crate::theme::{self, settings, Place};
use crate::win;

const TIMER_POLL: usize = 0x8E60;
const POLL_MS: u32 = 5000;

/// "Efficiency · 30% · Quiet" (what a place sets).
pub(crate) fn describe(p: &Place) -> String {
    let mut bits: Vec<String> = Vec::new();
    if let Some(m) = p.power.filter(|&m| m < MODE_NAMES.len()) {
        bits.push(MODE_NAMES[m].into());
    }
    match p.volume {
        Some(0) => bits.push("Muted".into()),
        Some(v) => bits.push(format!("{v}%")),
        None => {}
    }
    if p.quiet {
        bits.push("Quiet".into());
    }
    if bits.is_empty() {
        "Nothing to change".into()
    } else {
        bits.join(" \u{00B7} ")
    }
}

/// The current setup, as a place for `ssid`.
pub(crate) fn current(ssid: String) -> Place {
    let volume = Endpoint::open(false).map(|e| if e.muted() { 0 } else { (e.level() * 100.0).round() as u32 });
    Place { ssid, power: tray::power_mode(), volume, quiet: settings().quiet }
}

/// Save how the PC is set up right now for the connected Wi-Fi. Returns the network name.
pub(crate) fn remember() -> Option<String> {
    let ssid = tray::wifi_ssid()?;
    let p = current(ssid.clone());
    theme::update(|s| {
        s.places.retain(|x| x.ssid != p.ssid);
        s.places.push(p);
    });
    Some(ssid)
}

/// Picked on the Wi-Fi card: this network puts back power mode `mode` from now on. What else it
/// puts back stays as it was; a new one changes nothing else.
pub(crate) fn remember_power(ssid: &str, mode: usize) {
    theme::update(|s| {
        s.places_on = true;
        let quiet = s.quiet;
        match s.places.iter_mut().find(|p| p.ssid == ssid) {
            Some(p) => p.power = Some(mode),
            None => s.places.push(Place { ssid: ssid.into(), power: Some(mode), volume: None, quiet }),
        }
    });
}

pub(crate) fn forget(ssid: &str) {
    theme::update(|s| s.places.retain(|p| p.ssid != ssid));
}

fn apply(p: &Place) {
    if let Some(m) = p.power.filter(|&m| m < MODE_NAMES.len()) {
        tray::set_power_mode(m);
    }
    if let (Some(v), Some(ep)) = (p.volume, Endpoint::open(false)) {
        if v == 0 {
            ep.set_mute(true);
        } else {
            ep.set_level(v as f32 / 100.0);
        }
    }
    if settings().quiet != p.quiet {
        let q = p.quiet;
        theme::update(|s| s.quiet = q);
    }
    let v = notify::toast(Icon::Glyph("\u{E707}", notify::GREEN), &p.ssid, &describe(p));
    notify::transient("place", 50, 3.0, v, None);
}

struct Places {
    /// The network seen on the last poll ("" = none yet / not on Wi-Fi).
    last: String,
}

impl Places {
    fn poll(&mut self) {
        let ssid = tray::wifi_ssid().unwrap_or_default();
        if ssid == self.last {
            return;
        }
        self.last = ssid.clone();
        let st = settings();
        if !st.places_on || ssid.is_empty() {
            return;
        }
        if let Some(p) = st.places.iter().find(|p| p.ssid == ssid) {
            apply(p);
        }
    }
}

impl Plugin for Places {
    fn name(&self) -> &'static str {
        "places"
    }
    fn init(&mut self) {
        win::set_timer(TIMER_POLL, POLL_MS);
    }
    fn event(&mut self, ev: &Event) {
        if let Event::Timer(TIMER_POLL) = ev {
            self.poll();
        }
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Places { last: String::new() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_what_a_place_sets() {
        let p = Place { ssid: "CAMPUS-WIFI".into(), power: Some(0), volume: Some(30), quiet: true };
        assert_eq!(describe(&p), "Efficiency \u{00B7} 30% \u{00B7} Quiet");
        assert_eq!(describe(&Place { volume: Some(0), ..Default::default() }), "Muted");
        assert_eq!(describe(&Place { power: Some(9), ..Default::default() }), "Nothing to change");
    }
}
