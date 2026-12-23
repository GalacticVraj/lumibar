//! Plugin system. Every feature beyond the dock core is a plugin: it receives the event
//! stream, may host views in the island / sheet / dock tray, and may own its own windows.
//!
//! Plugin contract:
//! - `init` runs once on the UI thread after the dock exists.
//! - `event` sees every event (filter by your own window ids for `Mouse`/`Key`).
//! - `tick` is called every animation frame; return true while you are animating
//!   (call `motion::request_frame()` to start frames from an event handler).
//! - Talk to the core through `island::show/hide`, `sheet::open/close`, `dock::set_tray`,
//!   `event::action(Action::…)`, `event::run_on_ui(…)` for async completions.

use crate::event::Event;

pub mod claude;
pub mod clipboard;
pub mod corners;
pub mod focus;
pub mod fun;
pub mod gcal;
pub mod guide;
pub mod heat;
pub mod meetkeys;
pub mod gestures;
pub mod media;
pub mod multitask;
pub mod namecall;
pub mod news;
pub mod notes;
pub mod notify;
pub mod whatsapp;
pub mod battery;
pub mod board;
pub mod files;
pub mod calendar;
pub mod charge;
pub mod cleanup;
pub mod drain;
pub mod eyecare;
pub mod snippets;
pub mod selection;
pub mod ocr;
pub mod phonedrop;
pub mod shelf;
pub mod places;
pub mod portal;
pub mod presenter;
pub mod remote;
pub mod screentime;
pub mod search;
pub mod settings_ui;
pub mod sharesafe;
pub mod shots;
pub mod signin;
pub mod sitelogo;
pub mod spotlight;
pub mod talktime;
pub mod tiling;
pub mod tray;
pub mod tune;
pub mod webview;

pub trait Plugin {
    fn name(&self) -> &'static str;
    fn init(&mut self) {}
    fn event(&mut self, _ev: &Event) {}
    fn tick(&mut self, _dt: f64) -> bool {
        false
    }
    fn shutdown(&mut self) {}
}

/// Modules that can be switched off whole (Settings > Customize): nothing else needs them. One
/// that is off never starts, its shortcuts go to the app in front and search hides its commands.
/// (The rest have their own switches in Settings, or are what LumiBar is made of.)
pub const OPTIONAL: [&str; 11] = ["media", "clipboard", "notes", "ocr", "phonedrop", "tiling", "spotlight", "meetkeys", "signin", "charge", "news"];

/// What was off when LumiBar started.
static OFF: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// Is module `name` running? Any thread; cheap enough for the keyboard hook.
pub fn on(name: &str) -> bool {
    // The two phone remotes run on Phone Drop's server.
    let name = if matches!(name, "presenter" | "remote") { "phonedrop" } else { name };
    !(OPTIONAL.contains(&name) && OFF.get().is_some_and(|o| o.iter().any(|n| n == name)))
}

/// A short note in the island.
pub fn say(title: &str, sub: &str) {
    notify::transient("lumibar-note", 60, 6.0, notify::toast(notify::Icon::Glyph("\u{E946}", notify::ORANGE), title, sub), None);
}

pub fn all() -> Vec<Box<dyn Plugin>> {
    let _ = OFF.set(crate::theme::settings().modules_off.clone());
    let mut all = every();
    all.retain(|p| on(p.name()));
    all
}

fn every() -> Vec<Box<dyn Plugin>> {
    vec![
        media::create(),
        notify::create(),
        whatsapp::create(),
        tray::create(),
        calendar::create(),
        search::create(),
        multitask::create(),
        gestures::create(),
        settings_ui::create(),
        focus::create(),
        fun::create(),
        screentime::create(),
        tiling::create(),
        clipboard::create(),
        ocr::create(),
        corners::create(),
        phonedrop::create(),
        presenter::create(),
        remote::create(),
        charge::create(),
        battery::create(),
        drain::create(),
        heat::create(),
        places::create(),
        cleanup::create(),
        eyecare::create(),
        snippets::create(),
        selection::create(),
        claude::create(),
        board::create(),
        shots::create(),
        news::create(),
        notes::create(),
        spotlight::create(),
        meetkeys::create(),
        guide::create(),
        files::create(),
        signin::create(),
    ]
}

#[cfg(test)]
mod tests {
    #[test]
    fn optional_modules_exist_and_are_on_by_default() {
        for m in super::OPTIONAL {
            assert!(include_str!("mod.rs").contains(&format!("        {m}::create(),")), "{m}");
            assert!(super::on(m), "{m}");
        }
        assert!(super::on("presenter") && super::on("search"));
    }
}
