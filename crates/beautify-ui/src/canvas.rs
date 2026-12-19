//! Direct2D drawing primitives shared by the widget bar and the flyout.
//!
//! Both surfaces want the same handful of operations — a rounded panel, some
//! text truncated to a width, an image clipped to a rounded tile — and the two
//! differ only in where they render. Keeping the primitives here means the
//! lyric fits identically on both, which is the sort of thing that silently
//! drifts when it is duplicated.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use windows::core::{implement, w, IUnknown, Interface, Result};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::System::Com::{IAgileObject, IAgileObject_Impl};
use windows_numerics::{Matrix3x2, Vector2};

/// Owns a [`D2D1_LAYER_PARAMETERS`] and releases its `ManuallyDrop` COM
/// interface pointers on drop, preventing reference-count leaks even across
/// early `?` returns.
pub struct OwnedLayerParams(D2D1_LAYER_PARAMETERS);

impl OwnedLayerParams {
    pub fn new(bounds: Rect, mask: Option<ID2D1Geometry>, opacity: f32) -> Self {
        Self(D2D1_LAYER_PARAMETERS {
            contentBounds: rect_f(bounds),
            geometricMask: core::mem::ManuallyDrop::new(mask),
            maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            maskTransform: Matrix3x2::identity(),
            opacity,
            opacityBrush: core::mem::ManuallyDrop::new(None),
            layerOptions: D2D1_LAYER_OPTIONS_NONE,
        })
    }

    pub fn as_raw(&self) -> &D2D1_LAYER_PARAMETERS {
        &self.0
    }
}

impl Drop for OwnedLayerParams {
    fn drop(&mut self) {
        unsafe {
            core::mem::ManuallyDrop::drop(&mut self.0.geometricMask);
            core::mem::ManuallyDrop::drop(&mut self.0.opacityBrush);
        }
    }
}

use crate::geom::Rect;
use crate::theme::Rgba;

pub fn rect_f(rect: Rect) -> D2D_RECT_F {
    D2D_RECT_F {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

pub fn rounded(rect: Rect, radius: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT {
        rect: rect_f(rect),
        radiusX: radius.max(0.0),
        radiusY: radius.max(0.0),
    }
}

/// Recolour a solid brush. The one place `SetColor` is called.
pub fn set_brush(brush: &ID2D1SolidColorBrush, color: Rgba) {
    unsafe { brush.SetColor(&color.to_d2d()) };
}

/// A render target plus the one brush every shape recolours before filling.
///
/// A single cached brush matters more than it looks: creating one per shape
/// would allocate hundreds of COM objects a second while a spectrum animates.
pub struct Canvas<'a> {
    target: &'a ID2D1RenderTarget,
    brush: ID2D1SolidColorBrush,
}

impl<'a> Canvas<'a> {
    pub fn new(target: &'a ID2D1RenderTarget) -> Result<Self> {
        let brush = unsafe { target.CreateSolidColorBrush(&D2D1_COLOR_F::default(), None)? };
        Ok(Self { target, brush })
    }

    pub fn with_brush(target: &'a ID2D1RenderTarget, brush: ID2D1SolidColorBrush) -> Self {
        Self { target, brush }
    }

    pub fn target(&self) -> &ID2D1RenderTarget {
        self.target
    }

    pub fn begin(&self) {
        unsafe { self.target.BeginDraw() };
    }

    /// `EndDraw` reports device loss; the caller decides whether to rebuild.
    pub fn end(&self) -> Result<()> {
        unsafe { self.target.EndDraw(None, None) }
    }

    pub fn clear(&self, color: Rgba) {
        unsafe { self.target.Clear(Some(&color.to_d2d())) };
    }

    fn set(&self, color: Rgba) {
        set_brush(&self.brush, color);
    }

    pub fn fill_rect(&self, rect: Rect, color: Rgba) {
        self.set(color);
        unsafe { self.target.FillRectangle(&rect_f(rect), &self.brush) };
    }

    pub fn fill_rounded(&self, rect: Rect, radius: f32, color: Rgba) {
        self.set(color);
        unsafe {
            self.target
                .FillRoundedRectangle(&rounded(rect, radius), &self.brush)
        };
    }

    pub fn fill_rounded_gradient(&self, rect: Rect, radius: f32, start: Rgba, end: Rgba) {
        if let Some(grad) = self.linear_gradient_brush(rect, start, end) {
            unsafe {
                self.target
                    .FillRoundedRectangle(&rounded(rect, radius), &grad)
            };
        } else {
            self.fill_rounded(rect, radius, start);
        }
    }

    pub fn stroke_rounded(&self, rect: Rect, radius: f32, color: Rgba, width: f32) {
        self.set(color);
        unsafe {
            self.target
                .DrawRoundedRectangle(&rounded(rect, radius), &self.brush, width, None)
        };
    }

    /// A single-line run, vertically centred, horizontally per `format`.
    ///
    /// `optical_offset` shifts the run so the *glyphs* are centred rather than
    /// the line box; see [`TextEngine::vertical_correction`].
    pub fn text(
        &self,
        text: &str,
        format: &IDWriteTextFormat,
        rect: Rect,
        color: Rgba,
        optical_offset: f32,
    ) {
        if text.is_empty() {
            return;
        }
        self.set(color);
        if let Ok(brush) = self.brush.cast::<ID2D1Brush>() {
            self.draw_text_with_brush(text, format, rect, &brush, optical_offset);
        }
    }

    /// Single-line text run painted with a horizontal linear gradient spanning `rect`.
    pub fn text_gradient(
        &self,
        text: &str,
        format: &IDWriteTextFormat,
        rect: Rect,
        start: Rgba,
        end: Rgba,
        optical_offset: f32,
    ) {
        if text.is_empty() {
            return;
        }
        if let Some(grad) = self.linear_gradient_brush(rect, start, end) {
            if let Ok(brush) = grad.cast::<ID2D1Brush>() {
                self.draw_text_with_brush(text, format, rect, &brush, optical_offset);
                return;
            }
        }
        self.text(text, format, rect, start, optical_offset);
    }

    fn draw_text_with_brush(
        &self,
        text: &str,
        format: &IDWriteTextFormat,
        rect: Rect,
        brush: &ID2D1Brush,
        optical_offset: f32,
    ) {
        let shifted = Rect::new(
            rect.left,
            rect.top + optical_offset,
            rect.right,
            rect.bottom + optical_offset,
        );
        let units: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            self.target.DrawText(
                &units,
                format,
                &rect_f(shifted),
                brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            )
        };
    }

    fn linear_gradient_brush(
        &self,
        rect: Rect,
        start: Rgba,
        end: Rgba,
    ) -> Option<ID2D1LinearGradientBrush> {
        let stops = [
            D2D1_GRADIENT_STOP {
                position: 0.0,
                color: start.to_d2d(),
            },
            D2D1_GRADIENT_STOP {
                position: 1.0,
                color: end.to_d2d(),
            },
        ];
        let collection = unsafe {
            self.target
                .CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
        }
        .ok()?;
        let mid_y = (rect.top + rect.bottom) * 0.5;
        let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
            startPoint: Vector2 {
                X: rect.left,
                Y: mid_y,
            },
            endPoint: Vector2 {
                X: rect.right.max(rect.left + 1.0),
                Y: mid_y,
            },
        };
        unsafe {
            self.target
                .CreateLinearGradientBrush(&props, None, &collection)
        }
        .ok()
    }

    /// Clip everything drawn inside `f` to `rect`.
    ///
    /// Used for the scrolling list bodies, which must not paint over the tab
    /// strip or the footer.
    pub fn clipped<R>(&self, rect: Rect, f: impl FnOnce() -> R) -> R {
        unsafe {
            self.target
                .PushAxisAlignedClip(&rect_f(rect), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE)
        };
        let result = f();
        unsafe { self.target.PopAxisAlignedClip() };
        result
    }

    /// Draw a bitmap scaled into `rect` with anti-aliased rounded corners.
    ///
    /// Uses an `ID2D1BitmapBrush` with `FillRoundedRectangle` so no temporary
    /// `ID2D1RoundedRectangleGeometry` or offscreen `ID2D1Layer` is required.
    pub fn fill_image_rounded(&self, bitmap: &ID2D1Bitmap, rect: Rect, radius: f32) -> Result<()> {
        let width = rect.width();
        let height = rect.height();
        if width <= 0.0 || height <= 0.0 {
            return Ok(());
        }
        let bmp_size = unsafe { bitmap.GetSize() };
        if bmp_size.width <= 0.0 || bmp_size.height <= 0.0 {
            return Ok(());
        }
        let brush_props = D2D1_BITMAP_BRUSH_PROPERTIES {
            extendModeX: D2D1_EXTEND_MODE_CLAMP,
            extendModeY: D2D1_EXTEND_MODE_CLAMP,
            interpolationMode: D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
        };
        let props = D2D1_BRUSH_PROPERTIES {
            opacity: 1.0,
            transform: Matrix3x2 {
                M11: width / bmp_size.width,
                M12: 0.0,
                M21: 0.0,
                M22: height / bmp_size.height,
                M31: rect.left,
                M32: rect.top,
            },
        };
        let bmp_brush = unsafe {
            self.target
                .CreateBitmapBrush(bitmap, Some(&brush_props), Some(&props))?
        };
        unsafe {
            self.target
                .FillRoundedRectangle(&rounded(rect, radius), &bmp_brush)
        };
        Ok(())
    }

    /// Draw a bitmap into `rect`, clipped to a rounded tile.
    pub fn image_rounded(
        &self,
        _factory: &ID2D1Factory,
        _layer: &ID2D1Layer,
        bitmap: &ID2D1Bitmap,
        rect: Rect,
        radius: f32,
        _bounds: Rect,
    ) -> Result<()> {
        self.fill_image_rounded(bitmap, rect, radius)
    }

    /// A filled polygon from points, translated by `offset`.
    pub fn fill_polygon(
        &self,
        factory: &ID2D1Factory,
        points: &[(f32, f32)],
        offset: (f32, f32),
        color: Rgba,
    ) -> Result<()> {
        let geometry = build_path(factory, points, offset)?;
        self.set(color);
        unsafe { self.target.FillGeometry(&geometry, &self.brush, None) };
        Ok(())
    }

    /// Several closed contours filled as one path, translated by `offset`.
    ///
    /// The fill rule is alternate, so a contour drawn inside another becomes
    /// a hole: this is how an outline-style glyph — a ring, a hollow pin —
    /// is filled in one operation.
    pub fn fill_polygons(
        &self,
        factory: &ID2D1Factory,
        contours: &[&[(f32, f32)]],
        offset: (f32, f32),
        color: Rgba,
    ) -> Result<()> {
        let geometry = build_contours_path(factory, contours, offset, D2D1_FIGURE_END_CLOSED)?;
        self.set(color);
        unsafe { self.target.FillGeometry(&geometry, &self.brush, None) };
        Ok(())
    }

    /// A stroked polyline whose ends stay open — the shape a checkmark is.
    ///
    /// Stroking a closed figure instead would join the last point back to the
    /// first, which turns a tick into a triangle.
    pub fn stroke_polyline(
        &self,
        factory: &ID2D1Factory,
        points: &[(f32, f32)],
        offset: (f32, f32),
        color: Rgba,
        width: f32,
    ) -> Result<()> {
        let geometry = build_contours_path(factory, &[points], offset, D2D1_FIGURE_END_OPEN)?;
        self.set(color);
        unsafe {
            self.target
                .DrawGeometry(&geometry, &self.brush, width, None)
        };
        Ok(())
    }

    /// An outlined closed polygon, for the small "no artwork" style glyphs —
    /// the star and the pin, whose silhouettes include the closing edge.
    pub fn stroke_polygon(
        &self,
        factory: &ID2D1Factory,
        points: &[(f32, f32)],
        offset: (f32, f32),
        color: Rgba,
        width: f32,
    ) -> Result<()> {
        let geometry = build_contours_path(factory, &[points], offset, D2D1_FIGURE_END_CLOSED)?;
        self.set(color);
        unsafe {
            self.target
                .DrawGeometry(&geometry, &self.brush, width, None)
        };
        Ok(())
    }
}

/// Build a closed polygon path, with each point offset by `(dx, dy)`.
pub fn build_path(
    factory: &ID2D1Factory,
    points: &[(f32, f32)],
    offset: (f32, f32),
) -> Result<ID2D1PathGeometry> {
    build_contours_path(factory, &[points], offset, D2D1_FIGURE_END_CLOSED)
}

/// Build one closed figure per contour, with each point offset by `(dx, dy)`.
///
/// The fill mode is stated rather than relied on: alternate is what turns a
/// contour inside another into a hole. `figure_end` decides whether the stroke
/// variants leave the contour open — a checkmark — or close it back onto the
/// first point — a polygon.
fn build_contours_path(
    factory: &ID2D1Factory,
    contours: &[&[(f32, f32)]],
    offset: (f32, f32),
    figure_end: D2D1_FIGURE_END,
) -> Result<ID2D1PathGeometry> {
    unsafe {
        let geometry = factory.CreatePathGeometry()?;
        let sink = geometry.Open()?;
        sink.SetFillMode(D2D1_FILL_MODE_ALTERNATE);
        for points in contours {
            if let Some(((x, y), rest)) = points.split_first() {
                sink.BeginFigure(
                    Vector2 {
                        X: x + offset.0,
                        Y: y + offset.1,
                    },
                    D2D1_FIGURE_BEGIN_FILLED,
                );
                for (x, y) in rest {
                    sink.AddLine(Vector2 {
                        X: x + offset.0,
                        Y: y + offset.1,
                    });
                }
                sink.EndFigure(figure_end);
            }
        }
        sink.Close()?;
        Ok(geometry)
    }
}

/// The vertical extent of the ink of the probe glyph, drawn on its own.
///
/// `format` is the format the text will be drawn with, including its paragraph
/// alignment, because that is what decides where the line box sits inside the box
/// being measured. Returns `(top, bottom)` in pixels from the top of that box, or
/// `None` when there is nothing to draw into.
pub fn render_probe_ink(format: &IDWriteTextFormat, width: u32, height: u32) -> Option<(f32, f32)> {
    use windows::Win32::Graphics::Direct2D::{
        D2D1CreateFactory, ID2D1Factory, D2D1_FACTORY_TYPE_SINGLE_THREADED,
        D2D1_RENDER_TARGET_PROPERTIES,
    };
    use windows::Win32::Graphics::Imaging::{
        GUID_WICPixelFormat32bppPBGRA, IWICBitmap, IWICBitmapLock, WICBitmapCacheOnLoad,
        WICBitmapLockRead,
    };

    let factory: ID2D1Factory =
        unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }.ok()?;
    let wic = crate::images::create_wic_factory().ok()?;
    let bitmap: IWICBitmap = unsafe {
        wic.CreateBitmap(
            width,
            height,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapCacheOnLoad,
        )
    }
    .ok()?;
    let properties = D2D1_RENDER_TARGET_PROPERTIES {
        dpiX: 96.0,
        dpiY: 96.0,
        ..Default::default()
    };
    let target = unsafe { factory.CreateWicBitmapRenderTarget(&bitmap, &properties) }.ok()?;

    let canvas = Canvas::new(&target).ok()?;
    canvas.begin();
    canvas.clear(Rgba::from_rgb(0, 0, 0));
    // No optical offset: this is the measurement that produces it.
    let box_rect = Rect::new(0.0, 0.0, width as f32, height as f32);
    canvas.text(PROBE, format, box_rect, Rgba::from_rgb(255, 255, 255), 0.0);
    canvas.end().ok()?;

    let lock: IWICBitmapLock =
        unsafe { bitmap.Lock(std::ptr::null(), WICBitmapLockRead.0 as u32) }.ok()?;
    let stride = unsafe { lock.GetStride() }.ok()? as usize;
    let mut pointer = std::ptr::null_mut();
    let mut length = 0u32;
    unsafe { lock.GetDataPointer(&mut length, &mut pointer) }.ok()?;
    let pixels = unsafe { std::slice::from_raw_parts(pointer, length as usize) };

    let (mut top, mut bottom) = (f32::MAX, f32::MIN);
    for row in 0..height as usize {
        for column in 0..width as usize {
            let at = row * stride + column * 4;
            if at + 4 <= pixels.len() && pixels[at] > 32 {
                top = top.min(row as f32);
                bottom = bottom.max(row as f32);
            }
        }
    }
    (top <= bottom).then_some((top, bottom))
}

/// The glyph the optical correction is measured from.
pub const PROBE: &str = "国";

const MISANS_REGULAR_BYTES: &[u8] = include_bytes!("../assets/fonts/MiSans-Regular.otf");
const MISANS_SEMIBOLD_BYTES: &[u8] = include_bytes!("../assets/fonts/MiSans-Semibold.otf");

struct EmbeddedFonts {
    /// Kept alive and registered for the process lifetime on `DWRITE_FACTORY_TYPE_SHARED`.
    _loader: IDWriteInMemoryFontFileLoader,
    collection: IDWriteFontCollection,
    fallback: Option<IDWriteFontFallback>,
}

// SAFETY: `DWRITE_FACTORY_TYPE_SHARED` creates a free-threaded DirectWrite
// factory, and its in-memory font loader, immutable font collection and font
// fallback objects are process-wide thread-safe COM objects.
unsafe impl Send for EmbeddedFonts {}
unsafe impl Sync for EmbeddedFonts {}

fn shared_embedded_fonts(factory: &IDWriteFactory) -> Option<&'static EmbeddedFonts> {
    static EMBEDDED: std::sync::OnceLock<Option<EmbeddedFonts>> = std::sync::OnceLock::new();
    EMBEDDED
        .get_or_init(|| match init_embedded_fonts(factory) {
            Ok(fonts) => Some(fonts),
            Err(e) => {
                tracing::warn!("embedded MiSans unavailable, falling back to system fonts: {e}");
                None
            }
        })
        .as_ref()
}

/// Zero-sized agile COM owner passed to `CreateInMemoryFontFileReference` so
/// DirectWrite borrows our `'static` `.rdata` font bytes zero-copy instead of
/// `memcpy`-ing ~12.5 MB of OTF data into private heap memory.
#[implement(IAgileObject)]
struct StaticFontDataOwner;

impl IAgileObject_Impl for StaticFontDataOwner_Impl {}

fn init_embedded_fonts(factory: &IDWriteFactory) -> Result<EmbeddedFonts> {
    let factory5: IDWriteFactory5 = factory.cast()?;
    let loader = unsafe { factory5.CreateInMemoryFontFileLoader()? };
    let base_loader: IDWriteFontFileLoader = loader.cast()?;
    unsafe { factory.RegisterFontFileLoader(&base_loader)? };

    let build = (|| -> Result<EmbeddedFonts> {
        let set_builder = unsafe { factory5.CreateFontSetBuilder()? };
        let owner: IUnknown = StaticFontDataOwner.into();
        for bytes in [MISANS_REGULAR_BYTES, MISANS_SEMIBOLD_BYTES] {
            let file = unsafe {
                loader.CreateInMemoryFontFileReference(
                    factory,
                    bytes.as_ptr().cast(),
                    bytes.len() as u32,
                    &owner,
                )?
            };
            unsafe { set_builder.AddFontFile(&file)? };
        }
        let font_set = unsafe { set_builder.CreateFontSet()? };
        let collection = unsafe { factory5.CreateFontCollectionFromFontSet(&font_set)? };
        let collection: IDWriteFontCollection = collection.cast()?;

        let fallback = factory
            .cast::<IDWriteFactory2>()
            .ok()
            .and_then(|f2| build_font_fallback(&f2, &collection).ok());

        Ok(EmbeddedFonts {
            _loader: loader,
            collection,
            fallback,
        })
    })();

    if build.is_err() {
        let _ = unsafe { factory.UnregisterFontFileLoader(&base_loader) };
    }
    build
}

fn build_font_fallback(
    factory2: &IDWriteFactory2,
    private_col: &IDWriteFontCollection,
) -> Result<IDWriteFontFallback> {
    let system_fallback = unsafe { factory2.GetSystemFontFallback()? };
    let builder = unsafe { factory2.CreateFontFallbackBuilder()? };
    let full_range = [DWRITE_UNICODE_RANGE {
        first: 0,
        last: 0x10_FFFF,
    }];
    let misans = w!("MiSans");
    let family_ptrs = [misans.as_ptr()];
    unsafe {
        builder.AddMapping(
            &full_range,
            &family_ptrs,
            private_col,
            windows::core::PCWSTR::null(),
            windows::core::PCWSTR::null(),
            1.0,
        )?;
        builder.AddMappings(&system_fallback)?;
        builder.CreateFontFallback()
    }
}

/// Font selection and text measurement.
///
/// Measure and draw must go through the same object, or the bar can be sized
/// for a string it then renders differently.
pub struct TextEngine {
    factory: IDWriteFactory,
    embedded: Option<&'static EmbeddedFonts>,
    /// `(pixels, weight) -> (format, optical correction)`.
    ///
    /// Behind a `RefCell` because the engine lives on a single pump thread and
    /// a cached format lookup has no business requiring `&mut` from every
    /// caller — measurement happens from `&self` in several places.
    cache: std::cell::RefCell<Vec<CachedFormat>>,
}

struct CachedFormat {
    pixels: u32,
    weight: u32,
    alignment: i32,
    wrapping: i32,
    paragraph: i32,
    format: IDWriteTextFormat,
    /// How far the glyph ink sits above the centre of its line box.
    correction: f32,
}

impl TextEngine {
    pub fn new() -> Result<Self> {
        let factory: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? };
        let embedded = shared_embedded_fonts(&factory);
        Ok(Self {
            factory,
            embedded,
            cache: std::cell::RefCell::new(Vec::new()),
        })
    }

    pub fn private_font_collection(&self) -> Option<IDWriteFontCollection> {
        self.embedded.map(|e| e.collection.clone())
    }

    /// Embedded MiSans with Windows system fallback; falls back to
    /// "Segoe UI Variable Text" / "Segoe UI" if private font loading fails.
    pub fn format(&self, px: f32, weight: DWRITE_FONT_WEIGHT) -> Result<IDWriteTextFormat> {
        self.format_aligned(px, weight, DWRITE_TEXT_ALIGNMENT_LEADING)
    }

    /// Same, with an explicit horizontal alignment.
    ///
    /// Alignment is part of the cache key because it is set on the format
    /// object, and handing the same cached object to two callers that want
    /// different alignment would have them overwrite each other.
    pub fn format_aligned(
        &self,
        px: f32,
        weight: DWRITE_FONT_WEIGHT,
        alignment: DWRITE_TEXT_ALIGNMENT,
    ) -> Result<IDWriteTextFormat> {
        self.cached(
            px,
            weight,
            alignment,
            DWRITE_WORD_WRAPPING_NO_WRAP,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        )
    }

    /// A format for a block of text that may take several lines: it wraps, and
    /// it starts at the top of its box.
    ///
    /// Both differences matter. [`Self::format`] does not wrap, which is right
    /// for a label that must not silently become two lines, and it centres the
    /// paragraph, which for a block one line too tall would clip the first line
    /// and the last one instead of just the last.
    pub fn block_format(&self, px: f32, weight: DWRITE_FONT_WEIGHT) -> Result<IDWriteTextFormat> {
        self.cached(
            px,
            weight,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_WORD_WRAPPING_WRAP,
            DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
        )
    }

    fn cached(
        &self,
        px: f32,
        weight: DWRITE_FONT_WEIGHT,
        alignment: DWRITE_TEXT_ALIGNMENT,
        wrapping: DWRITE_WORD_WRAPPING,
        paragraph: DWRITE_PARAGRAPH_ALIGNMENT,
    ) -> Result<IDWriteTextFormat> {
        let key = (
            px.max(1.0).to_bits(),
            weight.0 as u32,
            alignment.0,
            wrapping.0,
            paragraph.0,
        );
        if let Some(entry) = self.cache.borrow().iter().find(|e| {
            e.pixels == key.0
                && e.weight == key.1
                && e.alignment == key.2
                && e.wrapping == key.3
                && e.paragraph == key.4
        }) {
            return Ok(entry.format.clone());
        }

        let build = |family, collection: Option<&IDWriteFontCollection>| unsafe {
            self.factory.CreateTextFormat(
                family,
                collection,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                px.max(1.0),
                w!("zh-cn"),
            )
        };
        let format = if let Some(embedded) = self.embedded {
            build(w!("MiSans"), Some(&embedded.collection)).or_else(|_| {
                build(w!("Segoe UI Variable Text"), None).or_else(|_| build(w!("Segoe UI"), None))
            })?
        } else {
            build(w!("Segoe UI Variable Text"), None).or_else(|_| build(w!("Segoe UI"), None))?
        };
        if let Some(fallback) = self.embedded.and_then(|e| e.fallback.as_ref()) {
            if let Ok(format1) = format.cast::<IDWriteTextFormat1>() {
                let _ = unsafe { format1.SetFontFallback(fallback) };
            }
        }
        unsafe {
            format.SetWordWrapping(wrapping)?;
            format.SetTextAlignment(alignment)?;
            format.SetParagraphAlignment(paragraph)?;
        }
        let correction = self.measure_correction(&format, px.max(1.0), weight, paragraph);
        self.cache.borrow_mut().push(CachedFormat {
            pixels: key.0,
            weight: key.1,
            alignment: key.2,
            wrapping: key.3,
            paragraph: key.4,
            format: format.clone(),
            correction,
        });
        Ok(format)
    }

    /// How far the glyph ink sits **above** the centre of its line box.
    ///
    /// Paragraph centring positions the *line box*, and a font's line box is
    /// not symmetric about the glyphs: for CJK text the em box ends at the
    /// baseline, so the ink ends up noticeably high. Measured rather than
    /// assumed, because the answer depends on the font's ascent/descent.
    pub fn vertical_correction(&self, format: &IDWriteTextFormat) -> f32 {
        let weight = unsafe { format.GetFontWeight() };
        let alignment = unsafe { format.GetTextAlignment() };
        // `format` came from this engine, so the entry exists; fall back to no
        // correction rather than panicking if it somehow does not.
        self.cache
            .borrow()
            .iter()
            .find(|e| unsafe {
                format.GetFontSize() == e.format.GetFontSize()
                    && weight == e.format.GetFontWeight()
                    && alignment == e.format.GetTextAlignment()
            })
            .map(|e| e.correction)
            .unwrap_or(0.0)
    }

    /// The correction for a freshly built format: draw the probe and look.
    ///
    /// # Why this is drawn rather than derived
    ///
    /// The first version computed it from the line metrics, assuming a CJK glyph
    /// box runs from `baseline - size` to `baseline`. It does not: the
    /// ideographic box sits about a tenth of an em *below* the baseline in the
    /// CJK faces this machine falls back to, so every line in the app was drawn a
    /// tenth of an em too low. At a 12.5-pixel label that is 1.5 pixels — too
    /// small to point at, and enough that everything reads as "not quite in the
    /// middle".
    ///
    /// Measuring the ink needs a render target, which is why this is the one
    /// place the text engine touches Direct2D. The probe is one glyph on a
    /// handful of pixels, and the answer is cached with the format, so it happens
    /// once per size and weight.
    ///
    /// The probe is CJK because what is measured is a property of the font, and
    /// the app's labels are Chinese: the ideographic box is the band they should
    /// be centred by. Digits and capitals land within half a pixel of the same
    /// place, and text with descenders hangs below it, which is what descenders
    /// are for.
    fn measure_correction(
        &self,
        format: &IDWriteTextFormat,
        size: f32,
        weight: DWRITE_FONT_WEIGHT,
        paragraph: DWRITE_PARAGRAPH_ALIGNMENT,
    ) -> f32 {
        type ProbeCache = Mutex<HashMap<(u32, u32, i32), f32>>;
        static PROBE_CACHE: OnceLock<ProbeCache> = OnceLock::new();
        let cache = PROBE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let key = (size.to_bits(), weight.0 as u32, paragraph.0);
        if let Ok(guard) = cache.lock() {
            if let Some(&cached) = guard.get(&key) {
                return cached;
            }
        }
        let height = (size * 4.0).ceil().max(8.0);
        let width = (size * 2.0).ceil().max(8.0);
        let Some((top, bottom)) = render_probe_ink(format, width as u32, height as u32) else {
            // No render target — a thread that never asked for COM, or no WIC:
            // no correction beats a guessed one.
            return 0.0;
        };
        // Pixel row `r` covers `[r, r + 1.0)`, so the true ink midpoint is
        // `(top + bottom + 1.0) * 0.5`.
        let correction = height * 0.5 - (top + bottom + 1.0) * 0.5;
        if let Ok(mut guard) = cache.lock() {
            guard.insert(key, correction);
        }
        correction
    }

    /// Natural width of `text` on a single line.
    pub fn measure(&self, text: &str, format: &IDWriteTextFormat, wrap_width: f32) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let Ok(layout) = (unsafe {
            self.factory.CreateTextLayout(
                &text.encode_utf16().collect::<Vec<u16>>(),
                format,
                wrap_width,
                1000.0,
            )
        }) else {
            // A rough estimate beats refusing to draw anything at all.
            return text.chars().count() as f32 * 8.0;
        };
        let mut metrics = DWRITE_TEXT_METRICS::default();
        if unsafe { layout.GetMetrics(&mut metrics) }.is_err() {
            return text.chars().count() as f32 * 8.0;
        }
        metrics.widthIncludingTrailingWhitespace
    }

    /// Tolerance (in physical px) when comparing measured text width against
    /// `max_width`, absorbing tiny `f32` subtraction loss between layout sizing
    /// and slot reconstruction so text that fits never turns into `…`.
    const FIT_EPSILON: f32 = 0.05;

    /// Longest prefix of `text` that fits in `max_width`, with an ellipsis.
    ///
    /// Truncating by hand avoids implementing a COM trimmer callback for what
    /// amounts to a handful of characters.
    pub fn fit(&self, text: &str, format: &IDWriteTextFormat, max_width: f32) -> String {
        if text.is_empty() || max_width <= 0.0 {
            return String::new();
        }
        if self.measure(text, format, 4096.0) <= max_width + Self::FIT_EPSILON {
            return text.to_string();
        }

        let chars: Vec<char> = text.chars().collect();
        // Invariant: `low` always fits with an ellipsis, `high` never does.
        let (mut low, mut high) = (0usize, chars.len());
        while high - low > 1 {
            let mid = (low + high) / 2;
            let candidate: String = chars[..mid].iter().collect::<String>() + "…";
            if self.measure(&candidate, format, 4096.0) <= max_width {
                low = mid;
            } else {
                high = mid;
            }
        }
        if low == 0 {
            return String::new();
        }
        chars[..low].iter().collect::<String>() + "…"
    }

    /// Like [`Self::fit`], but keeps the *tail*: the longest suffix that fits,
    /// headed by an ellipsis.
    ///
    /// For paths and other names whose interesting end is at the right —
    /// `…\WinBeautify\config.toml` says more than `C:\Users\…` does.
    pub fn fit_start(&self, text: &str, format: &IDWriteTextFormat, max_width: f32) -> String {
        if text.is_empty() || max_width <= 0.0 {
            return String::new();
        }
        if self.measure(text, format, 4096.0) <= max_width {
            return text.to_string();
        }

        let chars: Vec<char> = text.chars().collect();
        // Invariant: `low` always fits with a leading ellipsis, `high` never does.
        let (mut low, mut high) = (0usize, chars.len());
        while high - low > 1 {
            let mid = (low + high) / 2;
            let candidate: String =
                "…".to_string() + &chars[chars.len() - mid..].iter().collect::<String>();
            if self.measure(&candidate, format, 4096.0) <= max_width {
                low = mid;
            } else {
                high = mid;
            }
        }
        if low == 0 {
            return String::new();
        }
        "…".to_string() + &chars[chars.len() - low..].iter().collect::<String>()
    }

    /// Split `text` into lines that each fit `max_width`, at word boundaries
    /// where possible and mid-word where not.
    pub fn wrap(&self, text: &str, format: &IDWriteTextFormat, max_width: f32) -> Vec<String> {
        if text.is_empty() || max_width <= 0.0 {
            return Vec::new();
        }
        let mut lines = Vec::new();
        for paragraph in text.split('\n') {
            let mut current = String::new();
            for word in paragraph.split_inclusive(' ') {
                let candidate = format!("{current}{word}");
                if current.is_empty()
                    || self.measure(candidate.trim_end(), format, 4096.0) <= max_width
                {
                    current = candidate;
                } else {
                    lines.push(current.trim_end().to_string());
                    current = word.to_string();
                }
            }
            lines.push(current.trim_end().to_string());
        }
        lines.retain(|line| !line.is_empty());
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounded_rect_carries_the_corner_radius() {
        let shape = rounded(Rect::new(1.0, 2.0, 11.0, 12.0), 3.0);
        assert_eq!(shape.radiusX, 3.0);
        assert_eq!(shape.rect.right, 11.0);
    }

    #[test]
    fn a_negative_radius_is_clamped_rather_than_producing_broken_geometry() {
        assert_eq!(rounded(Rect::new(0.0, 0.0, 10.0, 10.0), -4.0).radiusX, 0.0);
    }

    /// Give this thread an apartment, once per test.
    fn init_com() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
            );
        }
    }

    /// Draw one line in a box and report where the ink actually landed.
    ///
    /// The whole question about the optical correction is what the pixels do, so
    /// this renders for real and reads the ink back: white glyphs on black in a
    /// bitmap, the bounding box of everything not black, and its centre compared
    /// with the box's centre. "国" is the honest probe — its ink is the full em
    /// box, so its ink centre *is* the em centre, which is what the correction
    /// claims to place in the middle.
    fn ink_centre(text: &str, px: f32, width: u32, height: u32) -> (f32, f32, f32) {
        use windows::Win32::Graphics::Direct2D::{
            D2D1CreateFactory, ID2D1Factory, D2D1_FACTORY_TYPE_SINGLE_THREADED,
            D2D1_RENDER_TARGET_PROPERTIES,
        };
        use windows::Win32::Graphics::Imaging::{
            GUID_WICPixelFormat32bppPBGRA, IWICBitmap, IWICBitmapLock, WICBitmapCacheOnLoad,
            WICBitmapLockRead,
        };

        // WIC wants an apartment. `format()` now measures its correction by
        // drawing, so every test that builds a format needs one too.
        init_com();
        let factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .expect("Direct2D is available");
        let wic = crate::images::create_wic_factory().expect("a WIC factory");
        let bitmap: IWICBitmap = unsafe {
            wic.CreateBitmap(
                width,
                height,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapCacheOnLoad,
            )
        }
        .expect("a bitmap");
        let properties = D2D1_RENDER_TARGET_PROPERTIES {
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        let target = unsafe { factory.CreateWicBitmapRenderTarget(&bitmap, &properties) }
            .expect("a render target");
        let canvas = Canvas::new(&target).expect("a canvas");
        let engine = TextEngine::new().expect("DirectWrite is available");
        let format = engine
            .format(px, DWRITE_FONT_WEIGHT_NORMAL)
            .expect("a UI font exists");
        let offset = engine.vertical_correction(&format);
        let rect = Rect::new(0.0, 0.0, width as f32, height as f32);
        canvas.begin();
        canvas.clear(Rgba::from_rgb(0, 0, 0));
        canvas.text(text, &format, rect, Rgba::from_rgb(255, 255, 255), offset);
        canvas.end().expect("a frame");

        let lock: IWICBitmapLock =
            unsafe { bitmap.Lock(std::ptr::null(), WICBitmapLockRead.0 as u32) }.expect("a lock");
        let stride = unsafe { lock.GetStride() }.expect("a stride") as usize;
        let mut pointer = std::ptr::null_mut();
        let mut length = 0u32;
        unsafe { lock.GetDataPointer(&mut length, &mut pointer) }.expect("pixels");
        let pixels = unsafe { std::slice::from_raw_parts(pointer, length as usize) };

        let (mut top, mut bottom) = (f32::MAX, f32::MIN);
        for row in 0..height as usize {
            for column in 0..width as usize {
                let at = row * stride + column * 4;
                if pixels[at] > 128 {
                    top = top.min(row as f32);
                    bottom = bottom.max(row as f32);
                }
            }
        }
        assert!(top <= bottom, "nothing was drawn");
        (top, bottom, (top + bottom) * 0.5)
    }

    #[test]
    fn a_cjk_glyph_is_centred_in_the_box_it_is_drawn_in() {
        // The probe glyph's ink is the ideographic box, so its centre is what the
        // correction is supposed to place in the middle of the box.
        let (top, bottom, centre) = ink_centre(PROBE, 20.0, 60, 60);
        assert!(
            (centre - 30.0).abs() <= 1.0,
            "the ink spans {top}..{bottom}, centre {centre}, box centre 30"
        );
    }

    /// Every size the app draws text at, in pixels.
    const UI_SIZES: [f32; 6] = [9.0, 10.5, 11.0, 12.5, 13.0, 20.0];

    #[test]
    fn text_is_centred_at_every_size_the_app_draws_at() {
        // The property that matters, and the one the old formula got wrong: at
        // each size, the ink ends up in the middle of the box it was drawn in.
        for size in UI_SIZES {
            let (top, bottom, centre) = ink_centre(PROBE, size, 80, (size * 4.0) as u32);
            let box_centre = (size * 4.0) * 0.5;
            assert!(
                (centre - box_centre).abs() <= 1.0,
                "at {size}px the ink spans {top}..{bottom}, centre {centre}, box centre {box_centre}"
            );
        }
    }

    #[test]
    fn digits_and_capitals_are_centred_too() {
        // Numbers are half the Latin text in this app ("800 × 600", "1.8 MB"),
        // and they have no descenders, so they are the fair test of a single
        // correction serving both scripts.
        for text in ["800", "AV", "1.8 MB"] {
            let (top, bottom, centre) = ink_centre(text, 12.5, 80, 50);
            assert!(
                (centre - 25.0).abs() <= 1.5,
                "{text} spans {top}..{bottom}, centre {centre}, box centre 25"
            );
        }
    }

    #[test]
    fn a_line_of_text_with_a_descender_hangs_below_the_middle() {
        // Not a defect: typography centres the ink band of the script, so a "g"
        // reaching below the baseline is supposed to reach below the middle. This
        // is here so that "everything looks centred" does not get "fixed" by
        // centring each string on its own ink, which would put a row of "mmm"
        // lower than a row of "MMM".
        let (_, _, plain) = ink_centre("800", 20.0, 80, 80);
        let (_, _, descender) = ink_centre("80g", 20.0, 80, 80);
        assert!(
            descender > plain,
            "a descender should sit lower: {descender} vs {plain}"
        );
    }

    #[test]
    fn the_correction_stays_small() {
        // Sanity bound on a measured quantity: a correction that grew to a
        // fraction of the font size would mean the measurement went wrong rather
        // than that the font is unusual.
        init_com();
        let engine = TextEngine::new().expect("DirectWrite is available");
        for size in UI_SIZES {
            let format = engine
                .format(size, DWRITE_FONT_WEIGHT_NORMAL)
                .expect("a UI font exists");
            let correction = engine.vertical_correction(&format);
            assert!(
                correction.abs() <= size * 0.15,
                "at {size}px the correction is {correction}"
            );
        }
    }

    #[test]
    fn rect_conversion_is_lossless() {
        let converted = rect_f(Rect::new(1.5, 2.5, 3.5, 4.5));
        assert_eq!(converted.left, 1.5);
        assert_eq!(converted.bottom, 4.5);
    }

    #[test]
    fn embedded_misans_is_active_for_normal_and_semibold() {
        init_com();
        let engine = TextEngine::new().expect("DirectWrite is available");
        let collection = engine
            .private_font_collection()
            .expect("embedded MiSans font collection must be loaded");

        let mut family_index = 0u32;
        let mut exists = windows::core::BOOL(0);
        unsafe {
            collection
                .FindFamilyName(w!("MiSans"), &mut family_index, &mut exists)
                .expect("FindFamilyName succeeds");
        }
        assert!(
            exists.as_bool(),
            "MiSans family must exist in private collection"
        );
        let family = unsafe { collection.GetFontFamily(family_index) }.expect("MiSans family");
        assert!(
            unsafe { family.GetFontCount() } >= 2,
            "both Regular and Semibold weights should be registered"
        );

        for weight in [DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD] {
            let format = engine.format(14.0, weight).expect("MiSans format builds");
            let len = unsafe { format.GetFontFamilyNameLength() } as usize;
            let mut buf = vec![0u16; len + 1];
            unsafe { format.GetFontFamilyName(&mut buf) }.expect("GetFontFamilyName succeeds");
            let name = String::from_utf16_lossy(&buf[..len]);
            assert_eq!(name, "MiSans");
        }
    }

    #[test]
    fn misans_renders_both_weights_and_falls_back_on_mixed_scripts() {
        use std::cell::RefCell;
        use windows::core::{implement, Ref};

        #[derive(Default)]
        struct RecordedRuns {
            weights_in_private: Vec<u32>,
            faces_outside_private: usize,
            total_glyphs: usize,
            missing_glyphs: usize,
        }

        #[implement(IDWriteTextRenderer, IDWritePixelSnapping)]
        struct SpyRenderer {
            private_col: IDWriteFontCollection,
            runs: RefCell<RecordedRuns>,
        }

        impl IDWritePixelSnapping_Impl for SpyRenderer_Impl {
            fn IsPixelSnappingDisabled(
                &self,
                _clientdrawingcontext: *const core::ffi::c_void,
            ) -> Result<windows::core::BOOL> {
                Ok(windows::core::BOOL(0))
            }

            fn GetCurrentTransform(
                &self,
                _clientdrawingcontext: *const core::ffi::c_void,
                transform: *mut DWRITE_MATRIX,
            ) -> Result<()> {
                unsafe {
                    *transform = DWRITE_MATRIX {
                        m11: 1.0,
                        m22: 1.0,
                        ..Default::default()
                    };
                }
                Ok(())
            }

            fn GetPixelsPerDip(
                &self,
                _clientdrawingcontext: *const core::ffi::c_void,
            ) -> Result<f32> {
                Ok(1.0)
            }
        }

        impl IDWriteTextRenderer_Impl for SpyRenderer_Impl {
            fn DrawGlyphRun(
                &self,
                _clientdrawingcontext: *const core::ffi::c_void,
                _baselineoriginx: f32,
                _baselineoriginy: f32,
                _measuringmode: DWRITE_MEASURING_MODE,
                glyphrun: *const DWRITE_GLYPH_RUN,
                _glyphrundescription: *const DWRITE_GLYPH_RUN_DESCRIPTION,
                _clientdrawingeffect: Ref<'_, windows::core::IUnknown>,
            ) -> Result<()> {
                let run = unsafe { &*glyphrun };
                let indices = if run.glyphCount > 0 && !run.glyphIndices.is_null() {
                    unsafe { std::slice::from_raw_parts(run.glyphIndices, run.glyphCount as usize) }
                } else {
                    &[]
                };
                let mut rec = self.runs.borrow_mut();
                rec.total_glyphs += indices.len();
                rec.missing_glyphs += indices.iter().filter(|&&g| g == 0).count();
                if let Some(face) = run.fontFace.as_ref() {
                    match unsafe { self.private_col.GetFontFromFontFace(face) } {
                        Ok(font) => {
                            let weight = unsafe { font.GetWeight() }.0 as u32;
                            rec.weights_in_private.push(weight);
                        }
                        Err(_) => {
                            rec.faces_outside_private += 1;
                        }
                    }
                }
                Ok(())
            }

            fn DrawUnderline(
                &self,
                _clientdrawingcontext: *const core::ffi::c_void,
                _baselineoriginx: f32,
                _baselineoriginy: f32,
                _underline: *const DWRITE_UNDERLINE,
                _clientdrawingeffect: Ref<'_, windows::core::IUnknown>,
            ) -> Result<()> {
                Ok(())
            }

            fn DrawStrikethrough(
                &self,
                _clientdrawingcontext: *const core::ffi::c_void,
                _baselineoriginx: f32,
                _baselineoriginy: f32,
                _strikethrough: *const DWRITE_STRIKETHROUGH,
                _clientdrawingeffect: Ref<'_, windows::core::IUnknown>,
            ) -> Result<()> {
                Ok(())
            }

            fn DrawInlineObject(
                &self,
                _clientdrawingcontext: *const core::ffi::c_void,
                _originx: f32,
                _originy: f32,
                _inlineobject: Ref<'_, IDWriteInlineObject>,
                _issideways: windows::core::BOOL,
                _isrighttoleft: windows::core::BOOL,
                _clientdrawingeffect: Ref<'_, windows::core::IUnknown>,
            ) -> Result<()> {
                Ok(())
            }
        }

        init_com();
        let engine = TextEngine::new().expect("DirectWrite is available");
        let private_col = engine
            .private_font_collection()
            .expect("embedded MiSans font collection must be loaded");

        let draw_text = |text: &str, weight: DWRITE_FONT_WEIGHT| -> RecordedRuns {
            let format = engine.format(14.0, weight).expect("format builds");
            let utf16: Vec<u16> = text.encode_utf16().collect();
            let layout = unsafe {
                engine
                    .factory
                    .CreateTextLayout(&utf16, &format, 1024.0, 200.0)
            }
            .expect("text layout builds");
            let spy = SpyRenderer {
                private_col: private_col.clone(),
                runs: RefCell::new(RecordedRuns::default()),
            };
            let renderer: IDWriteTextRenderer = spy.into();
            unsafe { layout.Draw(None, &renderer, 0.0, 0.0) }.expect("layout draws cleanly");
            let impl_ref = unsafe { windows::core::AsImpl::as_impl(&renderer) };
            let recorded = std::mem::take(&mut *impl_ref.runs.borrow_mut());
            recorded
        };

        let normal_probe = draw_text("国", DWRITE_FONT_WEIGHT_NORMAL);
        let semi_probe = draw_text("国", DWRITE_FONT_WEIGHT_SEMI_BOLD);
        assert_eq!(normal_probe.missing_glyphs, 0);
        assert_eq!(semi_probe.missing_glyphs, 0);
        assert_ne!(
            normal_probe.weights_in_private, semi_probe.weights_in_private,
            "Normal and SemiBold must select distinct MiSans font weights (got {:?} vs {:?})",
            normal_probe.weights_in_private, semi_probe.weights_in_private
        );

        let mixed = draw_text(
            "测试 MiSans 123 こんにちは 안녕하세요 🎵",
            DWRITE_FONT_WEIGHT_NORMAL,
        );
        assert!(mixed.total_glyphs > 10);
        assert_eq!(
            mixed.missing_glyphs, 0,
            "system font fallback must avoid missing .notdef glyphs"
        );
        assert!(
            !mixed.weights_in_private.is_empty(),
            "MiSans must render the core CJK/Latin glyphs"
        );
        assert!(
            mixed.faces_outside_private > 0,
            "Hangul/Emoji should fall back to Windows system fonts cleanly"
        );
    }

    #[test]
    fn fit_tolerates_subpixel_layout_rounding_without_false_ellipsis() {
        init_com();
        let engine = TextEngine::new().expect("DirectWrite is available");
        let format = engine
            .format(16.5, DWRITE_FONT_WEIGHT_NORMAL)
            .expect("format builds");
        let sample = "想不起当年模样";
        let exact_w = engine.measure(sample, &format, 4096.0);

        // Sub-pixel `f32` loss from layout rectangle arithmetic must not ellipsize.
        assert_eq!(engine.fit(sample, &format, exact_w - 0.01), sample);
        // Materially narrower slots still truncate with an ellipsis.
        let truncated = engine.fit(sample, &format, exact_w - 4.0);
        assert!(
            truncated.ends_with('…'),
            "expected ellipsis, got {truncated:?}"
        );
    }
}
