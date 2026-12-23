//! Copy text from anything (Win+Shift+T): freeze the screen under the cursor, drag over any
//! region, and Windows' built-in offline OCR puts the text on the clipboard.

use std::cell::RefCell;
use std::rc::Rc;

use windows::core::{h, Interface, HSTRING};
use windows::Foundation::TimeSpan;
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::{IWICBitmapSource, GUID_WICPixelFormat32bppBGR};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::UI::Composition::{AnimationIterationBehavior, CompositionRoundedRectangleGeometry, ContainerVisual, Desktop::DesktopWindowTarget, ShapeVisual, SpriteVisual};

use super::Plugin;
use crate::event::{self, Btn, Event, Hotkey, MouseKind};
use crate::gfx::*;
use crate::island::{self, Activity};
use crate::motion::{self, Rect, Spring};
use crate::theme::palette;
use crate::ui::{self, Fill, Label, View};
use crate::win;

const CF_UNICODETEXT: u32 = 13;

thread_local! {
    /// OCR result handed back from the worker (None = still reading).
    static RESULT: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The frozen monitor image: top-down BGRA pixels.
struct Shot {
    w: usize,
    h: usize,
    px: Vec<u8>,
}

struct Overlay {
    id: u32,
    hwnd: HWND,
    _target: DesktopWindowTarget,
    surf: Surface,
    shot_v: SpriteVisual,
    dim: Fill,
    clear: SpriteVisual,
    clear_clip: RoundClip,
    rim: ShapeVisual,
    rim_geom: CompositionRoundedRectangleGeometry,
    size_label: Label,
    hint_bg: Fill,
    hint: Label,
}

#[derive(PartialEq, Clone, Copy)]
enum Phase {
    Idle,
    Selecting,
    Reading,
    Closing,
}

struct Ocr {
    ov: Option<Overlay>,
    shot: Option<Shot>,
    phase: Phase,
    open: Spring,
    drag: Option<((f64, f64), (f64, f64))>,
}

impl Overlay {
    fn new() -> windows::core::Result<Overlay> {
        let id = win::new_id();
        let hwnd = win::create(win::WinCfg { id, topmost: true, noactivate: false, tool: true }, "LumiBar Copy Text")?;
        let interop: ICompositorDesktopInterop = comp().cast()?;
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root = container();
        target.SetRoot(&root)?;
        let p = palette();
        let surf = Surface::new(1.0, 1.0)?;
        // The frozen screenshot, a dim over it, and the same image again clipped to the
        // selection (so the selected area reads as clear) — both sprites share one surface.
        let shot_v = surf.sprite();
        let dim = Fill::new(rgba(0, 0, 0, 115));
        let clear = surf.sprite();
        let clear_clip = RoundClip::attach(&clear);
        let c = comp();
        let rim = c.CreateShapeVisual()?;
        let rim_geom = c.CreateRoundedRectangleGeometry()?;
        let shape = c.CreateSpriteShapeWithGeometry(&rim_geom)?;
        shape.SetStrokeBrush(&color_brush(p.accent))?;
        shape.SetStrokeThickness(s(2.0).max(2.0))?;
        rim.Shapes()?.Append(&shape)?;
        let size_label = Label::new("", Font::semibold(12.0), rgba(255, 255, 255, 235), 200.0);
        let hint_bg = Fill::new(p.fill_strong);
        let hint = Label::new("Drag to copy text \u{00B7} Esc to cancel", Font::semibold(13.0), p.text, 500.0);
        add(&root, &shot_v);
        add(&root, &dim.visual);
        add(&root, &clear);
        add(&root, &rim);
        add(&root, &size_label.visual);
        add(&root, &hint_bg.visual);
        add(&root, &hint.visual);
        Ok(Overlay { id, hwnd, _target: target, surf, shot_v, dim, clear, clear_clip, rim, rim_geom, size_label, hint_bg, hint })
    }

    /// Selection visuals for `sel` (window px); None hides them.
    fn select(&mut self, sel: Option<Rect>) {
        let Some(r) = sel else {
            self.clear_clip.set(0.0, 0.0, 0.0, 0.0, 0.0);
            self.rim.opacity(0.0);
            self.size_label.visual.opacity(0.0);
            return;
        };
        let rad = s(6.0);
        self.clear_clip.set(r.x as f32, r.y as f32, r.w as f32, r.h as f32, rad);
        let _ = self.rim_geom.SetOffset(v2(r.x as f32, r.y as f32));
        let _ = self.rim_geom.SetSize(v2(r.w as f32, r.h as f32));
        let _ = self.rim_geom.SetCornerRadius(v2(rad, rad));
        self.rim.opacity(1.0);
        self.size_label.set_text(&format!("{} \u{00D7} {}", r.w as i32, r.h as i32));
        self.size_label.pos(r.x as f32, (r.bottom() + sd(8.0)) as f32);
        self.size_label.visual.opacity(1.0);
    }

    /// While OCR runs, the rim breathes (compositor keyframes, no CPU).
    fn shimmer(&self, on: bool) {
        let prop = h!("Opacity");
        let _ = self.rim.StopAnimation(prop);
        if !on {
            return;
        }
        if let Ok(a) = comp().CreateScalarKeyFrameAnimation() {
            let _ = a.InsertKeyFrame(0.0, 1.0);
            let _ = a.InsertKeyFrame(0.5, 0.3);
            let _ = a.InsertKeyFrame(1.0, 1.0);
            let _ = a.SetDuration(TimeSpan { Duration: 9_000_000 });
            let _ = a.SetIterationBehavior(AnimationIterationBehavior::Forever);
            let _ = self.rim.StartAnimation(prop, &a);
        }
    }
}

impl Ocr {
    fn begin(&mut self) {
        if self.phase != Phase::Idle {
            return;
        }
        let mon = win::monitor_under_cursor();
        let Some(shot) = capture(mon.rect) else { return };
        if self.ov.is_none() {
            self.ov = Overlay::new().ok();
        }
        let Some(ov) = &mut self.ov else { return };
        let (w, h) = (shot.w as f32, shot.h as f32);
        if let Some(src) = wic_from(&shot) {
            let _ = ov.surf.draw(w, h, |dc| draw_bitmap(dc, &src, 0.0, 0.0, w, h));
        }
        ov.shot_v.frame(0.0, 0.0, w, h);
        ov.clear.frame(0.0, 0.0, w, h);
        ov.dim.frame(0.0, 0.0, w, h, 0.0);
        ov.select(None);
        win::place(ov.hwnd, mon.rect.x as i32, mon.rect.y as i32, shot.w as i32, shot.h as i32);
        win::show(ov.hwnd, true);
        win::force_foreground(ov.hwnd);
        self.shot = Some(shot);
        self.phase = Phase::Selecting;
        self.drag = None;
        self.open.snap(0.0);
        self.open.set(1.0);
        motion::request_frame();
    }

    fn cancel(&mut self) {
        if let Some(ov) = &self.ov {
            ov.shimmer(false);
        }
        self.phase = Phase::Closing;
        self.open.set(0.0);
        motion::request_frame();
    }

    fn finish_drag(&mut self) {
        let Some((a, b)) = self.drag else { return self.cancel() };
        let Some(shot) = &self.shot else { return self.cancel() };
        let Some((x, y, w, h)) = crop_rect(a, b, shot.w, shot.h) else { return self.cancel() };
        let (px, cw, ch) = crop(shot, x, y, w, h);
        self.phase = Phase::Reading;
        if let Some(ov) = &self.ov {
            ov.shimmer(true);
        }
        note("Reading text\u{2026}", None);
        RESULT.with(|r| *r.borrow_mut() = None);
        std::thread::spawn(move || {
            let text = recognize(px, cw, ch).unwrap_or_default();
            event::run_on_ui(move || {
                RESULT.with(|r| *r.borrow_mut() = Some(text));
                motion::request_frame();
            });
        });
    }

    fn deliver(&mut self, text: String) {
        if text.trim().is_empty() {
            note("No text found", Some(2.5));
        } else {
            set_clipboard(&text);
            let preview: String = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(40).collect();
            note(&format!("Copied text \u{00B7} {preview}"), Some(3.0));
        }
        self.cancel();
    }
}

impl Plugin for Ocr {
    fn name(&self) -> &'static str {
        "ocr"
    }

    fn event(&mut self, ev: &Event) {
        let my = self.ov.as_ref().map(|o| o.id);
        match ev {
            Event::Hotkey(Hotkey::Ocr) => self.begin(),
            Event::Key { win, vk: 0x1B, down: true } if Some(*win) == my && matches!(self.phase, Phase::Selecting | Phase::Reading) => {
                if self.phase == Phase::Reading {
                    island::hide("ocr"); // drop the open-ended "Reading text…" note
                }
                self.cancel();
            }
            Event::Mouse { win, ev: m } if Some(*win) == my && self.phase == Phase::Selecting => {
                let p = (m.x as f64, m.y as f64);
                match m.kind {
                    MouseKind::Down(Btn::Left) => self.drag = Some((p, p)),
                    MouseKind::Move => {
                        if let Some((a, _)) = self.drag {
                            self.drag = Some((a, p));
                            let sel = self.shot.as_ref().and_then(|s| crop_rect(a, p, s.w, s.h)).map(|(x, y, w, h)| Rect::new(x as f64, y as f64, w as f64, h as f64));
                            if let Some(ov) = &mut self.ov {
                                ov.select(sel);
                            }
                        }
                    }
                    MouseKind::Up(Btn::Left) => self.finish_drag(),
                    MouseKind::Down(Btn::Right) => self.cancel(),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn tick(&mut self, dt: f64) -> bool {
        if self.phase == Phase::Idle {
            return false;
        }
        if self.phase == Phase::Reading {
            if let Some(text) = RESULT.with(|r| r.borrow_mut().take()) {
                self.deliver(text);
            }
        }
        let m = self.open.step(dt);
        let o = self.open.value.clamp(0.0, 1.0) as f32;
        if let Some(ov) = &mut self.ov {
            ov.dim.visual.opacity(o);
            let (hw, hh) = (ov.hint.w as f64 + sd(32.0), ov.hint.h as f64 + sd(16.0));
            let x = (self.shot.as_ref().map_or(0.0, |s| s.w as f64) - hw) / 2.0;
            let y = sd(28.0) - (1.0 - o as f64) * sd(16.0);
            ov.hint_bg.frame(x as f32, y as f32, hw as f32, hh as f32, (hh / 2.0) as f32);
            ov.hint.pos((x + sd(16.0)) as f32, (y + sd(8.0)) as f32);
            let hint_o = if self.phase == Phase::Selecting { o } else { 0.0 };
            ov.hint_bg.visual.opacity(hint_o);
            ov.hint.visual.opacity(hint_o);
            if self.phase == Phase::Closing {
                ov.rim.opacity(o);
                ov.clear.opacity(o);
                ov.shot_v.opacity(o);
                ov.size_label.visual.opacity(0.0);
                if !m {
                    // Fully faded: hide and drop the frozen image (no idle cost).
                    win::show(ov.hwnd, false);
                    ov.select(None);
                    ov.clear.opacity(1.0);
                    ov.shot_v.opacity(1.0);
                    self.shot = None;
                    self.phase = Phase::Idle;
                    return false;
                }
            }
        }
        m || self.phase == Phase::Reading
    }
}

pub fn create() -> Box<dyn Plugin> {
    Box::new(Ocr { ov: None, shot: None, phase: Phase::Idle, open: Spring::new(0.0, motion::SMOOTH), drag: None })
}

// ───────────────────────────── helpers ─────────────────────────────

/// Normalised, clamped selection (x, y, w, h) in image px; None if too small to mean anything.
fn crop_rect(a: (f64, f64), b: (f64, f64), w: usize, h: usize) -> Option<(usize, usize, usize, usize)> {
    let x0 = a.0.min(b.0).clamp(0.0, w as f64) as usize;
    let y0 = a.1.min(b.1).clamp(0.0, h as f64) as usize;
    let x1 = a.0.max(b.0).clamp(0.0, w as f64) as usize;
    let y1 = a.1.max(b.1).clamp(0.0, h as f64) as usize;
    (x1 - x0 >= 6 && y1 - y0 >= 6).then_some((x0, y0, x1 - x0, y1 - y0))
}

/// Upscale factor for OCR: small selections read far better at 2×.
fn scale_for(w: usize, h: usize, max: usize) -> usize {
    if (w < 900 || h < 60) && w * 2 <= max && h * 2 <= max {
        2
    } else {
        1
    }
}

/// Crop (and maybe 2× nearest-upscale) to opaque BGRA. A region past the OCR engine's size
/// limit (4K screens) is stepped down to fit instead of failing as "No text found".
fn crop(s: &Shot, x: usize, y: usize, w: usize, h: usize) -> (Vec<u8>, usize, usize) {
    const MAX: usize = 2600;
    let k = scale_for(w, h, MAX);
    let d = w.max(h).div_ceil(MAX).max(1);
    let (ow, oh) = ((w * k / d).max(1), (h * k / d).max(1));
    let mut out = vec![0u8; ow * oh * 4];
    for oy in 0..oh {
        for ox in 0..ow {
            let si = ((y + oy * d / k) * s.w + (x + ox * d / k)) * 4;
            let di = (oy * ow + ox) * 4;
            out[di..di + 3].copy_from_slice(&s.px[si..si + 3]);
            out[di + 3] = 255; // BitBlt leaves alpha 0; OCR wants opaque premultiplied pixels
        }
    }
    (out, ow, oh)
}

fn join_lines<I: IntoIterator<Item = String>>(lines: I) -> String {
    lines.into_iter().map(|l| l.trim_end().to_string()).collect::<Vec<_>>().join("\n").trim().to_string()
}

/// Windows OCR on a worker thread (MTA). Polled with a deadline: a blocking `.get()` can hang
/// forever on this PC, which would leave the frozen overlay up with no way out.
fn recognize(px: Vec<u8>, w: usize, h: usize) -> windows::core::Result<String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let engine = OcrEngine::TryCreateFromUserProfileLanguages().or_else(|_| OcrEngine::TryCreateFromLanguage(&Language::CreateLanguage(h!("en-US"))?))?;
    let dw = DataWriter::new()?;
    dw.WriteBytes(&px)?;
    let buf = dw.DetachBuffer()?;
    let bmp = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(&buf, BitmapPixelFormat::Bgra8, w as i32, h as i32, BitmapAlphaMode::Premultiplied)?;
    let result = super::notify::wait(&engine.RecognizeAsync(&bmp)?, 10_000).ok_or_else(|| windows::core::Error::from(windows::core::HRESULT(0x8000_000Eu32 as i32)))?; // E_PENDING: timed out
    let lines = result.Lines()?;
    Ok(join_lines(lines.into_iter().filter_map(|l| l.Text().ok()).map(|t: HSTRING| t.to_string())))
}

/// Grab the monitor's pixels once (BitBlt|CAPTUREBLT into a top-down DIB).
fn capture(r: Rect) -> Option<Shot> {
    let (w, h) = (r.w as i32, r.h as i32);
    if w <= 0 || h <= 0 {
        return None;
    }
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(screen);
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default() },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(mem, &bi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0).ok();
        let mut out = None;
        if let Some(dib) = dib {
            let old = SelectObject(mem, dib);
            if BitBlt(mem, 0, 0, w, h, screen, r.x as i32, r.y as i32, SRCCOPY | CAPTUREBLT).is_ok() && !bits.is_null() {
                let px = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize).to_vec();
                out = Some(Shot { w: w as usize, h: h as usize, px });
            }
            SelectObject(mem, old);
            let _ = DeleteObject(dib);
        }
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        out
    }
}

fn wic_from(s: &Shot) -> Option<IWICBitmapSource> {
    unsafe { gfx().wic.CreateBitmapFromMemory(s.w as u32, s.h as u32, &GUID_WICPixelFormat32bppBGR, (s.w * 4) as u32, &s.px).ok()?.cast().ok() }
}

fn set_clipboard(text: &str) {
    unsafe {
        if OpenClipboard(win::msg_hwnd()).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        let w: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        if let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2) {
            let p = GlobalLock(g) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                let _ = GlobalUnlock(g);
                let _ = SetClipboardData(CF_UNICODETEXT, HANDLE(g.0));
            }
        }
        let _ = CloseClipboard();
    }
}

/// One island line under the "ocr" key (replaced in place as the state changes).
fn note(text: &str, duration: Option<f64>) {
    island::show(Activity { key: "ocr".into(), priority: 85, view: ui::view(Note::new(text)), expanded: None, duration, on_click: None::<Rc<dyn Fn()>> });
}

struct Note {
    root: ContainerVisual,
    label: Label,
}

impl Note {
    fn new(text: &str) -> Note {
        let root = container();
        let label = Label::new(text, Font::semibold(13.0), palette().text, 360.0);
        add(&root, &label.visual);
        label.pos(0.0, (island::content_height() - label.h) / 2.0);
        Note { root, label }
    }
}

impl View for Note {
    fn root(&self) -> windows::UI::Composition::Visual {
        self.root.vis()
    }
    fn size(&self) -> (f32, f32) {
        (self.label.w, island::content_height())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_rect_normalises_clamps_and_rejects_slivers() {
        assert_eq!(crop_rect((50.0, 40.0), (10.0, 10.0), 100, 100), Some((10, 10, 40, 30)));
        assert_eq!(crop_rect((-20.0, -5.0), (30.0, 200.0), 100, 100), Some((0, 0, 30, 100)));
        assert_eq!(crop_rect((10.0, 10.0), (13.0, 80.0), 100, 100), None);
    }

    #[test]
    fn lines_join_with_breaks_and_small_crops_upscale() {
        assert_eq!(join_lines(vec!["Hello  ".to_string(), "world".to_string()]), "Hello\nworld");
        assert_eq!(join_lines(Vec::<String>::new()), "");
        assert_eq!(scale_for(300, 40, 2600), 2);
        assert_eq!(scale_for(2000, 900, 2600), 1);
        assert_eq!(scale_for(1500, 40, 2600), 1);
    }

    #[test]
    fn crop_upscales_and_makes_pixels_opaque() {
        let s = Shot { w: 2, h: 1, px: vec![1, 2, 3, 0, 4, 5, 6, 0] };
        let (px, w, h) = crop(&s, 0, 0, 2, 1);
        assert_eq!((w, h), (4, 2));
        assert_eq!(&px[0..4], &[1, 2, 3, 255]);
        assert_eq!(&px[8..12], &[4, 5, 6, 255]);
        // Wider than the engine's limit: stepped down to fit, never past the source.
        let wide = Shot { w: 6000, h: 20, px: vec![7; 6000 * 20 * 4] };
        let (px, w, h) = crop(&wide, 0, 0, 6000, 20);
        assert!(w <= 2600 && h >= 1 && px.len() == w * h * 4);
        assert_eq!(&px[0..4], &[7, 7, 7, 255]);
    }
}
