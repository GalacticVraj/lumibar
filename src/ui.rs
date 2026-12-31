//! LumiBar UI kit — a tiny retained widget set built directly on composition visuals.
//! Every interactive element uses the motion engine: hover glows in, press compresses,
//! release settles with a spring. Coordinates are physical px, local to the parent.

use std::cell::RefCell;
use std::rc::Rc;

use windows::core::Interface;
use windows::Win32::Graphics::Imaging::IWICBitmapSource;
use windows::UI::Color;
use windows::UI::Composition::*;

use crate::event::{Btn, MouseEv, MouseKind};
use crate::gfx::{self, *};
use crate::motion::{self, Rect, Spring};
use crate::theme::palette;

// ───────────────────────────── View contract ─────────────────────────────

/// A self-contained piece of UI hosted by the dock island, a sheet, or an overlay.
/// Coordinates passed in are local to the view's origin (px).
pub trait View {
    fn root(&self) -> Visual;
    /// Desired size in px. Hosts read this every frame, so it may animate.
    fn size(&self) -> (f32, f32);
    /// Return true if the event was consumed.
    fn mouse(&mut self, _ev: MouseEv) -> bool {
        false
    }
    fn key(&mut self, _vk: u32, _down: bool) -> bool {
        false
    }
    fn char(&mut self, _ch: char) -> bool {
        false
    }
    /// Advance animations; return true while anything is still moving.
    fn tick(&mut self, _dt: f64) -> bool {
        false
    }
    fn theme_changed(&mut self) {}
    /// Hover hint for the host's shared tooltip: (text, center x in view-local px).
    fn tip(&self) -> Option<(String, f32)> {
        None
    }
    /// The host removed this view.
    fn closed(&mut self) {}
    /// A fresh standalone copy for the fullscreen toast (island alerts while the dock is hidden).
    fn mirror(&self) -> Option<Box<dyn View>> {
        None
    }
}

pub type ViewRc = Rc<RefCell<dyn View>>;

pub fn view<V: View + 'static>(v: V) -> ViewRc {
    Rc::new(RefCell::new(v))
}

// ───────────────────────────── Glass material ─────────────────────────────

/// The LumiBar material: host-backdrop blur + tint + specular rim + soft outside shadow,
/// all clipped to an anti-aliased rounded rect that can morph every frame.
pub struct Glass {
    pub root: ContainerVisual,
    shadow: SpriteVisual,
    shadow_src: Option<Shadow>,
    backdrop: SpriteVisual,
    backdrop_clip: RoundClip,
    tint: SpriteVisual,
    tint_brush: CompositionColorBrush,
    tint_clip: RoundClip,
    rim: ShapeVisual,
    rim_geom: CompositionRoundedRectangleGeometry,
    rim_brush: CompositionLinearGradientBrush,
    strong: bool,
    pub rect: Rect,
    pub radius: f64,
}

impl Glass {
    /// `strong` = denser tint (sheets with lots of text). `shadow_radius` px for the shadow mask.
    pub fn new(strong: bool, shadow_radius: f32) -> Glass {
        let c = comp();
        let root = container();
        let shadow_src = Shadow::new(shadow_radius, s(28.0), s(10.0), 0.5).ok();
        let shadow = sprite();
        if let Some(sh) = &shadow_src {
            let _ = shadow.SetBrush(&sh.brush);
        }
        let backdrop = sprite();
        if let Ok(b) = c.CreateHostBackdropBrush() {
            let _ = backdrop.SetBrush(&b);
        }
        let backdrop_clip = RoundClip::attach(&backdrop);
        let tint_brush = color_brush(Color::default());
        let tint = sprite();
        let _ = tint.SetBrush(&tint_brush);
        let tint_clip = RoundClip::attach(&tint);
        let rim = c.CreateShapeVisual().unwrap();
        let rim_geom = c.CreateRoundedRectangleGeometry().unwrap();
        let rim_shape = c.CreateSpriteShapeWithGeometry(&rim_geom).unwrap();
        let rim_brush = c.CreateLinearGradientBrush().unwrap();
        let _ = rim_brush.SetStartPoint(v2(0.0, 0.0));
        let _ = rim_brush.SetEndPoint(v2(0.0, 1.0));
        let _ = rim_shape.SetStrokeBrush(&rim_brush);
        let _ = rim_shape.SetStrokeThickness(s(1.0).max(1.0));
        let _ = rim.Shapes().and_then(|sh| sh.Append(&rim_shape));
        for v in [&shadow.cast::<Visual>().unwrap(), &backdrop.cast().unwrap(), &tint.cast().unwrap(), &rim.cast().unwrap()] {
            add(&root, v);
        }
        let mut g = Glass { root, shadow, shadow_src, backdrop, backdrop_clip, tint, tint_brush, tint_clip, rim, rim_geom, rim_brush, strong, rect: Rect::default(), radius: 0.0 };
        g.apply_theme();
        g
    }

    pub fn apply_theme(&mut self) {
        let p = palette();
        let _ = self.tint_brush.SetColor(if self.strong { p.fill_strong } else { p.fill });
        self.backdrop.visible(p.backdrop);
        // Blur amount: the frosted layer fades in over the crisp view behind the glass.
        // Text sheets (strong) always fully frosted, so the page behind never shows crisp through text.
        self.backdrop.opacity(if self.strong { 1.0 } else { (0.25 + 0.75 * p.blur) as f32 });
        self.shadow.opacity(p.shadow as f32);
        if let Ok(stops) = self.rim_brush.ColorStops() {
            let _ = stops.Clear();
            let c = comp();
            let _ = stops.Append(&c.CreateColorGradientStopWithOffsetAndColor(0.0, p.rim_top).unwrap());
            let _ = stops.Append(&c.CreateColorGradientStopWithOffsetAndColor(0.45, with_alpha(p.rim_top, p.rim_top.A as f64 / 255.0 * 0.35)).unwrap());
            let _ = stops.Append(&c.CreateColorGradientStopWithOffsetAndColor(1.0, p.rim_bottom).unwrap());
        }
    }

    /// Morph to rect (px, parent-local) with corner radius (px).
    pub fn set(&mut self, r: Rect, radius: f64) {
        self.rect = r;
        self.radius = radius;
        let (x, y, w, h, rad) = (r.x as f32, r.y as f32, r.w as f32, r.h as f32, radius as f32);
        let m = self.shadow_src.as_ref().map(|s| s.margin()).unwrap_or(0.0);
        self.shadow.frame(x - m, y - m, w + 2.0 * m, h + 2.0 * m);
        self.backdrop.frame(x, y, w, h);
        self.backdrop_clip.set(0.0, 0.0, w, h, rad);
        self.tint.frame(x, y, w, h);
        self.tint_clip.set(0.0, 0.0, w, h, rad);
        self.rim.frame(x, y, w, h);
        let half = 0.5;
        let _ = self.rim_geom.SetOffset(v2(half, half));
        let _ = self.rim_geom.SetSize(v2((w - 1.0).max(0.0), (h - 1.0).max(0.0)));
        let rr = (rad - half).max(0.0).min(w / 2.0).min(h / 2.0);
        let _ = self.rim_geom.SetCornerRadius(v2(rr, rr));
    }

    pub fn set_opacity(&self, o: f32) {
        self.root.opacity(o);
    }
}

// ───────────────────────────── primitives ─────────────────────────────

/// Rounded solid fill.
pub struct Fill {
    pub visual: SpriteVisual,
    brush: CompositionColorBrush,
    clip: RoundClip,
    pub color: Color,
}
impl Fill {
    pub fn new(color: Color) -> Fill {
        let brush = color_brush(color);
        let visual = sprite();
        let _ = visual.SetBrush(&brush);
        let clip = RoundClip::attach(&visual);
        Fill { visual, brush, clip, color }
    }
    pub fn frame(&self, x: f32, y: f32, w: f32, h: f32, r: f32) {
        self.visual.frame(x, y, w, h);
        self.clip.set(0.0, 0.0, w, h, r);
    }
    pub fn set_color(&mut self, c: Color) {
        if c != self.color {
            self.color = c;
            let _ = self.brush.SetColor(c);
        }
    }
}

/// Text: one line ellipsized to `max_w`, or every line when the font is `Font::wrapped()`.
pub struct Label {
    pub visual: SpriteVisual,
    surf: Surface,
    text: String,
    font: Font,
    color: Color,
    max_w: f32,
    pub w: f32,
    pub h: f32,
}
impl Label {
    pub fn new(text: &str, font: Font, color: Color, max_w: f32) -> Label {
        let surf = Surface::new(1.0, 1.0).expect("surface");
        let visual = surf.sprite();
        let mut l = Label { visual, surf, text: String::new(), font, color, max_w, w: 0.0, h: 0.0 };
        l.text = text.to_string();
        l.redraw();
        l
    }
    fn redraw(&mut self) {
        let (mw, mh) = measure(&self.text, &self.font, self.max_w);
        let (w, h) = (mw.max(1.0), mh.max(1.0));
        self.w = mw;
        self.h = mh;
        let (text, font, color) = (self.text.clone(), self.font, self.color);
        let _ = self.surf.draw(w, h, |dc| draw_text(dc, &text, &font, 0.0, 0.0, w, h, color));
        self.visual.size(self.surf.w, self.surf.h);
    }
    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn set_text(&mut self, t: &str) {
        if t != self.text {
            self.text = t.to_string();
            self.redraw();
        }
    }
    pub fn set_color(&mut self, c: Color) {
        if c != self.color {
            self.color = c;
            self.redraw();
        }
    }
    pub fn set_max_w(&mut self, w: f32) {
        if (w - self.max_w).abs() > 0.5 {
            self.max_w = w;
            self.redraw();
        }
    }
    pub fn pos(&self, x: f32, y: f32) {
        self.visual.pos(x.round(), y.round());
    }
}

/// Image (icon, album art) with optional rounded corners.
pub struct Img {
    pub visual: SpriteVisual,
    surf: Option<Surface>,
    clip: RoundClip,
}
impl Img {
    pub fn new() -> Img {
        let visual = sprite();
        let clip = RoundClip::attach(&visual);
        Img { visual, surf: None, clip }
    }
    /// Render `src` at `px` × `px_h` pixels (the visual can then scale freely).
    pub fn set_image(&mut self, src: Option<&IWICBitmapSource>, px: f32, px_h: f32) {
        match src {
            None => {
                let _ = self.visual.SetBrush(None::<&CompositionBrush>);
                self.surf = None;
            }
            Some(img) => {
                let mut surf = match self.surf.take() {
                    Some(s) => s,
                    None => Surface::new(px, px_h).expect("surface"),
                };
                let _ = surf.draw(px, px_h, |dc| draw_bitmap(dc, img, 0.0, 0.0, px, px_h));
                let _ = self.visual.SetBrush(&surf.brush);
                self.surf = Some(surf);
            }
        }
    }
    pub fn frame(&self, x: f32, y: f32, w: f32, h: f32, r: f32) {
        self.visual.frame(x, y, w, h);
        self.clip.set(0.0, 0.0, w, h, r);
    }
}

impl Default for Img {
    fn default() -> Self {
        Self::new()
    }
}

// ───────────────────────────── Button ─────────────────────────────

pub enum Content {
    Glyph(Label),
    Text(Label),
}

/// Interactive capsule/circle with hover glow, press compression and spring release.
pub struct Button {
    pub root: ContainerVisual,
    bg: Fill,
    pub content: Content,
    pub rect: Rect,
    pub radius: f32,
    hover: Spring,
    press: Spring,
    inside: bool,
    down: bool,
    pub active: bool,
    /// Draw a resting background even when not hovered.
    pub solid: bool,
    pub enabled: bool,
}

impl Button {
    fn with(content: Content) -> Button {
        let root = container();
        let bg = Fill::new(Color::default());
        add(&root, &bg.visual);
        match &content {
            Content::Glyph(l) | Content::Text(l) => add(&root, &l.visual),
        }
        let mut b = Button {
            root,
            bg,
            content,
            rect: Rect::default(),
            radius: 0.0,
            hover: Spring::new(0.0, motion::SNAPPY),
            press: Spring::new(1.0, motion::PRESS),
            inside: false,
            down: false,
            active: false,
            solid: false,
            enabled: true,
        };
        b.paint();
        b
    }
    /// Icon button using a Segoe Fluent Icons glyph (e.g. "\u{E768}").
    pub fn glyph(glyph: &str, size_dip: f64) -> Button {
        Button::with(Content::Glyph(Label::new(glyph, Font::icon(size_dip), palette().text, 400.0)))
    }
    pub fn text(t: &str, font: Font) -> Button {
        Button::with(Content::Text(Label::new(t, font, palette().text, 600.0)))
    }
    pub fn set_rect(&mut self, r: Rect, radius: f32) {
        self.rect = r;
        self.radius = radius;
        let (w, h) = (r.w as f32, r.h as f32);
        self.root.frame(r.x as f32, r.y as f32, w, h);
        self.bg.frame(0.0, 0.0, w, h, radius);
        match &self.content {
            Content::Glyph(l) | Content::Text(l) => l.pos((w - l.w) / 2.0, (h - l.h) / 2.0),
        }
        self.apply_scale();
    }

    fn paint(&mut self) {
        let p = palette();
        let h = self.hover.get();
        let base = if self.active {
            p.accent
        } else if self.solid {
            mix(p.inner, p.inner_hover, h)
        } else {
            with_alpha(p.inner_hover, h * p.inner_hover.A as f64 / 255.0)
        };
        self.bg.set_color(base);
        let fg = if self.active { p.on_accent } else { p.text };
        match &mut self.content {
            Content::Glyph(l) | Content::Text(l) => l.set_color(if self.enabled { fg } else { with_alpha(fg, 0.35) }),
        }
    }

    fn apply_scale(&self) {
        let s = self.press.f();
        self.root.scale_about(s, self.rect.w as f32 / 2.0, self.rect.h as f32 / 2.0);
    }

    /// Feed a parent-local mouse event. Returns true on click (release inside after press).
    pub fn mouse(&mut self, ev: MouseEv) -> bool {
        if !self.enabled {
            // Disabled under the pointer: drop any hover/press it had while live.
            if self.inside || self.down {
                self.inside = false;
                self.down = false;
                self.hover.set(0.0);
                self.press.set_with(1.0, motion::BOUNCY);
            }
            return false;
        }
        let inside = self.rect.contains(ev.x as f64, ev.y as f64);
        if inside != self.inside && !matches!(ev.kind, MouseKind::Leave) {
            self.inside = inside;
            self.hover.set(if inside { 1.0 } else { 0.0 });
            gfx_hand(inside);
        }
        match ev.kind {
            MouseKind::Leave => {
                if self.inside {
                    self.inside = false;
                    self.hover.set(0.0);
                }
                if self.down {
                    self.down = false;
                    self.press.set_with(1.0, motion::BOUNCY);
                }
                false
            }
            MouseKind::Down(Btn::Left) if inside => {
                self.down = true;
                self.press.set_with(0.88, motion::PRESS);
                true
            }
            MouseKind::Up(Btn::Left) if self.down => {
                self.down = false;
                self.press.set_with(1.0, motion::BOUNCY);
                inside
            }
            MouseKind::Move if self.down && !inside => {
                self.press.set_with(0.96, motion::SNAPPY);
                false
            }
            MouseKind::Move if self.down && inside => {
                self.press.set_with(0.88, motion::PRESS);
                false
            }
            _ => false,
        }
    }

    pub fn tick(&mut self, dt: f64) -> bool {
        let a = self.hover.step(dt);
        let b = self.press.step(dt);
        if a {
            self.paint();
        }
        if b || a {
            self.apply_scale();
        }
        a || b
    }

    pub fn theme_changed(&mut self) {
        self.paint();
    }
}

fn gfx_hand(on: bool) {
    crate::win::set_hand_cursor(on);
}

// ───────────────────────────── Slider ─────────────────────────────

/// VisionOS-style capsule slider: the track thickens under the pointer, fill follows with a spring.
pub struct Slider {
    pub root: ContainerVisual,
    track: Fill,
    fill: Fill,
    glyph: Option<Label>,
    pub rect: Rect,
    pub value: f64,
    shown: Spring,
    grow: Spring,
    drag: bool,
    inside: bool,
    /// A color strip with a round knob, instead of a filled bar.
    knob: bool,
}

impl Slider {
    pub fn new(value: f64, glyph: Option<&str>) -> Slider {
        let p = palette();
        let root = container();
        let track = Fill::new(p.inner_hover);
        let fill = Fill::new(p.text);
        add(&root, &track.visual);
        add(&root, &fill.visual);
        let glyph = glyph.map(|g| {
            let l = Label::new(g, Font::icon(14.0), p.dark.then(|| rgba(20, 20, 24, 230)).unwrap_or(rgba(255, 255, 255, 235)), 100.0);
            add(&root, &l.visual);
            l
        });
        Slider { root, track, fill, glyph, rect: Rect::default(), value, shown: Spring::new(value, motion::SNAPPY), grow: Spring::new(0.0, motion::SNAPPY), drag: false, inside: false, knob: false }
    }

    /// Paint the track with `b` and mark the place with a knob.
    pub fn strip(&mut self, b: &windows::UI::Composition::CompositionLinearGradientBrush) {
        let _ = self.track.visual.SetBrush(b);
        self.knob = true;
    }

    pub fn set_rect(&mut self, r: Rect) {
        self.rect = r;
        self.root.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32);
        self.layout();
    }

    pub fn set_value(&mut self, v: f64) {
        if !self.drag {
            self.value = v.clamp(0.0, 1.0);
            self.shown.set(self.value);
        }
    }

    fn layout(&mut self) {
        let (w, h) = (self.rect.w as f32, self.rect.h as f32);
        let g = self.grow.f();
        let th = h * (0.55 + 0.45 * g);
        let y = (h - th) / 2.0;
        self.track.frame(0.0, y, w, th, th / 2.0);
        if self.knob {
            let d = th + 4.0;
            self.fill.frame((w - d) * self.shown.f().clamp(0.0, 1.0), y - 2.0, d, d, d / 2.0);
            return;
        }
        let fw = (w * self.shown.f()).clamp(th.min(w), w);
        self.fill.frame(0.0, y, fw, th, th / 2.0);
        if let Some(l) = &self.glyph {
            l.pos(th * 0.5, (h - l.h) / 2.0);
            l.visual.opacity(g.max(0.0));
        }
    }

    fn value_at(&self, x: f32) -> f64 {
        ((x as f64 - self.rect.x) / self.rect.w.max(1.0)).clamp(0.0, 1.0)
    }

    /// Returns Some(new_value) while dragging / on click.
    pub fn mouse(&mut self, ev: MouseEv) -> Option<f64> {
        let inside = self.rect.inflate(0.0, 6.0).contains(ev.x as f64, ev.y as f64);
        if inside != self.inside {
            self.inside = inside;
        }
        self.grow.set(if self.inside || self.drag { 1.0 } else { 0.0 });
        match ev.kind {
            MouseKind::Down(Btn::Left) if inside => {
                self.drag = true;
                self.value = self.value_at(ev.x);
                self.shown.set(self.value);
                Some(self.value)
            }
            MouseKind::Move if self.drag => {
                self.value = self.value_at(ev.x);
                self.shown.set(self.value);
                Some(self.value)
            }
            MouseKind::Up(Btn::Left) if self.drag => {
                self.drag = false;
                self.grow.set(if inside { 1.0 } else { 0.0 });
                Some(self.value)
            }
            MouseKind::Wheel(d) if inside => {
                self.value = (self.value + d as f64 * 0.05).clamp(0.0, 1.0);
                self.shown.set(self.value);
                Some(self.value)
            }
            MouseKind::Leave => {
                self.inside = false;
                if !self.drag {
                    self.grow.set(0.0);
                }
                None
            }
            _ => None,
        }
    }

    pub fn dragging(&self) -> bool {
        self.drag
    }

    pub fn tick(&mut self, dt: f64) -> bool {
        let a = self.shown.step(dt);
        let b = self.grow.step(dt);
        if a || b {
            self.layout();
        }
        a || b
    }

    pub fn theme_changed(&mut self) {
        let p = palette();
        self.track.set_color(p.inner_hover);
        self.fill.set_color(p.text);
    }
}

pub use gfx::VisualExt;
