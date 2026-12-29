//! The island pill the call features share: a coloured dot, a short tag and one line of text.

use windows::UI::Composition::{ContainerVisual, Visual};

use crate::gfx::*;
use crate::island;
use crate::theme::palette;
use crate::ui::{Fill, Label, View};

/// "● Talk time · You've talked 70%".
pub(super) struct CallView {
    root: ContainerVisual,
    text: Label,
    w: f32,
    tip: &'static str,
}

impl CallView {
    pub(super) fn new(tag: &str, color: windows::UI::Color, q: &str, tip: &'static str) -> CallView {
        let p = palette();
        let root = container();
        let h = island::content_height();
        let d = s(8.0);
        let dot = Fill::new(color);
        dot.frame(s(2.0), ((h - d) / 2.0).round(), d, d, d / 2.0);
        let who = Label::new(&format!("{tag} \u{00B7}"), Font::semibold(13.0), color, s(160.0));
        let wx = s(2.0) + d + s(8.0);
        who.pos(wx, ((h - who.h) / 2.0).round());
        let text = Label::new(q, Font::semibold(13.0), p.text, s(560.0));
        let tx = wx + who.w + s(6.0);
        text.pos(tx, ((h - text.h) / 2.0).round());
        for v in [&dot.visual, &who.visual, &text.visual] {
            add(&root, v);
        }
        CallView { root, w: tx + text.w + s(2.0), text, tip }
    }
}

impl View for CallView {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, island::content_height())
    }
    fn theme_changed(&mut self) {
        self.text.set_color(palette().text);
    }
    fn tip(&self) -> Option<(String, f32)> {
        Some((self.tip.into(), self.w / 2.0))
    }
}
