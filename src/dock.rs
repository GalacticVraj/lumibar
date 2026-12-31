//! LumiBar Dock — floating glass pill, bottom center.
//!
//! Magnification is physical: each icon's scale is its own spring chasing a cosine falloff
//! of the pointer distance (measured in the *unmagnified* layout so there is no feedback
//! jitter). Positions are derived from the live scales every frame, so neighbours glide
//! apart and the pill breathes wider in sync. Icons are bottom-anchored and lift slightly,
//! a soft tooltip slides between icons instead of popping.

use std::cell::RefCell;
use std::rc::Rc;

use windows::Foundation::Numerics::Vector3;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::UI::Composition::{ContainerVisual, Desktop::DesktopWindowTarget, Visual};

use windows::core::Interface;

use crate::apps::{self, DockApp};
use crate::event::{self, Action, Btn, MouseEv, MouseKind};
use crate::gfx::*;
use crate::island::Island;
use crate::motion::{self, ease, Rect, Spring, Tween};
use crate::sheet::{self, Anchor, Sheet};
use crate::shell;
use crate::theme::{palette, settings};
use crate::ui::{self, Fill, Glass, Img, Label, View, ViewRc};
use crate::win;

thread_local! {
    static TRAY: RefCell<Option<ViewRc>> = const { RefCell::new(None) };
}

pub const TIMER_PREVIEW: usize = 0x9EE7;
/// Ends an island peek (and the fullscreen alert toast).
pub const TIMER_PEEK: usize = 0x9EE8;

thread_local! {
    static DIM: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

thread_local! {
    static MIC_LIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A microphone is recording: while the dock is tucked away its handle glows red and pulses
/// (the island's "Mic on" pill is hidden then).
pub fn set_mic_live(on: bool) {
    if MIC_LIVE.with(|m| m.replace(on)) != on {
        motion::request_frame();
    }
}

thread_local! {
    /// The tour is showing the dock: it stays up whatever is in front.
    static SHOWCASE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Where the dock and the island rest (screen px).
    static SPOTS: std::cell::Cell<(Rect, Rect)> = const { std::cell::Cell::new((Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 }, Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 })) };
}

pub fn showcase(on: bool) {
    SHOWCASE.set(on);
    motion::request_frame();
}

pub fn spots() -> (Rect, Rect) {
    SPOTS.get()
}

/// Is a microphone recording right now (a call)?
pub fn mic_live() -> bool {
    MIC_LIVE.with(|m| m.get())
}

/// Plugins: dim (and desaturate) dock icons whose app name or any window title contains one
/// of these keywords (case-insensitive). Empty = nothing dimmed. Used by the focus shield.
pub fn set_dim_keywords(words: Vec<String>) {
    DIM.with(|d| *d.borrow_mut() = words.into_iter().map(|w| w.to_lowercase()).filter(|w| !w.is_empty()).collect());
    motion::request_frame();
}

fn is_dimmed(app: &DockApp) -> bool {
    DIM.with(|d| {
        let d = d.borrow();
        if d.is_empty() {
            return false;
        }
        let name = app.name.to_lowercase();
        d.iter().any(|w| name.contains(w.as_str()) || app.windows.iter().any(|&h| shell::find(h).is_some_and(|aw| aw.title.to_lowercase().contains(w.as_str()))))
    })
}

thread_local! {
    /// The app playing music or video now (its media-session id), shown by equaliser bars.
    static PLAYING: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Apps with a new notification you haven't switched to yet (ids and names): a badge.
    static NEWS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// Apps that just got a notification: their icon hops once.
    static HOPS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Media: this app (a media-session id: AUMID, exe or short name) is playing now, or nothing is.
pub fn set_playing(app: Option<String>) {
    if PLAYING.with(|p| p.replace(app.clone())) != app {
        motion::request_frame();
    }
}

/// Notifications: these apps (each an AUMID or app name) just sent one. Their icons hop and
/// keep a badge until you switch to them.
pub fn app_notified(keys: Vec<String>) {
    let keys: Vec<String> = keys.into_iter().filter(|k| !k.trim().is_empty()).collect();
    NEWS.with(|n| {
        let mut n = n.borrow_mut();
        for k in &keys {
            if !n.contains(k) {
                n.push(k.clone());
            }
        }
    });
    HOPS.with(|h| h.borrow_mut().extend(keys));
    motion::request_frame();
}

/// Does an app id from a media session or a notification ("SpotifyAB.SpotifyMusic_…!Spotify",
/// "Spotify.exe", "Chrome", "WhatsApp") name this dock app?
fn app_is(app: &DockApp, key: &str) -> bool {
    let k = key.trim().to_lowercase();
    if k.is_empty() {
        return false;
    }
    let stem = |s: &str| {
        let f = s.rsplit(['\\', '/']).next().unwrap_or(s).to_lowercase();
        f.strip_suffix(".exe").map(str::to_string).unwrap_or(f)
    };
    let ks = stem(&k);
    if let Some(a) = &app.aumid {
        let a = a.to_lowercase();
        if a == k || a.split('!').next() == k.split('!').next() {
            return true;
        }
    }
    if app.exe.as_deref().is_some_and(|e| stem(e) == ks) {
        return true;
    }
    let name = app.name.to_lowercase();
    ks.len() >= 3 && (name == ks || name.split_whitespace().next() == Some(ks.as_str()))
}

/// Plugins: host a compact view at the right end of the dock (the system tray cluster).
pub fn set_tray(v: ViewRc) {
    TRAY.with(|t| *t.borrow_mut() = Some(v));
    motion::request_frame();
}

/// Three bars that dance on the compositor (nothing per frame), 13×10 dip, bottom-aligned.
fn equaliser(color: windows::UI::Color) -> ContainerVisual {
    let eq = container();
    eq.size(sd(13.0) as f32, sd(10.0) as f32);
    let (w, h) = (sd(3.0) as f32, sd(10.0) as f32);
    for (i, (keys, ms)) in [(&[0.35f32, 1.0, 0.5, 0.85, 0.35][..], 820i64), (&[0.9f32, 0.4, 1.0, 0.3, 0.9][..], 660), (&[0.5f32, 0.8, 0.3, 1.0, 0.5][..], 940)].into_iter().enumerate() {
        let bar = Fill::new(color);
        bar.frame(i as f32 * sd(5.0) as f32, 0.0, w, h, w / 2.0);
        let _ = bar.visual.SetCenterPoint(v3(w / 2.0, h));
        if let Ok(a) = comp().CreateVector3KeyFrameAnimation() {
            for (j, &k) in keys.iter().enumerate() {
                let _ = a.InsertKeyFrame(j as f32 / (keys.len() - 1) as f32, Vector3 { X: 1.0, Y: k, Z: 1.0 });
            }
            let _ = a.SetDuration(windows::Foundation::TimeSpan { Duration: ms * 10_000 });
            let _ = a.SetIterationBehavior(windows::UI::Composition::AnimationIterationBehavior::Forever);
            let _ = bar.visual.StartAnimation(&"Scale".into(), &a);
        }
        add(&eq, &bar.visual);
    }
    eq
}

struct Item {
    app: DockApp,
    img: Img,
    indicator: Fill,
    pulse: Fill,
    pulse_t: Option<Tween>,
    scale: Spring,
    press: Spring,
    appear: Spring,
    bounce: Spring,
    ind_w: Spring,
    ind_o: Spring,
    /// Wiggle (degrees) — a loose spring so it rocks a couple of times.
    tilt: Spring,
    /// 0..1 dimmed by the focus shield.
    dim: Spring,
    /// A ripple wave reaches this icon at the given time with the given strength.
    ripple: Option<(std::time::Instant, f64)>,
    removing: bool,
    /// Current on-screen icon rect (window px).
    rect: Rect,
    base_cx: f64,
    /// Visual offset that springs to 0 after a reorder (neighbours glide out of the way).
    shift: Spring,
    /// Launched and waiting for its first window: the icon keeps bouncing (macOS style).
    launching: Option<std::time::Instant>,
    /// Hop height (px) of the launch bounce, and where in the hop we are (0..1).
    hop: f64,
    phase: f64,
    /// The app's own color (sampled from its icon) for its glow.
    glow: Option<windows::UI::Color>,
    /// Center of the slot the layout assigns (before any drag override).
    slot_cx: f64,
    /// Playing music: three bars dancing under the icon (compositor-only), in place of the dot.
    eq: ContainerVisual,
    /// A new notification not yet looked at.
    badge: Fill,
    badge_o: Spring,
}

impl Item {
    fn new(app: DockApp, layer: &ContainerVisual, px: f32, appear_from: f64) -> Item {
        let p = palette();
        let pulse = Fill::new(with_alpha(p.accent, 0.0));
        add(layer, &pulse.visual);
        let mut img = Img::new();
        img.set_image(apps::icon(&app.icon_source()).as_ref(), px, px);
        add(layer, &img.visual);
        let indicator = Fill::new(p.text);
        add(layer, &indicator.visual);
        let eq = equaliser(p.text);
        add(layer, &eq);
        eq.opacity(0.0);
        let badge = Fill::new(windows::UI::Color { A: 255, R: 255, G: 69, B: 88 });
        add(layer, &badge.visual);
        badge.visual.opacity(0.0);
        Item {
            app,
            img,
            indicator,
            pulse,
            pulse_t: None,
            scale: Spring::new(1.0, motion::MAGNIFY),
            press: Spring::new(1.0, motion::PRESS),
            appear: Spring::new(appear_from, motion::BOUNCY),
            bounce: Spring::px(0.0, motion::BOUNCY),
            ind_w: Spring::px(0.0, motion::SNAPPY),
            ind_o: Spring::new(0.0, motion::SNAPPY),
            tilt: Spring::new(0.0, motion::SpringSpec { response: 0.42, damping: 0.32 }),
            dim: Spring::new(0.0, motion::GENTLE),
            ripple: None,
            removing: false,
            rect: Rect::default(),
            base_cx: 0.0,
            shift: Spring::px(0.0, motion::SMOOTH),
            launching: None,
            hop: 0.0,
            phase: 0.0,
            glow: None,
            slot_cx: 0.0,
            eq,
            badge,
            badge_o: Spring::new(0.0, motion::SNAPPY),
        }
    }
    fn phase_sign(&self) -> bool {
        (self.base_cx as i64 / 7) % 2 == 0
    }

    /// The app's own color (average of its icon), used for its launch / arrival glow.
    fn glow_color(&mut self) -> windows::UI::Color {
        if self.glow.is_none() {
            self.glow = apps::icon(&self.app.icon_source()).as_ref().and_then(average_color).map(vivid);
        }
        self.glow.unwrap_or_else(|| palette().accent)
    }

    fn detach(&self, layer: &ContainerVisual) {
        remove(layer, &self.img.visual);
        remove(layer, &self.indicator.visual);
        remove(layer, &self.pulse.visual);
        remove(layer, &self.eq);
        remove(layer, &self.badge.visual);
    }
    fn step(&mut self, dt: f64) -> bool {
        // Bounce while the app starts: a new hop each time the last one lands, until its window
        // appears (or 8 s pass).
        // Classic slow dock bounce: smooth parabolic hops (rise decelerates, fall accelerates).
        if let Some(t0) = self.launching {
            let el = t0.elapsed().as_secs_f64();
            if !self.app.windows.is_empty() || el > 8.0 {
                self.launching = None;
                self.bounce.set_with(0.0, motion::GENTLE); // settle softly from wherever it is
            } else {
                let period = 0.95 / motion::speed();
                let u = (el % period) / period;
                self.phase = u;
                self.bounce.snap(self.hop * 4.0 * u * (1.0 - u));
            }
        }
        let mut m = self.scale.step(dt);
        m |= self.shift.step(dt);
        m |= self.press.step(dt);
        m |= self.appear.step(dt);
        m |= self.bounce.step(dt);
        m |= self.ind_w.step(dt);
        m |= self.ind_o.step(dt);
        // A ripple arriving: a small hop and a wiggle, scaled by its strength.
        if let Some((at, amp)) = self.ripple {
            if std::time::Instant::now() >= at {
                self.ripple = None;
                self.bounce.kick(sd(150.0) * amp);
                self.tilt.kick(if self.phase_sign() { 70.0 } else { -70.0 } * amp);
            } else {
                m = true;
            }
        }
        m |= self.tilt.step(dt);
        m |= self.dim.step(dt);
        m |= self.badge_o.step(dt);
        m |= self.launching.is_some();
        if let Some(t) = &mut self.pulse_t {
            if t.step(dt) {
                m = true;
            } else {
                self.pulse_t = None;
                self.pulse.visual.opacity(0.0);
            }
        }
        m
    }
}

pub struct Dock {
    pub id: u32,
    pub hwnd: HWND,
    _target: DesktopWindowTarget,
    glass: Glass,
    layer: ContainerVisual,
    items: Vec<Item>,
    seps: [Fill; 3],
    launcher: Launcher,
    pub island: Island,
    tray: Option<ViewRc>,
    pub sheet: Sheet,
    preview: crate::preview::Preview,
    /// Running app under the pointer and since when (previews appear after a short rest).
    hover_app: Option<(String, std::time::Instant)>,
    /// A file is being dragged over the dock: (icon under it, since when, already raised).
    file_drag: Option<(Option<String>, std::time::Instant, bool)>,
    /// Phone Drop target shown in the island during a file drag: 0 off, 1 dock, 2 over island.
    phone_target: u8,
    tip_glass: Fill,
    tip_label: Label,
    tip_x: Spring,
    tip_o: Spring,
    tip_key: Option<String>,
    tip_top: f64,
    pub mon: win::Monitor,
    /// Window rect in screen px.
    pub frame: Rect,
    mouse: Option<(f64, f64)>,
    hovering: bool,
    hover_amt: Spring,
    pressed: Option<usize>,
    /// Icon being dragged to a new position.
    drag: Option<Drag>,
    pressed_island: bool,
    pressed_tray: bool,
    pub pill: Rect,
    island_rect: Rect,
    /// Red pulsing glow over the collapsed handle while the mic is live.
    live_root: ContainerVisual,
    live_fill: Fill,
    live_glow: Fill,
    tray_rect: Rect,
    hide: Spring,
    /// Light layer clipped to the glass: hover spotlight + event sheen.
    fx: ContainerVisual,
    fx_clip: RoundClip,
    spot: windows::UI::Composition::SpriteVisual,
    spot_x: Spring,
    spot_o: Spring,
    sheen: windows::UI::Composition::SpriteVisual,
    sheen_brush: windows::UI::Composition::CompositionLinearGradientBrush,
    sheen_t: Option<Tween>,
    /// Jelly squash of the glass on impacts (1 = rest).
    squash: Spring,
    hidden_for_fullscreen: bool,
    /// The focused window reaches into the dock's footprint → the dock slides away.
    dodged: bool,
    /// 0 = full floating dock, 1 = collapsed into the bottom handle (a window is in the way).
    collapse: Spring,
    /// The glass surface actually drawn (pill or bar), window px.
    glass_rect: Rect,
    /// Summoned from the bottom edge while dodged.
    revealed: bool,
    /// Risen for a drag at the screen's bottom edge: back down after the release unless kept.
    edge_reveal: bool,
    /// Briefly up while dodged so a new island activity is seen (ends on TIMER_PEEK).
    peeking: bool,
    /// Top-centre copy of an island alert while a fullscreen app hides the dock.
    alert: Option<crate::toast::Toast>,
    /// Island activity the alert card mirrors (its click action runs from the card).
    alert_key: Option<String>,
    /// The app (or desktop) window the dodge / fullscreen state was last decided by.
    dodge_src: isize,
    last_region: Vec<(i32, i32, i32, i32)>,
    icon_px: f32,
    /// Window that had focus before a keyboard sheet took it (restored afterwards).
    focus_return: isize,
    kb_held: bool,
    /// Whether the last tick was still animating (diagnostics).
    pub last_moving: bool,
}

impl Dock {
    pub fn new() -> windows::core::Result<Dock> {
        let id = win::new_id();
        let hwnd = win::create(win::WinCfg { id, ..Default::default() }, "LumiBar Dock")?;
        let interop: ICompositorDesktopInterop = comp().cast()?;
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root = container();
        target.SetRoot(&root)?;
        let glass = Glass::new(false, s(30.0));
        add(&root, &glass.root);
        let (fx, fx_clip, spot, sheen, sheen_brush) = light_layer();
        add(&root, &fx);
        let layer = container();
        add(&root, &layer);
        let p = palette();
        let seps = [Fill::new(with_alpha(p.text, 0.16)), Fill::new(with_alpha(p.text, 0.16)), Fill::new(with_alpha(p.text, 0.16))];
        let launcher = Launcher::new(&layer);
        for sp in &seps {
            add(&layer, &sp.visual);
        }
        let island = Island::new();
        add(&root, &island.root);
        let red = rgba(255, 69, 58, 255);
        let live_root = container();
        add(&root, &live_root);
        live_root.opacity(0.0);
        let live_pulse = container();
        add(&live_root, &live_pulse);
        let live_glow = Fill::new(with_alpha(red, 0.35));
        let live_fill = Fill::new(red);
        add(&live_pulse, &live_glow.visual);
        add(&live_pulse, &live_fill.visual);
        if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
            let _ = a.InsertKeyFrame(0.0, 1.0);
            let _ = a.InsertKeyFrame(0.5, 0.35);
            let _ = a.InsertKeyFrame(1.0, 1.0);
            let _ = a.SetDuration(windows::Foundation::TimeSpan { Duration: 14_000_000 });
            let _ = a.SetIterationBehavior(windows::UI::Composition::AnimationIterationBehavior::Forever);
            let _ = live_pulse.vis().StartAnimation(&"Opacity".into(), &a);
        }
        let sheet = Sheet::new();
        add(&root, &sheet.root);
        let preview = crate::preview::Preview::new(&root);
        let tip_glass = Fill::new(p.fill_strong);
        let tip_label = Label::new("", Font::semibold(12.5), p.text, 400.0);
        add(&root, &tip_glass.visual);
        add(&root, &tip_label.visual);
        tip_glass.visual.opacity(0.0);
        tip_label.visual.opacity(0.0);
        let mut d = Dock {
            id,
            hwnd,
            _target: target,
            glass,
            layer,
            items: Vec::new(),
            seps,
            launcher,
            island,
            tray: None,
            sheet,
            preview,
            hover_app: None,
            file_drag: None,
            phone_target: 0,
            tip_glass,
            tip_label,
            tip_x: Spring::px(0.0, motion::SNAPPY),
            tip_o: Spring::new(0.0, motion::SNAPPY),
            tip_key: None,
            tip_top: 0.0,
            mon: win::primary_monitor(),
            frame: Rect::default(),
            mouse: None,
            hovering: false,
            hover_amt: Spring::new(0.0, motion::SMOOTH),
            pressed: None,
            drag: None,
            pressed_island: false,
            pressed_tray: false,
            pill: Rect::default(),
            island_rect: Rect::default(),
            live_root,
            live_fill,
            live_glow,
            tray_rect: Rect::default(),
            hide: Spring::new(1.0, motion::GENTLE),
            fx,
            fx_clip,
            spot,
            spot_x: Spring::px(0.0, motion::SpringSpec { response: 0.3, damping: 0.85 }),
            spot_o: Spring::new(0.0, motion::GENTLE),
            sheen,
            sheen_brush,
            sheen_t: None,
            squash: Spring::new(1.0, motion::SpringSpec { response: 0.38, damping: 0.42 }),
            hidden_for_fullscreen: false,
            dodged: false,
            collapse: Spring::new(0.0, motion::MORPH),
            glass_rect: Rect::default(),
            revealed: false,
            edge_reveal: false,
            peeking: false,
            alert: None,
            alert_key: None,
            dodge_src: 0,
            last_region: Vec::new(),
            icon_px: 0.0,
            focus_return: 0,
            kb_held: false,
            last_moving: false,
        };
        d.reposition();
        crate::dnd::register(d.hwnd);
        crate::input::DOCK_HWND.store(d.hwnd.0 as isize, std::sync::atomic::Ordering::Relaxed);
        win::show(d.hwnd, true);
        d.hide.set(0.0); // rise into place on startup
        Ok(d)
    }

    // ───────────── metrics (px) ─────────────
    fn icon(&self) -> f64 {
        sd(settings().icon_size)
    }
    fn gap(&self) -> f64 {
        sd(settings().spacing)
    }
    fn pad(&self) -> f64 {
        sd(9.0)
    }
    fn pill_h(&self) -> f64 {
        self.icon() + self.pad() * 2.0
    }
    fn margin(&self) -> f64 {
        sd(palette().gap)
    }
    /// Height reserved at the bottom of the screen (for the work area).
    pub fn reserved_height(&self) -> f64 {
        // Only the handle's strip: maximized windows end just above the collapsed dock.
        sd(14.0)
    }

    /// The collapsed form: a slim glass capsule at the bottom center (window px).
    fn handle_rect(&self, bottom: f64) -> Rect {
        let w = (self.pill.w * 0.28).clamp(sd(120.0), sd(240.0));
        let h = sd(6.0);
        Rect::new(self.pill.cx() - w / 2.0, bottom - sd(4.0) - h, w, h)
    }

    /// Place the window on the primary monitor (call on display changes).
    pub fn reposition(&mut self) {
        self.mon = win::primary_monitor();
        set_scale(self.mon.scale as f32);
        let st = settings();
        let bottom = if st.hide_taskbar { self.mon.rect.bottom() } else { self.mon.work.bottom() };
        // Nearly the whole screen: the bell's panel has the calendar in it.
        let h = (self.mon.rect.h - sd(8.0)).min(sd(860.0));
        self.frame = Rect::new(self.mon.rect.x, bottom - h, self.mon.rect.w, h);
        win::place(self.hwnd, self.frame.x as i32, self.frame.y as i32, self.frame.w as i32, self.frame.h as i32);
        self.last_region.clear();
        motion::request_frame();
    }

    /// Diff the app list into dock items (new ones grow in, gone ones shrink out).
    pub fn sync(&mut self) {
        let st = settings();
        let previous: Vec<DockApp> = self.items.iter().filter(|i| !i.removing).map(|i| i.app.clone()).collect();
        let apps = apps::build(&st.pinned, &shell::windows(), &previous);
        let px = (self.icon() * st.magnification.max(1.0) * 1.1).ceil() as f32;
        let mut old: Vec<Item> = std::mem::take(&mut self.items);
        let mut next: Vec<Item> = Vec::with_capacity(apps.len());
        for a in apps {
            if let Some(i) = old.iter().position(|it| it.app.id == a.id && !it.removing) {
                let mut it = old.remove(i);
                it.app = a;
                next.push(it);
            } else {
                next.push(Item::new(a, &self.layer, px, 0.0));
                next.last_mut().unwrap().appear.set(1.0);
            }
        }
        // Departing items keep their slot while they shrink away.
        for (idx, mut it) in old.into_iter().enumerate() {
            it.removing = true;
            it.appear.set_with(0.0, motion::SMOOTH);
            next.insert(idx.min(next.len()), it);
        }
        self.items = next;
        self.cancel_press();
        motion::request_frame();
    }

    /// Forget a press / drag whose item index is no longer valid, and let the icon spring
    /// back (otherwise it stays shrunk or lifted until it is pressed again).
    fn cancel_press(&mut self) {
        self.pressed = None;
        self.drag = None;
        for it in &mut self.items {
            if it.press.target != 1.0 {
                it.press.set_with(1.0, motion::BOUNCY);
            }
        }
    }

    pub fn theme_changed(&mut self) {
        self.glass.apply_theme();
        let p = palette();
        for sp in &mut self.seps {
            sp.set_color(with_alpha(p.text, 0.16));
        }
        self.launcher.theme_changed();
        self.tip_glass.set_color(p.fill_strong);
        self.tip_label.set_color(p.text);
        self.island.theme_changed();
        self.sheet.theme_changed();
        self.preview.theme_changed();
        if let Some(t) = &self.tray {
            t.borrow_mut().theme_changed();
        }
        // Icon surfaces only need re-rasterizing when their pixel size changes (slider drags
        // fire theme changes ~10×/s; re-decoding every icon each time would be wasteful).
        let px = (self.icon() * settings().magnification.max(1.0) * 1.1).ceil() as f32;
        if px != self.icon_px {
            self.icon_px = px;
            for it in &mut self.items {
                it.img.set_image(apps::icon(&it.app.icon_source()).as_ref(), px, px);
            }
        }
        self.reposition();
    }

    // ───────────── per-frame layout ─────────────

    pub fn tick(&mut self, dt: f64) -> bool {
        let mut moving = false;
        // Adopt a tray view if a plugin registered one.
        if self.tray.is_none() {
            if let Some(t) = TRAY.with(|t| t.borrow_mut().take()) {
                add(&self.layer, &t.borrow().root());
                self.tray = Some(t);
            }
        }
        // Sheet commands from plugins.
        for c in sheet::take_cmds() {
            match c {
                sheet::Cmd::Open { key, view, anchor, keyboard, within } => {
                    let held = within.is_some_and(|from| self.sheet.start_card(key.clone(), view.clone(), from, keyboard));
                    if !held {
                        let (from, rad) = self.anchor_rect(anchor);
                        self.sheet.start_open(key, view, from, rad, anchor, keyboard);
                    }
                    if keyboard {
                        let fg = shell::foreground();
                        if fg != self.hwnd.0 as isize {
                            self.focus_return = fg;
                        }
                        win::set_noactivate(self.hwnd, false);
                        win::force_foreground(self.hwnd);
                        self.kb_held = true;
                    }
                }
                sheet::Cmd::Close(k) => {
                    if k.is_none() && self.sheet.close_card() {
                        // just the card
                    } else if k.is_none() || self.sheet.key() == k.as_deref() || self.sheet.card_key() == k.as_deref() {
                        self.close_sheet();
                    }
                }
            }
        }
        // Keyboard sheet gone → become non-activating again and hand focus back.
        if self.kb_held && !(self.sheet.open && self.sheet.keyboard) {
            self.kb_held = false;
            win::set_noactivate(self.hwnd, true);
            let fg = shell::foreground();
            let ours = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() } == self.hwnd;
            if (ours || fg == self.hwnd.0 as isize) && self.focus_return != 0 && shell::is_app_window(win::hwnd_of(self.focus_return)) {
                win::force_foreground(win::hwnd_of(self.focus_return));
            }
        }
        if let Some((key, build)) = self.island.open_request.take() {
            let by_rest = std::mem::take(&mut self.island.open_by_rest);
            if self.sheet.key() == Some(key.as_str()) && self.sheet.open {
                if !by_rest {
                    self.close_sheet();
                }
            } else {
                let (from, rad) = self.anchor_rect(Anchor::Island);
                self.sheet.start_open(key, build(), from, rad, Anchor::Island, false);
            }
        }

        let st = settings();
        let (icon, gap, pad) = (self.icon(), self.gap(), self.pad());
        let mag = if st.magnification > 1.01 { st.magnification } else { 1.0 };
        let pill_h = self.pill_h();
        let hide = self.hide.value;
        let pill_bottom = self.frame.h - self.margin() + hide * (pill_h + self.margin() * 3.0);

        // Island & tray widths.
        moving |= self.island.tick(dt);
        if let Some((key, pri, dur, view)) = self.island.fresh.take() {
            self.announce(&key, pri, dur, &view);
        }
        let island_w = self.island.width();
        let island_h = icon * 0.8;
        let tray_w = self.tray.as_ref().map(|t| t.borrow().size().0 as f64).unwrap_or(0.0);
        if let Some(t) = &self.tray {
            moving |= t.borrow_mut().tick(dt);
        }

        // Retire fully-shrunk departed items.
        let layer = self.layer.clone();
        let before = self.items.len();
        self.items.retain(|it| {
            let dead = it.removing && it.appear.value <= 0.01 && !it.appear.moving();
            if dead {
                it.detach(&layer);
            }
            !dead
        });
        if self.items.len() != before {
            self.cancel_press(); // indices shifted
        }
        // 1) Base (unmagnified) layout → used for pointer distance (no feedback loop).
        let mut x = 0.0;
        for it in &mut self.items {
            let a = it.appear.value.max(0.0);
            it.base_cx = x + icon * a / 2.0;
            x += (icon + gap) * a;
        }
        let apps_w_base = x;
        let sep_w = gap;
        let lead_w = self.launcher.width(icon) + gap + sep_w;
        let base_total = lead_w + apps_w_base + sep_w + island_w + gap + sep_w + if tray_w > 0.0 { tray_w + gap } else { 0.0 } - gap;
        let base_left = (self.frame.w - (base_total + pad * 2.0)) / 2.0 + pad + lead_w;

        // 2) Magnification targets.
        let range = icon * 2.8;
        for it in &mut self.items {
            let target = match (self.hovering, self.mouse) {
                (true, Some((mx, _))) if !it.removing => {
                    let d = ((mx - (base_left + it.base_cx)) / range).abs();
                    let f = if d < 1.0 { (1.0 + (std::f64::consts::PI * d).cos()) / 2.0 } else { 0.0 };
                    1.0 + (mag - 1.0) * f
                }
                _ => 1.0,
            };
            it.scale.set(target);
            moving |= it.step(dt);
        }

        // 3) Live layout from current scales.
        let widths: Vec<f64> = self.items.iter().map(|it| (icon * it.scale.value + gap) * it.appear.value.max(0.0)).collect();
        let apps_w: f64 = widths.iter().sum();
        let total = lead_w + apps_w + sep_w + island_w + gap + sep_w + if tray_w > 0.0 { tray_w + gap } else { 0.0 } - gap;
        let pill_w = total + pad * 2.0;
        let pill_x = (self.frame.w - pill_w) / 2.0;
        self.pill = Rect::new(pill_x, pill_bottom - pill_h, pill_w, pill_h);
        // Maximized window in front → the pill stretches into a full-width bar that fills the
        // reserved row (no dead strip beside the dock). Content keeps its exact position: the bar
        // and the pill share the same vertical center.
        moving |= self.collapse.step(dt);
        let c = self.collapse.value.clamp(0.0, 1.0);
        let handle = self.handle_rect(pill_bottom + self.margin());
        // Shape leads (compress), content fades/shrinks into the handle (settle).
        self.glass_rect = Rect::lerp(self.pill, handle, ease::in_out_cubic(c));
        // Jelly: impacts squash the glass a little (bottom-anchored) and it springs back.
        moving |= self.squash.step(dt);
        let sq = self.squash.value;
        if (sq - 1.0).abs() > 1e-4 {
            let g = self.glass_rect;
            let (w, h) = (g.w * (2.0 - sq).clamp(0.9, 1.1), g.h * sq.clamp(0.85, 1.15));
            self.glass_rect = Rect::new(g.cx() - w / 2.0, g.bottom() - h, w, h);
        }
        self.glass.set(self.glass_rect, self.glass_rect.h.min(self.glass_rect.w) / 2.0 * palette().round);
        {
            let r = self.glass_rect;
            self.live_fill.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32, (r.h / 2.0) as f32);
            let (gw, gh) = (r.w + sd(12.0), r.h + sd(6.0));
            self.live_glow.frame((r.cx() - gw / 2.0) as f32, (r.cy() - gh / 2.0) as f32, gw as f32, gh as f32, (gh / 2.0) as f32);
            let live = MIC_LIVE.with(|m| m.get()) && !self.hidden_for_fullscreen;
            self.live_root.opacity(if live { ((c - 0.5) * 2.0).clamp(0.0, 1.0) as f32 } else { 0.0 });
        }
        moving |= self.light(dt);
        let content = (1.0 - c * 1.6).clamp(0.0, 1.0) as f32;
        self.layer.opacity(content);
        self.layer.scale_about((1.0 - 0.18 * c) as f32, handle.cx() as f32, handle.cy() as f32);

        let mut cx = pill_x + pad;
        // Start + Search lead the dock, like the native taskbar's center group.
        moving |= self.launcher.tick(dt);
        cx = self.launcher.place(cx, pill_bottom - pill_h / 2.0, icon, gap);
        // Room above the dock at rest (not mid-slide), less the sheet's top/bottom gaps.
        let sep_h0 = icon * 0.62;
        self.seps[2].frame((cx + sep_w / 2.0 - gap * 0.5) as f32 - 0.5, (pill_bottom - pad - icon / 2.0 - sep_h0 / 2.0) as f32, 1.0f32.max(s(1.0)), sep_h0 as f32, 0.5);
        cx += sep_w;
        let p = palette();
        let fg = shell::foreground();
        let drag_x = self.drag.as_ref().filter(|d| d.started).map(|d| (d.idx, d.x - d.grab_dx));
        let mut hovered_item: Option<usize> = None;
        let mut best_scale = 1.0;
        // A notification arrived: its app's icon hops once and wiggles.
        for k in HOPS.with(|h| std::mem::take(&mut *h.borrow_mut())) {
            for it in self.items.iter_mut().filter(|it| app_is(&it.app, &k)) {
                it.bounce.kick(sd(120.0));
                it.tilt.kick(if it.phase_sign() { 40.0 } else { -40.0 });
            }
        }
        let playing = PLAYING.with(|p| p.borrow().clone());
        for (i, it) in self.items.iter_mut().enumerate() {
            let a = it.appear.value.max(0.0);
            let sz = icon * it.scale.value * it.press.value * a;
            let slot = widths[i];
            it.slot_cx = cx + (slot - gap * a) / 2.0;
            let mut center = it.slot_cx + it.shift.value;
            let dragging = matches!(drag_x, Some((di, _)) if di == i);
            if let Some((di, dx)) = drag_x {
                if di == i {
                    center = dx; // follows the pointer; its slot stays open underneath
                }
            }
            let lift = (it.scale.value - 1.0) * icon * 0.12 + it.bounce.value + if dragging { sd(8.0) } else { 0.0 };
            let bottom = pill_bottom - pad - lift - (1.0 - it.press.value) * icon * 0.5;
            // Launch bounce squash & stretch: flattens on touching down, stretches on take-off.
            let (sx, sy) = if it.launching.is_some() {
                let d = it.phase.min(1.0 - it.phase);
                if d < 0.16 { let k = 1.0 - d / 0.16; (1.0 + 0.10 * k, 1.0 - 0.12 * k) } else { (0.97, 1.04) }
            } else {
                (1.0, 1.0)
            };
            let (iw, ih) = (sz * sx, sz * sy);
            it.rect = Rect::new(center - iw / 2.0, bottom - ih, iw, ih);
            it.img.frame(it.rect.x as f32, it.rect.y as f32, iw as f32, ih as f32, 0.0);
            let _ = it.img.visual.SetCenterPoint(v3((iw / 2.0) as f32, ih as f32));
            let _ = it.img.visual.SetRotationAngleInDegrees(it.tilt.f());
            // Focus shield: distracting apps fade back.
            it.dim.set(if is_dimmed(&it.app) { 1.0 } else { 0.0 });
            it.img.visual.opacity((a.min(1.0) * (1.0 - 0.7 * it.dim.value)) as f32);
            // Running indicator: dot, a short capsule for the focused app.
            let running = !it.app.windows.is_empty() && !it.removing;
            let focused = it.app.windows.contains(&fg);
            let (wide, small) = match palette().mark {
                crate::theme::Mark::Dot => (sd(14.0), sd(4.0)),
                crate::theme::Mark::Line => (icon * 0.6, icon * 0.32),
                crate::theme::Mark::Off => (0.0, 0.0),
            };
            it.ind_w.set(if !running { 0.0 } else if focused { wide } else { small });
            it.ind_o.set(if running { if focused { 0.95 } else { 0.55 } } else { 0.0 });
            let iw = it.ind_w.value.max(0.0);
            let ih = sd(4.0);
            it.indicator.frame((center - iw / 2.0) as f32, (pill_bottom - sd(4.5) - ih / 2.0) as f32, iw as f32, ih as f32, (ih / 2.0) as f32);
            // Playing: the dot gives way to dancing equaliser bars.
            let plays = running && playing.as_deref().is_some_and(|k| app_is(&it.app, k));
            it.indicator.visual.opacity(if plays { 0.0 } else { it.ind_o.f() });
            it.indicator.set_color(if focused { p.text } else { p.subtext });
            it.eq.pos((center - sd(6.5)) as f32, (pill_bottom - sd(3.0) - sd(10.0)) as f32);
            it.eq.opacity(if plays { a.min(1.0) as f32 } else { 0.0 });
            // A new notification: a badge until you switch to the app.
            let news = NEWS.with(|n| n.borrow().iter().any(|k| app_is(&it.app, k)));
            if news && focused {
                NEWS.with(|n| n.borrow_mut().retain(|k| !app_is(&it.app, k)));
            }
            it.badge_o.set(if news && !focused && !it.removing { 1.0 } else { 0.0 });
            let b = sd(9.0) * (0.6 + 0.4 * it.badge_o.value.clamp(0.0, 1.0));
            it.badge.frame((it.rect.x + it.rect.w - b * 0.75) as f32, (it.rect.y - b * 0.25) as f32, b as f32, b as f32, (b / 2.0) as f32);
            it.badge.visual.opacity((it.badge_o.value.clamp(0.0, 1.0) * a.min(1.0)) as f32);
            if let Some(t) = &it.pulse_t {
                // Slow, soft bloom in the app's color.
                let v = t.value();
                let ps = sz * (1.0 + 1.1 * v);
                it.pulse.frame((center - ps / 2.0) as f32, (it.rect.cy() - ps / 2.0) as f32, ps as f32, ps as f32, (ps / 2.0) as f32);
                it.pulse.visual.opacity(((1.0 - v) * (1.0 - v) * 0.55) as f32);
            } else if let Some(t0) = it.launching {
                // While the app starts, its glow breathes softly behind the bouncing icon.
                let b = (t0.elapsed().as_secs_f64() * std::f64::consts::TAU / 1.6).sin() * 0.5 + 0.5;
                let ps = sz * (1.25 + 0.1 * b);
                it.pulse.frame((center - ps / 2.0) as f32, (it.rect.cy() + it.bounce.value * 0.5 - ps / 2.0) as f32, ps as f32, ps as f32, (ps / 2.0) as f32);
                it.pulse.visual.opacity((0.14 + 0.14 * b) as f32);
            } else {
                it.pulse.visual.opacity(0.0);
            }
            if it.scale.value > best_scale + 0.02 && self.hovering {
                best_scale = it.scale.value;
                hovered_item = Some(i);
            }
            cx += slot;
        }
        // Magnification off (or barely on): no icon grows, so hit-test the pointer instead —
        // otherwise tooltips and window previews never appear.
        if hovered_item.is_none() && self.hovering {
            hovered_item = self.mouse.and_then(|(x, y)| self.item_at(x, y));
        }
        // Separator, island, separator, tray.
        let sep_h = icon * 0.62;
        self.seps[0].frame((cx + sep_w / 2.0 - gap * 0.5) as f32 - 0.5, (pill_bottom - pad - icon / 2.0 - sep_h / 2.0) as f32, 1.0f32.max(s(1.0)), sep_h as f32, 0.5);
        cx += sep_w;
        self.island_rect = Rect::new(cx, pill_bottom - pill_h / 2.0 - island_h / 2.0, island_w, island_h);
        self.island.place(self.island_rect);
        self.island.root.opacity(content);
        let rest = self.rest_pill();
        SPOTS.set((rest.offset(self.frame.x, self.frame.y), Rect::new(self.island_rect.x, rest.y + self.island_rect.y - self.pill.y, island_w, island_h).offset(self.frame.x, self.frame.y)));
        cx += island_w + gap;
        self.seps[1].frame((cx + sep_w / 2.0 - gap * 0.5) as f32 - 0.5, (pill_bottom - pad - icon / 2.0 - sep_h / 2.0) as f32, 1.0f32.max(s(1.0)), sep_h as f32, 0.5);
        self.seps[1].visual.opacity(if tray_w > 0.0 { 1.0 } else { 0.0 });
        cx += sep_w;
        if let Some(t) = &self.tray {
            let (tw, th) = t.borrow().size();
            self.tray_rect = Rect::new(cx, pill_bottom - pill_h / 2.0 - th as f64 / 2.0, tw as f64, th as f64);
            t.borrow().root().pos(cx as f32, self.tray_rect.y as f32);
        }


        // Tooltip glides between icons.
        {
            let mut zones: Vec<(Rect, Option<String>)> = self.items.iter().filter(|it| !it.removing).map(|it| (it.rect.offset(self.frame.x, self.frame.y), it.app.exe.clone())).collect();
            // Files dropped on the island: its left half keeps them on the shelf, its right half
            // sends them to your phone (the island shows the two while a drag is over it).
            let r = self.island_rect.offset(self.frame.x, self.frame.y);
            zones.push((Rect::new(r.x, r.y, r.w / 2.0, r.h), Some(crate::dnd::SHELF.to_string())));
            zones.push((Rect::new(r.x + r.w / 2.0, r.y, r.w / 2.0, r.h), Some(crate::dnd::PHONE.to_string())));
            crate::dnd::set_zones(zones);
        }
        moving |= self.update_preview(hovered_item, dt);
        let tip_req = if self.preview.visible() {
            None
        } else if let Some(i) = hovered_item {
            let it = &self.items[i];
            Some((it.app.id.clone(), it.app.name.clone(), it.rect.cx(), it.rect.y))
        } else if let Some((text, lx)) = self.tray.as_ref().and_then(|t| t.borrow().tip()).filter(|_| self.hovering) {
            Some((format!("tray:{lx:.0}"), text, self.tray_rect.x + lx as f64, self.tray_rect.y - sd(4.0)))
        } else if let Some((text, r)) = self.launcher.tip().filter(|_| self.hovering) {
            Some((format!("launch:{}", text), text, r.cx(), r.y - sd(4.0)))
        } else {
            None
        };
        moving |= self.tooltip(tip_req, dt);

        // Sheet: follow the content size; anchors track the reflowing dock.
        if let Some((tw, th)) = self.sheet.wanted_size() {
            let anchor = self.sheet.anchor;
            let (from, rad) = self.anchor_rect(anchor);
            self.sheet.set_from(from, rad);
            let ax = match anchor {
                Anchor::Island => self.island_rect.cx(),
                Anchor::Tray => self.tray_rect.cx(),
                Anchor::DockTop => self.pill.cx(),
                Anchor::Rect(r) => r.cx(),
            };
            let (tw, th) = (tw as f64, th as f64);
            let edge = sd(12.0);
            let x = (ax - tw / 2.0).min(self.frame.w - tw - edge).max(edge);
            let bottom = self.pill.y - sd(12.0);
            self.sheet.set_target(Rect::new(x, (bottom - th).max(edge), tw, th));
        }
        moving |= self.sheet.tick(dt);
        let (vx, vy, vs) = self.sheet.view_offset();
        sheet::set_view_screen_origin((self.frame.x + vx, self.frame.y + vy, vs));

        moving |= self.hover_amt.step(dt);
        // Reconcile visibility (sheets opening/closing, pointer gone after a summon).
        if self.revealed && !self.sheet.open && self.pressed.is_none() && !self.cursor_in_keep() {
            self.revealed = false;
            crate::input::DOCK_PEEKING.store(false, std::sync::atomic::Ordering::Relaxed);
        }
        let collapse = !self.hidden_for_fullscreen && self.dodged && !self.revealed && !self.peeking && !self.sheet.open && !SHOWCASE.get();
        if self.hidden() != (self.hide.target > 0.5) || collapse != (self.collapse.target > 0.5) {
            self.update_visibility();
        }
        let was_hidden = self.hide.value > 0.99;
        moving |= self.hide.step(dt);
        if self.hide.value > 0.99 && !was_hidden && self.hidden() {
            win::show(self.hwnd, false);
        }

        self.update_region();
        self.last_moving = moving;
        moving
    }

    /// One gliding tooltip for everything in the dock: app icons, Start/Search and the
    /// tray glyphs (via View::tip). eq = (key, text, center x, top y) in window px.
    fn tooltip(&mut self, req: Option<(String, String, f64, f64)>, dt: f64) -> bool {
        let key = req.as_ref().map(|r| r.0.clone());
        if let Some((_, text, cx, _)) = &req {
            if self.tip_label.text() != text {
                self.tip_label.set_text(text);
            }
            if key != self.tip_key && self.tip_o.value < 0.05 {
                self.tip_x.snap(*cx);
            }
            self.tip_x.set(*cx);
            self.tip_o.set(1.0);
        } else {
            self.tip_o.set(0.0);
        }
        if req.is_some() {
            self.tip_top = req.as_ref().unwrap().3;
        }
        self.tip_key = key;
        let m = self.tip_x.step(dt) | self.tip_o.step(dt);
        let (lw, lh) = (self.tip_label.w as f64, self.tip_label.h as f64);
        let (pw, ph) = (lw + sd(22.0), lh + sd(10.0));
        let o = self.tip_o.value;
        let y = self.tip_top - sd(10.0) - ph + (1.0 - o) * sd(6.0);
        let x = (self.tip_x.value - pw / 2.0).min(self.frame.w - pw - 4.0).max(4.0); // (clamp would panic on a too-wide tip)
        self.tip_glass.frame(x as f32, y as f32, pw as f32, ph as f32, (ph / 2.0) as f32);
        self.tip_label.pos((x + (pw - lw) / 2.0) as f32, (y + (ph - lh) / 2.0) as f32);
        self.tip_glass.visual.opacity((o * 0.96) as f32);
        self.tip_label.visual.opacity(o as f32);
        m
    }
    fn anchor_rect(&self, a: Anchor) -> (Rect, f64) {
        match a {
            Anchor::Island => (self.island_rect, self.island_rect.h / 2.0),
            Anchor::Tray => (self.tray_rect, self.tray_rect.h / 2.0),
            Anchor::DockTop => {
                let r = Rect::new(self.pill.x + self.pill.w * 0.2, self.pill.y, self.pill.w * 0.6, self.pill.h * 0.5);
                (r, r.h / 2.0)
            }
            Anchor::Rect(r) => (r, r.w.min(r.h) * 0.25),
        }
    }

    fn close_sheet(&mut self) {
        self.sheet.start_close();
        motion::request_frame();
    }

    /// Click-through everywhere except our surfaces.
    fn update_region(&mut self) {
        // Slid away: only a thin strip on the screen edge under the dock stays live, so
        // touching the bottom edge summons it (like an auto-hiding taskbar, but local).
        if self.dodged && !self.revealed && !self.hidden_for_fullscreen && self.collapse.value > 0.5 {
            // Collapsed: the handle (with a forgiving margin) and the screen edge under the
            // dock are live — hovering either expands it.
            let r = self.rest_pill();
            let hz = self.handle_rect(self.frame.h).inflate(sd(10.0), sd(3.0));
            let strip = Rect::new(r.x, self.frame.h - sd(2.0), r.w, sd(2.0));
            let key = vec![(hz.x as i32, hz.y as i32, hz.w as i32, hz.h as i32), (strip.x as i32, strip.y as i32, strip.w as i32, strip.h as i32)];
            if key != self.last_region {
                win::set_region(self.hwnd, Some(&[(hz, hz.h / 2.0), (strip, 0.0)]));
                self.last_region = key;
            }
            return;
        }
        let m = sd(30.0);
        let g = self.glass_rect;
        let mut shapes: Vec<(Rect, f64)> = vec![(g.inflate(m, m), (g.h / 2.0).min(self.pill.h / 2.0) + m)];
        if self.hovering || self.tip_o.value > 0.01 {
            let mag = settings().magnification.max(1.0);
            let head = self.icon() * (mag - 1.0) + sd(60.0);
            shapes.push((Rect::new(self.pill.x - sd(60.0), self.pill.y - head, self.pill.w + sd(120.0), head + self.pill.h), 0.0));
        }
        if let Some(r) = self.preview.peek_rect() {
            shapes.push((r.inflate(sd(16.0), sd(16.0)), sd(18.0)));
        }
        if self.preview.visible() {
            let r = self.preview.rect;
            shapes.push((Rect::new(r.x - sd(8.0), r.y - sd(8.0), r.w + sd(16.0), self.pill.bottom() - r.y + sd(8.0)), sd(18.0)));
        }
        if let Some(r) = self.sheet.visible_rect() {
            shapes.push((r.inflate(m, m), sd(settings().radius) + m));
        }
        let key: Vec<(i32, i32, i32, i32)> = shapes.iter().map(|(r, _)| (r.x as i32, r.y as i32, r.w as i32, r.h as i32)).collect();
        if key != self.last_region {
            win::set_region(self.hwnd, Some(&shapes));
            self.last_region = key;
        }
    }

    // ───────────── input ─────────────

    fn item_at(&self, x: f64, y: f64) -> Option<usize> {
        self.items.iter().position(|it| !it.removing && it.rect.inflate(self.gap() / 2.0, sd(6.0)).contains(x, y))
    }

    pub fn mouse(&mut self, ev: MouseEv) {
        let (x, y) = (ev.x as f64, ev.y as f64);
        motion::request_frame();
        // Slid away: the only live pixels are the edge strip — touching it summons the dock.
        if self.dodged && !self.revealed && !self.hidden_for_fullscreen {
            if ev.kind == MouseKind::Leave {
                self.mouse = None;
                self.drop_preview();
            }
            if ev.kind == MouseKind::Move {
                self.revealed = true;
                crate::input::DOCK_PEEKING.store(true, std::sync::atomic::Ordering::Relaxed);
                self.update_visibility();
            }
            return;
        }
        // Summoned: stay while the pointer is over the dock or the gap below it.
        if self.revealed && !self.sheet.open && self.pressed.is_none() {
            if !self.edge_reveal && (ev.kind == MouseKind::Leave || !self.keep_zone().contains(x, y)) {
                self.retract();
            }
        }
        // Sheet first.
        if self.sheet.mouse(ev) {
            return;
        }
        let in_pill = self.pill.inflate(0.0, sd(4.0)).contains(x, y);
        let in_zone = self.hovering && Rect::new(self.pill.x - sd(20.0), self.pill.y - self.icon() * 1.4, self.pill.w + sd(40.0), self.pill.h + self.icon() * 1.4 + sd(20.0)).contains(x, y);
        let now_hover = ev.kind != MouseKind::Leave && (in_pill || in_zone);
        if now_hover != self.hovering {
            self.hovering = now_hover;
            self.hover_amt.set(if now_hover { 1.0 } else { 0.0 });
        }
        self.mouse = if ev.kind == MouseKind::Leave { None } else { Some((x, y)) };

        // Island.
        let ir = self.island_rect;
        let il = ev.local(ir.x as f32, ir.y as f32);
        let on_island = ir.contains(x, y);
        if on_island || self.pressed_island || ev.kind == MouseKind::Leave {
            let consumed = self.island.mouse(if on_island || self.pressed_island { il } else { MouseEv { kind: MouseKind::Leave, ..il } });
            match ev.kind {
                MouseKind::Down(Btn::Left) if on_island => self.pressed_island = consumed,
                MouseKind::Up(_) => self.pressed_island = false,
                _ => {}
            }
            if on_island && consumed {
                win::set_hand_cursor(true);
                return;
            }
        }
        // Tray.
        if let Some(t) = self.tray.clone() {
            let tr = self.tray_rect;
            let on_tray = tr.inflate(sd(4.0), sd(8.0)).contains(x, y);
            if on_tray || self.pressed_tray || ev.kind == MouseKind::Leave {
                let tl = ev.local(tr.x as f32, tr.y as f32);
                let consumed = t.borrow_mut().mouse(if on_tray || self.pressed_tray { tl } else { MouseEv { kind: MouseKind::Leave, ..tl } });
                match ev.kind {
                    MouseKind::Down(Btn::Left) if on_tray => self.pressed_tray = consumed,
                    MouseKind::Up(_) => self.pressed_tray = false,
                    _ => {}
                }
                if on_tray && consumed {
                    return;
                }
            }
        }

        if self.preview.mouse(ev) {
            return;
        }
        if let Some(clicked) = self.launcher.mouse(ev) {
            win::set_hand_cursor(true);
            if let Some((which, right)) = clicked {
                self.launcher_click(which, right);
            }
            return;
        }
        let hit = self.item_at(x, y);
        win::set_hand_cursor(hit.is_some());
        match ev.kind {
            MouseKind::Down(Btn::Left) => {
                if let Some(i) = hit {
                    self.preview.hide();
                    self.hover_app = None;
                    self.pressed = Some(i);
                    self.items[i].press.set_with(0.8, motion::PRESS);
                    self.drag = Some(Drag { idx: i, down_x: x, x, grab_dx: x - self.items[i].rect.cx(), started: false });
                } else if self.sheet.open && !in_pill {
                    self.close_sheet();
                }
            }
            MouseKind::Up(Btn::Left) => {
                let dragged = self.drag.take().filter(|d| d.started);
                if let Some(i) = self.pressed.take() {
                    if i < self.items.len() {
                        self.items[i].press.set_with(1.0, motion::BOUNCY);
                        if let Some(d) = dragged {
                            self.drop_reorder(d.idx);
                        } else if hit == Some(i) {
                            self.activate(i);
                        }
                    }
                }
            }
            MouseKind::Up(Btn::Right) => {
                if let Some(i) = hit {
                    self.context_menu(i);
                } else if in_pill {
                    event::action(Action::OpenSettings);
                }
            }
            MouseKind::Move if self.drag_move(x) => {}
            MouseKind::Move => {
                if let Some(i) = self.pressed {
                    if i < self.items.len() {
                        self.items[i].press.set_with(if hit == Some(i) { 0.8 } else { 0.94 }, motion::SNAPPY);
                    }
                }
            }
            MouseKind::Leave => {
                self.drag = None;
                if let Some(i) = self.pressed.take() {
                    if i < self.items.len() {
                        self.items[i].press.set_with(1.0, motion::BOUNCY);
                    }
                }
                win::set_hand_cursor(false);
            }
            _ => {}
        }
    }

    /// Pointer moved while an icon is held: past a small threshold it lifts off and follows;
    /// crossing a neighbour's center swaps them, and the neighbour glides into the gap.
    fn drag_move(&mut self, x: f64) -> bool {
        let Some(mut d) = self.drag.take() else { return false };
        if !d.started {
            if (x - d.down_x).abs() < sd(10.0) || d.idx >= self.items.len() {
                self.drag = Some(d);
                return false;
            }
            d.started = true;
            self.items[d.idx].press.set_with(1.06, motion::SNAPPY);
            win::set_hand_cursor(true);
        }
        d.x = x;
        let pos = x - d.grab_dx;
        let w = self.icon() + self.gap();
        let mut i = d.idx;
        while i + 1 < self.items.len() && !self.items[i + 1].removing && pos > self.items[i + 1].rect.cx() {
            self.items.swap(i, i + 1);
            self.items[i].shift.value += w; // neighbour starts where it was, then glides left
            i += 1;
        }
        while i > 0 && !self.items[i - 1].removing && pos < self.items[i - 1].rect.cx() {
            self.items.swap(i, i - 1);
            self.items[i].shift.value -= w;
            i -= 1;
        }
        d.idx = i;
        self.pressed = Some(i);
        self.drag = Some(d);
        motion::request_frame();
        true
    }

    /// Commit a drag: persist pin order; an unpinned app dropped among pinned ones gets pinned.
    fn drop_reorder(&mut self, idx: usize) {
        let Some(it) = self.items.get_mut(idx) else { return };
        // Glide from where it was released into its slot.
        it.shift.value = it.rect.cx() - it.slot_cx;
        it.shift.target = 0.0;
        let pin_here = self.items[idx + 1..].iter().any(|o| o.app.pinned && !o.removing);
        if !self.items[idx].app.pinned && pin_here {
            self.items[idx].app.pinned = true;
        }
        let order: Vec<String> = self.items.iter().filter(|o| o.app.pinned && !o.removing).map(|o| o.app.id.clone()).collect();
        crate::theme::update(move |s| s.pinned = order);
        motion::request_frame();
    }

    /// Screen-px rect of an icon (for flights).
    pub fn icon_screen_rect(&self, i: usize) -> Rect {
        let r = self.items[i].rect;
        let r = if r.w < 4.0 { Rect::centered(r.cx(), r.cy(), self.icon(), self.icon()) } else { r };
        // Target the icon's resting place even while the dock is slid away (fullscreen apps):
        // the dock rises back as the flight lands.
        let hidden_offset = self.hide.value * (self.pill_h() + self.margin() * 3.0);
        r.offset(self.frame.x, self.frame.y - hidden_offset)
    }

    fn index_for_window(&self, h: isize) -> Option<usize> {
        if let Some(i) = self.items.iter().position(|it| !it.removing && it.app.windows.contains(&h)) {
            return Some(i);
        }
        let w = shell::find(h)?;
        self.items.iter().position(|it| !it.removing && it.app.matches(&w))
    }

    pub fn icon_rect_for_window(&self, h: isize) -> Option<Rect> {
        self.index_for_window(h).map(|i| self.icon_screen_rect(i))
    }
    pub fn icon_rect_for_target(&self, target: &str) -> Option<Rect> {
        self.items.iter().position(|it| it.app.id == target).map(|i| self.icon_screen_rect(i))
    }
    /// A wave travels outward from icon i: neighbours hop and wiggle one after another
    /// (weaker with distance), the glass squashes, and a sheen of color light sweeps across.
    fn ripple(&mut self, i: usize, amp: f64, color: windows::UI::Color) {
        let now = std::time::Instant::now();
        for (j, it) in self.items.iter_mut().enumerate() {
            let d = (j as i64 - i as i64).unsigned_abs() as f64;
            if d == 0.0 {
                it.tilt.kick(if it.phase_sign() { 90.0 } else { -90.0 } * amp);
                continue;
            }
            let strength = amp * 0.6f64.powf(d);
            // Already rippling: keep the stronger wave instead of stacking another one.
            if strength > 0.06 && it.ripple.map_or(true, |(_, a)| a < strength) && it.tilt.value.abs() < 8.0 {
                it.ripple = Some((now + std::time::Duration::from_secs_f64(0.07 * d / motion::speed()), strength));
            }
        }
        // Several windows landing together read as one reaction, not a jittery stack.
        if (self.squash.value - 1.0).abs() < 0.03 && self.squash.velocity.abs() < 0.5 {
            self.squash.kick(-1.6 * amp);
        }
        if self.sheen_t.as_ref().map_or(true, |t| t.progress() > 0.7) {
            self.sheen_t = Some(Tween::new(1.1, ease::in_out_cubic));
            set_sheen_color(&self.sheen_brush, color);
        }
        motion::request_frame();
    }

    /// Previews: after resting ~0.35 s on a running app's icon its windows rise above it; they
    /// stay while the pointer is on the icon, the panel, or the gap between them.
    fn update_preview(&mut self, hovered: Option<usize>, dt: f64) -> bool {
        let hovered = hovered.filter(|_| self.file_drag.is_none()); // no previews mid-drag
        let running = hovered.filter(|&i| !self.items[i].app.windows.is_empty() && self.drag.as_ref().map_or(true, |d| !d.started) && !self.sheet.open);
        // On the way up to an open panel the pointer crosses neighbours' columns (magnification
        // calls the nearest icon "hovered"): switch apps only when it's really on another icon,
        // or the panel would jump away from the tile (and its ×) being reached for.
        let running = running.filter(|&i| !self.preview.visible() || self.preview.app.as_deref() == Some(self.items[i].app.id.as_str()) || self.mouse.and_then(|(x, y)| self.item_at(x, y)) == Some(i));
        match running {
            Some(i) => {
                let id = self.items[i].app.id.clone();
                let since = match &self.hover_app {
                    Some((h, t)) if *h == id => *t,
                    _ => {
                        let now = std::time::Instant::now();
                        self.hover_app = Some((id.clone(), now));
                        win::set_timer(TIMER_PREVIEW, 360);
                        now
                    }
                };
                // Once a panel is up, moving to another running icon switches immediately.
                if since.elapsed().as_secs_f64() >= 0.35 || self.preview.visible() {
                    let wins = self.items[i].app.windows.clone();
                    let icon = self.items[i].rect;
                    self.preview.show(self.hwnd, &id, &wins, icon, self.frame.w);
                }
            }
            None => {
                let bridge = self.mouse.map_or(false, |(x, y)| {
                    let r = self.preview.rect;
                    x >= r.x && x <= r.right() && y >= r.y && y <= self.pill.bottom()
                });
                // Keep the panel while a peek is up (the pointer may wander onto the big view).
                if !self.preview.pointer_inside() && !bridge && !self.preview.peeking() && !self.preview.pressing() {
                    self.hover_app = None;
                    self.preview.hide();
                } else if let Some(app) = self.preview.app.clone() {
                    // Pointer on the panel: a window closed from its tile (or opened) updates it.
                    let it = self.items.iter().find(|it| it.app.id == app && !it.removing);
                    let (wins, icon) = it.map(|it| (it.app.windows.clone(), it.rect)).unwrap_or_default();
                    self.preview.refresh(self.hwnd, &wins, icon, self.frame.w);
                }
            }
        }
        self.preview.tick(dt)
    }

    /// Close the previews and forget the hover (pointer gone, dock sliding away).
    fn drop_preview(&mut self) {
        self.hover_app = None;
        self.preview.leave();
        self.preview.hide();
    }

    /// Space held / released on a hovered preview.
    pub fn peek(&mut self, on: bool) {
        let area = Rect::new(0.0, 0.0, self.frame.w, self.frame.h);
        self.preview.peek(on, self.hwnd, area);
    }

    /// The preview hover delay elapsed: run a frame so update_preview can open the panel.
    /// Also a safety net while a preview is up: if the pointer has left the dock and no leave
    /// message arrived, let go anyway (otherwise the panel would stick).
    pub fn preview_timer(&mut self) {
        if self.preview.visible() || self.hover_app.is_some() {
            if !win::cursor_over(self.hwnd) && !self.preview.peeking() {
                self.mouse = None;
                self.drop_preview();
            }
            win::set_timer(TIMER_PREVIEW, 250);
        } else {
            win::kill_timer(TIMER_PREVIEW);
        }
        motion::request_frame();
    }

    /// Glass lighting: a soft spotlight follows the pointer; event sheens sweep across.
    fn light(&mut self, dt: f64) -> bool {
        let g = self.glass_rect;
        self.fx.frame(0.0, 0.0, self.frame.w as f32, self.frame.h as f32);
        self.fx_clip.set(g.x as f32, g.y as f32, g.w as f32, g.h as f32, (g.h.min(g.w) / 2.0 * palette().round) as f32);
        match (self.hovering, self.mouse) {
            (true, Some((mx, _))) => {
                if self.spot_o.value < 0.02 {
                    self.spot_x.snap(mx);
                }
                self.spot_x.set(mx);
                self.spot_o.set(1.0);
            }
            _ => self.spot_o.set(0.0),
        }
        let mut m = self.spot_x.step(dt) | self.spot_o.step(dt);
        let d = g.h * 2.8;
        self.spot.frame((self.spot_x.value - d / 2.0) as f32, (g.cy() - d / 2.0) as f32, d as f32, d as f32);
        self.spot.opacity(self.spot_o.f());
        if let Some(t) = &mut self.sheen_t {
            m |= t.step(dt);
            let w = g.h * 2.2;
            let x = motion::lerp(g.x - w, g.right(), t.value());
            self.sheen.frame(x as f32, (g.y - g.h * 0.2) as f32, w as f32, (g.h * 1.4) as f32);
            let _ = self.sheen.SetCenterPoint(v3((w / 2.0) as f32, (g.h * 0.7) as f32));
            let _ = self.sheen.SetRotationAngleInDegrees(18.0);
            self.sheen.opacity((1.0 - (2.0 * t.progress() - 1.0).powi(4)) as f32);
            if t.progress() >= 1.0 {
                self.sheen_t = None;
                self.sheen.opacity(0.0);
            }
        }
        m
    }

    /// Launch feedback: pulse ring + hop.
    pub fn pulse_target(&mut self, target: &str) {
        if let Some(it) = self.items.iter_mut().find(|it| it.app.id == target) {
            let c = it.glow_color();
            it.pulse.set_color(c);
            it.pulse_t = Some(Tween::new(1.2, ease::out_cubic));
            it.hop = sd(24.0);
            it.launching = Some(std::time::Instant::now());
            if let Some(i) = self.items.iter().position(|o| o.app.id == target) {
                self.ripple(i, 0.55, c);
            }
        }
    }

    /// Win + 1…9: the n-th app in the dock (launch / focus / cycle, exactly like a click).
    pub fn open_index(&mut self, n: usize) {
        let live: Vec<usize> = (0..self.items.len()).filter(|&i| !self.items[i].removing).collect();
        if let Some(&i) = live.get(n) {
            self.items[i].press.snap(0.86);
            self.items[i].press.set_with(1.0, motion::BOUNCY);
            self.activate(i);
        }
    }

    fn activate(&mut self, i: usize) {
        let app = self.items[i].app.clone();
        let fg = shell::foreground();
        let wins: Vec<shell::AppWindow> = shell::mru().into_iter().filter(|w| app.windows.contains(&w.hwnd)).collect();
        if wins.is_empty() {
            self.pulse_target(&app.id);
            let r = self.icon_screen_rect(i);
            event::action(Action::Launch { target: app.id.clone(), from: Some((r.x, r.y, r.w, r.h)) });
            return;
        }
        if let Some(pos) = wins.iter().position(|w| w.hwnd == fg && !w.minimized) {
            if wins.len() == 1 {
                event::action(Action::Minimize(fg));
            } else {
                // Cycle through this app's windows.
                let next = &wins[(pos + 1) % wins.len()];
                event::action(if next.minimized { Action::Restore(next.hwnd) } else { Action::Activate(next.hwnd) });
            }
            return;
        }
        match wins.iter().find(|w| !w.minimized) {
            Some(w) => event::action(Action::Activate(w.hwnd)),
            None => event::action(Action::Restore(wins[0].hwnd)),
        }
    }

    /// The capsule opens the LumiBar palette (Win+Space); right-click it for Windows Start /
    /// Windows Search.
    fn launcher_click(&mut self, which: usize, right: bool) {
        match (which, right) {
            (_, false) => event::post(event::Event::Hotkey(event::Hotkey::WinSpace)),
            (_, true) => {
                let r = self.launcher.search;
                let entries: Vec<(String, Rc<dyn Fn()>)> = vec![("Windows Start".into(), Rc::new(|| native_launcher(0))), ("Windows Search".into(), Rc::new(|| native_launcher(1)))];
                sheet::open("dock-menu", ui::view(Menu::new(entries)), Anchor::Rect(r), false);
            }
        }
    }

    fn context_menu(&mut self, i: usize) {
        let app = self.items[i].app.clone();
        let mut entries: Vec<(String, Rc<dyn Fn()>)> = Vec::new();
        let id = app.id.clone();
        if !app.windows.is_empty() {
            entries.push(("New window".into(), {
                let id = id.clone();
                Rc::new(move || event::action(Action::Launch { target: id.clone(), from: None }))
            }));
        }
        let pinned = app.pinned;
        entries.push((if pinned { "Unpin from Dock" } else { "Keep in Dock" }.into(), {
            let id = id.clone();
            let src = app.icon_source();
            Rc::new(move || {
                let id = id.clone();
                let src = src.clone();
                crate::theme::update(move |s| {
                    if pinned {
                        s.pinned.retain(|p| *p != id);
                    } else if !s.pinned.contains(&id) {
                        // Running-only apps pin by their exe / AUMID source.
                        s.pinned.push(if id.is_empty() { src } else { id });
                    }
                });
                event::post(event::Event::Shell(event::ShellEv::Refresh));
            })
        }));
        if !app.windows.is_empty() {
            let wins = app.windows.clone();
            entries.push((if wins.len() > 1 { format!("Close {} windows", wins.len()) } else { "Close".into() }, Rc::new(move || {
                for &h in &wins {
                    event::action(Action::Close(h));
                }
            })));
        }
        let r = self.items[i].rect;
        sheet::open("dock-menu", ui::view(Menu::new(entries)), Anchor::Rect(r), false);
    }

    // ───────────── visibility ─────────────

    /// A file drag passing over the dock: rise if tucked away, magnify under the file, and
    /// after resting ~0.5 s on a running app's icon bring that app forward (like the stock
    /// taskbar) so the file can be dropped straight into it.
    pub fn drag(&mut self, phase: u8, x: i32, y: i32) {
        let (lx, ly) = (x as f64 - self.frame.x, y as f64 - self.frame.y);
        // The dock's window is taller than the dock: a file crossing the screen above it is
        // passing by, not coming to the dock.
        let phase = dock_phase(phase, ly, self.rest_pill().y.min(self.island_rect.y) - sd(60.0));
        if phase == crate::dnd::ENTER || phase == crate::dnd::OVER {
            // A file on its way: the dock is up and stays up until the button is released (it
            // moving under the file makes Windows report a leave; that's not the drag ending).
            self.edge_reveal = true;
            if self.dodged && !self.revealed {
                self.revealed = true;
                crate::input::DOCK_PEEKING.store(true, std::sync::atomic::Ordering::Relaxed);
                self.update_visibility();
            }
            self.mouse = Some((lx, ly));
            self.hovering = Rect::new(self.pill.x - sd(20.0), self.pill.y - self.icon() * 1.4, self.pill.w + sd(40.0), self.frame.h).contains(lx, ly);
            // 1 = on the dock, 2 = the island's shelf half, 3 = its phone half.
            let target = if self.island_rect.inflate(sd(6.0), sd(10.0)).contains(lx, ly) { if lx < self.island_rect.cx() { 2 } else { 3 } } else { 1 };
            if target != self.phone_target {
                self.phone_target = target;
                crate::plugins::shelf::drag_target(target);
            }
            let id = self.item_at(lx, ly).map(|i| self.items[i].app.id.clone());
            let same = matches!(&self.file_drag, Some((cur, _, _)) if *cur == id);
            if !same {
                self.file_drag = Some((id, std::time::Instant::now(), false));
            }
            if let Some((Some(id), since, raised)) = &mut self.file_drag {
                if !*raised && since.elapsed().as_secs_f64() >= 0.5 {
                    *raised = true;
                    if let Some(app) = self.items.iter().find(|it| &it.app.id == id).map(|it| it.app.clone()) {
                        if let Some(w) = shell::mru().into_iter().find(|w| app.windows.contains(&w.hwnd)) {
                            event::action(Action::Activate(w.hwnd));
                        }
                    }
                }
            }
        } else {
            if self.phone_target != 0 {
                self.phone_target = 0;
                crate::plugins::shelf::drag_target(0);
            }
            self.file_drag = None;
            self.mouse = None;
            self.hovering = false;
            if !drag_continues(phase, button_held()) {
                self.edge_reveal = false;
            }
            if self.revealed && !self.cursor_in_keep() {
                self.retract();
            }
        }
        motion::request_frame();
    }

    /// A held-button drag (a file, most often) reached the bottom edge near the dock: a dock
    /// that slid away rises to take it, and goes back after the release unless kept.
    pub fn edge_drag(&mut self, x: i32) {
        crate::dlog(&format!("edge drag x={x} dodged={} revealed={} fullscreen={}", self.dodged, self.revealed, self.hidden_for_fullscreen));
        let lx = x as f64 - self.frame.x;
        if lx < -sd(200.0) || lx > self.frame.w + sd(200.0) {
            return;
        }
        if self.dodged && !self.revealed && !self.hidden_for_fullscreen {
            self.revealed = true;
            self.edge_reveal = true;
            crate::input::DOCK_PEEKING.store(true, std::sync::atomic::Ordering::Relaxed);
            self.update_visibility();
        }
    }

    /// The left button was released anywhere.
    pub fn global_up(&mut self) {
        if std::mem::take(&mut self.edge_reveal) && self.revealed && !self.cursor_in_keep() {
            self.retract();
        }
    }

    /// The user started typing: a summoned dock gets out of the way.
    pub fn typing(&mut self) {
        if self.revealed && !self.sheet.open {
            self.retract();
        }
    }

    /// A new island activity: pop a tucked-away dock up for a moment so it is seen, or, while a
    /// fullscreen app hides the dock, mirror an alert to the top-centre toast.
    fn announce(&mut self, key: &str, pri: i32, dur: Option<f64>, view: &ViewRc) {
        let hush = crate::island::is_quiet() || MIC_LIVE.with(|m| m.get());
        if !crate::island::should_peek(key, pri, hush) {
            return;
        }
        if self.hidden() {
            let Some(v) = view.borrow().mirror().filter(|_| pri >= 70) else { return };
            if self.alert.is_none() {
                self.alert = crate::toast::Toast::new().ok();
            }
            if let Some(t) = &mut self.alert {
                t.show(crate::island::with_time(v));
                self.alert_key = Some(key.to_string());
            }
        } else if self.dodged && !self.revealed {
            self.peeking = true;
            self.update_visibility();
        } else {
            return;
        }
        // Persistent activities (download, privacy…) only peek; transients stay their length.
        let secs = dur.unwrap_or(4.0).min(12.0);
        win::set_timer(TIMER_PEEK, (secs * 1000.0) as u32);
    }

    /// The peek is over: tuck back (unless hovered / summoned / a sheet is open — the usual
    /// rules decide) and drop the fullscreen alert.
    pub fn end_peek(&mut self) {
        win::kill_timer(TIMER_PEEK);
        if let Some(t) = &mut self.alert {
            t.hide();
        }
        if self.peeking {
            self.peeking = false;
            self.update_visibility();
        }
    }

    /// The fullscreen alert card was clicked: do what clicking the activity in the island does
    /// (e.g. join the meeting), then dismiss the card.
    pub fn alert_click(&mut self) {
        if let Some(f) = self.alert_key.take().and_then(|k| self.island.on_click_for(&k)) {
            f();
        }
        self.end_peek();
    }

    /// Window id of the fullscreen alert toast, if one was made.
    pub fn alert_id(&self) -> Option<u32> {
        self.alert.as_ref().map(|t| t.id())
    }

    fn retract(&mut self) {
        self.drop_preview();
        self.revealed = false;
        crate::input::DOCK_PEEKING.store(false, std::sync::atomic::Ordering::Relaxed);
        self.update_visibility();
    }

    pub fn foreground_changed(&mut self, fg: isize) {
        // Popups (autocomplete, emoji/IME panels, menus) count as the window that owns them;
        // shell/desktop surfaces and our own windows leave the dodge state as it is.
        let raw = win::hwnd_of(fg);
        let h = unsafe { windows::Win32::UI::WindowsAndMessaging::GetAncestor(raw, windows::Win32::UI::WindowsAndMessaging::GA_ROOTOWNER) };
        let h = if h.is_invalid() { raw } else { h };
        let cls = shell::class_name(h);
        let desktop = matches!(cls.as_str(), "Progman" | "WorkerW");
        let h = if desktop || shell::is_app_window(h) {
            self.dodge_src = h.0 as isize;
            h
        } else if self.dodge_src != 0 {
            // Keep deciding by the window that set the state: when it is minimized or closed
            // and focus lands on the taskbar or one of ours, the dock must still come back.
            win::hwnd_of(self.dodge_src)
        } else {
            return;
        };
        let on_our_monitor = win::monitor_of(h).handle == self.mon.handle;
        let fs = shell::is_fullscreen(h) && on_our_monitor;
        let dodged = on_our_monitor && self.overlaps(h);
        // Location events can be frequent (apps nudging their own window): act only on change.
        if fs != self.hidden_for_fullscreen || dodged != self.dodged {
            self.hidden_for_fullscreen = fs;
            self.dodged = dodged;
            self.update_visibility();
        }
    }

    /// While summoned, the dock stays as long as the pointer is over it or the gap below it.
    fn keep_zone(&self) -> Rect {
        let r = self.rest_pill();
        let head = if self.hovering { self.icon() * 1.4 } else { 0.0 };
        let mut z = Rect::new(r.x - sd(24.0), r.y - sd(12.0) - head, r.w + sd(48.0), self.frame.h);
        // Moving up into the window previews (or a peek) is still "on the dock".
        for p in [self.preview.visible().then_some(self.preview.rect), self.preview.peek_rect()].into_iter().flatten() {
            let p = p.inflate(sd(12.0), sd(12.0));
            let (x0, y0) = (z.x.min(p.x), z.y.min(p.y));
            z = Rect::new(x0, y0, z.right().max(p.right()) - x0, z.bottom().max(p.bottom()) - y0);
        }
        z
    }

    fn cursor_in_keep(&self) -> bool {
        // Summoned by a drag: it stays up until the button is released, wherever the pointer is.
        if self.edge_reveal {
            return true;
        }
        let (cx, cy) = win::cursor_pos();
        self.keep_zone().contains(cx as f64 - self.frame.x, cy as f64 - self.frame.y)
    }

    /// Where the pill sits when shown (window px), independent of the current slide.
    fn rest_pill(&self) -> Rect {
        Rect::new(self.pill.x, self.frame.h - self.margin() - self.pill_h(), self.pill.w, self.pill_h())
    }

    /// Does this (focused) window cover any part of the dock's footprint?
    fn overlaps(&self, h: HWND) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::IsIconic;
        if h.is_invalid() || !shell::is_app_window(h) || unsafe { IsIconic(h).as_bool() } {
            return false;
        }
        let w = win::frame_bounds(h);
        let d = self.rest_pill().offset(self.frame.x, self.frame.y).inflate(sd(6.0), sd(6.0));
        w.x < d.right() && d.x < w.right() && w.y < d.bottom() && d.y < w.bottom()
    }

    /// Out of the way for a fullscreen app — unless a sheet was summoned (Win+Space search,
    /// clipboard history…): that lives in the dock window and would open invisibly.
    fn hidden(&self) -> bool {
        self.hidden_for_fullscreen && !self.sheet.open && !SHOWCASE.get()
    }

    /// One place decides whether the dock is up: fullscreen hides it completely; an
    /// overlapping window makes it slide away until summoned from the bottom edge.
    fn update_visibility(&mut self) {
        let collapse = !self.hidden_for_fullscreen && self.dodged && !self.revealed && !self.peeking && !self.sheet.open && !SHOWCASE.get();
        self.collapse.set(if collapse { 1.0 } else { 0.0 });
        if self.hidden() {
            self.hide.set_with(1.0, motion::GENTLE);
        } else {
            win::show(self.hwnd, true);
            self.hide.set_with(0.0, motion::SMOOTH);
        }
        motion::request_frame();
    }

    /// Clicks elsewhere on screen dismiss non-keyboard sheets.
    pub fn global_click(&mut self, x: i32, y: i32) {
        let lx = x as f64 - self.frame.x;
        let ly = y as f64 - self.frame.y;
        // Clicking back into the app sends a summoned dock back down. (Not a click on its
        // previews, a peek or a magnified icon's top: those lie outside the pill but are the dock.)
        if self.revealed && !self.sheet.open && !self.keep_zone().contains(lx, ly) {
            self.retract();
        }
        if !self.sheet.open {
            return;
        }
        let inside_sheet = self.sheet.visible_rect().map(|r| r.contains(lx, ly)).unwrap_or(false);
        crate::dlog(&format!("sheet click {x},{y} local {lx:.0},{ly:.0} inside_sheet={inside_sheet} on_dock={} sheet={:?}", self.pill.contains(lx, ly), self.sheet.visible_rect()));
        if !inside_sheet && !self.pill.contains(lx, ly) {
            self.close_sheet();
            motion::request_frame();
        }
    }

    pub fn key(&mut self, vk: u32, down: bool) {
        if !self.sheet.key_event(vk, down) && down && vk == 0x1B {
            self.close_sheet();
        }
        motion::request_frame();
    }
    pub fn char(&mut self, ch: char) {
        self.sheet.char_event(ch);
        motion::request_frame();
    }
    pub fn deactivated(&mut self) {
        if self.sheet.keyboard {
            self.close_sheet();
            motion::request_frame();
        }
    }

}

// ───────────────────────────── context menu view ─────────────────────────────

/// A compact vertical action list (used for icon context menus; plugins can reuse it).
pub struct Menu {
    root: ContainerVisual,
    rows: Vec<(ui::Button, Rc<dyn Fn()>)>,
    w: f32,
    h: f32,
}

impl Menu {
    pub fn new(entries: Vec<(String, Rc<dyn Fn()>)>) -> Menu {
        let root = container();
        let font = Font::text(13.5);
        let row_h = s(34.0);
        let pad = s(6.0);
        let w = entries.iter().map(|(t, _)| measure(t, &font, 600.0).0).fold(s(150.0), f32::max) + s(32.0);
        let mut rows = Vec::new();
        for (i, (t, f)) in entries.into_iter().enumerate() {
            let mut b = ui::Button::text(&t, font);
            b.set_rect(Rect::new(pad as f64, (pad + row_h * i as f32) as f64, (w - pad * 2.0) as f64, row_h as f64), s(10.0));
            if let ui::Content::Text(l) = &b.content {
                l.pos(s(12.0), (row_h - l.h) / 2.0);
            }
            add(&root, &b.root);
            rows.push((b, f));
        }
        let h = pad * 2.0 + row_h * rows.len() as f32;
        Menu { root, rows, w, h }
    }
}

impl View for Menu {
    fn root(&self) -> Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.w, self.h)
    }
    fn mouse(&mut self, ev: MouseEv) -> bool {
        let mut fire: Option<Rc<dyn Fn()>> = None;
        for (b, f) in &mut self.rows {
            if b.mouse(ev) && matches!(ev.kind, MouseKind::Up(Btn::Left)) {
                fire = Some(f.clone());
            }
        }
        if let Some(f) = fire {
            f();
            sheet::close(None);
        }
        true
    }
    fn tick(&mut self, dt: f64) -> bool {
        let mut m = false;
        for (b, _) in &mut self.rows {
            m |= b.tick(dt);
        }
        m
    }
    fn theme_changed(&mut self) {
        for (b, _) in &mut self.rows {
            b.theme_changed();
        }
    }
}

// ───────────────────────────── Start + Search ─────────────────────────────

/// Windows 11 logo blues (top-left → bottom-right), drawn as four rounded squares.
const LOGO: [windows::UI::Color; 4] = [rgba(0x52, 0xC6, 0xFF, 255), rgba(0x34, 0xAC, 0xF6, 255), rgba(0x22, 0x92, 0xEA, 255), rgba(0x10, 0x72, 0xD6, 255)];

/// The entry point at the head of the dock: a search capsule opening the LumiBar palette,
/// with the dock's press/hover physics; right-click it for the stock Windows Start / Search.
struct Launcher {
    start_bg: Fill,
    tiles: [Fill; 4],
    search_bg: Fill,
    glyph: Label,
    text: Label,
    start: Rect,
    search: Rect,
    hover: [Spring; 2],
    press: [Spring; 2],
    down: Option<usize>,
    inside: Option<usize>,
}

impl Launcher {
    fn new(layer: &ContainerVisual) -> Launcher {
        let p = palette();
        let start_bg = Fill::new(windows::UI::Color::default());
        add(layer, &start_bg.visual);
        let tiles = LOGO.map(Fill::new);
        for t in &tiles {
            add(layer, &t.visual);
        }
        let search_bg = Fill::new(p.inner);
        add(layer, &search_bg.visual);
        let glyph = Label::new("\u{E721}", Font::icon(15.0), p.text, 100.0);
        let text = Label::new("Search", Font::text(13.5), p.subtext, 200.0);
        add(layer, &glyph.visual);
        add(layer, &text.visual);
        Launcher {
            start_bg,
            tiles,
            search_bg,
            glyph,
            text,
            start: Rect::default(),
            search: Rect::default(),
            hover: [Spring::new(0.0, motion::SNAPPY), Spring::new(0.0, motion::SNAPPY)],
            press: [Spring::new(1.0, motion::PRESS), Spring::new(1.0, motion::PRESS)],
            down: None,
            inside: None,
        }
    }

    fn search_w(&self) -> f64 {
        sd(118.0)
    }

    fn tip(&self) -> Option<(String, Rect)> {
        match self.inside {
            Some(1) => Some(("Search  ·  Win + Space".into(), self.search)),
            _ => None,
        }
    }

    fn width(&self, _icon: f64) -> f64 {
        self.search_w()
    }

    /// Lay out at x (vertical center cy); returns the x after the launcher + gap.
    fn place(&mut self, x: f64, cy: f64, icon: f64, gap: f64) -> f64 {
        let p = palette();
        // No Start button any more (the Win key opens Windows Start; the capsule is the palette).
        self.start = Rect::new(x, cy, 0.0, 0.0);
        for f in std::iter::once(&self.start_bg).chain(self.tiles.iter()) {
            f.frame(0.0, 0.0, 0.0, 0.0, 0.0);
        }
        let _ = icon;
        // Search capsule.
        let h = icon * 0.8;
        let w = self.search_w();
        let pr = self.press[1].value;
        let base = Rect::new(x, cy - h / 2.0, w, h);
        self.search = base;
        let r = Rect::centered(base.cx(), base.cy(), w * pr, h * pr);
        self.search_bg.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32, (r.h / 2.0) as f32);
        self.search_bg.set_color(mix(p.inner, p.inner_hover, self.hover[1].value));
        let pad = sd(14.0) * pr;
        self.glyph.pos((r.x + pad) as f32, (r.cy() - self.glyph.h as f64 / 2.0) as f32);
        self.text.pos((r.x + pad + self.glyph.w as f64 + sd(9.0)) as f32, (r.cy() - self.text.h as f64 / 2.0) as f32);
        base.right() + gap
    }

    /// None = not ours (let the dock handle it); Some(Some((i, right))) = clicked i (0 Start,
    /// 1 Search) with the left / right button.
    fn mouse(&mut self, ev: MouseEv) -> Option<Option<(usize, bool)>> {
        let (x, y) = (ev.x as f64, ev.y as f64);
        let inside = if ev.kind == MouseKind::Leave {
            None
        } else if self.start.contains(x, y) {
            Some(0)
        } else if self.search.contains(x, y) {
            Some(1)
        } else {
            None
        };
        if inside != self.inside {
            for i in 0..2 {
                self.hover[i].set(if inside == Some(i) { 1.0 } else { 0.0 });
            }
            self.inside = inside;
        }
        match ev.kind {
            MouseKind::Down(Btn::Left) if inside.is_some() => {
                self.down = inside;
                self.press[inside.unwrap()].set_with(0.86, motion::PRESS);
                Some(None)
            }
            MouseKind::Up(Btn::Left) if self.down.is_some() => {
                let d = self.down.take().unwrap();
                self.press[d].set_with(1.0, motion::BOUNCY);
                if inside == Some(d) { Some(Some((d, false))) } else { inside.map(|_| None) }
            }
            MouseKind::Up(Btn::Right) => inside.map(|i| Some((i, true))),
            MouseKind::Leave => {
                if let Some(d) = self.down.take() {
                    self.press[d].set_with(1.0, motion::BOUNCY);
                }
                None
            }
            _ => inside.map(|_| None),
        }
    }

    fn tick(&mut self, dt: f64) -> bool {
        let mut m = false;
        for s in self.hover.iter_mut().chain(self.press.iter_mut()) {
            m |= s.step(dt);
        }
        m
    }

    fn theme_changed(&mut self) {
        let p = palette();
        self.glyph.set_color(p.text);
        self.text.set_color(p.subtext);
    }
}

/// Open the real Windows Start menu / Windows Search (synthetic Win / Win+S, only ever on the
/// user's explicit menu pick; our input hook ignores injected keys, so Win+Space etc. are
/// unaffected).
fn native_launcher(which: usize) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{keybd_event, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VK_LWIN};
    unsafe {
        keybd_event(VK_LWIN.0 as u8, 0, KEYBD_EVENT_FLAGS(0), crate::input::NEXUS_TAG);
        if which == 1 {
            keybd_event(b'S', 0, KEYBD_EVENT_FLAGS(0), crate::input::NEXUS_TAG);
            keybd_event(b'S', 0, KEYEVENTF_KEYUP, crate::input::NEXUS_TAG);
        }
        keybd_event(VK_LWIN.0 as u8, 0, KEYEVENTF_KEYUP, crate::input::NEXUS_TAG);
    }
}
/// An icon held for reordering.
struct Drag {
    idx: usize,
    down_x: f64,
    x: f64,
    /// Pointer offset from the icon center when grabbed.
    grab_dx: f64,
    started: bool,
}
/// The dock's light layer: a container clipped to the glass holding a soft radial spotlight
/// (follows the pointer) and a slanted gradient sheen (sweeps across on events).
fn light_layer() -> (ContainerVisual, RoundClip, windows::UI::Composition::SpriteVisual, windows::UI::Composition::SpriteVisual, windows::UI::Composition::CompositionLinearGradientBrush) {
    let c = comp();
    let fx = container();
    let clip = RoundClip::attach(&fx);
    let spot = sprite();
    if let Ok(rb) = c.CreateRadialGradientBrush() {
        if let Ok(stops) = rb.ColorStops() {
            let _ = stops.Append(&c.CreateColorGradientStopWithOffsetAndColor(0.0, rgba(255, 255, 255, 70)).unwrap());
            let _ = stops.Append(&c.CreateColorGradientStopWithOffsetAndColor(0.45, rgba(255, 255, 255, 22)).unwrap());
            let _ = stops.Append(&c.CreateColorGradientStopWithOffsetAndColor(1.0, rgba(255, 255, 255, 0)).unwrap());
        }
        let _ = spot.SetBrush(&rb);
    }
    spot.opacity(0.0);
    add(&fx, &spot);
    let sheen_brush = c.CreateLinearGradientBrush().unwrap();
    let _ = sheen_brush.SetStartPoint(v2(0.0, 0.5));
    let _ = sheen_brush.SetEndPoint(v2(1.0, 0.5));
    set_sheen_color(&sheen_brush, rgba(255, 255, 255, 255));
    let sheen = sprite();
    let _ = sheen.SetBrush(&sheen_brush);
    sheen.opacity(0.0);
    add(&fx, &sheen);
    (fx, clip, spot, sheen, sheen_brush)
}

fn set_sheen_color(b: &windows::UI::Composition::CompositionLinearGradientBrush, color: windows::UI::Color) {
    let c = comp();
    let tint = mix(rgba(255, 255, 255, 255), color, 0.45);
    if let Ok(stops) = b.ColorStops() {
        let _ = stops.Clear();
        let _ = stops.Append(&c.CreateColorGradientStopWithOffsetAndColor(0.0, with_alpha(tint, 0.0)).unwrap());
        let _ = stops.Append(&c.CreateColorGradientStopWithOffsetAndColor(0.5, with_alpha(tint, 0.42)).unwrap());
        let _ = stops.Append(&c.CreateColorGradientStopWithOffsetAndColor(1.0, with_alpha(tint, 0.0)).unwrap());
    }
}
/// A mouse button is physically down (a drag with either button is still going).
fn button_held() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
    unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 || GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0 }
}

/// A drag over the dock's window counts only from a little above the dock and island down;
/// higher up it's treated as having left.
fn dock_phase(phase: u8, ly: f64, band_top: f64) -> u8 {
    if (phase == crate::dnd::ENTER || phase == crate::dnd::OVER) && ly < band_top {
        crate::dnd::LEAVE
    } else {
        phase
    }
}

/// After a leave or drop on the dock, is the file drag still going? A leave with a button held
/// is the dock moving under the file (or the file passing by); a drop, or no button, ends it.
fn drag_continues(phase: u8, held: bool) -> bool {
    phase == crate::dnd::LEAVE && held
}

#[cfg(test)]
mod drag_tests {
    use super::drag_continues;
    use crate::dnd::{DROP, LEAVE};

    #[test]
    fn a_file_passing_high_above_the_dock_is_not_coming_to_it() {
        use super::dock_phase;
        use crate::dnd::{ENTER, OVER};
        assert_eq!(dock_phase(ENTER, 100.0, 500.0), LEAVE);
        assert_eq!(dock_phase(OVER, 100.0, 500.0), LEAVE);
        assert_eq!(dock_phase(OVER, 520.0, 500.0), OVER);
        assert_eq!(dock_phase(DROP, 100.0, 500.0), DROP);
    }

    #[test]
    fn a_leave_while_the_button_is_held_keeps_the_dock_up() {
        assert!(drag_continues(LEAVE, true));
        assert!(!drag_continues(LEAVE, false));
        assert!(!drag_continues(DROP, true));
        assert!(!drag_continues(DROP, false));
    }
}

#[cfg(test)]
mod living_tests {
    use super::*;

    fn app(name: &str, exe: Option<&str>, aumid: Option<&str>) -> DockApp {
        DockApp { id: name.into(), name: name.into(), exe: exe.map(Into::into), aumid: aumid.map(Into::into), pinned: true, windows: vec![] }
    }

    #[test]
    fn media_and_notification_ids_find_their_dock_app() {
        let spotify = app("Spotify", None, Some("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"));
        assert!(app_is(&spotify, "SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"));
        assert!(app_is(&spotify, "Spotify.exe"), "by name, when the session gives the exe");
        let chrome = app("Google Chrome", Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe"), None);
        assert!(app_is(&chrome, "Chrome"));
        assert!(app_is(&chrome, "chrome.exe"));
        let edge = app("Microsoft Edge", Some(r"C:\x\msedge.exe"), None);
        assert!(app_is(&edge, "MSEdge"));
        let wa = app("WhatsApp", None, Some("5319275A.WhatsAppDesktop_cv1g1gvanyjgm!App"));
        assert!(app_is(&wa, "WhatsApp"), "a notification's app name");
        assert!(!app_is(&chrome, "Spotify"));
        assert!(!app_is(&edge, ""));
        assert!(!app_is(&app("Go", None, None), "go"), "too short to trust a name");
    }
}
