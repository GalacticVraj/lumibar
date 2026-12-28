//! Rendering core: Windows.UI.Composition (the WinRT face of DirectComposition) for the
//! retained, GPU-composited visual tree, and Direct2D/DirectWrite for drawing into
//! composition surfaces. All coordinates are physical pixels.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;

use windows::core::{Interface, Result, HSTRING, PCWSTR};
use windows::Foundation::Numerics::{Matrix3x2, Vector2, Vector3};
use windows::Foundation::Size;
use windows::Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat};
use windows::Win32::Foundation::{HMODULE, POINT};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIDevice3};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::WinRT::Composition::{ICompositionDrawingSurfaceInterop, ICompositorInterop};
use windows::UI::Color;
use windows::UI::Composition::*;

pub struct Gfx {
    pub comp: Compositor,
    pub gdev: CompositionGraphicsDevice,
    pub dwrite: IDWriteFactory,
    pub wic: IWICImagingFactory,
    d2d: ID2D1Device,
    formats: RefCell<HashMap<(String, u32, i32, bool, bool), IDWriteTextFormat>>,
}

thread_local! {
    static GFX: OnceCell<&'static Gfx> = const { OnceCell::new() };
    static SCALE: Cell<f32> = const { Cell::new(1.0) };
}

/// Must be called on the UI thread after the DispatcherQueue exists.
pub fn init() -> Result<()> {
    unsafe {
        let comp = Compositor::new()?;
        let mut d3d: Option<ID3D11Device> = None;
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_10_0];
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        let hw = D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), flags, Some(&levels), D3D11_SDK_VERSION, Some(&mut d3d), None, None);
        if hw.is_err() {
            D3D11CreateDevice(None, D3D_DRIVER_TYPE_WARP, HMODULE::default(), flags, Some(&levels), D3D11_SDK_VERSION, Some(&mut d3d), None, None)?;
        }
        let d3d = d3d.unwrap();
        let d2d: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, Some(&D2D1_FACTORY_OPTIONS::default()))?;
        let dxgi: IDXGIDevice = d3d.cast()?;
        let d2d_device: ID2D1Device = d2d.CreateDevice(&dxgi)?.cast()?;
        let interop: ICompositorInterop = comp.cast()?;
        let gdev = interop.CreateGraphicsDevice(&d2d_device)?;
        let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let g = Box::leak(Box::new(Gfx { comp, gdev, dwrite, wic, d2d: d2d_device, formats: RefCell::new(HashMap::new()) }));
        GFX.with(|c| {
            let _ = c.set(g);
        });
    }
    Ok(())
}

pub fn gfx() -> &'static Gfx {
    GFX.with(|c| *c.get().expect("gfx not initialised"))
}
/// Hand back the memory Direct2D and the graphics driver keep for reuse (rebuilt on demand).
/// What's on screen stays: only their caches go. Call it while nothing is animating.
pub fn trim() {
    let d2d = &gfx().d2d;
    unsafe {
        d2d.ClearResources(0);
        if let Ok(d) = d2d.cast::<ID2D1Device2>().and_then(|d| d.GetDxgiDevice()).and_then(|d| d.cast::<IDXGIDevice3>()) {
            d.Trim();
        }
    }
}
pub fn comp() -> &'static Compositor {
    &gfx().comp
}

/// Blocks until the next compositor frame (vsync of the compositor clock, any refresh rate).
pub fn wait_for_vblank() {
    unsafe {
        let r = windows::Win32::Graphics::DirectComposition::DCompositionWaitForCompositorClock(None, 100);
        // WAIT_FAILED / missing compositor clock → fall back to DWM flush, then a timer.
        if r == u32::MAX {
            if windows::Win32::Graphics::Dwm::DwmFlush().is_err() {
                std::thread::sleep(std::time::Duration::from_millis(7));
            }
        }
    }
}

// ───────────────────────────── device loss ─────────────────────────────

static DEVICE_LOST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn note_device_error(e: &windows::core::Error) {
    use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET};
    let c = e.code();
    if c == DXGI_ERROR_DEVICE_REMOVED || c == DXGI_ERROR_DEVICE_RESET || c == windows::Win32::Foundation::D2DERR_RECREATE_TARGET {
        DEVICE_LOST.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// True once the GPU device was lost (driver update, TDR, RDP). The app restarts itself
/// cleanly rather than re-creating every surface in place.
pub fn device_lost() -> bool {
    DEVICE_LOST.load(std::sync::atomic::Ordering::Relaxed)
}

// ───────────────────────────── DPI scale ─────────────────────────────

pub fn set_scale(s: f32) {
    SCALE.with(|c| c.set(s.max(0.5)));
}
pub fn scale() -> f32 {
    SCALE.with(|c| c.get())
}
/// DIP → physical px.
pub fn s(dip: f64) -> f32 {
    (dip as f32) * scale()
}
pub fn sd(dip: f64) -> f64 {
    dip * scale() as f64
}

// ───────────────────────────── small constructors ─────────────────────────────

pub fn v2(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}
pub fn v3(x: f32, y: f32) -> Vector3 {
    Vector3 { X: x, Y: y, Z: 0.0 }
}
pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color { A: a, R: r, G: g, B: b }
}
pub fn with_alpha(c: Color, a: f64) -> Color {
    Color { A: (a.clamp(0.0, 1.0) * 255.0).round() as u8, ..c }
}
pub fn mix(a: Color, b: Color, t: f64) -> Color {
    let l = |x: u8, y: u8| (x as f64 + (y as f64 - x as f64) * t).round().clamp(0.0, 255.0) as u8;
    Color { A: l(a.A, b.A), R: l(a.R, b.R), G: l(a.G, b.G), B: l(a.B, b.B) }
}
/// Push a colour away from grey so glows read as colour, not haze.
pub fn vivid(c: Color) -> Color {
    let (r, g, b) = (c.R as f64, c.G as f64, c.B as f64);
    let grey = (r + g + b) / 3.0;
    let f = |v: f64| (grey + (v - grey) * 1.7).clamp(0.0, 255.0) as u8;
    Color { A: 255, R: f(r), G: f(g), B: f(b) }
}
pub fn d2c(c: Color) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: c.R as f32 / 255.0, g: c.G as f32 / 255.0, b: c.B as f32 / 255.0, a: c.A as f32 / 255.0 }
}
pub fn rectf(x: f32, y: f32, w: f32, h: f32) -> D2D_RECT_F {
    D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + h }
}

pub fn container() -> ContainerVisual {
    comp().CreateContainerVisual().unwrap()
}
pub fn sprite() -> SpriteVisual {
    comp().CreateSpriteVisual().unwrap()
}
pub fn color_brush(c: Color) -> CompositionColorBrush {
    comp().CreateColorBrushWithColor(c).unwrap()
}
/// Insert `child` on top of `parent`'s children.
pub fn add<T: Interface>(parent: &ContainerVisual, child: &T) {
    if let Ok(v) = child.cast::<Visual>() {
        let _ = parent.Children().and_then(|c| c.InsertAtTop(&v));
    }
}
/// Insert child beneath parent's other children.
pub fn add_bottom<T: Interface>(parent: &ContainerVisual, child: &T) {
    if let Ok(v) = child.cast::<Visual>() {
        let _ = parent.Children().and_then(|c| c.InsertAtBottom(&v));
    }
}
pub fn remove<T: Interface>(parent: &ContainerVisual, child: &T) {
    if let Ok(v) = child.cast::<Visual>() {
        let _ = parent.Children().and_then(|c| c.Remove(&v));
    }
}

/// Fast property setters for any visual.
pub trait VisualExt {
    fn vis(&self) -> Visual;
    fn pos(&self, x: f32, y: f32) {
        let _ = self.vis().SetOffset(v3(x, y));
    }
    fn size(&self, w: f32, h: f32) {
        let _ = self.vis().SetSize(v2(w.max(0.0), h.max(0.0)));
    }
    fn frame(&self, x: f32, y: f32, w: f32, h: f32) {
        let v = self.vis();
        let _ = v.SetOffset(v3(x, y));
        let _ = v.SetSize(v2(w.max(0.0), h.max(0.0)));
    }
    fn opacity(&self, o: f32) {
        let _ = self.vis().SetOpacity(o.clamp(0.0, 1.0));
    }
    fn visible(&self, b: bool) {
        let _ = self.vis().SetIsVisible(b);
    }
    /// Uniform scale around the given local center point.
    fn scale_about(&self, s: f32, cx: f32, cy: f32) {
        let v = self.vis();
        let _ = v.SetCenterPoint(v3(cx, cy));
        let _ = v.SetScale(Vector3 { X: s, Y: s, Z: 1.0 });
    }
    fn scale_xy(&self, sx: f32, sy: f32, cx: f32, cy: f32) {
        let v = self.vis();
        let _ = v.SetCenterPoint(v3(cx, cy));
        let _ = v.SetScale(Vector3 { X: sx, Y: sy, Z: 1.0 });
    }
}
macro_rules! visual_ext {
    ($($t:ty),*) => { $(impl VisualExt for $t { fn vis(&self) -> Visual { self.cast().unwrap() } })* };
}
visual_ext!(SpriteVisual, ContainerVisual, ShapeVisual, LayerVisual);
impl VisualExt for Visual {
    fn vis(&self) -> Visual {
        self.clone()
    }
}

// ───────────────────────────── rounded clip ─────────────────────────────

/// Anti-aliased rounded-rectangle clip for a visual (animatable every frame).
pub struct RoundClip {
    pub geom: CompositionRoundedRectangleGeometry,
}
impl RoundClip {
    pub fn attach<T: Interface>(v: &T) -> RoundClip {
        let geom = comp().CreateRoundedRectangleGeometry().unwrap();
        let clip = comp().CreateGeometricClipWithGeometry(&geom).unwrap();
        if let Ok(vis) = v.cast::<Visual>() {
            let _ = vis.SetClip(&clip);
        }
        RoundClip { geom }
    }
    pub fn set(&self, x: f32, y: f32, w: f32, h: f32, r: f32) {
        let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
        let _ = self.geom.SetOffset(v2(x, y));
        let _ = self.geom.SetSize(v2(w.max(0.0), h.max(0.0)));
        let _ = self.geom.SetCornerRadius(v2(r, r));
    }
}

// ───────────────────────────── drawing surfaces ─────────────────────────────

pub struct Surface {
    pub surface: CompositionDrawingSurface,
    pub brush: CompositionSurfaceBrush,
    pub w: f32,
    pub h: f32,
}

impl Surface {
    pub fn new(w: f32, h: f32) -> Result<Surface> {
        let g = gfx();
        let (w, h) = (w.ceil().max(1.0), h.ceil().max(1.0));
        let surface = g.gdev.CreateDrawingSurface(Size { Width: w, Height: h }, DirectXPixelFormat::B8G8R8A8UIntNormalized, DirectXAlphaMode::Premultiplied)?;
        let brush = g.comp.CreateSurfaceBrushWithSurface(&surface)?;
        brush.SetStretch(CompositionStretch::Fill)?;
        brush.SetBitmapInterpolationMode(CompositionBitmapInterpolationMode::Linear)?;
        Ok(Surface { surface, brush, w, h })
    }

    /// Redraw the whole surface (resizing if needed). The closure draws in local px.
    pub fn draw(&mut self, w: f32, h: f32, f: impl FnOnce(&ID2D1DeviceContext)) -> Result<()> {
        let (w, h) = (w.ceil().max(1.0), h.ceil().max(1.0));
        unsafe {
            let interop: ICompositionDrawingSurfaceInterop = self.surface.cast()?;
            if w != self.w || h != self.h {
                interop.Resize(windows::Win32::Foundation::SIZE { cx: w as i32, cy: h as i32 })?;
                self.w = w;
                self.h = h;
            }
            let mut off = POINT::default();
            let dc: ID2D1DeviceContext = match interop.BeginDraw(None, &mut off) {
                Ok(dc) => dc,
                Err(e) => {
                    note_device_error(&e);
                    return Err(e);
                }
            };
            dc.SetTransform(&Matrix3x2::translation(off.x as f32, off.y as f32));
            dc.Clear(Some(&D2D1_COLOR_F::default()));
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            f(&dc);
            if let Err(e) = interop.EndDraw() {
                note_device_error(&e);
                return Err(e);
            }
        }
        Ok(())
    }

    /// A sprite visual showing this surface.
    pub fn sprite(&self) -> SpriteVisual {
        let s = sprite();
        let _ = s.SetBrush(&self.brush);
        let _ = s.SetSize(v2(self.w, self.h));
        s
    }
}

pub fn brush(dc: &ID2D1DeviceContext, c: Color) -> ID2D1SolidColorBrush {
    unsafe { dc.CreateSolidColorBrush(&d2c(c), None).unwrap() }
}

// ───────────────────────────── text ─────────────────────────────

pub const FONT_TEXT: &str = "Segoe UI Variable Text";
pub const FONT_DISPLAY: &str = "Segoe UI Variable Display";
pub const FONT_ICONS: &str = "Segoe Fluent Icons";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Font {
    pub family: &'static str,
    /// Size in DIPs; converted to px using the current scale.
    pub size: f64,
    pub weight: i32,
    pub center: bool,
    /// Word-wrap onto as many lines as the max width needs (instead of one ellipsized line).
    pub wrap: bool,
}

impl Font {
    pub const fn text(size: f64) -> Font {
        Font { family: FONT_TEXT, size, weight: 400, center: false, wrap: false }
    }
    pub const fn semibold(size: f64) -> Font {
        Font { family: FONT_TEXT, size, weight: 600, center: false, wrap: false }
    }
    pub const fn display(size: f64, weight: i32) -> Font {
        Font { family: FONT_DISPLAY, size, weight, center: false, wrap: false }
    }
    pub const fn icon(size: f64) -> Font {
        Font { family: FONT_ICONS, size, weight: 400, center: true, wrap: false }
    }
    /// The same font, word-wrapped: a Label with it grows downward to fit max_w.
    pub const fn wrapped(self) -> Font {
        Font { wrap: true, ..self }
    }
}

fn text_format(font: &Font) -> Result<IDWriteTextFormat> {
    let g = gfx();
    let px = s(font.size);
    let key = (font.family.to_string(), px.to_bits(), font.weight, font.center, font.wrap);
    if let Some(f) = g.formats.borrow().get(&key) {
        return Ok(f.clone());
    }
    unsafe {
        let family = HSTRING::from(font.family);
        let f = g.dwrite.CreateTextFormat(
            PCWSTR(family.as_ptr()),
            None,
            DWRITE_FONT_WEIGHT(font.weight),
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            px,
            windows::core::w!("en-us"),
        )?;
        f.SetWordWrapping(if font.wrap { DWRITE_WORD_WRAPPING_WRAP } else { DWRITE_WORD_WRAPPING_NO_WRAP })?;
        if font.center {
            f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        let sign = g.dwrite.CreateEllipsisTrimmingSign(&f)?;
        let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
        f.SetTrimming(&trim, &sign)?;
        g.formats.borrow_mut().insert(key, f.clone());
        Ok(f)
    }
}

pub fn text_layout(text: &str, font: &Font, max_w: f32, max_h: f32) -> Result<IDWriteTextLayout> {
    let wide: Vec<u16> = text.encode_utf16().collect();
    unsafe { gfx().dwrite.CreateTextLayout(&wide, &text_format(font)?, max_w.max(1.0), max_h.max(1.0)) }
}

/// Measured (width, height) in px of a string (all its lines when the font wraps).
pub fn measure(text: &str, font: &Font, max_w: f32) -> (f32, f32) {
    let Ok(l) = text_layout(text, font, max_w, 10_000.0) else { return (0.0, 0.0) };
    unsafe {
        let mut m = DWRITE_TEXT_METRICS::default();
        if l.GetMetrics(&mut m).is_ok() {
            (m.widthIncludingTrailingWhitespace.min(max_w).ceil(), m.height.ceil())
        } else {
            (0.0, 0.0)
        }
    }
}

pub fn draw_text(dc: &ID2D1DeviceContext, text: &str, font: &Font, x: f32, y: f32, w: f32, h: f32, c: Color) {
    if let Ok(l) = text_layout(text, font, w, h) {
        unsafe {
            dc.DrawTextLayout(D2D_POINT_2F { x, y }, &l, &brush(dc, c), D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT);
        }
    }
}

// ───────────────────────────── images ─────────────────────────────

/// Draw a WIC bitmap scaled into (x,y,w,h) with high-quality filtering.
pub fn draw_bitmap(dc: &ID2D1DeviceContext, src: &IWICBitmapSource, x: f32, y: f32, w: f32, h: f32) {
    unsafe {
        let Ok(conv) = gfx().wic.CreateFormatConverter() else { return };
        if conv.Initialize(src, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut).is_err() {
            return;
        }
        if let Ok(bmp) = dc.CreateBitmapFromWicBitmap(&conv, None) {
            dc.DrawBitmap(&bmp, Some(&rectf(x, y, w, h)), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
        }
    }
}

/// Size in px of a WIC image.
pub fn image_size(src: &IWICBitmapSource) -> (u32, u32) {
    let (mut w, mut h) = (0u32, 0u32);
    unsafe {
        let _ = src.GetSize(&mut w, &mut h);
    }
    (w, h)
}

/// Decode an encoded image (PNG/JPEG/...) from bytes.
pub fn decode_image(bytes: &[u8]) -> Option<IWICBitmapSource> {
    unsafe {
        let wic = &gfx().wic;
        let stream = wic.CreateStream().ok()?;
        stream.InitializeFromMemory(bytes).ok()?;
        let dec = wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnLoad).ok()?;
        let frame = dec.GetFrame(0).ok()?;
        // Copy into memory so the stream can be released.
        let bmp = wic.CreateBitmapFromSource(&frame, WICBitmapCacheOnLoad).ok()?;
        bmp.cast().ok()
    }
}

/// Average color of an image file without decoding it at full size (the scaler pulls a
/// reduced decode from the frame) — wallpapers can be 8K.
pub fn average_color_of_file(path: &str) -> Option<Color> {
    unsafe {
        let dec = gfx().wic.CreateDecoderFromFilename(&HSTRING::from(path), None, windows::Win32::Foundation::GENERIC_READ, WICDecodeMetadataCacheOnDemand).ok()?;
        let frame = dec.GetFrame(0).ok()?;
        average_color(&frame.cast().ok()?)
    }
}

/// Average color of an image (sampled on a tiny downscale) — used for artwork tints & wallpaper awareness.
pub fn average_color(src: &IWICBitmapSource) -> Option<Color> {
    unsafe {
        let wic = &gfx().wic;
        let scaler = wic.CreateBitmapScaler().ok()?;
        scaler.Initialize(src, 16, 16, WICBitmapInterpolationModeFant).ok()?;
        let conv = wic.CreateFormatConverter().ok()?;
        conv.Initialize(&scaler, &GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut).ok()?;
        let mut buf = vec![0u8; 16 * 16 * 4];
        conv.CopyPixels(std::ptr::null(), 16 * 4, &mut buf).ok()?;
        let (mut r, mut g, mut b, mut n) = (0u64, 0u64, 0u64, 0u64);
        for px in buf.chunks_exact(4) {
            if px[3] > 32 {
                b += px[0] as u64;
                g += px[1] as u64;
                r += px[2] as u64;
                n += 1;
            }
        }
        if n == 0 {
            return None;
        }
        Some(rgba((r / n) as u8, (g / n) as u8, (b / n) as u8, 255))
    }
}

// ───────────────────────────── soft shadows ─────────────────────────────

/// A nine-grid brush that renders a soft, outside-only shadow for a rounded rectangle of
/// corner radius `radius` (px). Size the visual as the shape inflated by `margin()`.
pub struct Shadow {
    pub brush: CompositionNineGridBrush,
    pub blur: f32,
    pub dy: f32,
}

impl Shadow {
    pub fn new(radius: f32, blur: f32, dy: f32, strength: f32) -> Result<Shadow> {
        Shadow::tinted(radius, blur, dy, strength, Color { A: 255, R: 0, G: 0, B: 0 })
    }

    /// Same soft outside-only falloff in any color — used as a glowing halo.
    pub fn tinted(radius: f32, blur: f32, dy: f32, strength: f32, color: Color) -> Result<Shadow> {
        let m = blur + dy.abs();
        let core = radius * 2.0 + 4.0;
        let side = core + m * 2.0;
        let mut surf = Surface::new(side, side)?;
        surf.draw(side, side, |dc| unsafe {
            let steps = blur.max(1.0).ceil() as i32;
            let a = (strength * 2.2 / steps as f32).min(1.0);
            let b = brush(dc, Color { A: (a * 255.0) as u8, ..color });
            for i in 0..steps {
                let t = i as f32 / steps as f32; // 0 = outermost
                let inf = blur * (1.0 - t);
                let rr = D2D1_ROUNDED_RECT { rect: rectf(m - inf, m - inf + dy, core + inf * 2.0, core + inf * 2.0), radiusX: radius + inf, radiusY: radius + inf };
                dc.FillRoundedRectangle(&rr, &b);
            }
            // Punch out the interior so translucent glass above never looks muddy.
            dc.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_COPY);
            let hole = D2D1_ROUNDED_RECT { rect: rectf(m + 1.0, m + 1.0, core - 2.0, core - 2.0), radiusX: radius - 1.0, radiusY: radius - 1.0 };
            dc.FillRoundedRectangle(&hole, &brush(dc, Color::default()));
            dc.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_SOURCE_OVER);
        })?;
        let ng = comp().CreateNineGridBrush()?;
        ng.SetSource(&surf.brush)?;
        ng.SetInsets(m + radius + 1.0)?;
        Ok(Shadow { brush: ng, blur, dy })
    }
    pub fn margin(&self) -> f32 {
        self.blur + self.dy.abs()
    }
}
