//! Direct2D painting of the widget bar.
//!
//! The frame is rendered into a `32bppPBGRA` WIC bitmap rather than onto a DC.
//! A `ID2D1DCRenderTarget` would be the obvious choice, but DC render targets
//! are built for GDI interop and do not reliably write the alpha channel — and
//! alpha is the entire point of a floating pill. A WIC bitmap render target
//! does support premultiplied alpha, and its buffer can be handed straight to
//! `UpdateLayeredWindow`.
//!
//! Everything is drawn in *physical pixels*: the render target is pinned at
//! 96 DPI and the DPI scale is applied to the design constants instead. One
//! coordinate space, no hidden scaling.
//!
//! # Shape of this module
//!
//! [`Painter`] owns the device-bound resources and performs every `&mut self`
//! step inside [`Painter::render`] *before* drawing begins. Drawing itself is
//! free functions over borrowed resources, which keeps the borrow checker happy
//! and makes the draw code obviously read-only.
//!
//! Brush allocation is deliberately one per frame: `SetColor` mutates it
//! between fills. Creating a brush per shape would allocate hundreds of COM
//! objects a second for no visual benefit.

use windows::core::{Interface, Result};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{
    GUID_WICPixelFormat32bppPBGRA, IWICBitmap, IWICBitmapLock, IWICImagingFactory,
    WICBitmapCacheOnLoad, WICBitmapLockRead,
};
use windows_numerics::{Matrix3x2, Vector2};

use crate::canvas::{self, TextEngine};
use crate::images::{self, ArtworkCache};
use crate::layout::{self, Align, AudioLayout, Content, Hit, Layout, Metrics, Rect, Transport};
use crate::state::WidgetState;
use crate::theme::{Rgba, Theme};

/// Refuse to allocate a DIB larger than this, so a bad config cannot exhaust
/// memory: far wider and taller than any real taskbar.
const MAX_WINDOW_PIXELS: i64 = 4096 * 256;

/// Text sizes from the design, in 96-DPI pixels at 1.0x design scale.
const BADGE_PX: f32 = 8.0;
/// Smooth squircle corner radius on the album cover (`5 px` at 24 px cover).
const COVER_RADIUS: f32 = 5.0;

pub struct Painter {
    d2d: ID2D1Factory,
    round_cap: ID2D1StrokeStyle,
    wic: IWICImagingFactory,
    frame: Option<Frame>,
    /// Bumped whenever the frame is rebuilt, to invalidate device-dependent
    /// resources such as the album-art bitmap.
    generation: u64,
    artwork: ArtworkCache,
    glyphs: Option<Glyphs>,
    text: TextEngine,
    badge_format: Option<IDWriteTextFormat>,
    badge_scale: f32,
    /// The display lines fitted to the slot width, cached as one batch: they
    /// change together (new track, new lyric line), so a per-line cache would
    /// just thrash against the spectrum's ~30 fps redraws. Storing exact `f32`
    /// slot width avoids integer-rounding collisions across subtle width steps.
    fitted: Option<(String, f32, f32, Vec<String>)>,
    /// The single brush every shape recolours before filling. Held across
    /// frames so a 30 fps spectrum does not allocate a COM object per frame.
    brush: Option<ID2D1SolidColorBrush>,
}

struct Frame {
    width: u32,
    height: u32,
    bitmap: IWICBitmap,
    target: ID2D1RenderTarget,
}

/// Transport-control outlines, built once per scale using smooth Bezier
/// rounded triangles and pill capsules.
#[derive(Clone)]
pub(crate) struct Glyphs {
    pub(crate) scale: f32,
    pub(crate) previous: ID2D1Geometry,
    pub(crate) next: ID2D1Geometry,
    pub(crate) play: ID2D1Geometry,
    pub(crate) pause: ID2D1Geometry,
}

/// Everything a frame needs, with no way back to `&mut Painter`.
struct Scene<'a> {
    frame: &'a Frame,
    brush: &'a ID2D1SolidColorBrush,
    factory: &'a ID2D1Factory,
    round_cap: &'a ID2D1StrokeStyle,
    glyphs: &'a Glyphs,
    artwork: Option<&'a ID2D1Bitmap>,
    badge_format: Option<&'a IDWriteTextFormat>,
    lyric_format: &'a IDWriteTextFormat,
    layout: &'a Layout,
    content: &'a Content,
    metrics: &'a Metrics,
    theme: &'a Theme,
    state: &'a WidgetState,
    /// The single line to draw, already truncated to the slot width, with
    /// whether it is the dimmed track fallback.
    lines: &'a [(String, bool)],
    spectrum_bars: &'a [f32],
    hover: Option<Hit>,
    corner_radius: f32,
    /// Optical centring corrections, measured from the font's line metrics.
    lyric_optical_offset: f32,
    badge_optical_offset: f32,
}

impl Painter {
    /// Create the painter. Must run on a COM-initialised thread.
    pub fn new() -> Result<Self> {
        unsafe {
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let round_cap = d2d.CreateStrokeStyle(
                &D2D1_STROKE_STYLE_PROPERTIES {
                    startCap: D2D1_CAP_STYLE_ROUND,
                    endCap: D2D1_CAP_STYLE_ROUND,
                    ..Default::default()
                },
                None,
            )?;
            let wic = images::create_wic_factory()
                .map_err(|e| windows::core::Error::new(e.code(), "WIC factory unavailable"))?;
            Ok(Self {
                d2d,
                round_cap,
                wic,
                frame: None,
                generation: 0,
                artwork: ArtworkCache::new(),
                glyphs: None,
                text: TextEngine::new()?,
                badge_format: None,
                badge_scale: 0.0,
                fitted: None,
                brush: None,
            })
        }
    }

    /// The shared brush, created on first use and reused thereafter.
    ///
    /// Borrows the target separately from `self.brush` so the two do not
    /// conflict: both live in `self`, but the brush is only created when the
    /// cache is empty, at which point nothing else is borrowed.
    fn ensure_brush(&mut self) -> Result<()> {
        if self.brush.is_some() {
            return Ok(());
        }
        let target = self.frame.as_ref().expect("frame ensured").target.clone();
        self.brush = Some(unsafe { target.CreateSolidColorBrush(&D2D1_COLOR_F::default(), None)? });
        Ok(())
    }

    /// Render one frame and hand the premultiplied BGRA buffer to `out`.
    ///
    /// `out` receives `(pixels, stride)`; the borrow ends when it returns, which
    /// is what lets the caller feed `UpdateLayeredWindow` with no extra copy.
    // The parameters mirror the frame's inputs one-for-one; grouping them into
    // a struct would only move the same list somewhere else.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        state: &WidgetState,
        spectrum_bars: &[f32],
        size: (u32, u32),
        dpi: u32,
        bar_width: f32,
        align: Align,
        hover: Option<Hit>,
        out: impl FnOnce(&[u8], usize) -> Result<()>,
    ) -> Result<()> {
        let metrics = Metrics::with_scale(dpi, state.config.widget.scale);
        self.render_with_metrics(
            state,
            spectrum_bars,
            size,
            &metrics,
            bar_width,
            align,
            hover,
            out,
        )
    }

    /// Render one frame using caller-resolved adaptive [`Metrics`] so geometry,
    /// hit-testing, and Direct2D painting never diverge.
    #[allow(clippy::too_many_arguments)]
    pub fn render_with_metrics(
        &mut self,
        state: &WidgetState,
        spectrum_bars: &[f32],
        size: (u32, u32),
        metrics: &Metrics,
        bar_width: f32,
        align: Align,
        hover: Option<Hit>,
        out: impl FnOnce(&[u8], usize) -> Result<()>,
    ) -> Result<()> {
        self.render_frame(
            state,
            spectrum_bars,
            size,
            metrics,
            bar_width,
            bar_width,
            align,
            hover,
            out,
        )
    }

    /// Render one frame at animated `bar_width`, fitting text against `fit_bar_width`
    /// (typically the target width) so expanding pills smoothly reveal lyrics
    /// inside their clip rectangle instead of flashing transient ellipses.
    #[allow(clippy::too_many_arguments)]
    pub fn render_frame(
        &mut self,
        state: &WidgetState,
        spectrum_bars: &[f32],
        size: (u32, u32),
        metrics: &Metrics,
        bar_width: f32,
        fit_bar_width: f32,
        align: Align,
        hover: Option<Hit>,
        out: impl FnOnce(&[u8], usize) -> Result<()>,
    ) -> Result<()> {
        self.ensure_frame(size)?;
        self.ensure_badge_format(metrics.scale);

        // Every `&mut self` step happens here, before drawing borrows the frame.
        // Interfaces are refcounted, so cloning one is cheap.
        let glyphs = self.glyphs(metrics.scale)?.clone();
        let content = self.resolve_content(state, metrics);
        let theme = crate::theme::resolve(&state.config);
        let display = state.display_lines();
        let lyric_format = self.lyric_format(metrics.scale)?;

        let (window, generation) = {
            let frame = self.frame.as_ref().expect("just ensured");
            (
                Rect::new(0.0, 0.0, frame.width as f32, frame.height as f32),
                self.generation,
            )
        };
        let layout = layout::layout(window, bar_width, align, &content, metrics);
        let fit_slot_width = if (fit_bar_width - bar_width).abs() <= f32::EPSILON {
            layout.audio.map(|a| a.slot.width()).unwrap_or(0.0)
        } else {
            layout::layout(window, fit_bar_width, align, &content, metrics)
                .audio
                .map(|a| a.slot.width())
                .unwrap_or(0.0)
        };

        // Truncation needs DirectWrite metrics, i.e. `&self`, so it happens here
        // rather than in the draw code. Skip text fitting while showing the
        // translucent lyric-width guide rectangle.
        let fitted: Vec<(String, bool)> = if layout.audio.is_some() && !state.lyric_width_preview {
            let lines: Vec<(&str, &IDWriteTextFormat)> = display
                .iter()
                .take(1)
                .map(|(line, _)| (line.as_str(), &lyric_format))
                .collect();
            self.fit_batch(&lines, metrics.scale, fit_slot_width)
                .into_iter()
                .zip(display.iter().map(|(_, dim)| *dim))
                .collect()
        } else {
            Vec::new()
        };

        let artwork = if layout.audio.is_some() {
            let frame = self.frame.as_ref().expect("just ensured");
            self.artwork
                .get(
                    &frame.target,
                    &self.wic,
                    generation,
                    state.media.artwork.as_ref(),
                )
                .cloned()
        } else {
            None
        };

        let corner_radius = state.config.widget.corner_radius;
        self.ensure_brush()?;
        let brush = self.brush.as_ref().expect("just ensured").clone();
        {
            let frame = self.frame.as_ref().expect("just ensured");
            let scene = Scene {
                brush: &brush,
                frame,
                factory: &self.d2d,
                round_cap: &self.round_cap,
                glyphs: &glyphs,
                artwork: artwork.as_ref(),
                badge_format: self.badge_format.as_ref(),
                lyric_format: &lyric_format,
                layout: &layout,
                content: &content,
                metrics,
                theme: &theme,
                state,
                lines: &fitted,
                spectrum_bars,
                hover,
                corner_radius,
                lyric_optical_offset: self.text.vertical_correction(&lyric_format),
                badge_optical_offset: self
                    .badge_format
                    .as_ref()
                    .map(|f| self.text.vertical_correction(f))
                    .unwrap_or(0.0),
            };
            draw_scene(&scene)?;
        }

        let frame = self.frame.as_ref().expect("just ensured");
        let lock: IWICBitmapLock = unsafe {
            frame
                .bitmap
                .Lock(std::ptr::null(), WICBitmapLockRead.0 as u32)?
        };
        let stride = unsafe { lock.GetStride()? } as usize;
        let mut pointer = std::ptr::null_mut();
        let mut length = 0u32;
        unsafe { lock.GetDataPointer(&mut length, &mut pointer)? };
        let pixels = unsafe { std::slice::from_raw_parts(pointer, length as usize) };
        // The presenting step is part of the frame: drawing into a buffer
        // nothing looks at is not a rendered frame, and the caller has to hear
        // about the difference.
        out(pixels, stride)
    }

    fn ensure_frame(&mut self, size: (u32, u32)) -> Result<()> {
        let width = size.0.max(1);
        let height = size.1.max(1);
        if (width as i64) * (height as i64) > MAX_WINDOW_PIXELS {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_INVALIDARG,
                "widget window size out of range",
            ));
        }
        if let Some(frame) = self.frame.as_ref() {
            if frame.width == width && frame.height == height {
                return Ok(());
            }
        }

        // A Direct2D bitmap belongs to the device that made it, so a resize
        // invalidates the album art too.
        self.artwork.clear();
        self.generation = self.generation.wrapping_add(1);
        self.fitted = None;
        // The brush belongs to the old render target.
        self.brush = None;

        let bitmap = unsafe {
            self.wic.CreateBitmap(
                width,
                height,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapCacheOnLoad,
            )?
        };
        let properties = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            // Pinned at 96 so drawing coordinates are physical pixels.
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let target = unsafe { self.d2d.CreateWicBitmapRenderTarget(&bitmap, &properties)? };

        self.frame = Some(Frame {
            width,
            height,
            bitmap,
            target,
        });
        Ok(())
    }

    /// Release offscreen WIC/D2D frame buffers while the bar is hidden.
    pub fn release_frame(&mut self) {
        if self.frame.take().is_some() {
            self.artwork.clear();
            self.brush = None;
            self.generation = self.generation.wrapping_add(1);
        }
    }

    // -- text ---------------------------------------------------------------

    /// "Segoe UI Variable Text" is the Windows 11 face; plain "Segoe UI" is the
    /// fallback on 10. DirectWrite handles CJK fallback on its own.
    /// Build a [`Content`] for `state` at `metrics`.
    pub fn resolve_content(&self, state: &WidgetState, _metrics: &Metrics) -> Content {
        state.content()
    }

    /// Width of a lyric line at `scale`, for the caller to feed the layout.
    ///
    /// Goes through the same format and the same DirectWrite metrics as the
    /// draw path, so the bar can never be sized for a string it then renders
    /// differently.
    pub fn measure_line(&self, text: &str, scale: f32) -> f32 {
        match self.lyric_format(scale) {
            Ok(format) => self.text.measure(text, &format, 4096.0),
            Err(_) => text.chars().count() as f32 * 8.0 * scale,
        }
    }

    /// The lyric format for `scale`.
    ///
    /// Left-aligned: the bar hugs the text, so there is normally no slack at
    /// all, and when there is — the one-character floor, or the hover state's
    /// reserved controls width — the line belongs against the cover, not
    /// drifting in the middle of the slot.
    fn lyric_format(&self, scale: f32) -> Result<IDWriteTextFormat> {
        self.text.format_aligned(
            (layout::LYRIC_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        )
    }

    /// Width of the single display line, measured in the format it will actually
    /// be drawn with.
    pub fn measure_display(&self, lines: &[&str], scale: f32) -> f32 {
        match lines.first() {
            Some(line) => self.measure_line(line, scale),
            None => 0.0,
        }
    }

    /// [`TextEngine::fit`] memoised on the lines and the width they must fit
    /// in. Each line is fitted in the format it will be drawn with.
    fn fit_batch(
        &mut self,
        lines: &[(&str, &IDWriteTextFormat)],
        scale: f32,
        max_width: f32,
    ) -> Vec<String> {
        let joined = lines
            .iter()
            .map(|(line, _)| *line)
            .collect::<Vec<_>>()
            .join("\u{1}");
        let hit = matches!(
            self.fitted.as_ref(),
            Some((cached, cached_scale, cached_width, _))
                if *cached == joined
                    && (cached_scale - scale).abs() < f32::EPSILON
                    && (cached_width - max_width).abs() < 0.01
        );
        if !hit {
            let fitted = lines
                .iter()
                .map(|(line, format)| self.text.fit(line, format, max_width).to_string())
                .collect();
            self.fitted = Some((joined, scale, max_width, fitted));
        }
        self.fitted.as_ref().expect("just filled").3.clone()
    }

    // -- cached resources ---------------------------------------------------

    fn ensure_badge_format(&mut self, scale: f32) {
        if self.badge_format.is_some() && (self.badge_scale - scale).abs() < f32::EPSILON {
            return;
        }
        // The badge is a centred pill of digits.
        let format = self
            .text
            .format_aligned(
                (BADGE_PX * scale).max(1.0),
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_TEXT_ALIGNMENT_CENTER,
            )
            .ok();
        self.badge_format = format;
        self.badge_scale = scale;
    }

    fn glyphs(&mut self, scale: f32) -> Result<&Glyphs> {
        let rebuild = match self.glyphs.as_ref() {
            Some(glyphs) => (glyphs.scale - scale).abs() > f32::EPSILON,
            None => true,
        };
        if rebuild {
            self.glyphs = Some(Glyphs::build(&self.d2d, scale)?);
        }
        Ok(self.glyphs.as_ref().expect("just built"))
    }
}

// ---------------------------------------------------------------------------
// Frame drawing
// ---------------------------------------------------------------------------

fn draw_scene(scene: &Scene<'_>) -> Result<()> {
    let target = &scene.frame.target;
    let brush = scene.brush;

    unsafe { target.BeginDraw() };
    unsafe { target.Clear(Some(&Rgba::TRANSPARENT.to_d2d())) };

    draw_pill(target, brush, scene);
    if scene.content.show_launcher {
        draw_launcher(target, brush, scene);
    }

    if let Some(airpods) = scene.layout.airpods.as_ref() {
        draw_airpods_widget(target, brush, scene, airpods);
    }

    if let Some(audio) = scene.layout.audio.as_ref() {
        draw_cover(target, brush, scene, audio)?;
        draw_slot(target, brush, scene, audio)?;
        if scene.content.show_spectrum && audio.spectrum.width() >= 2.0 {
            draw_spectrum(
                target,
                brush,
                audio.spectrum,
                scene.spectrum_bars,
                scene.theme.spectrum,
                scene.metrics,
                scene.state.config.media.spectrum_style,
            );
        }
    }

    unsafe { target.EndDraw(None, None)? };
    Ok(())
}

fn draw_pill(target: &ID2D1RenderTarget, brush: &ID2D1SolidColorBrush, scene: &Scene<'_>) {
    let theme = scene.theme;
    // A pill with no opacity is still a pill as far as the mouse is concerned.
    //
    // A layered window is hit-tested per pixel by alpha, so a pill filled with
    // nothing at all lets the pointer fall straight through to the taskbar: at
    // opacity 0 only the launcher's ink and the transport glyphs could be
    // hovered, and the buttons around that ink — the actual targets — could not.
    // One part in 255 is the smallest alpha that is not "transparent": invisible
    // to the eye, present to the hit test, so the bar has the same hit area at
    // opacity 0 that it has at any other setting.
    let invisible = theme.pill.a <= 0.0;
    let fill = if invisible {
        theme.pill.with_alpha(1.0 / 255.0)
    } else {
        theme.pill
    };

    let shape = canvas::rounded(scene.layout.pill, scene.corner_radius);
    canvas::set_brush(brush, fill);
    unsafe { target.FillRoundedRectangle(&shape, brush) };
    if invisible {
        // The hairline would be a no-op anyway: its alpha tracks the pill's.
        return;
    }

    // A hairline stroke keeps the pill legible against a wallpaper of the same
    // tone as its fill. Its alpha already tracks the pill's, so a translucent
    // pill cannot end up outlined by a stroke stronger than the fill.
    canvas::set_brush(brush, theme.pill_border);
    unsafe { target.DrawRoundedRectangle(&shape, brush, 1.0, None) };
}

fn draw_launcher(target: &ID2D1RenderTarget, brush: &ID2D1SolidColorBrush, scene: &Scene<'_>) {
    let rect = scene.layout.launcher;
    let theme = scene.theme;
    let hovered = scene.hover == Some(Hit::Launcher);
    let highlighted = scene.state.flyout_open || hovered;
    let foreground = if highlighted {
        theme.active
    } else {
        theme.foreground
    };

    draw_bento_glyph(target, brush, rect, foreground, highlighted);

    let todo = &scene.state.config.todo;
    if todo.enabled && todo.show_badge && scene.state.open_tasks > 0 {
        draw_badge(target, brush, scene, rect);
    }
}

/// Asymmetric 2×2 rounded squircle bento icon: modern editorial widget-hub
/// silhouette (tall card + compact tile on opposite diagonals) instead of stiff
/// stacked horizontal stripes.
fn draw_bento_glyph(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    bounds: Rect,
    color: Rgba,
    highlighted: bool,
) {
    let side = bounds.width().min(bounds.height()) * 0.90;
    if side <= 2.0 {
        return;
    }
    let x0 = bounds.center_x() - side * 0.5;
    let y0 = bounds.center_y() - side * 0.5;
    let gap = (side * 0.14).max(1.6);
    let col_w = (side - gap) * 0.5;
    let tall_h = (side - gap) * 0.61;
    let short_h = (side - gap) * 0.39;
    let radius = (col_w * 0.42).max(1.4);

    let tiles = [
        // Top-left tall vertical pill (Todo / hub lead)
        (Rect::new(x0, y0, x0 + col_w, y0 + tall_h), 1.0f32),
        // Bottom-left compact squircle
        (
            Rect::new(x0, y0 + tall_h + gap, x0 + col_w, y0 + side),
            if highlighted { 1.0 } else { 0.62 },
        ),
        // Top-right compact squircle (subtle tonal offset at rest)
        (
            Rect::new(x0 + col_w + gap, y0, x0 + side, y0 + short_h),
            if highlighted { 1.0 } else { 0.62 },
        ),
        // Bottom-right tall vertical pill
        (
            Rect::new(x0 + col_w + gap, y0 + short_h + gap, x0 + side, y0 + side),
            if highlighted { 1.0 } else { 0.88 },
        ),
    ];

    for (tile, alpha) in tiles {
        canvas::set_brush(brush, color.with_alpha(color.a * alpha));
        unsafe { target.FillRoundedRectangle(&canvas::rounded(tile, radius), brush) };
    }
}

fn draw_airpods_widget(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    scene: &Scene<'_>,
    layout: &crate::layout::AirPodsLayout,
) {
    let airpods = &scene.state.airpods;
    let hovered = scene.hover == Some(Hit::AirPods);
    let fg = if hovered {
        scene.theme.active
    } else {
        scene.theme.foreground
    };

    let hover_bg = if hovered || airpods.is_default_audio {
        Some(if hovered {
            scene.theme.active.with_alpha(0.14)
        } else {
            scene.theme.foreground.with_alpha(0.08)
        })
    } else {
        None
    };
    if let Some(fill) = hover_bg {
        canvas::set_brush(brush, fill);
        unsafe {
            target.FillRoundedRectangle(
                &canvas::rounded(layout.bounds, layout.bounds.height() * 0.5),
                brush,
            );
        }
    }

    for unit in layout.units.into_iter().flatten() {
        let (pct, charging) = match unit.kind {
            crate::layout::AirPodsSlotKind::Left => (airpods.left.battery, airpods.left.charging),
            crate::layout::AirPodsSlotKind::Right => {
                (airpods.right.battery, airpods.right.charging)
            }
            crate::layout::AirPodsSlotKind::Case => (airpods.case.battery, airpods.case.charging),
            crate::layout::AirPodsSlotKind::Headset => {
                (airpods.primary_battery(), airpods.any_charging())
            }
        };
        let ring_color = if charging || pct.is_some_and(|p| p > 20) {
            Rgba::new(0.20, 0.84, 0.47, 1.0)
        } else if pct.is_some() {
            Rgba::new(0.98, 0.36, 0.28, 1.0)
        } else if airpods.connecting {
            scene.theme.active
        } else {
            fg.with_alpha(0.45)
        };
        let fraction = if let Some(p) = pct {
            if p == 0 {
                None
            } else {
                Some((p as f32 / 100.0).clamp(0.04, 1.0))
            }
        } else if airpods.connecting {
            Some(0.45)
        } else {
            None
        };

        let stroke = crate::layout::battery_ring_stroke(unit.ring.width(), scene.metrics.scale);
        draw_battery_ring(
            target,
            scene.factory,
            brush,
            scene.round_cap,
            unit.ring,
            stroke,
            fraction,
            fg.with_alpha(0.20),
            ring_color,
        );

        draw_airpods_slot_icon(target, brush, unit.icon, fg, airpods.model, unit.kind);
    }
}

fn draw_airpods_slot_icon(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    bounds: Rect,
    color: Rgba,
    model: beautify_core::model::AirPodsModel,
    kind: crate::layout::AirPodsSlotKind,
) {
    match kind {
        crate::layout::AirPodsSlotKind::Headset => {
            draw_airpods_icon(target, brush, bounds, color, model, false);
        }
        crate::layout::AirPodsSlotKind::Left | crate::layout::AirPodsSlotKind::Right => {
            let side = bounds.width().min(bounds.height()) * 0.90;
            if side <= 2.0 {
                return;
            }
            let cx = bounds.center_x();
            let cy = bounds.center_y();
            let head_w = side * 0.58;
            let head_h = side * 0.44;
            let stem_w = (side * 0.24).max(1.7);
            let stem_h = side * 0.58;
            let (head, stem) = if kind == crate::layout::AirPodsSlotKind::Left {
                let h = Rect::new(
                    cx - side * 0.34,
                    cy - side * 0.42,
                    cx - side * 0.34 + head_w,
                    cy - side * 0.42 + head_h,
                );
                let s = Rect::new(
                    h.right - stem_w,
                    h.top + head_h * 0.45,
                    h.right,
                    (h.top + head_h * 0.45 + stem_h).min(cy + side * 0.46),
                );
                (h, s)
            } else {
                let h = Rect::new(
                    cx + side * 0.34 - head_w,
                    cy - side * 0.42,
                    cx + side * 0.34,
                    cy - side * 0.42 + head_h,
                );
                let s = Rect::new(
                    h.left,
                    h.top + head_h * 0.45,
                    h.left + stem_w,
                    (h.top + head_h * 0.45 + stem_h).min(cy + side * 0.46),
                );
                (h, s)
            };
            canvas::set_brush(brush, color);
            unsafe {
                target.FillRoundedRectangle(&canvas::rounded(head, head_h * 0.48), brush);
                target.FillRoundedRectangle(&canvas::rounded(stem, stem_w * 0.48), brush);
            }
        }
        crate::layout::AirPodsSlotKind::Case => {
            let side = bounds.width().min(bounds.height()) * 0.88;
            if side <= 2.0 {
                return;
            }
            let cx = bounds.center_x();
            let cy = bounds.center_y();
            let w = side * 0.90;
            let h = side * 0.82;
            let body = Rect::new(cx - w * 0.5, cy - h * 0.5, cx + w * 0.5, cy + h * 0.5);
            let r = w * 0.27;
            let seam_gap = (h * 0.14).max(1.2);
            let seam_top = body.top + h * 0.34;
            let seam_bottom = (seam_top + seam_gap).min(body.bottom - 1.5);
            let lid_clip = Rect::new(body.left - 0.5, body.top - 0.5, body.right + 0.5, seam_top);
            let base_clip = Rect::new(
                body.left - 0.5,
                seam_bottom,
                body.right + 0.5,
                body.bottom + 0.5,
            );

            canvas::set_brush(brush, color);
            unsafe {
                target.PushAxisAlignedClip(
                    &canvas::rect_f(lid_clip),
                    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                );
                target.FillRoundedRectangle(&canvas::rounded(body, r), brush);
                target.PopAxisAlignedClip();

                target.PushAxisAlignedClip(
                    &canvas::rect_f(base_clip),
                    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                );
                target.FillRoundedRectangle(&canvas::rounded(body, r), brush);
                target.PopAxisAlignedClip();
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_battery_ring(
    target: &ID2D1RenderTarget,
    factory: &ID2D1Factory,
    brush: &ID2D1SolidColorBrush,
    round_cap: &ID2D1StrokeStyle,
    rect: Rect,
    stroke_width: f32,
    fraction: Option<f32>,
    track_color: Rgba,
    arc_color: Rgba,
) {
    let rx = ((rect.width() - stroke_width) * 0.5).max(1.0);
    let ry = ((rect.height() - stroke_width) * 0.5).max(1.0);
    let cx = rect.center_x();
    let cy = rect.center_y();
    let ellipse = D2D1_ELLIPSE {
        point: Vector2 { X: cx, Y: cy },
        radiusX: rx,
        radiusY: ry,
    };

    canvas::set_brush(brush, track_color);
    unsafe {
        target.DrawEllipse(&ellipse, brush, stroke_width, None);
    }

    let Some(frac) = fraction.map(|f| f.clamp(0.0, 1.0)) else {
        return;
    };
    if frac <= 0.004 {
        return;
    }

    canvas::set_brush(brush, arc_color);
    if frac >= 0.995 {
        unsafe {
            target.DrawEllipse(&ellipse, brush, stroke_width, None);
        }
        return;
    }

    let start = Vector2 { X: cx, Y: cy - ry };
    let angle = -std::f32::consts::FRAC_PI_2 + frac * std::f32::consts::TAU;
    let end = Vector2 {
        X: cx + rx * angle.cos(),
        Y: cy + ry * angle.sin(),
    };
    let arc_size = if frac > 0.5 {
        D2D1_ARC_SIZE_LARGE
    } else {
        D2D1_ARC_SIZE_SMALL
    };

    if let Ok(geom) = unsafe { factory.CreatePathGeometry() } {
        if let Ok(sink) = unsafe { geom.Open() } {
            unsafe {
                sink.BeginFigure(start, D2D1_FIGURE_BEGIN_HOLLOW);
                sink.AddArc(&D2D1_ARC_SEGMENT {
                    point: end,
                    size: D2D_SIZE_F {
                        width: rx,
                        height: ry,
                    },
                    rotationAngle: 0.0,
                    sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
                    arcSize: arc_size,
                });
                sink.EndFigure(D2D1_FIGURE_END_OPEN);
                if sink.Close().is_ok() {
                    target.DrawGeometry(&geom, brush, stroke_width, round_cap);
                }
            }
        }
    }
}

/// Draw crisp minimalist AirPods or AirPods Max vector silhouette inside `bounds`.
pub(crate) fn draw_airpods_icon(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    bounds: Rect,
    color: Rgba,
    model: beautify_core::model::AirPodsModel,
    charging: bool,
) {
    let side = bounds.width().min(bounds.height()) * 0.86;
    if side <= 2.0 {
        return;
    }
    let cx = bounds.center_x();
    let cy = bounds.center_y();
    canvas::set_brush(brush, color);

    if model.is_over_ear() {
        let arch = Rect::new(
            cx - side * 0.38,
            cy - side * 0.42,
            cx + side * 0.38,
            cy + side * 0.16,
        );
        unsafe {
            target.DrawRoundedRectangle(
                &canvas::rounded(arch, side * 0.34),
                brush,
                (side * 0.12).max(1.2),
                None,
            );
        }
        let cup_w = side * 0.22;
        let cup_h = side * 0.44;
        let left_cup = Rect::new(
            cx - side * 0.44,
            cy - side * 0.04,
            cx - side * 0.44 + cup_w,
            cy - side * 0.04 + cup_h,
        );
        let right_cup = Rect::new(
            cx + side * 0.44 - cup_w,
            cy - side * 0.04,
            cx + side * 0.44,
            cy - side * 0.04 + cup_h,
        );
        unsafe {
            target.FillRoundedRectangle(&canvas::rounded(left_cup, cup_w * 0.48), brush);
            target.FillRoundedRectangle(&canvas::rounded(right_cup, cup_w * 0.48), brush);
        }
    } else {
        let is_pro = matches!(
            model,
            beautify_core::model::AirPodsModel::AirPodsPro1
                | beautify_core::model::AirPodsModel::AirPodsPro2
                | beautify_core::model::AirPodsModel::AirPodsPro2UsbC
                | beautify_core::model::AirPodsModel::AirPodsPro3
        );
        let head_w = if is_pro { side * 0.36 } else { side * 0.31 };
        let head_h = side * 0.32;
        let stem_w = (side * 0.14).max(1.6);
        let stem_h = side * 0.48;
        let gap = side * 0.08;

        let l_head = Rect::new(
            cx - gap * 0.5 - head_w,
            cy - side * 0.36,
            cx - gap * 0.5,
            cy - side * 0.36 + head_h,
        );
        let l_stem = Rect::new(
            l_head.right - stem_w,
            l_head.top + head_h * 0.52,
            l_head.right,
            (l_head.top + head_h * 0.52 + stem_h).min(cy + side * 0.44),
        );
        let r_head = Rect::new(
            cx + gap * 0.5,
            cy - side * 0.36,
            cx + gap * 0.5 + head_w,
            cy - side * 0.36 + head_h,
        );
        let r_stem = Rect::new(
            r_head.left,
            r_head.top + head_h * 0.52,
            r_head.left + stem_w,
            (r_head.top + head_h * 0.52 + stem_h).min(cy + side * 0.44),
        );

        unsafe {
            target.FillRoundedRectangle(&canvas::rounded(l_head, head_h * 0.46), brush);
            target.FillRoundedRectangle(&canvas::rounded(l_stem, stem_w * 0.48), brush);
            target.FillRoundedRectangle(&canvas::rounded(r_head, head_h * 0.46), brush);
            target.FillRoundedRectangle(&canvas::rounded(r_stem, stem_w * 0.48), brush);
        }
    }

    if charging {
        let dot_r = (side * 0.14).max(1.5);
        canvas::set_brush(brush, Rgba::new(0.24, 0.88, 0.52, 1.0));
        unsafe {
            target.FillEllipse(
                &D2D1_ELLIPSE {
                    point: Vector2 {
                        X: bounds.right - dot_r * 1.1,
                        Y: bounds.bottom - dot_r * 1.1,
                    },
                    radiusX: dot_r,
                    radiusY: dot_r,
                },
                brush,
            );
        }
    }
}

fn draw_badge(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    scene: &Scene<'_>,
    launcher: Rect,
) {
    let scale = scene.metrics.scale;
    let count = scene.state.open_tasks;
    let text = if count > 99 {
        "99+".to_string()
    } else {
        count.to_string()
    };

    let height = 11.5 * scale;
    let width = (height + text.chars().count() as f32 * 4.4 * scale).max(height);
    let rect = Rect::new(
        launcher.right - width + 3.0 * scale,
        launcher.top - 2.0 * scale,
        launcher.right + 3.0 * scale,
        launcher.top - 2.0 * scale + height,
    );

    canvas::set_brush(brush, scene.theme.accent);
    unsafe { target.FillRoundedRectangle(&canvas::rounded(rect, height * 0.5), brush) };

    let Some(format) = scene.badge_format else {
        return;
    };
    canvas::set_brush(brush, scene.theme.on_accent);
    // Same optical correction as the lyric: a 14 px pill is small enough that a
    // line-box-centred digit looks visibly high.
    let centred = Rect::new(
        rect.left,
        rect.top + scene.badge_optical_offset,
        rect.right,
        rect.bottom + scene.badge_optical_offset,
    );
    unsafe {
        target.DrawText(
            &text.encode_utf16().collect::<Vec<u16>>(),
            format,
            &canvas::rect_f(centred),
            brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        )
    };
}

/// Album art, or a quaver tile when the track has none.
fn draw_cover(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    scene: &Scene<'_>,
    audio: &AudioLayout,
) -> Result<()> {
    let rect = audio.cover;
    let radius = (COVER_RADIUS * scene.metrics.scale).min(scene.corner_radius.max(2.0));
    let shape = canvas::rounded(rect, radius);

    match scene.artwork {
        Some(bitmap) => {
            let canvas = canvas::Canvas::with_brush(target, brush.clone());
            canvas.fill_image_rounded(bitmap, rect, radius)?;
            // Hairline edge keeps bright or dark artwork edges visually crisp
            // against the taskbar backdrop so top/bottom align with icons.
            let border = (0.8 * scene.metrics.scale).max(0.75);
            canvas::set_brush(brush, scene.theme.foreground.with_alpha(0.16));
            unsafe { target.DrawRoundedRectangle(&shape, brush, border, None) };
        }
        None => {
            canvas::set_brush(brush, scene.theme.accent);
            unsafe { target.FillRoundedRectangle(&shape, brush) };
            draw_quaver(target, brush, rect, scene.theme.on_accent);
            let border = (0.8 * scene.metrics.scale).max(0.75);
            canvas::set_brush(brush, scene.theme.foreground.with_alpha(0.16));
            unsafe { target.DrawRoundedRectangle(&shape, brush, border, None) };
        }
    }
    Ok(())
}

/// The single-line lyric, or the transport controls (always when `show_controls`
/// is set, or on hover in `lyrics` mode).
fn draw_slot(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    scene: &Scene<'_>,
    audio: &AudioLayout,
) -> Result<()> {
    if scene.state.lyric_width_preview && scene.content.show_lyrics {
        if audio.slot.width() > 0.0 {
            let radius = (scene.metrics.scale * 4.5).min(audio.slot.height() * 0.45);
            let shape = canvas::rounded(audio.slot, radius);
            canvas::set_brush(brush, scene.theme.foreground.with_alpha(0.32));
            unsafe { target.FillRoundedRectangle(&shape, brush) };
        }
        return Ok(());
    }
    if scene.content.show_controls
        || (scene.content.show_lyrics && scene.hover.is_some_and(Hit::is_audio))
    {
        return draw_controls(target, brush, scene);
    }
    if !scene.content.show_lyrics || scene.lines.is_empty() || audio.slot.width() <= 0.0 {
        return Ok(());
    }
    if let Some((line, dim)) = scene.lines.first() {
        draw_slot_line(
            target,
            brush,
            line,
            *dim,
            audio.slot,
            scene.lyric_format,
            scene.lyric_optical_offset,
            scene.theme,
        );
    }
    Ok(())
}

/// One text run inside `rect`, in `format`.
///
/// Paragraph centring positions the line box; the glyph ink sits above that
/// centre, by ~2 px at this size. Shift the run so the text *looks* centred.
#[allow(clippy::too_many_arguments)]
fn draw_slot_line(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    line: &str,
    dim: bool,
    rect: Rect,
    format: &IDWriteTextFormat,
    optical_offset: f32,
    theme: &Theme,
) {
    let color = if dim {
        theme.foreground_dim
    } else {
        theme.foreground
    };
    canvas::set_brush(brush, color);
    // Clip only horizontally to `rect` so CJK glyphs and Latin ascenders are
    // never vertically shaved when shifted by `optical_offset` inside a tight
    // 20 px slot.
    let clip = Rect::new(rect.left, rect.top - 4.0, rect.right, rect.bottom + 4.0);
    let shifted = Rect::new(
        rect.left,
        rect.top + optical_offset,
        rect.right,
        rect.bottom + optical_offset,
    );
    unsafe {
        target.PushAxisAlignedClip(&canvas::rect_f(clip), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        target.DrawText(
            &line.encode_utf16().collect::<Vec<u16>>(),
            format,
            &canvas::rect_f(shifted),
            brush,
            D2D1_DRAW_TEXT_OPTIONS_NONE,
            DWRITE_MEASURING_MODE_NATURAL,
        );
        target.PopAxisAlignedClip();
    }
}

fn draw_controls(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    scene: &Scene<'_>,
) -> Result<()> {
    let Some(controls) = scene.layout.controls(scene.metrics) else {
        return Ok(());
    };
    let state = scene.state;

    let enabled = |transport: Transport| match transport {
        Transport::Previous => state.media.can_skip_previous,
        Transport::Next => state.media.can_skip_next,
        Transport::Toggle => {
            if state.is_playing() {
                state.media.can_pause
            } else {
                state.media.can_play
            }
        }
    };
    let color = |transport: Transport| {
        if !enabled(transport) {
            scene.theme.foreground.with_alpha(0.3)
        } else if scene.hover == Some(Hit::Transport(transport)) {
            scene.theme.active
        } else {
            scene.theme.foreground
        }
    };

    // Each geometry is centered cleanly inside `(0..BUTTON, 0..BUTTON_HEIGHT)` /
    // `(0..BUTTON_PRIMARY, 0..BUTTON_HEIGHT)`, so translating by `(rect.left,
    // rect.top)` keeps rounded icons centered with zero hover box fill.
    let draw_glyph = |geometry: &ID2D1Geometry, rect: Rect, tint: Rgba| {
        let translation = Matrix3x2 {
            M11: 1.0,
            M12: 0.0,
            M21: 0.0,
            M22: 1.0,
            M31: rect.left,
            M32: rect.top,
        };
        canvas::set_brush(brush, tint);
        unsafe {
            target.SetTransform(&translation);
            target.FillGeometry(geometry, brush, None);
            target.SetTransform(&Matrix3x2::identity());
        }
    };

    draw_glyph(
        &scene.glyphs.previous,
        controls.previous,
        color(Transport::Previous),
    );
    draw_glyph(&scene.glyphs.next, controls.next, color(Transport::Next));
    let toggle = if state.is_playing() {
        &scene.glyphs.pause
    } else {
        &scene.glyphs.play
    };
    draw_glyph(toggle, controls.toggle, color(Transport::Toggle));
    Ok(())
}

fn draw_spectrum(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    area: Rect,
    bands: &[f32],
    color: Rgba,
    metrics: &Metrics,
    style: beautify_core::config::SpectrumStyle,
) {
    draw_spectrum_gradient(target, brush, area, bands, color, color, metrics, style);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_spectrum_gradient(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    area: Rect,
    bands: &[f32],
    start: Rgba,
    end: Rgba,
    metrics: &Metrics,
    _style: beautify_core::config::SpectrumStyle,
) {
    let count = bands.len();
    if count == 0 || area.width() < 2.0 || area.height() < 2.0 {
        return;
    }
    let (bar, gap) = crate::layout::spectrum_band(metrics);
    let radius = bar * 0.5;
    let middle = area.center_y();
    let travel = (area.height() - bar).max(0.0);
    let denom = (count.saturating_sub(1)).max(1) as f32;

    for (index, value) in bands.iter().enumerate() {
        let level = value.clamp(0.0, 1.0);
        let t = index as f32 / denom;
        let color = Rgba::new(
            start.r + (end.r - start.r) * t,
            start.g + (end.g - start.g) * t,
            start.b + (end.b - start.b) * t,
            start.a + (end.a - start.a) * t,
        );
        let left = area.left + index as f32 * (bar + gap);
        let height = bar + level * travel;
        let rect = Rect::new(
            left,
            middle - height * 0.5,
            left + bar,
            middle + height * 0.5,
        );
        canvas::set_brush(brush, color.with_alpha(color.a * (0.26 + level * 0.74)));
        unsafe { target.FillRoundedRectangle(&canvas::rounded(rect, radius), brush) };
    }
}

/// The no-artwork tile: a quaver built from an ellipse, a stem and a flag.
pub(crate) fn draw_quaver(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    bounds: Rect,
    color: Rgba,
) {
    let unit = bounds.width() / 24.0;
    canvas::set_brush(brush, color);

    let head = D2D1_ELLIPSE {
        point: Vector2 {
            X: bounds.left + 9.6 * unit,
            Y: bounds.top + 16.4 * unit,
        },
        radiusX: 3.6 * unit,
        radiusY: 3.0 * unit,
    };
    unsafe { target.FillEllipse(&head, brush) };

    let stem = Rect::new(
        bounds.left + 12.2 * unit,
        bounds.top + 5.6 * unit,
        bounds.left + 13.8 * unit,
        bounds.top + 16.6 * unit,
    );
    unsafe { target.FillRectangle(&canvas::rect_f(stem), brush) };

    let flag = Rect::new(
        bounds.left + 12.4 * unit,
        bounds.top + 5.2 * unit,
        bounds.left + 18.6 * unit,
        bounds.top + 10.2 * unit,
    );
    unsafe { target.FillRoundedRectangle(&canvas::rounded(flag, 1.8 * unit), brush) };
}

/// Merge several geometries into one path, so the caller fills a single shape.
/// Build a closed polygon with smooth quadratic Bezier rounded corners so media
/// play/skip triangles look soft and organic instead of razor-sharp wedges.
fn rounded_polygon_path(
    factory: &ID2D1Factory,
    points: &[(f32, f32)],
    corner: f32,
) -> Result<ID2D1PathGeometry> {
    let path = unsafe { factory.CreatePathGeometry()? };
    let sink = unsafe { path.Open()? };
    let n = points.len();
    for i in 0..n {
        let prev = points[(i + n - 1) % n];
        let curr = points[i];
        let next = points[(i + 1) % n];

        let (dx_in, dy_in) = (prev.0 - curr.0, prev.1 - curr.1);
        let len_in = (dx_in * dx_in + dy_in * dy_in).sqrt().max(1e-4);
        let (dx_out, dy_out) = (next.0 - curr.0, next.1 - curr.1);
        let len_out = (dx_out * dx_out + dy_out * dy_out).sqrt().max(1e-4);

        let trim = corner.min(len_in * 0.42).min(len_out * 0.42);
        let entry = Vector2 {
            X: curr.0 + dx_in / len_in * trim,
            Y: curr.1 + dy_in / len_in * trim,
        };
        let exit = Vector2 {
            X: curr.0 + dx_out / len_out * trim,
            Y: curr.1 + dy_out / len_out * trim,
        };
        let ctrl = Vector2 {
            X: curr.0,
            Y: curr.1,
        };

        unsafe {
            if i == 0 {
                sink.BeginFigure(entry, D2D1_FIGURE_BEGIN_FILLED);
            } else {
                sink.AddLine(entry);
            }
            sink.AddQuadraticBezier(&D2D1_QUADRATIC_BEZIER_SEGMENT {
                point1: ctrl,
                point2: exit,
            });
        }
    }
    unsafe {
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
        sink.Close()?;
    }
    Ok(path)
}

fn pill_capsule(
    factory: &ID2D1Factory,
    left: f32,
    top: f32,
    width: f32,
    height: f32,
) -> Result<ID2D1Geometry> {
    let shape = canvas::rounded(
        Rect::new(left, top, left + width, top + height),
        width * 0.5,
    );
    let geom: ID2D1RoundedRectangleGeometry =
        unsafe { factory.CreateRoundedRectangleGeometry(&shape)? };
    geom.cast()
}

fn group_geometries(factory: &ID2D1Factory, parts: &[ID2D1Geometry]) -> Result<ID2D1Geometry> {
    let raw: Vec<Option<ID2D1Geometry>> = parts.iter().map(|g| Some(g.clone())).collect();
    let group: ID2D1GeometryGroup =
        unsafe { factory.CreateGeometryGroup(D2D1_FILL_MODE_WINDING, &raw)? };
    group.cast()
}

impl Glyphs {
    pub(crate) fn build(factory: &ID2D1Factory, scale: f32) -> Result<Self> {
        let s = |v: f32| v * scale;
        let cx = layout::BUTTON * 0.5;
        let cpx = layout::BUTTON_PRIMARY * 0.5;
        let cy = layout::BUTTON_HEIGHT * 0.5;

        // Skip Previous / Next: slender pill vertical bar + smooth rounded triangle,
        // optically balanced inside the 18 × 24 button rect (~14.5 px visual height).
        let skip_h = 14.5;
        let bar_w = 2.6;
        let bar_h = 13.6;
        let gap = 1.6;
        let tri_w = 10.6;
        let total_skip_w = bar_w + gap + tri_w;
        let skip_left = cx - total_skip_w * 0.5;
        let skip_top = cy - skip_h * 0.5;

        let previous_bar = pill_capsule(
            factory,
            s(skip_left),
            s(cy - bar_h * 0.5),
            s(bar_w),
            s(bar_h),
        )?;
        let prev_tri_left = skip_left + bar_w + gap;
        let previous_triangle: ID2D1Geometry = rounded_polygon_path(
            factory,
            &[
                (s(prev_tri_left + tri_w), s(skip_top)),
                (s(prev_tri_left + tri_w), s(skip_top + skip_h)),
                (s(prev_tri_left), s(cy)),
            ],
            s(2.4),
        )?
        .cast()?;

        let next_tri_left = skip_left;
        let next_triangle: ID2D1Geometry = rounded_polygon_path(
            factory,
            &[
                (s(next_tri_left), s(skip_top)),
                (s(next_tri_left), s(skip_top + skip_h)),
                (s(next_tri_left + tri_w), s(cy)),
            ],
            s(2.4),
        )?
        .cast()?;
        let next_bar = pill_capsule(
            factory,
            s(next_tri_left + tri_w + gap),
            s(cy - bar_h * 0.5),
            s(bar_w),
            s(bar_h),
        )?;

        // Play: plump smooth Apple Music style rounded triangle.
        let play_h = 16.0;
        let play_w = 13.8;
        let play_left = cpx - play_w * 0.44;
        let play_top = cy - play_h * 0.5;
        let play: ID2D1Geometry = rounded_polygon_path(
            factory,
            &[
                (s(play_left), s(play_top)),
                (s(play_left + play_w), s(cy)),
                (s(play_left), s(play_top + play_h)),
            ],
            s(2.8),
        )?
        .cast()?;

        // Pause: twin slender semicircular-cap pill bars.
        let pause_h = 15.6;
        let pause_bar_w = 3.8;
        let pause_gap = 4.0;
        let pause_left_x = cpx - (pause_bar_w * 2.0 + pause_gap) * 0.5;
        let pause_top = cy - pause_h * 0.5;
        let pause_left = pill_capsule(
            factory,
            s(pause_left_x),
            s(pause_top),
            s(pause_bar_w),
            s(pause_h),
        )?;
        let pause_right = pill_capsule(
            factory,
            s(pause_left_x + pause_bar_w + pause_gap),
            s(pause_top),
            s(pause_bar_w),
            s(pause_h),
        )?;

        Ok(Self {
            scale,
            previous: group_geometries(factory, &[previous_bar, previous_triangle])?,
            next: group_geometries(factory, &[next_triangle, next_bar])?,
            play,
            pause: group_geometries(factory, &[pause_left, pause_right])?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounded_rect_carries_the_corner_radius() {
        let shape = canvas::rounded(Rect::new(1.0, 2.0, 11.0, 12.0), 3.0);
        assert_eq!(shape.radiusX, 3.0);
        assert_eq!(shape.rect.right, 11.0);
    }

    #[test]
    fn a_negative_radius_is_clamped_rather_than_producing_broken_geometry() {
        let shape = canvas::rounded(Rect::new(0.0, 0.0, 10.0, 10.0), -4.0);
        assert_eq!(shape.radiusX, 0.0);
    }

    #[test]
    fn rect_conversion_is_lossless() {
        let source = Rect::new(1.5, 2.5, 3.5, 4.5);
        let converted = canvas::rect_f(source);
        assert_eq!(converted.left, 1.5);
        assert_eq!(converted.bottom, 4.5);
    }

    #[test]
    fn rendered_slot_lyric_is_vertically_centred_at_96_and_144_dpi() {
        use beautify_core::config::{Config, MediaSlotMode, Theme, WidgetColorMode};
        use beautify_core::model::{MediaSnapshot, PlaybackStatus};
        use std::sync::Arc;
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        for dpi in [96u32, 144] {
            let mut painter = Painter::new().expect("Direct2D/DirectWrite available");
            let mut cfg = Config::default();
            cfg.ui.theme = Theme::Dark;
            cfg.widget.color_mode = WidgetColorMode::Custom;
            cfg.widget.foreground = beautify_core::Color::rgb(255, 255, 255);
            cfg.widget.opacity = 0.0;
            cfg.media.enabled = true;
            cfg.media.slot_mode = MediaSlotMode::Lyrics;
            cfg.media.show_spectrum = false;
            cfg.todo.enabled = false;
            cfg.clipboard.enabled = false;

            let mut state = WidgetState::new(cfg);
            state.media = Arc::new(MediaSnapshot {
                has_session: true,
                title: "测试居中标题 - ABC123".into(),
                artist: String::new(),
                status: PlaybackStatus::Playing,
                ..Default::default()
            });

            let metrics = Metrics::new(dpi);
            let content = state.content();
            let limits = state.limits(&metrics);
            let line = state.display_lines()[0].0.clone();
            let lyric_w = painter.measure_line(&line, metrics.scale);
            let bar_w = layout::bar_width(&content, &limits, &metrics, lyric_w, false);
            let height = (44.0 * metrics.scale).round() as u32;
            let width = ((bar_w + 2.0 * metrics.inset()).ceil() as u32).max(200);
            let window = Rect::new(0.0, 0.0, width as f32, height as f32);
            let lay = layout::layout(window, bar_w, Align::End, &content, &metrics);
            let slot = lay.audio.unwrap().slot;

            let mut slot_center_delta = f32::MAX;
            let mut ink_height = 0.0f32;
            painter
                .render(
                    &state,
                    &[0.0; layout::SPECTRUM_BARS],
                    (width, height),
                    dpi,
                    bar_w,
                    Align::End,
                    None,
                    |pixels, stride| {
                        let x0 = (slot.left.ceil() as usize).min(width as usize);
                        let x1 = (slot.right.floor() as usize).min(width as usize);
                        let y0 = ((slot.top - 4.0).max(0.0).floor() as usize).min(height as usize);
                        let y1 = ((slot.bottom + 4.0).ceil() as usize).min(height as usize);
                        let (mut min_y, mut max_y) = (usize::MAX, 0usize);
                        for y in y0..y1 {
                            for x in x0..x1 {
                                let a = pixels[y * stride + x * 4 + 3];
                                if a > 48 {
                                    min_y = min_y.min(y);
                                    max_y = max_y.max(y);
                                }
                            }
                        }
                        assert!(
                            min_y <= max_y,
                            "at {dpi} DPI no visible glyph pixels rendered in slot {slot:?}"
                        );
                        ink_height = (max_y - min_y + 1) as f32;
                        let ink_center = (min_y as f32 + max_y as f32 + 1.0) * 0.5;
                        slot_center_delta = (ink_center - slot.center_y()).abs();
                        Ok(())
                    },
                )
                .expect("render succeeds");

            assert!(
                slot_center_delta <= 1.25 * metrics.scale,
                "at {dpi} DPI slot glyph ink deviated from center by {slot_center_delta}px (slot center {})",
                slot.center_y()
            );
            assert!(
                ink_height >= slot.height() * 0.52,
                "at {dpi} DPI lyric ink height {ink_height}px looked too faint for {}px row",
                slot.height()
            );
        }
    }

    #[test]
    fn launcher_cover_and_controls_render_clean_proportions_without_hover_box() {
        use beautify_core::config::{Config, MediaSlotMode, Theme, WidgetColorMode};
        use beautify_core::model::{MediaSnapshot, PlaybackStatus};
        use std::sync::Arc;
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let mut painter = Painter::new().expect("Direct2D/DirectWrite available");
        let mut cfg = Config::default();
        cfg.ui.theme = Theme::Dark;
        cfg.ui.accent = beautify_core::Color::rgb(0x4C, 0xAF, 0x50);
        cfg.widget.color_mode = WidgetColorMode::Custom;
        cfg.widget.foreground = beautify_core::Color::rgb(0xFF, 0xFF, 0xFF);
        cfg.widget.opacity = 0.0;
        cfg.widget.scale = 1.0;
        cfg.media.enabled = true;
        cfg.media.slot_mode = MediaSlotMode::Controls;
        cfg.media.show_spectrum = true;
        cfg.todo.enabled = true;
        cfg.todo.show_badge = false;

        let mut state = WidgetState::new(cfg);
        state.media = Arc::new(MediaSnapshot {
            has_session: true,
            title: "Song".into(),
            status: PlaybackStatus::Playing,
            can_pause: true,
            can_skip_previous: true,
            can_skip_next: true,
            ..Default::default()
        });

        // Simulate 125% DPI (120) desktop where SM_CXSMICON = 20px and taskbar = 48px.
        let metrics = Metrics::adaptive(120, Some(20.0), Some(48), state.config.widget.scale);
        let content = state.content();
        let limits = state.limits(&metrics);
        let bar_w = layout::bar_width(&content, &limits, &metrics, 0.0, false);
        let width = ((bar_w + 2.0 * metrics.inset()).ceil() as u32).max(200);
        let height = 48u32;
        let window = Rect::new(0.0, 0.0, width as f32, height as f32);
        let lay = layout::layout(window, bar_w, Align::End, &content, &metrics);
        let controls = lay.controls(&metrics).unwrap();
        let cover = lay.audio.unwrap().cover;

        let y_span = |pixels: &[u8], stride: usize, r: Rect| -> (usize, usize) {
            let x0 = (r.left.floor() as usize).min(width as usize);
            let x1 = (r.right.ceil() as usize).min(width as usize);
            let (mut min_y, mut max_y) = (usize::MAX, 0usize);
            for y in 0..height as usize {
                for x in x0..x1 {
                    let a = pixels[y * stride + x * 4 + 3];
                    if a > 32 {
                        min_y = min_y.min(y);
                        max_y = max_y.max(y);
                    }
                }
            }
            (min_y, max_y)
        };

        painter
            .render_with_metrics(
                &state,
                &[1.0; layout::SPECTRUM_BARS],
                (width, height),
                &metrics,
                bar_w,
                Align::End,
                Some(Hit::Launcher),
                |pixels, stride| {
                    let l_span = y_span(pixels, stride, lay.launcher);
                    let c_span = y_span(pixels, stride, cover);
                    let p_span = y_span(pixels, stride, controls.previous);
                    let t_span = y_span(pixels, stride, controls.toggle);
                    let n_span = y_span(pixels, stride, controls.next);
                    let c_h = c_span.1 - c_span.0 + 1;
                    let l_h = l_span.1 - l_span.0 + 1;
                    let p_h = p_span.1 - p_span.0 + 1;
                    let t_h = t_span.1 - t_span.0 + 1;
                    let n_h = n_span.1 - n_span.0 + 1;

                    // Cover fills the full ~22.4px adaptive artwork height; Bento
                    // launcher & rounded controls stay optically smaller and centered
                    // inside the same horizontal band so Cover stands out cleanly.
                    assert!((c_h as i32 - 22).abs() <= 2, "cover height {c_h}");
                    assert!(l_h >= 16 && l_h <= c_h, "bento launcher height {l_h}");
                    assert!(p_h >= 11 && p_h < c_h, "previous height {p_h}");
                    assert!(t_h >= 12 && t_h < c_h, "toggle height {t_h}");
                    assert!(n_h >= 11 && n_h < c_h, "next height {n_h}");

                    let center = |span: (usize, usize)| (span.0 as f32 + span.1 as f32 + 1.0) * 0.5;
                    let c_mid = center(c_span);
                    assert!((center(l_span) - c_mid).abs() <= 1.2);
                    assert!((center(t_span) - c_mid).abs() <= 1.2);
                    assert!((center(p_span) - c_mid).abs() <= 1.2);

                    // Hovering Launcher illuminates its bento tiles without drawing
                    // a grey rectangle backdrop in the center gap.
                    let gap_x = lay.launcher.center_x() as usize;
                    let gap_y = lay.launcher.center_y() as usize;
                    let gap_alpha = pixels[gap_y * stride + gap_x * 4 + 3];
                    assert!(
                        gap_alpha <= 2,
                        "hovered launcher must have zero transparent box fill, got alpha {gap_alpha}"
                    );
                    Ok(())
                },
            )
            .expect("render succeeds");
    }

    #[test]
    fn fit_batch_ignores_stale_integer_bucket_and_expanding_frame_keeps_full_text() {
        use beautify_core::config::MediaSlotMode;
        use beautify_core::model::{LyricLine, Lyrics, MediaSnapshot, PlaybackStatus};
        use std::sync::Arc;
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let mut painter = Painter::new().expect("Direct2D/DirectWrite available");
        let scale = 1.158_f32;
        let sample = "想不起当年模样";
        let lyric_format = painter.lyric_format(scale).expect("lyric format");
        let exact_w = painter.measure_line(sample, scale);

        // Step 1: Fit at a width that forces truncation (`exact_w - 0.4`) and verify
        // growing to `exact_w` (within the same rounded integer bucket) does not
        // return the stale truncated string.
        let slightly_short = exact_w - 0.4;
        let first = painter.fit_batch(&[(sample, &lyric_format)], scale, slightly_short);
        assert!(
            first[0].ends_with('…'),
            "materially shorter width must truncate, got {:?}",
            first[0]
        );
        let exact = painter.fit_batch(&[(sample, &lyric_format)], scale, exact_w);
        assert_eq!(
            exact[0], sample,
            "growing across sub-pixel threshold must invalidate truncated cache"
        );

        // Step 2: While bar_width expands toward target_width, render_frame fits
        // against target_width instead of prematurely adding `…`.
        let mut cfg = beautify_core::Config::default();
        cfg.media.enabled = true;
        cfg.media.slot_mode = MediaSlotMode::Lyrics;
        let mut state = WidgetState::new(cfg);
        state.lyrics = Arc::new(Lyrics {
            lines: vec![LyricLine {
                time_ms: 0,
                text: sample.into(),
            }],
            ..Default::default()
        });
        state.media = Arc::new(MediaSnapshot {
            has_session: true,
            status: PlaybackStatus::Playing,
            ..Default::default()
        });
        state.lyric_index = Some(0);

        let metrics = Metrics::adaptive(120, Some(20.0), Some(48), 1.0);
        let content = state.content();
        let limits = state.limits(&metrics);
        let lyric_w = painter.measure_line(sample, metrics.scale);
        let target_w = layout::bar_width(&content, &limits, &metrics, lyric_w, false);
        let mid_w = target_w - 30.0;
        let width = ((target_w + 2.0 * metrics.inset()).ceil() as u32).max(200);
        let height = 48u32;

        painter
            .render_frame(
                &state,
                &[0.0; layout::SPECTRUM_BARS],
                (width, height),
                &metrics,
                mid_w,
                target_w,
                Align::End,
                None,
                |_, _| Ok(()),
            )
            .expect("render_frame succeeds");

        let cached_line = &painter.fitted.as_ref().expect("fitted line cached").3[0];
        assert_eq!(
            cached_line, sample,
            "mid-animation frame must fit to target_width without transient ellipsis"
        );
    }

    #[test]
    fn lyric_width_preview_hides_lyrics_and_fills_translucent_foreground_box() {
        use beautify_core::config::{MediaSlotMode, Theme, WidgetColorMode};
        use beautify_core::model::{MediaSnapshot, PlaybackStatus};
        use std::sync::Arc;
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let mut painter = Painter::new().expect("Direct2D/DirectWrite available");
        let mut cfg = beautify_core::Config::default();
        cfg.ui.theme = Theme::Dark;
        cfg.widget.color_mode = WidgetColorMode::Custom;
        cfg.widget.foreground = beautify_core::Color::rgb(0x40, 0xE0, 0x90);
        cfg.widget.opacity = 0.0;
        cfg.widget.lyric_max_width = 240;
        cfg.media.enabled = true;
        cfg.media.slot_mode = MediaSlotMode::Lyrics;

        let mut state = WidgetState::new(cfg);
        state.media = Arc::new(MediaSnapshot {
            has_session: true,
            title: "Preview Track".into(),
            status: PlaybackStatus::Playing,
            ..Default::default()
        });
        state.lyric_width_preview = true;

        let metrics = Metrics::adaptive(120, Some(20.0), Some(48), 1.0);
        let content = state.content();
        let limits = state.limits(&metrics);
        let bar_w = layout::bar_width(&content, &limits, &metrics, limits.lyric_max, false);
        let width = ((bar_w + 2.0 * metrics.inset()).ceil() as u32).max(200);
        let height = 48u32;
        let window = Rect::new(0.0, 0.0, width as f32, height as f32);
        let slot = layout::layout(window, bar_w, Align::End, &content, &metrics)
            .audio
            .unwrap()
            .slot;

        painter
            .render_with_metrics(
                &state,
                &[0.0; layout::SPECTRUM_BARS],
                (width, height),
                &metrics,
                bar_w,
                Align::End,
                None,
                |pixels, stride| {
                    // Center of slot must contain translucent foreground green (~32% alpha),
                    // NOT opaque glyph ink.
                    let cx = slot.center_x() as usize;
                    let cy = slot.center_y() as usize;
                    let px = &pixels[cy * stride + cx * 4..cy * stride + cx * 4 + 4];
                    assert!(
                        (70..=95).contains(&px[3]),
                        "expected ~32% translucent foreground alpha, got {:?}",
                        px
                    );
                    assert!(
                        px[1] > px[0] && px[1] > px[2],
                        "expected green foreground tint"
                    );
                    Ok(())
                },
            )
            .expect("render succeeds");
    }

    #[test]
    fn airpods_taskbar_badge_renders_per_unit_battery_rings_at_unified_height() {
        use beautify_core::config::{Config, Theme, WidgetColorMode};
        use beautify_core::model::{AirPodsModel, AirPodsPodState, AirPodsSnapshot};
        use std::sync::Arc;
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let mut painter = Painter::new().expect("Direct2D/DirectWrite available");
        let mut cfg = Config::default();
        cfg.ui.theme = Theme::Dark;
        cfg.widget.color_mode = WidgetColorMode::Custom;
        cfg.widget.foreground = beautify_core::Color::rgb(255, 255, 255);
        cfg.widget.opacity = 0.0;
        cfg.media.enabled = false;
        cfg.airpods.enabled = true;
        cfg.airpods.show_in_widget = true;

        let mut state = WidgetState::new(cfg);
        state.airpods = Arc::new(AirPodsSnapshot {
            model: AirPodsModel::AirPodsPro2,
            connected: true,
            paired: true,
            left: AirPodsPodState {
                battery: Some(50),
                charging: false,
            },
            right: AirPodsPodState {
                battery: Some(15),
                charging: false,
            },
            case: AirPodsPodState {
                battery: Some(90),
                charging: true,
            },
            ..Default::default()
        });

        let metrics = Metrics::new(96);
        let content = painter.resolve_content(&state, &metrics);
        assert!(content.show_airpods);
        assert_eq!(content.airpods_slot_count(), 3);
        let limits = state.limits(&metrics);
        let bar_w = layout::bar_width(&content, &limits, &metrics, 0.0, false);
        let width = ((bar_w + 2.0 * metrics.inset()).ceil() as u32).max(200);
        let height = 44u32;
        let window = Rect::new(0.0, 0.0, width as f32, height as f32);
        let lay = layout::layout(window, bar_w, Align::End, &content, &metrics);
        let ap = lay.airpods.expect("airpods badge present");
        assert!((ap.bounds.height() - lay.launcher.height()).abs() < 0.01);
        assert!((ap.bounds.width() - layout::airpods_width_for(&metrics, 3)).abs() < 0.01);

        let left_u = ap.units[0].expect("left unit");
        let right_u = ap.units[1].expect("right unit");
        let case_u = ap.units[2].expect("case unit");

        painter
            .render_with_metrics(
                &state,
                &[0.0; layout::SPECTRUM_BARS],
                (width, height),
                &metrics,
                bar_w,
                Align::End,
                None,
                |pixels, stride| {
                    let count_alpha = |r: Rect| -> usize {
                        let x0 = (r.left.floor() as usize).min(width as usize);
                        let x1 = (r.right.ceil() as usize).min(width as usize);
                        let y0 = (r.top.floor() as usize).min(height as usize);
                        let y1 = (r.bottom.ceil() as usize).min(height as usize);
                        let mut inked = 0usize;
                        for y in y0..y1 {
                            for x in x0..x1 {
                                if pixels[y * stride + x * 4 + 3] > 24 {
                                    inked += 1;
                                }
                            }
                        }
                        inked
                    };
                    assert!(count_alpha(left_u.icon) > 10, "Left bud icon must render");
                    assert!(count_alpha(right_u.icon) > 10, "Right bud icon must render");
                    assert!(count_alpha(case_u.icon) > 10, "Case icon must render");

                    // Verify Left (50% green arc at 3 o'clock, track at 9 o'clock),
                    // Right (15% red arc near 1 o'clock), and Case (90% charging green arc at 9 o'clock).
                    let stroke = layout::battery_ring_stroke(left_u.ring.width(), metrics.scale);
                    let rx = (left_u.ring.width() - stroke) * 0.5;
                    let mid_y = left_u.ring.center_y().round() as usize;
                    let l_right_x = (left_u.ring.center_x() + rx).round() as usize;
                    let l_left_x = (left_u.ring.center_x() - rx).round() as usize;
                    let l_right_px = &pixels[mid_y * stride + l_right_x * 4..mid_y * stride + l_right_x * 4 + 4];
                    let l_left_px = &pixels[mid_y * stride + l_left_x * 4..mid_y * stride + l_left_x * 4 + 4];
                    assert!(
                        l_right_px[3] > 180 && l_right_px[1] > l_right_px[2],
                        "50% left bud ring at 3 o'clock must draw green, got bgra={:?}",
                        l_right_px
                    );
                    assert!(
                        l_left_px[3] > 20 && l_left_px[3] < 120,
                        "50% unfilled left bud track at 9 o'clock must stay translucent, got bgra={:?}",
                        l_left_px
                    );

                    // 15% low battery right bud: 45deg top-right should be coral-red (R > G, R > B).
                    let ang15 = -std::f32::consts::FRAC_PI_2 + 0.12 * std::f32::consts::TAU;
                    let r_red_x = (right_u.ring.center_x() + rx * ang15.cos()).round() as usize;
                    let r_red_y = (right_u.ring.center_y() + rx * ang15.sin()).round() as usize;
                    let r_px = &pixels[r_red_y * stride + r_red_x * 4..r_red_y * stride + r_red_x * 4 + 4];
                    assert!(
                        r_px[3] > 180 && r_px[2] > r_px[1] && r_px[2] > r_px[0],
                        "15% right bud ring must draw coral-red, got bgra={:?}",
                        r_px
                    );

                    // 90% charging case: 9 o'clock (75% point) must be opaque green.
                    let c_left_x = (case_u.ring.center_x() - rx).round() as usize;
                    let c_px = &pixels[mid_y * stride + c_left_x * 4..mid_y * stride + c_left_x * 4 + 4];
                    assert!(
                        c_px[3] > 180 && c_px[1] > c_px[2],
                        "90% charging case ring at 9 o'clock must draw green, got bgra={:?}",
                        c_px
                    );
                    Ok(())
                },
            )
            .expect("render succeeds");
    }
}
