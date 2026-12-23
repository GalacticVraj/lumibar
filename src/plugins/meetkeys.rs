//! Meeting keys: when a call starts, a small card at the top lists the call shortcuts for 12 s
//! (private notes, mute, spotlight, the wallpaper topic), because they're easy to forget
//! mid-call. Hidden from screen share and recordings, like the notes card. Win+Space →
//! "meeting keys" shows it again any time; a click closes it.

use windows::Win32::UI::WindowsAndMessaging::{SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE};
use windows::UI::Composition::{ContainerVisual, Visual};

use super::Plugin;
use crate::event::{Btn, Event, Hotkey, MouseEv, MouseKind};
use crate::gfx::*;
use crate::theme::palette;
use crate::toast::Toast;
use crate::ui::{Label, View};
use crate::win;

const TIMER_HIDE: usize = 0x6D4B;
const SHOW_MS: u32 = 12_000;

/// (keys, what they do)
pub const KEYS: [(&str, &str); 5] = [
    ("Right Alt  Right Alt", "Private notes / teleprompter (hidden from share)"),
    ("Shift  Shift", "Mute / unmute the mic"),
    ("Ctrl + Shift + Space", "Spotlight your cursor (Esc to stop)"),
    ("Win + Space \u{2192} topic \u{2026}", "What your share wallpaper says"),
    ("Win + Plus", "Zoom in (Win + Esc to stop)"),
];

struct KeysView {
    root: ContainerVisual,
    labels: Vec<Label>,
    w: f32,
    h: f32,
}

impl KeysView {
    fn new() -> KeysView {
        let p = palette();
        let root = container();
        let head = Label::new("Meeting keys", Font::display(15.0, 600), p.text, s(400.0));
        let sub = Label::new("only you can see this", Font::text(11.5), p.subtext, s(200.0));
        head.pos(0.0, 0.0);
        sub.pos(head.w + s(10.0), (head.h - sub.h) / 2.0 + s(1.0));
        let key_w = s(190.0);
        let mut y = head.h + s(10.0);
        let mut labels = vec![head, sub];
        for (k, what) in KEYS {
            let kl = Label::new(k, Font::semibold(12.5), p.accent, key_w);
            let wl = Label::new(what, Font::text(12.5), p.text, s(330.0));
            let row_h = kl.h.max(wl.h);
            kl.pos(0.0, y + (row_h - kl.h) / 2.0);
            wl.pos(key_w + s(12.0), y + (row_h - wl.h) / 2.0);
            y += row_h + s(6.0);
            labels.push(kl);
            labels.push(wl);
        }
        for l in &labels {
            add(&root, &l.visual);
        }
        KeysView { root, labels, w: key_w + s(12.0) + s(330.0), h: y - s(6.0) }
    }
}

impl View for KeysView {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        if matches!(ev.kind, MouseKind::Up(Btn::Left)) {
            crate::event::post(Event::Timer(TIMER_HIDE));
        }
        true
    }
    fn theme_changed(&mut self) {
        let _ = &self.labels;
    }
}

#[derive(Default)]
struct MeetKeys {
    card: Option<Toast>,
}

impl Plugin for MeetKeys {
    fn name(&self) -> &'static str {
        "meetkeys"
    }

    fn event(&mut self, ev: &Event) {
        match ev {
            Event::Hotkey(Hotkey::MeetKeys) => {
                if self.card.is_none() {
                    self.card = Toast::new().ok();
                    if let Some(c) = &self.card {
                        let _ = unsafe { SetWindowDisplayAffinity(c.hwnd(), WDA_EXCLUDEFROMCAPTURE) };
                    }
                }
                if let Some(c) = &mut self.card {
                    c.show_with_radius(Box::new(KeysView::new()), Some(s(18.0)));
                    win::set_timer(TIMER_HIDE, SHOW_MS);
                }
            }
            Event::Timer(TIMER_HIDE) => {
                win::kill_timer(TIMER_HIDE);
                if let Some(c) = &mut self.card {
                    c.hide();
                }
            }
            Event::Mouse { win: id, ev } => {
                if let Some(c) = self.card.as_mut().filter(|c| c.id() == *id) {
                    c.mouse(*ev);
                }
            }
            _ => {}
        }
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(MeetKeys::default())
}
