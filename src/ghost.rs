//! Window lifecycle choreography.
//!
//! - Close / minimize: the window turns to dust — it breaks into small pieces that sweep away
//!   left to right, drifting up, shrinking and fading (`dust`; run by the compositor). Needs a
//!   picture of the window taken just before (close/minimize button click, LumiBar's own
//!   close/minimize, Alt+F4); without one a minimize falls back to the "Glide" (the live
//!   window shrinking into its icon).
//! - Restore: the Glide in reverse, growing out of the icon.
//! - Open (from the dock): the new window zooms up out of its icon. The real window is hidden
//!   meanwhile behind a picture of the screen taken at the click, with its live thumbnail
//!   growing on top.
//!
//! Windows of other processes can't be transformed, so the glide uses a stand-in on a
//! transparent overlay: a live DWM thumbnail (minimize / restore) or a snapshot taken just
//! before the window closed. The real window is already minimized / gone meanwhile.

use std::collections::HashMap;
use std::time::Instant;

use windows::core::Interface;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::{IWICBitmapSource, WICBitmapIgnoreAlpha};
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Color;
use windows::UI::Composition::{ContainerVisual, Desktop::DesktopWindowTarget, SpriteVisual};

use crate::gfx::*;
use crate::motion::{self, lerp, Rect, Spring, SpringSpec};
use crate::shell;
use crate::theme::palette;
use crate::win;

/// A live DWM thumbnail of another window, drawn into one of ours.
pub(crate) struct Thumb(isize);
impl Thumb {
    pub(crate) fn new(dest: HWND, src: HWND) -> Option<Thumb> {
        unsafe { DwmRegisterThumbnail(dest, src).ok().map(Thumb) }
    }
    pub(crate) fn update(&self, dest: Rect, opacity: f64) {
        let p = DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_OPACITY | DWM_TNP_VISIBLE | DWM_TNP_SOURCECLIENTAREAONLY,
            rcDestination: RECT { left: dest.x.round() as i32, top: dest.y.round() as i32, right: dest.right().round() as i32, bottom: dest.bottom().round() as i32 },
            rcSource: RECT::default(),
            opacity: (opacity.clamp(0.0, 1.0) * 255.0) as u8,
            fVisible: BOOL((opacity > 0.003) as i32),
            fSourceClientAreaOnly: BOOL(0),
        };
        unsafe {
            let _ = DwmUpdateThumbnailProperties(self.0, &p);
        }
    }
}
impl Thumb {
    /// The source window's size in its own pixels (for aspect-correct previews).
    pub(crate) fn source_size(&self) -> (f64, f64) {
        unsafe { DwmQueryThumbnailSourceSize(self.0).map(|s| (s.cx as f64, s.cy as f64)).unwrap_or((16.0, 10.0)) }
    }
}
impl Drop for Thumb {
    fn drop(&mut self) {
        unsafe {
            let _ = DwmUnregisterThumbnail(self.0);
        }
    }
}

/// The Glide springs (≈0.5 s) with a soft overshoot.
const RESTORE: SpringSpec = SpringSpec { response: 0.44, damping: 0.72 };
/// A window zooming up out of its icon as it opens.
const OPEN: SpringSpec = SpringSpec { response: 0.6, damping: 0.82 };
/// The dust: how long it takes (s, at 1× speed), the share of it the sweep takes to cross the
/// window, and how many pieces across.
const DUST_SECS: f64 = 0.75;
const SWEEP: f64 = 0.45;
const DUST_COLS: usize = 18;

enum Kind {
    /// Live (minimized) window growing back out of its dock icon.
    Flight { hwnd: isize, thumb: Option<Thumb>, restored: bool },
    /// Picture of a closed/minimized window turning to dust. Each piece is the whole picture
    /// clipped to its own tile; the compositor animates them.
    Dust { layer: ContainerVisual, _surf: Surface, hwnd: isize, born: Instant, secs: f64 },
    /// An app launched from its icon: waits for its window, then zooms it up out of the icon.
    /// `cover` (the screen as it was at the click) hides the real window meanwhile.
    Open { cover: SpriteVisual, cover_clip: RoundClip, _shot: Surface, thumb: Option<Thumb>, hwnd: Option<isize>, born: Instant },
}

struct Ghost {
    kind: Kind,
    /// Window rect and icon rect (overlay px).
    window: Rect,
    icon: Rect,
    /// Progress spring 0 → 1 (may overshoot: that's the bounce).
    t: Spring,
    /// Furthest progress reached (fades are monotonic even while the spring wobbles).
    peak: f64,
    /// Glowing halo in the app's colour.
    halo: SpriteVisual,
}

pub struct Snapshot {
    at: Instant,
    rect: Rect,
    /// Already uploaded to the GPU at capture time, so the animation's first frame does no work.
    surf: Surface,
    /// Its dust pieces, built (hidden) at capture time too: the window is cut over to them the
    /// moment it goes, with no gap.
    layer: ContainerVisual,
    pieces: Vec<(SpriteVisual, Piece)>,
    /// When the picture was put up over the (identical-looking) window, ready for the moment it
    /// goes: covers the frame between the window vanishing and the dust starting.
    held: Option<Instant>,
}

pub struct Ghosts {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    origin: (f64, f64),
    list: Vec<Ghost>,
    snapshots: HashMap<isize, Snapshot>,
    /// Rects captured just before a LumiBar-initiated minimize.
    /// Halo brushes per colour (built once; nine-grid so they fit any size).
    halos: HashMap<u32, Shadow>,
    last_region: Vec<(i32, i32, i32, i32)>,
}

impl Ghosts {
    pub fn new() -> windows::core::Result<Ghosts> {
        let id = win::new_id();
        // Plain composition window, always present but with an empty region while idle (no
        // pixels, no hit-testing): showing a full-screen window per animation would hitch.
        let hwnd = win::create(win::WinCfg { id, ..Default::default() }, "LumiBar Motion")?;
        unsafe {
            // Clicks fall straight through: a picture held over a window while its close/minimize
            // button is pressed must not take the release (or the hover) away from that button.
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize);
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        }
        let interop: ICompositorDesktopInterop = comp().cast()?;
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root = container();
        target.SetRoot(&root)?;
        let mut g = Ghosts {
            hwnd,
            _target: target,
            root,
            origin: (0.0, 0.0),
            list: Vec::new(),
            snapshots: HashMap::new(),
            halos: HashMap::new(),
            last_region: Vec::new(),
        };
        g.reposition();
        win::show(g.hwnd, true);
        Ok(g)
    }

    pub fn reposition(&mut self) {
        let v = win::virtual_screen();
        self.origin = (v.x, v.y);
        win::place(self.hwnd, v.x as i32, v.y as i32, v.w as i32, v.h as i32);
        self.last_region.clear();
        win::set_region(self.hwnd, Some(&[]));
    }

    fn local(&self, r: Rect) -> Rect {
        r.offset(-self.origin.0, -self.origin.1)
    }

    /// A vivid halo sprite in the colour of `h`'s app (added below everything else).
    fn halo_for(&mut self, h: isize) -> SpriteVisual {
        self.halo_of(app_color(h))
    }
    fn halo_of(&mut self, c: Color) -> SpriteVisual {
        let key = ((c.R as u32) << 16) | ((c.G as u32) << 8) | c.B as u32;
        let s = sprite();
        if !self.halos.contains_key(&key) {
            if let Ok(sh) = Shadow::tinted(sd(16.0) as f32, sd(46.0) as f32, 0.0, 0.9, c) {
                self.halos.insert(key, sh);
            }
        }
        if let Some(sh) = self.halos.get(&key) {
            let _ = s.SetBrush(&sh.brush);
        }
        s.opacity(0.0);
        add_bottom(&self.root, &s);
        s
    }

    fn begin(&mut self, kind: Kind, window: Rect, icon: Rect, spec: SpringSpec, h: isize, dock: HWND) {
        let halo = self.halo_for(h);
        self.begin_with(kind, window, icon, spec, halo, dock);
    }
    fn begin_with(&mut self, kind: Kind, window: Rect, icon: Rect, spec: SpringSpec, halo: SpriteVisual, dock: HWND) {
        let mut t = Spring::new(0.0, spec);
        t.eps = 0.0015;
        t.set(1.0);
        self.list.push(Ghost { kind, window, icon, t, peak: 0.0, halo });
        // Keep the overlay above windows but below the dock.
        win::raise_topmost(self.hwnd);
        win::raise_topmost(dock);
        motion::request_frame();
    }

    // ───────────── triggers ─────────────

    /// LumiBar is about to minimize a window: picture it and put the picture up.
    pub fn note_minimize(&mut self, h: isize) {
        self.snapshot(h);
        self.hold(h);
    }

    /// A window just minimized. Pictured just before (its minimize button, or LumiBar minimized
    /// it): turn it to dust. Otherwise (keyboard, another app) Windows' own animation is already
    /// playing, and a second one on top would flash: leave it be.
    pub fn minimize(&mut self, h: isize, dock: HWND) {
        crate::dlog(&format!("anim: minimized {h:#x}"));
        match self.snapshots.remove(&h) {
            Some(snap) if snap.at.elapsed().as_secs_f64() < 1.5 => {
                self.drop_flight(h);
                self.dust(h, snap, dock);
            }
            _ => crate::dlog(&format!("anim: minimize {h:#x} left to Windows (no picture)")),
        }
    }

    /// Grow a minimized window back out of its dock icon, then actually restore it.
    pub fn restore(&mut self, h: isize, icon: Rect, dock: HWND) {
        let hw = win::hwnd_of(h);
        let window = self.local(shell::restored_rect(hw));
        let thumb = Thumb::new(self.hwnd, hw);
        self.drop_flight(h);
        let icon = self.local(icon);
        // Windows' own restore animation would fly the real window in on top of ours (a flash).
        transitions(hw, false);
        self.begin(Kind::Flight { hwnd: h, thumb, restored: false }, window, icon, RESTORE, h, dock);
    }

    fn drop_flight(&mut self, h: isize) {
        let root = self.root.clone();
        self.list.retain(|g| {
            let same = matches!(g.kind, Kind::Flight { hwnd, .. } if hwnd == h);
            if same {
                remove(&root, &g.halo);
            }
            !same
        });
    }

    /// Capture what a window looks like right now (it may be about to close).
    pub fn snapshot(&mut self, h: isize) {
        let hw = win::hwnd_of(h);
        let r = win::frame_bounds(hw);
        if r.w < 8.0 || r.h < 8.0 || !in_view(hw, r) {
            crate::dlog(&format!("anim: no picture of {h:#x} (hidden or covered)"));
            // Minimized or buried under other windows (closing from the dock menu, "Close it"):
            // flying a full-size picture of it over everything would look like it popped up.
            return;
        }
        // Windows' own close/minimize animation would play first and the dust after it (a
        // flash): switch it off for this window first, before anything slow.
        transitions(hw, false);
        // The focused window is on top, so the screen shows exactly it (fast). Anything else may
        // be partly covered: ask it to render itself instead.
        let on_top = unsafe { GetForegroundWindow() } == hw;
        let shot = if on_top { capture_screen(r) } else { capture_window(hw, r).or_else(|| capture_screen(r)) };
        if let Some(src) = shot {
            // Pre-render now (no animation is running yet); the dust starts at full size, so only
            // very large windows are scaled down.
            let (iw, ih) = image_size(&src);
            let k = (sd(1800.0) / iw.max(1) as f64).min(1.0);
            let (pw, ph) = ((iw as f64 * k) as f32, (ih as f64 * k) as f32);
            if let Ok(mut surf) = Surface::new(pw, ph) {
                if surf.draw(pw, ph, |dc| draw_bitmap(dc, &src, 0.0, 0.0, pw, ph)).is_ok() {
                    let w = self.local(r);
                    let layer = container();
                    layer.visible(false);
                    let pieces = dust_pieces(w, DUST_COLS)
                        .into_iter()
                        .map(|p| {
                            // The whole picture, clipped to this piece.
                            let s = sprite();
                            let _ = s.SetBrush(&surf.brush);
                            s.frame(w.x as f32, w.y as f32, w.w as f32, w.h as f32);
                            RoundClip::attach(&s).set(p.tile.x as f32, p.tile.y as f32, (p.tile.w + 0.5) as f32, (p.tile.h + 0.5) as f32, 0.0);
                            let _ = s.SetCenterPoint(v3(p.tile.cx() as f32, p.tile.cy() as f32));
                            add(&layer, &s);
                            (s, p)
                        })
                        .collect();
                    add(&self.root, &layer);
                    if let Some(old) = self.snapshots.insert(h, Snapshot { at: Instant::now(), rect: r, surf, layer, pieces, held: None }) {
                        remove(&self.root, &old.layer);
                    }
                    crate::dlog(&format!("anim: pictured {h:#x}"));
                }
            }
        }
        if !self.snapshots.contains_key(&h) {
            transitions(hw, true);
        }
        self.expire();
    }

    /// Drop pictures of windows that never closed (each holds a window-sized image).
    pub fn expire(&mut self) {
        let root = self.root.clone();
        self.snapshots.retain(|&h, s| {
            let keep = s.at.elapsed().as_secs_f64() < 5.0;
            if !keep {
                // Never closed (e.g. it asked to save first): give it its animations back.
                remove(&root, &s.layer);
                transitions(win::hwnd_of(h), true);
            }
            keep
        });
    }

    /// Check whether a global click hit a window's close or minimize button; if so snapshot it.
    pub fn maybe_snapshot_close(&mut self, x: i32, y: i32) {
        unsafe {
            let h = WindowFromPoint(POINT { x, y });
            if h.is_invalid() {
                return;
            }
            let root = GetAncestor(h, GA_ROOT);
            if !shell::is_app_window(root) {
                return;
            }
            let lp = LPARAM(((y as u16 as isize) << 16) | (x as u16 as isize));
            let mut res = 0usize;
            let ok = SendMessageTimeoutW(root, WM_NCHITTEST, WPARAM(0), lp, SMTO_ABORTIFHUNG, 60, Some(&mut res));
            if ok.0 != 0 && (res as u32 == HTCLOSE || res as u32 == HTMINBUTTON) {
                // Put the picture up already while the button is held: it looks exactly like the
                // window, and on release the window can vanish under it with no frame between
                // (waiting for the release loses that race by a frame or two: a flash).
                let h = root.0 as isize;
                self.snapshot(h);
                self.hold(h);
            }
        }
    }

    /// The window is about to go (its close/minimize button was released, or LumiBar is closing
    /// it): put its picture up over it now, so there's no frame without either.
    pub fn hold(&mut self, h: isize) {
        if let Some(s) = self.snapshots.get_mut(&h) {
            crate::dlog(&format!("anim: hold {h:#x}"));
            s.layer.visible(true);
            s.held = Some(Instant::now());
            win::raise_topmost(self.hwnd);
            motion::request_frame();
        }
    }

    /// The pointer was released at (x, y): if that was on a button just pictured, hold it.
    pub fn release(&mut self, x: i32, y: i32) {
        let p = (x as f64, y as f64);
        let hit = self.snapshots.iter().find(|(_, s)| s.held.is_none() && s.at.elapsed().as_secs_f64() < 3.0 && s.rect.contains(p.0, p.1)).map(|(h, _)| *h);
        if let Some(h) = hit {
            self.hold(h);
        }
    }

    /// A window vanished. If we have a fresh snapshot, turn it to dust.
    pub fn window_gone(&mut self, h: isize, dock: HWND) {
        let Some(snap) = self.snapshots.remove(&h) else { return };
        if snap.at.elapsed().as_secs_f64() <= 4.0 {
            self.dust(h, snap, dock);
        } else {
            remove(&self.root, &snap.layer); // too old to play, and its picture must go too
            transitions(win::hwnd_of(h), true);
        }
    }

    fn dust(&mut self, h: isize, snap: Snapshot, dock: HWND) {
        crate::dlog(&format!("anim: dust {h:#x}"));
        let w = self.local(snap.rect);
        let secs = DUST_SECS / motion::speed();
        let life = (1.0 - SWEEP) * secs;
        // Each piece drifts off, shrinking and fading.
        for (s, p) in &snap.pieces {
            let delay = p.delay * secs;
            keys(s, "Offset", v3(w.x as f32, w.y as f32), v3((w.x + p.drift.0) as f32, (w.y + p.drift.1) as f32), life, delay);
            keys(s, "Scale", v3(1.0, 1.0), v3(0.2, 0.2), life, delay);
            fade(s, life, delay);
        }
        snap.layer.visible(true);
        // The overlay's live area: the window plus the way the dust drifts (up and right).
        let reach = w.offset(sd(220.0), -sd(220.0));
        self.begin_with(Kind::Dust { layer: snap.layer, _surf: snap.surf, hwnd: h, born: Instant::now(), secs }, w, reach, OPEN, sprite(), dock);
    }

    /// An app is launching from `icon` (screen px): remember the screen as it is now, so its
    /// window can be hidden behind it while it zooms up out of the icon.
    pub fn launch_open(&mut self, icon: Rect, dock: HWND) {
        let v = win::virtual_screen();
        let Some(src) = capture_screen(v) else { return };
        let (iw, ih) = image_size(&src);
        let Ok(mut shot) = Surface::new(iw as f32, ih as f32) else { return };
        if shot.draw(iw as f32, ih as f32, |dc| draw_bitmap(dc, &src, 0.0, 0.0, iw as f32, ih as f32)).is_err() {
            return;
        }
        crate::dlog("anim: open waits for its window");
        let cover = sprite();
        let _ = cover.SetBrush(&shot.brush);
        cover.frame(0.0, 0.0, v.w as f32, v.h as f32);
        let cover_clip = RoundClip::attach(&cover);
        cover_clip.set(0.0, 0.0, 0.0, 0.0, 0.0);
        add(&self.root, &cover);
        let icon = self.local(icon);
        let kind = Kind::Open { cover, cover_clip, _shot: shot, thumb: None, hwnd: None, born: Instant::now() };
        self.begin_with(kind, icon, icon, OPEN, sprite(), dock);
    }

    /// A window was just shown: if it's a new app window and a launch is waiting, it's that
    /// app's window — zoom it up out of the icon.
    // ponytail: the first new app window after a launch is taken as that app's (a stray popup
    // in that moment would get the zoom).
    pub fn window_shown(&mut self, h: isize) {
        let dest = self.hwnd;
        let origin = self.origin;
        let Some(g) = self.list.iter_mut().find(|g| matches!(g.kind, Kind::Open { hwnd: None, .. })) else { return };
        let hw = win::hwnd_of(h);
        if shell::find(h).is_some() || !shell::is_app_window(hw) {
            return;
        }
        crate::dlog(&format!("anim: open zooms {h:#x}"));
        g.window = win::frame_bounds(hw).offset(-origin.0, -origin.1);
        if let Kind::Open { hwnd, thumb, cover_clip, .. } = &mut g.kind {
            *hwnd = Some(h);
            *thumb = Thumb::new(dest, hw);
            // Hide it right now (this commits with the event, not a frame later).
            let w = g.window;
            cover_clip.set(w.x as f32, w.y as f32, w.w as f32, w.h as f32, 0.0);
        }
        g.t = Spring::new(0.0, OPEN);
        g.t.eps = 0.0015;
        g.t.set(1.0);
        g.peak = 0.0;
        win::raise_topmost(dest);
        motion::request_frame();
    }

    // ───────────── frame ─────────────

    pub fn tick(&mut self, dt: f64) -> bool {
        // A held picture whose window didn't go after all (it asked to save first, the click
        // was dragged off): take it down again.
        for (&h, s) in self.snapshots.iter_mut() {
            if s.held.is_some_and(|t| t.elapsed().as_secs_f64() > 0.6) {
                let hw = win::hwnd_of(h);
                if unsafe { IsWindowVisible(hw).as_bool() && !IsIconic(hw).as_bool() } {
                    s.layer.visible(false);
                    s.held = None;
                }
            }
        }
        let held: Vec<Rect> = self.snapshots.values().filter(|s| s.held.is_some()).map(|s| s.rect.offset(-self.origin.0, -self.origin.1)).collect();
        if !held.is_empty() {
            motion::request_frame();
        }
        if self.list.is_empty() && held.is_empty() {
            if !self.last_region.is_empty() {
                self.last_region.clear();
                win::set_region(self.hwnd, Some(&[]));
            }
            return false;
        }
        let root = self.root.clone();
        let mut finished = Vec::new();
        let origin = self.origin;
        for (i, g) in self.list.iter_mut().enumerate() {
            let mut moving = g.t.step(dt);
            let p = g.t.value;
            g.peak = g.peak.max(p.min(1.0));
            let pk = g.peak;
            let (r, op) = match &mut g.kind {
                Kind::Flight { hwnd, thumb, restored } => {
                    // Grows out of the icon and swells a touch past full size, then settles.
                    let (r, op) = (fit_glide(g.window, g.icon, 1.0 - p), motion::remap01(pk, 0.0, 0.15));
                    if let Some(th) = thumb {
                        th.update(r, op);
                    }
                    // The real window takes over (underneath) as the stand-in first reaches full
                    // size; the stand-in's soft overshoot then settles over it.
                    if !*restored && pk > 0.96 {
                        *restored = true;
                        let hw = win::hwnd_of(*hwnd);
                        win::unminimize(hw);
                        win::force_foreground(hw);
                    }
                    // Back for real: settle onto where it actually is (a maximized window
                    // reaches past the screen by its borders), so the hand-over doesn't jump.
                    if *restored {
                        g.window = win::window_rect(win::hwnd_of(*hwnd)).offset(-origin.0, -origin.1);
                    }
                    (r, op)
                }
                // The compositor runs the pieces; just wait for them.
                Kind::Dust { born, secs, .. } => {
                    moving = born.elapsed().as_secs_f64() < *secs + 0.05;
                    motion::request_frame();
                    (g.window, 0.0)
                }
                Kind::Open { cover_clip, thumb, hwnd, born, .. } => match hwnd {
                    // Still starting (gives up after 6 s: no window of its own, e.g. a tray app).
                    None => {
                        moving = born.elapsed().as_secs_f64() < 6.0;
                        (g.icon, 0.0)
                    }
                    Some(h) => {
                        let fb = win::frame_bounds(win::hwnd_of(*h)).offset(-origin.0, -origin.1);
                        if fb.w > 60.0 && fb.h > 40.0 {
                            g.window = fb;
                        }
                        // The real window stays hidden behind the screen as it was; its live
                        // picture zooms up out of the icon on top, then the cover goes.
                        let w = g.window;
                        cover_clip.set(w.x as f32, w.y as f32, w.w as f32, w.h as f32, 0.0);
                        let r = fit_glide(w, g.icon, 1.0 - p);
                        if let Some(th) = thumb {
                            // The thumbnail is the whole window rect (with its invisible resize
                            // borders): stretch it by those so at full size it lands exactly on
                            // the real window and the hand-over doesn't jump.
                            let wr = win::window_rect(win::hwnd_of(*h)).offset(-origin.0, -origin.1);
                            let k = r.w / w.w.max(1.0);
                            let dest = Rect::new(r.x - (w.x - wr.x) * k, r.y - (w.y - wr.y) * k, wr.w * k, wr.h * k);
                            th.update(dest, motion::remap01(pk, 0.0, 0.12));
                        }
                        (r, 1.0)
                    }
                },
            };
            // The halo hugs the flying window and glows brightest mid-flight.
            let glow = (4.0 * pk * (1.0 - pk)).clamp(0.0, 1.0) * 0.9 + 0.1 * op;
            let m = sd(46.0);
            g.halo.frame((r.x - m) as f32, (r.y - m) as f32, (r.w + 2.0 * m) as f32, (r.h + 2.0 * m) as f32);
            g.halo.opacity((glow * op.max(0.25)) as f32);
            if !moving {
                finished.push(i);
            }
        }
        for i in finished.into_iter().rev() {
            let g = self.list.remove(i);
            remove(&root, &g.halo);
            match g.kind {
                Kind::Dust { layer, hwnd, .. } => {
                    remove(&root, &layer);
                    // A minimized window gets Windows' own animations back (a closed one is gone).
                    transitions(win::hwnd_of(hwnd), true);
                }
                Kind::Open { cover, .. } => remove(&root, &cover),
                Kind::Flight { hwnd, restored, .. } => {
                    if !restored {
                        win::unminimize(win::hwnd_of(hwnd));
                    }
                    win::force_foreground(win::hwnd_of(hwnd));
                    transitions(win::hwnd_of(hwnd), true);
                }
            }
        }
        // Only each glide's envelope (window ∪ icon, plus halo) is live; rebuilt only when glides change.
        let shapes: Vec<(Rect, f64)> = self.list.iter().map(|g| (envelope(g.window, g.icon).inflate(sd(60.0), sd(60.0)), 0.0)).chain(held.iter().map(|r| (r.inflate(sd(2.0), sd(2.0)), 0.0))).collect();
        let key: Vec<(i32, i32, i32, i32)> = shapes.iter().map(|(r, _)| (r.x as i32, r.y as i32, r.w as i32, r.h as i32)).collect();
        if key != self.last_region {
            win::set_region(self.hwnd, Some(&shapes));
            self.last_region = key;
        }
        true
    }

    pub fn shutdown(&mut self) {
        self.list.clear();
    }
}

/// The window is on screen and you can see it: not minimized, and on top at its centre.
fn in_view(h: HWND, r: Rect) -> bool {
    unsafe {
        if IsIconic(h).as_bool() || !IsWindowVisible(h).as_bool() {
            return false;
        }
        if GetForegroundWindow() == h {
            return true;
        }
        // ponytail: centre point only; a window covered everywhere but its middle still animates.
        let top = WindowFromPoint(POINT { x: r.cx() as i32, y: r.cy() as i32 });
        GetAncestor(top, GA_ROOT) == h
    }
}

/// The app's colour for a window, made vivid (sampled from its icon).
fn app_color(h: isize) -> Color {
    let base = shell::find(h).and_then(|w| crate::apps::window_icon(&w)).and_then(|i| average_color(&i)).unwrap_or(palette().accent);
    vivid(base)
}

/// The window shrunk uniformly (aspect preserved) and moved onto the icon at progress `p`
/// (p > 1 overshoots slightly smaller — the spring's bounce).
fn fit_glide(window: Rect, icon: Rect, p: f64) -> Rect {
    let aspect = window.w / window.h.max(1.0);
    // End size: the window's shape fitted inside the icon.
    let (ew, eh) = if aspect >= 1.0 { (icon.w, icon.w / aspect) } else { (icon.h * aspect, icon.h) };
    let w = lerp(window.w, ew, p).max(1.0);
    let h = lerp(window.h, eh, p).max(1.0);
    let cx = lerp(window.cx(), icon.cx(), p.min(1.0));
    let cy = lerp(window.cy(), icon.cy(), p.min(1.0));
    Rect::centered(cx, cy, w, h)
}

fn envelope(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}

/// Render a window's own contents (even if covered) and crop to its visible frame.
fn capture_window(hw: HWND, frame: Rect) -> Option<IWICBitmapSource> {
    unsafe {
        if IsHungAppWindow(hw).as_bool() {
            return None;
        }
        let wr = win::window_rect(hw);
        let (ww, wh) = (wr.w as i32, wr.h as i32);
        let (fw, fh) = (frame.w as i32, frame.h as i32);
        if ww <= 0 || wh <= 0 || fw <= 0 || fh <= 0 {
            return None;
        }
        let screen = GetDC(None);
        let full_dc = CreateCompatibleDC(screen);
        let full = CreateCompatibleBitmap(screen, ww, wh);
        let old_full = SelectObject(full_dc, full);
        // PW_RENDERFULLCONTENT (2): includes DirectComposition / GPU-rendered content.
        let ok = windows::Win32::Storage::Xps::PrintWindow(hw, full_dc, windows::Win32::Storage::Xps::PRINT_WINDOW_FLAGS(2)).as_bool();
        let crop_dc = CreateCompatibleDC(screen);
        let crop = CreateCompatibleBitmap(screen, fw, fh);
        let old_crop = SelectObject(crop_dc, crop);
        let ok = ok && BitBlt(crop_dc, 0, 0, fw, fh, full_dc, (frame.x - wr.x) as i32, (frame.y - wr.y) as i32, SRCCOPY).is_ok();
        SelectObject(full_dc, old_full);
        SelectObject(crop_dc, old_crop);
        let _ = DeleteDC(full_dc);
        let _ = DeleteDC(crop_dc);
        let _ = DeleteObject(full);
        ReleaseDC(None, screen);
        let out: Option<IWICBitmapSource> = if ok { gfx().wic.CreateBitmapFromHBITMAP(crop, None, WICBitmapIgnoreAlpha).ok().and_then(|b| b.cast().ok()) } else { None };
        let _ = DeleteObject(crop);
        // Some apps answer PrintWindow with a black frame: treat that as a failure.
        out.filter(|img| !looks_black(img))
    }
}

fn looks_black(img: &IWICBitmapSource) -> bool {
    let (w, h) = image_size(img);
    if w == 0 || h == 0 {
        return true;
    }
    let row = (w * 4) as usize;
    let mut buf = vec![0u8; row];
    let r = windows::Win32::Graphics::Imaging::WICRect { X: 0, Y: (h / 2) as i32, Width: w as i32, Height: 1 };
    unsafe { img.CopyPixels(&r, row as u32, &mut buf).is_ok() && buf.chunks_exact(4).all(|p| p[0] < 4 && p[1] < 4 && p[2] < 4) }
}

/// Copy a screen region (already-composited pixels) into a WIC bitmap.
pub(crate) fn capture_screen(r: Rect) -> Option<IWICBitmapSource> {
    unsafe {
        let (x, y, w, h) = (r.x as i32, r.y as i32, r.w as i32, r.h as i32);
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp);
        let ok = BitBlt(mem, 0, 0, w, h, screen, x, y, SRCCOPY | CAPTUREBLT).is_ok();
        SelectObject(mem, old);
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        let out = if ok { gfx().wic.CreateBitmapFromHBITMAP(bmp, None, WICBitmapIgnoreAlpha).ok().and_then(|b| b.cast().ok()) } else { None };
        let _ = DeleteObject(bmp);
        out
    }
}

/// One piece of a window turning to dust: its tile (window-local px), when it starts (share of
/// the whole animation, 0..SWEEP) and how far it drifts (px, right and up).
struct Piece {
    tile: Rect,
    delay: f64,
    drift: (f64, f64),
}

/// The window cut into `cols` pieces across (rows to match). They go left to right with a little
/// randomness, each drifting up and to the right by its own amount.
fn dust_pieces(w: Rect, cols: usize) -> Vec<Piece> {
    let tw = w.w / cols as f64;
    let rows = ((w.h / tw).round() as usize).clamp(4, 24);
    let th = w.h / rows as f64;
    let mut out = Vec::with_capacity(cols * rows);
    for r in 0..rows {
        for c in 0..cols {
            // Cheap fixed noise (no RNG): the same window always crumbles the same way.
            let n = ((c * 73 + r * 151 + 17) % 101) as f64 / 100.0;
            let m = ((c * 37 + r * 89 + 5) % 97) as f64 / 96.0;
            let delay = SWEEP * (0.75 * c as f64 / (cols - 1) as f64 + 0.25 * n);
            let drift = (sd(60.0) + sd(140.0) * m, -(sd(50.0) + sd(150.0) * n));
            out.push(Piece { tile: Rect::new(c as f64 * tw, r as f64 * th, tw, th), delay, drift });
        }
    }
    out
}

/// Windows' own open/close/minimize animations for a window (any process may switch them).
fn transitions(h: HWND, on: bool) {
    let off = BOOL((!on) as i32);
    unsafe {
        let _ = DwmSetWindowAttribute(h, DWMWA_TRANSITIONS_FORCEDISABLED, &off as *const _ as _, 4);
    }
}

fn ms(secs: f64) -> windows::Foundation::TimeSpan {
    windows::Foundation::TimeSpan { Duration: (secs * 10_000_000.0) as i64 }
}

/// Compositor-run `from` → `to` on a Vector3 property, accelerating away like blown dust.
fn keys(v: &SpriteVisual, prop: &str, from: windows::Foundation::Numerics::Vector3, to: windows::Foundation::Numerics::Vector3, secs: f64, delay: f64) {
    let Ok(a) = comp().CreateVector3KeyFrameAnimation() else { return };
    let _ = a.InsertKeyFrame(0.0, from);
    match comp().CreateCubicBezierEasingFunction(v2(0.45, 0.0), v2(0.85, 0.55)) {
        Ok(e) => {
            let _ = a.InsertKeyFrameWithEasingFunction(1.0, to, &e);
        }
        Err(_) => {
            let _ = a.InsertKeyFrame(1.0, to);
        }
    }
    let _ = a.SetDuration(ms(secs));
    let _ = a.SetDelayTime(ms(delay));
    let _ = a.SetDelayBehavior(windows::UI::Composition::AnimationDelayBehavior::SetInitialValueBeforeDelay);
    let _ = v.StartAnimation(&prop.into(), &a);
}

/// Compositor-run fade: holds, then fades out as the piece drifts away.
fn fade(v: &SpriteVisual, secs: f64, delay: f64) {
    let Ok(a) = comp().CreateScalarKeyFrameAnimation() else { return };
    let _ = a.InsertKeyFrame(0.0, 1.0);
    let _ = a.InsertKeyFrame(0.3, 0.9);
    let _ = a.InsertKeyFrame(1.0, 0.0);
    let _ = a.SetDuration(ms(secs));
    let _ = a.SetDelayTime(ms(delay));
    let _ = v.StartAnimation(&"Opacity".into(), &a);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glide_is_a_pure_scale_into_the_icon() {
        let w = Rect::new(100.0, 50.0, 1200.0, 800.0);
        let icon = Rect::new(600.0, 1400.0, 96.0, 96.0);
        assert_eq!(fit_glide(w, icon, 0.0), w);
        let end = fit_glide(w, icon, 1.0);
        assert!((end.cx() - icon.cx()).abs() < 1e-9 && (end.cy() - icon.cy()).abs() < 1e-9);
        assert!((end.w - 96.0).abs() < 1e-9 && (end.h - 64.0).abs() < 1e-9);
        for i in 1..10 {
            let r = fit_glide(w, icon, i as f64 / 10.0);
            assert!((r.w / r.h - 1.5).abs() < 1e-9, "aspect preserved");
        }
        // Overshoot stays on the icon (no drifting past it) and never inverts.
        let over = fit_glide(w, icon, 1.08);
        assert!((over.cx() - icon.cx()).abs() < 1e-9 && over.w > 0.0 && over.w < 96.0);
    }

    #[test]
    fn glides_take_about_half_a_second() {
        for spec in [RESTORE, OPEN] {
            let mut s = Spring::new(0.0, spec);
            s.target = 1.0;
            let (mut t, mut peak) = (0.0, 0.0f64);
            while s.step(1.0 / 144.0) {
                t += 1.0 / 144.0;
                peak = peak.max(s.value);
            }
            assert!(t > 0.3 && t < 1.0, "settles in {t:.2}s");
            assert!(peak < 1.12, "overshoot should stay soft");
        }
    }

    #[test]
    fn dust_covers_the_window_and_sweeps_left_to_right() {
        let w = Rect::new(100.0, 50.0, 1400.0, 800.0);
        let pieces = dust_pieces(w, DUST_COLS);
        // The pieces tile the window exactly (it looks whole before it crumbles).
        let area: f64 = pieces.iter().map(|p| p.tile.w * p.tile.h).sum();
        assert!((area - w.w * w.h).abs() < 1e-3);
        let last = pieces.last().unwrap().tile;
        assert!((last.right() - w.w).abs() < 1e-6 && (last.bottom() - w.h).abs() < 1e-6);
        assert!(pieces.len() <= DUST_COLS * 24);
        // Every piece starts within the sweep and blows up and to the right.
        assert!(pieces.iter().all(|p| (0.0..=SWEEP).contains(&p.delay) && p.drift.0 > 0.0 && p.drift.1 < 0.0));
        // The left side goes first.
        let avg = |f: &dyn Fn(&Piece) -> bool| {
            let v: Vec<f64> = pieces.iter().filter(|p| f(p)).map(|p| p.delay).collect();
            v.iter().sum::<f64>() / v.len() as f64
        };
        assert!(avg(&|p| p.tile.x < w.w * 0.25) < avg(&|p| p.tile.x > w.w * 0.75));
    }
}
