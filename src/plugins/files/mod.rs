//! Lumi Files: LumiBar's file manager. A window hosting one embedded page (`assets/files/`)
//! that browses real folders through a token-protected loopback API.
//!
//! `fsx` lists, watches and searches the file system; `shell` does what needs the Windows
//! shell (thumbnails, open); `api` serves the page; `host` is the window.

pub mod api;
mod contents;
pub mod fsx;
mod imgdim;
pub mod insights;
pub mod ops;
pub mod selection;
pub mod takeover;
pub mod host;
pub mod shell;

use super::Plugin;
use crate::event::Event;

struct Files;

impl Plugin for Files {
    fn name(&self) -> &'static str {
        "files"
    }
    fn init(&mut self) {
        api::start();
        note_wallpaper();
        crate::win::set_timer(host::TIMER_PREWARM, host::PREWARM_MS);
        takeover::set(crate::theme::settings().files_takeover);
    }
    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Timer(host::TIMER_OPEN) => host::open(None),
            Event::Timer(host::TIMER_RELEASE) => host::release(),
            Event::Timer(host::TIMER_DEADLINE) => host::deadline(),
            Event::Timer(host::TIMER_PAINT) => host::painted(),
            Event::Timer(host::TIMER_PREWARM) => host::prewarm(),
            Event::Timer(takeover::TIMER_CATCH) => takeover::tick(),
            Event::Shell(crate::event::ShellEv::Shown(h)) => takeover::on_shown(*h),
            Event::ThemeChanged => {
                note_wallpaper();
                let on = crate::theme::settings().files_takeover;
                if on != takeover::ON.load(std::sync::atomic::Ordering::Relaxed) {
                    takeover::set(on);
                }
            }
            _ => {}
        }
    }
    fn shutdown(&mut self) {
        // Folders go back to Explorer while LumiBar isn't running.
        takeover::set(false);
        host::shutdown();
    }
}

/// The wallpaper's main colour (0xRRGGBB, 0 = not known yet), for the page's palette.
pub static WALL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn note_wallpaper() {
    if let Some(c) = crate::theme::wallpaper_color() {
        WALL.store(((c.R as u32) << 16) | ((c.G as u32) << 8) | c.B as u32 | 0x0100_0000, std::sync::atomic::Ordering::Relaxed);
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Files)
}
