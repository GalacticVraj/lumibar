//! Window tiling. Drag a window and hold Shift: a glass layout picker drops in at the top of
//! that monitor (halves, thirds, a 2×2 grid, centre focus) and the screen edges become zones
//! too. A glass preview morphs to the chosen zone; release to place the window there, with a
//! 10 dip gap all round. Without Shift nothing happens, so Windows' own Snap keeps working.

use std::cell::RefCell;

use windows::core::Interface;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::{ContainerVisual, Desktop::DesktopWindowTarget};

use super::Plugin;
use crate::gfx::*;
use crate::motion::{self, Rect, Spring, SpringRect};
use crate::shell;
use crate::theme::palette;
use crate::ui::{Fill, Glass};
use crate::win;

const EVENT_SYSTEM_MOVESIZESTART: u32 = 0x000A;
const EVENT_SYSTEM_MOVESIZEEND: u32 = 0x000B;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Zone {
    Left,
    Right,
    LeftThird,
    CenterThird,
    RightThird,
    /// 0 top-left, 1 top-right, 2 bottom-left, 3 bottom-right.
    Quarter(u8),
    Max,
    Center,
}

/// Zone rect inside `work` (screen px) with `gap` between windows and screen edges.
fn zone_rect(z: Zone, work: Rect, gap: f64) -> Rect {
    let a = work.inflate(-gap, -gap);
    let half = (a.w - gap) / 2.0;
    let third = (a.w - 2.0 * gap) / 3.0;
    let qh = (a.h - gap) / 2.0;
    match z {
        Zone::Left => Rect::new(a.x, a.y, half, a.h),
        Zone::Right => Rect::new(a.x + half + gap, a.y, half, a.h),
        Zone::LeftThird => Rect::new(a.x, a.y, third, a.h),
        Zone::CenterThird => Rect::new(a.x + third + gap, a.y, third, a.h),
        Zone::RightThird => Rect::new(a.x + 2.0 * (third + gap), a.y, third, a.h),
        Zone::Quarter(q) => {
            let x = if q % 2 == 0 { a.x } else { a.x + half + gap };
            let y = if q < 2 { a.y } else { a.y + qh + gap };
            Rect::new(x, y, half, qh)
        }
        Zone::Max => a,
        Zone::Center => Rect::centered(a.cx(), a.cy(), a.w * 0.7, a.h * 0.7),
    }
}

// ───────────── picker geometry (dip-scaled by k) ─────────────

/// What each picker cell shows (the grid cell holds the four quarters).
const CELLS: [&[Zone]; 7] = [
    &[Zone::Left],
    &[Zone::Right],
    &[Zone::LeftThird],
    &[Zone::CenterThird],
    &[Zone::RightThird],
    &[Zone::Quarter(0), Zone::Quarter(1), Zone::Quarter(2), Zone::Quarter(3)],
    &[Zone::Center],
];
const CELL_W: f64 = 56.0;
const CELL_H: f64 = 38.0;
const CELL_GAP: f64 = 8.0;
const PAD: f64 = 10.0;

fn picker_size(k: f64) -> (f64, f64) {
    let n = CELLS.len() as f64;
    ((PAD * 2.0 + n * CELL_W + (n - 1.0) * CELL_GAP) * k, (PAD * 2.0 + CELL_H) * k)
}

fn cell_rect(i: usize, k: f64) -> Rect {
    Rect::new((PAD + i as f64 * (CELL_W + CELL_GAP)) * k, PAD * k, CELL_W * k, CELL_H * k)
}

/// The miniature of `z` inside cell `c` (picker-local px).
fn mini_rect(z: Zone, c: Rect, k: f64) -> Rect {
    zone_rect(z, c.inflate(-2.0 * k, -2.0 * k), 3.0 * k)
}

/// Zone under a picker-local point.
fn picker_hit(x: f64, y: f64, k: f64) -> Option<Zone> {
    (0..CELLS.len()).find_map(|i| {
        let c = cell_rect(i, k);
        if !c.contains(x, y) {
            return None;
        }
        let zones = CELLS[i];
        if zones.len() == 1 {
            return Some(zones[0]);
        }
        let q = (x >= c.cx()) as u8 + 2 * (y >= c.cy()) as u8;
        Some(Zone::Quarter(q))
    })
}

/// Screen-edge zones: corners → quarters, top → maximize, sides → halves.
fn edge_zone(x: f64, y: f64, m: Rect) -> Option<Zone> {
    let e = 8.0;
    let (l, r) = (x <= m.x + e, x >= m.right() - 1.0 - e);
    let (t, b) = (y <= m.y + e, y >= m.bottom() - 1.0 - e);
    match (l, r, t, b) {
        (true, _, true, _) => Some(Zone::Quarter(0)),
        (_, true, true, _) => Some(Zone::Quarter(1)),
        (true, _, _, true) => Some(Zone::Quarter(2)),
        (_, true, _, true) => Some(Zone::Quarter(3)),
        (_, _, true, _) => Some(Zone::Max),
        (true, ..) => Some(Zone::Left),
        (_, true, ..) => Some(Zone::Right),
        _ => None,
    }
}

// ───────────── hook → plugin ─────────────

thread_local! {
    /// (event, hwnd) from the WinEvent hook, drained each frame.
    static EVENTS: RefCell<Vec<(u32, isize)>> = const { RefCell::new(Vec::new()) };
}

unsafe extern "system" fn on_movesize(_h: HWINEVENTHOOK, ev: u32, hwnd: HWND, id_object: i32, _c: i32, _t: u32, _ms: u32) {
    if id_object == 0 && !hwnd.is_invalid() {
        EVENTS.with(|e| e.borrow_mut().push((ev, hwnd.0 as isize)));
        motion::request_frame();
    }
}

// ───────────── overlay ─────────────

struct Overlay {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    preview: Glass,
    tint: Fill,
    picker: Glass,
    picker_root: ContainerVisual,
    cells: Vec<Fill>,
    minis: Vec<(Zone, Fill)>,
    mon: Option<win::Monitor>,
}

impl Overlay {
    fn new() -> windows::core::Result<Overlay> {
        let hwnd = win::create(win::WinCfg { id: win::new_id(), ..Default::default() }, "LumiBar Tiling")?;
        let interop: ICompositorDesktopInterop = comp().cast()?;
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root = container();
        target.SetRoot(&root)?;
        let p = palette();
        let preview = Glass::new(false, s(16.0));
        add(&root, &preview.root);
        let tint = Fill::new(with_alpha(p.accent, 0.16));
        add(&root, &tint.visual);
        let picker_root = container();
        add(&root, &picker_root);
        let picker = Glass::new(true, s(18.0));
        add(&picker_root, &picker.root);
        let mut cells = Vec::new();
        let mut minis = Vec::new();
        for zones in CELLS {
            let c = Fill::new(p.inner);
            add(&picker_root, &c.visual);
            cells.push(c);
            for &z in zones {
                let f = Fill::new(with_alpha(p.text, 0.35));
                add(&picker_root, &f.visual);
                minis.push((z, f));
            }
        }
        Ok(Overlay { hwnd, _target: target, preview, tint, picker, picker_root, cells, minis, mon: None })
    }

    fn place_on(&mut self, m: win::Monitor) {
        if self.mon.map(|o| o.rect) != Some(m.rect) {
            win::place(self.hwnd, m.rect.x as i32, m.rect.y as i32, m.rect.w as i32, m.rect.h as i32);
            self.mon = Some(m);
        }
    }

    fn theme_changed(&mut self) {
        self.preview.apply_theme();
        self.picker.apply_theme();
        let p = palette();
        self.tint.set_color(with_alpha(p.accent, 0.16));
        for c in &mut self.cells {
            c.set_color(p.inner);
        }
    }
}

// ───────────── plugin ─────────────

struct Drag {
    hwnd: isize,
    size0: (f64, f64),
    mon: win::Monitor,
}

struct Tiling {
    ov: Option<Overlay>,
    drag: Option<Drag>,
    zone: Option<Zone>,
    show: Spring,
    preview: SpringRect,
    preview_o: Spring,
    shown: bool,
}

fn shift_down() -> bool {
    unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000 != 0 }
}

/// Put `h` into `z` on monitor `m`. Zones are visible frames; add the invisible borders back.
fn place(h: HWND, z: Zone, m: &win::Monitor) {
    unsafe {
        if z == Zone::Max {
            let _ = ShowWindowAsync(h, SW_MAXIMIZE);
            return;
        }
        if IsZoomed(h).as_bool() {
            let _ = ShowWindowAsync(h, SW_RESTORE);
        }
        let r = zone_rect(z, m.work, 10.0 * m.scale); // 10 dip on *that* monitor
        let (wr, fb) = (win::window_rect(h), win::frame_bounds(h));
        let (l, t) = (fb.x - wr.x, fb.y - wr.y);
        let (x, y, w, hh) = (r.x - l, r.y - t, r.w + (wr.w - fb.w), r.h + (wr.h - fb.h));
        let _ = SetWindowPos(h, None, x as i32, y as i32, w as i32, hh as i32, SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
    }
}

impl Tiling {
    fn handle(&mut self, ev: u32, h: isize) {
        let hw = win::hwnd_of(h);
        match ev {
            EVENT_SYSTEM_MOVESIZESTART if shell::is_app_window(hw) => {
                let r = win::window_rect(hw);
                self.drag = Some(Drag { hwnd: h, size0: (r.w, r.h), mon: win::monitor_of(hw) });
                self.zone = None;
            }
            EVENT_SYSTEM_MOVESIZEEND => {
                if let Some(d) = self.drag.take().filter(|d| d.hwnd == h) {
                    if let Some(z) = self.zone.take() {
                        place(hw, z, &d.mon);
                    }
                }
                self.zone = None;
                self.show.set(0.0);
                self.preview_o.set(0.0);
            }
            _ => {}
        }
    }

    /// While dragging: is Shift held, and which zone is the cursor on?
    fn track(&mut self) {
        let Some(d) = &self.drag else { return };
        let hw = win::hwnd_of(d.hwnd);
        // Window gone mid-drag (no MOVESIZEEND will come): stop, or frames would run forever.
        if !unsafe { IsWindow(hw) }.as_bool() {
            self.drag = None;
            self.zone = None;
            self.show.set(0.0);
            self.preview_o.set(0.0);
            return;
        }
        let r = win::window_rect(hw);
        let resizing = (r.w - d.size0.0).abs() > 1.0 || (r.h - d.size0.1).abs() > 1.0;
        if resizing || !shift_down() {
            self.zone = None;
            self.show.set(0.0);
            self.preview_o.set(0.0);
            return;
        }
        // The cursor's monitor wins (dragging across screens).
        let (cx, cy) = win::cursor_pos();
        let m = win::monitor_at(cx, cy);
        let mon = d.mon;
        if m.rect != mon.rect {
            if let Some(d) = &mut self.drag {
                d.mon = m;
            }
        }
        if self.ov.is_none() {
            self.ov = Overlay::new().ok();
        }
        let Some(ov) = &mut self.ov else { return };
        ov.place_on(m);
        if !self.shown {
            self.shown = true;
            win::show(ov.hwnd, true);
            win::raise_topmost(ov.hwnd);
        }
        self.show.set(1.0);
        let k = m.scale;
        let (pw, _) = picker_size(k);
        let (lx, ly) = (cx as f64 - m.rect.x, cy as f64 - m.rect.y);
        let px = (m.rect.w - pw) / 2.0;
        let py = sd(24.0);
        let zone = picker_hit(lx - px, ly - py, k).or_else(|| edge_zone(cx as f64, cy as f64, m.rect));
        if zone != self.zone {
            if let Some(z) = zone {
                let target = zone_rect(z, m.work, 10.0 * m.scale).offset(-m.rect.x, -m.rect.y);
                if self.preview_o.value < 0.05 {
                    // Grow out of the cursor the first time; morph between zones after that.
                    self.preview.snap(Rect::centered(lx, ly, target.w * 0.3, target.h * 0.3));
                }
                self.preview.set(target);
                self.preview_o.set(1.0);
            } else {
                self.preview_o.set(0.0);
            }
            self.zone = zone;
        }
    }

    fn render(&mut self) {
        let Some(ov) = &mut self.ov else { return };
        let Some(m) = ov.mon else { return };
        let k = m.scale;
        let p = palette();
        // Picker drops in from above the screen edge.
        let o = self.show.value.clamp(0.0, 1.2);
        let (pw, ph) = picker_size(k);
        let px = (m.rect.w - pw) / 2.0;
        let py = motion::lerp(-ph - sd(10.0), sd(24.0), o);
        ov.picker_root.pos(px as f32, py as f32);
        ov.picker_root.opacity(o.min(1.0) as f32);
        ov.picker.set(Rect::new(0.0, 0.0, pw, ph), ph / 2.0);
        let mut mi = 0;
        for (i, zones) in CELLS.iter().enumerate() {
            let c = cell_rect(i, k);
            ov.cells[i].frame(c.x as f32, c.y as f32, c.w as f32, c.h as f32, (8.0 * k) as f32);
            for &z in zones.iter() {
                let r = mini_rect(z, c, k);
                let (zz, f) = &mut ov.minis[mi];
                f.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32, (3.0 * k) as f32);
                f.set_color(if self.zone == Some(*zz) { p.accent } else { with_alpha(p.text, 0.35) });
                mi += 1;
            }
        }
        // Zone preview.
        let r = self.preview.get();
        let po = (self.preview_o.value.clamp(0.0, 1.0) * self.show.value.clamp(0.0, 1.0)) as f32;
        let rad = sd(14.0);
        ov.preview.set(r, rad);
        ov.preview.set_opacity(po * 0.85);
        ov.tint.frame(r.x as f32, r.y as f32, r.w as f32, r.h as f32, rad as f32);
        ov.tint.visual.opacity(po);
    }
}

impl Plugin for Tiling {
    fn name(&self) -> &'static str {
        "tiling"
    }

    fn init(&mut self) {
        unsafe {
            // Out-of-context: delivered on this (UI) thread; skip our own windows.
            let _ = SetWinEventHook(EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND, None, Some(on_movesize), 0, 0, 0 | 2);
        }
    }

    fn event(&mut self, ev: &crate::event::Event) {
        // Win + Alt + arrows: same zones and gaps as the picker, for the focused window.
        if let crate::event::Event::Hotkey(crate::event::Hotkey::Tile(d)) = ev {
            let h = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
            if crate::shell::is_app_window(h) {
                let z = match d {
                    0 => Zone::Left,
                    1 => Zone::Right,
                    2 => Zone::Max,
                    _ => Zone::Center,
                };
                place(h, z, &win::monitor_of(h));
            }
            return;
        }
        if let crate::event::Event::ThemeChanged = ev {
            if let Some(ov) = &mut self.ov {
                ov.theme_changed();
            }
        }
    }

    fn tick(&mut self, dt: f64) -> bool {
        for (ev, h) in EVENTS.with(|e| std::mem::take(&mut *e.borrow_mut())) {
            self.handle(ev, h);
        }
        self.track();
        let mut m = self.show.step(dt) | self.preview.step(dt) | self.preview_o.step(dt);
        self.render();
        // Keep polling the cursor / Shift while a window is being dragged.
        m |= self.drag.is_some();
        if !m && self.shown && self.show.value <= 0.001 {
            self.shown = false;
            if let Some(ov) = &self.ov {
                win::show(ov.hwnd, false);
            }
        }
        m
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Tiling {
        ov: None,
        drag: None,
        zone: None,
        show: Spring::new(0.0, motion::SpringSpec { response: 0.34, damping: 0.78 }),
        preview: SpringRect::new(Rect::default(), motion::SpringSpec { response: 0.3, damping: 0.86 }),
        preview_o: Spring::new(0.0, motion::SNAPPY),
        shown: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zones_tile_the_work_area_with_gaps() {
        let work = Rect::new(0.0, 0.0, 1000.0, 600.0);
        let g = 10.0;
        let (l, r) = (zone_rect(Zone::Left, work, g), zone_rect(Zone::Right, work, g));
        assert_eq!(l, Rect::new(10.0, 10.0, 485.0, 580.0));
        assert_eq!(r.x, l.right() + g);
        assert_eq!(r.right(), 990.0);
        let t: Vec<Rect> = [Zone::LeftThird, Zone::CenterThird, Zone::RightThird].iter().map(|&z| zone_rect(z, work, g)).collect();
        assert!((t[1].x - (t[0].right() + g)).abs() < 1e-9 && (t[2].x - (t[1].right() + g)).abs() < 1e-9);
        assert!((t[2].right() - 990.0).abs() < 1e-9);
        let q3 = zone_rect(Zone::Quarter(3), work, g);
        assert_eq!(q3, Rect::new(505.0, 305.0, 485.0, 285.0));
        assert_eq!(zone_rect(Zone::Max, work, g), Rect::new(10.0, 10.0, 980.0, 580.0));
        assert!((zone_rect(Zone::Center, work, g).cx() - 500.0).abs() < 1e-9);
    }

    #[test]
    fn picker_and_edges_hit_the_right_zone() {
        let k = 1.0;
        let c0 = cell_rect(0, k);
        assert_eq!(picker_hit(c0.cx(), c0.cy(), k), Some(Zone::Left));
        let g = cell_rect(5, k);
        assert_eq!(picker_hit(g.x + 2.0, g.y + 2.0, k), Some(Zone::Quarter(0)));
        assert_eq!(picker_hit(g.right() - 2.0, g.bottom() - 2.0, k), Some(Zone::Quarter(3)));
        assert_eq!(picker_hit(c0.right() + 1.0, c0.cy(), k), None); // the gap between cells
        let m = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        assert_eq!(edge_zone(0.0, 500.0, m), Some(Zone::Left));
        assert_eq!(edge_zone(1919.0, 500.0, m), Some(Zone::Right));
        assert_eq!(edge_zone(900.0, 0.0, m), Some(Zone::Max));
        assert_eq!(edge_zone(1919.0, 1079.0, m), Some(Zone::Quarter(3)));
        assert_eq!(edge_zone(900.0, 500.0, m), None);
    }
}
