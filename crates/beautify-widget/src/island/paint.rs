//! Direct2D rendering for the independent Media Dynamic Island:
//! pure `#000000` opaque capsule backdrop, enlarged rounded album artwork,
//! album-extracted two-stop gradients, seekable progress bar, and controls.

use std::sync::Arc;

use windows::core::{Interface, Result};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{
    IWICBitmap, IWICBitmapLock, IWICImagingFactory, WICBitmapCacheOnLoad, WICBitmapLockRead,
    GUID_WICPixelFormat32bppPBGRA,
};
use windows_numerics::Matrix3x2;

use beautify_ui::canvas::{self, Canvas, TextEngine};
use beautify_ui::colors::{extract_album_gradient_from_bytes, FALLBACK_GRADIENT};
use beautify_ui::images::{self, ArtworkCache};
use beautify_ui::theme::Rgba;

use crate::island::layout::{self, IslandHit};
use crate::layout::{Metrics, Rect, Transport, BUTTON, BUTTON_HEIGHT, BUTTON_PRIMARY};
use crate::paint::{draw_quaver, draw_spectrum_gradient, Glyphs};
use crate::state::WidgetState;

const MAX_ISLAND_PIXELS: i64 = 2048 * 512;
/// Pure black opaque island fill + subtle perimeter hairline for dark wallpapers.
const ISLAND_BG: Rgba = Rgba::new(0.0, 0.0, 0.0, 1.0);
const ISLAND_RIM: Rgba = Rgba::new(1.0, 1.0, 1.0, 0.09);

pub struct IslandPainter {
    d2d: ID2D1Factory,
    wic: IWICImagingFactory,
    frame: Option<Frame>,
    generation: u64,
    artwork: ArtworkCache,
    gradient_cache: Option<(Option<Arc<[u8]>>, (Rgba, Rgba))>,
    glyphs: Option<Glyphs>,
    glyphs_scale: f32,
    text: TextEngine,
    brush: Option<ID2D1SolidColorBrush>,
}

struct Frame {
    width: u32,
    height: u32,
    bitmap: IWICBitmap,
    target: ID2D1RenderTarget,
    shell_layer: ID2D1Layer,
    cover_layer: ID2D1Layer,
}

pub struct IslandDrawParams<'a> {
    pub state: &'a WidgetState,
    pub spectrum_bars: &'a [f32],
    pub size: (u32, u32),
    pub dpi: u32,
    pub pill_width: f32,
    pub expand_t: f32,
    pub position_ms: i64,
    pub hover: Option<IslandHit>,
    pub dragging_seek: bool,
}

impl IslandPainter {
    pub fn new() -> Result<Self> {
        unsafe {
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let wic = images::create_wic_factory()
                .map_err(|e| windows::core::Error::new(e.code(), "WIC factory unavailable"))?;
            Ok(Self {
                d2d,
                wic,
                frame: None,
                generation: 0,
                artwork: ArtworkCache::new(),
                gradient_cache: None,
                glyphs: None,
                glyphs_scale: 0.0,
                text: TextEngine::new()?,
                brush: None,
            })
        }
    }

    pub fn measure_pill_line(&self, text: &str, scale: f32) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let Ok(fmt) = self.text.format_aligned(
            (layout::PILL_LYRIC_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        ) else {
            return 0.0;
        };
        self.text.measure(text, &fmt, 2000.0)
    }

    pub fn render(
        &mut self,
        params: &IslandDrawParams<'_>,
        out: impl FnOnce(&[u8], usize) -> Result<()>,
    ) -> Result<()> {
        let state = params.state;
        let metrics = layout::island_metrics(&state.config, params.dpi);
        let size = (params.size.0.max(1), params.size.1.max(1));
        self.ensure_frame(size)?;
        self.ensure_brush()?;
        let grad = self.album_gradient(state.media.artwork.as_ref());

        let window = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
        let (shell, shell_r) = layout::morphed_shell(window, params.pill_width, params.expand_t, &metrics);
        let show_spectrum = state.config.media.enabled && state.config.media.show_spectrum;
        let collapsed = layout::collapsed_layout(shell, show_spectrum, &metrics);
        let duration_ms = state.media.duration_ms;
        let ratio = if duration_ms > 0 {
            (params.position_ms as f32 / duration_ms as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let expanded = layout::expanded_layout(shell, show_spectrum, ratio, &metrics);

        let scale = metrics.scale;
        let pill_fmt = self.text.format_aligned(
            (layout::PILL_LYRIC_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        )?;
        let line1_fmt = self.text.format_aligned(
            (layout::CARD_LINE1_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        )?;
        let line2_fmt = self.text.format_aligned(
            (layout::CARD_LINE2_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        )?;
        let elapsed_fmt = self.text.format_aligned(
            (layout::CARD_TIME_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        )?;
        let duration_fmt = self.text.format_aligned(
            (layout::CARD_TIME_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
        )?;

        let pill_raw = state.island_pill_line().unwrap_or_default();
        let pill_text = if state.lyric_width_preview || pill_raw.is_empty() {
            String::new()
        } else {
            self.text
                .fit(&pill_raw, &pill_fmt, collapsed.slot.width())
                .to_string()
        };

        let (raw_line1, raw_line2) = expanded_header_lines(state);
        let line1_fitted = self
            .text
            .fit(&raw_line1, &line1_fmt, expanded.line1.width())
            .to_string();
        let line2_fitted = self
            .text
            .fit(&raw_line2, &line2_fmt, expanded.line2.width())
            .to_string();

        let elapsed_str = layout::format_mm_ss(params.position_ms, false);
        let duration_str = layout::format_mm_ss(duration_ms, true);

        let artwork = {
            let frame = self.frame.as_ref().expect("just ensured");
            self.artwork
                .get(&frame.target, &self.wic, self.generation, state.media.artwork.as_ref())
                .cloned()
        };

        let card_glyph_scale = (scale * 1.35).max(0.5);
        self.ensure_glyphs(card_glyph_scale)?;
        let glyphs = self.glyphs.as_ref().expect("just ensured").clone();
        let brush = self.brush.as_ref().expect("just ensured").clone();
        let frame = self.frame.as_ref().expect("just ensured");
        let canvas = Canvas::with_brush(&frame.target, brush.clone());

        canvas.begin();
        canvas.clear(Rgba::TRANSPARENT);

        // Pure black opaque capsule + hairline border so `#000000` island cleanly
        // separates from both light and dark wallpapers.
        canvas.fill_rounded(shell, shell_r, ISLAND_BG);
        canvas.stroke_rounded(shell, shell_r, ISLAND_RIM, (1.0 * scale).max(1.0));

        // Clip all interior layers to the rounded shell while morphing.
        let mask_geom = unsafe {
            self.d2d
                .CreateRoundedRectangleGeometry(&canvas::rounded(shell, shell_r))
        }?;
        let mask_d2d: ID2D1Geometry = mask_geom.cast()?;

        let t = params.expand_t.clamp(0.0, 1.0);
        if t < 0.38 {
            let pill_alpha = (1.0 - t / 0.38).clamp(0.0, 1.0);
            let layer_params = D2D1_LAYER_PARAMETERS {
                contentBounds: canvas::rect_f(shell),
                geometricMask: std::mem::ManuallyDrop::new(Some(mask_d2d.clone())),
                maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                maskTransform: Matrix3x2::identity(),
                opacity: pill_alpha,
                opacityBrush: std::mem::ManuallyDrop::new(None),
                layerOptions: D2D1_LAYER_OPTIONS_NONE,
            };
            unsafe {
                frame.target.PushLayer(&layer_params, Some(&frame.shell_layer));
            }

            let cover_res = draw_cover_art(
                &canvas,
                &self.d2d,
                &frame.cover_layer,
                &brush,
                artwork.as_ref(),
                collapsed.cover,
                collapsed.cover_radius,
                grad.0,
            );

            if state.lyric_width_preview {
                let preview_r = (collapsed.slot.height() * 0.35).min(6.0 * scale);
                canvas.fill_rounded(collapsed.slot, preview_r, grad.0.with_alpha(0.32));
            } else if !pill_text.is_empty() && collapsed.slot.width() > 2.0 {
                let off = self.text.vertical_correction(&pill_fmt);
                let text_box = Rect::new(
                    collapsed.slot.left,
                    collapsed.slot.top - 4.0 * scale,
                    collapsed.slot.right,
                    collapsed.slot.bottom + 4.0 * scale,
                );
                canvas.text_gradient(&pill_text, &pill_fmt, text_box, grad.0, grad.1, off);
            }

            if show_spectrum && collapsed.spectrum.width() >= 2.0 {
                draw_spectrum_gradient(
                    &frame.target,
                    &brush,
                    collapsed.spectrum,
                    params.spectrum_bars,
                    grad.0,
                    grad.1,
                    &metrics,
                    state.config.media.spectrum_style,
                );
            }
            unsafe { frame.target.PopLayer() };
            let _ = std::mem::ManuallyDrop::into_inner(layer_params.geometricMask);
            let _ = std::mem::ManuallyDrop::into_inner(layer_params.opacityBrush);
            cover_res?;
        }

        if t > 0.22 {
            let card_alpha = ((t - 0.22) / 0.78).clamp(0.0, 1.0);
            let layer_params = D2D1_LAYER_PARAMETERS {
                contentBounds: canvas::rect_f(shell),
                geometricMask: std::mem::ManuallyDrop::new(Some(mask_d2d)),
                maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                maskTransform: Matrix3x2::identity(),
                opacity: card_alpha,
                opacityBrush: std::mem::ManuallyDrop::new(None),
                layerOptions: D2D1_LAYER_OPTIONS_NONE,
            };
            unsafe {
                frame.target.PushLayer(&layer_params, Some(&frame.shell_layer));
            }

            let cover_res = draw_cover_art(
                &canvas,
                &self.d2d,
                &frame.cover_layer,
                &brush,
                artwork.as_ref(),
                expanded.cover,
                expanded.cover_radius,
                grad.0,
            );

            if !line1_fitted.is_empty() {
                let off = self.text.vertical_correction(&line1_fmt);
                let l1_box = Rect::new(
                    expanded.line1.left,
                    expanded.line1.top - 2.0 * scale,
                    expanded.line1.right,
                    expanded.line1.bottom + 2.0 * scale,
                );
                canvas.text_gradient(&line1_fitted, &line1_fmt, l1_box, grad.0, grad.1, off);
            }
            if !line2_fitted.is_empty() {
                let off = self.text.vertical_correction(&line2_fmt);
                let l2_box = Rect::new(
                    expanded.line2.left,
                    expanded.line2.top - 2.0 * scale,
                    expanded.line2.right,
                    expanded.line2.bottom + 2.0 * scale,
                );
                canvas.text(
                    &line2_fitted,
                    &line2_fmt,
                    l2_box,
                    Rgba::new(1.0, 1.0, 1.0, 0.72),
                    off,
                );
            }
            if show_spectrum && expanded.spectrum.width() >= 2.0 {
                let spec_metrics = Metrics {
                    scale: metrics.scale * 1.12,
                };
                draw_spectrum_gradient(
                    &frame.target,
                    &brush,
                    expanded.spectrum,
                    params.spectrum_bars,
                    grad.0,
                    grad.1,
                    &spec_metrics,
                    state.config.media.spectrum_style,
                );
            }

            // Seekable progress row.
            let time_off = self.text.vertical_correction(&elapsed_fmt);
            let time_color = Rgba::new(1.0, 1.0, 1.0, 0.62);
            canvas.text(&elapsed_str, &elapsed_fmt, expanded.elapsed, time_color, time_off);
            canvas.text(&duration_str, &duration_fmt, expanded.duration, time_color, time_off);

            let track_r = expanded.progress_track.height() * 0.5;
            canvas.fill_rounded(
                expanded.progress_track,
                track_r,
                Rgba::new(1.0, 1.0, 1.0, 0.18),
            );
            if expanded.progress_fill.width() >= track_r * 2.0 {
                canvas.fill_rounded_gradient(expanded.progress_fill, track_r, grad.0, grad.1);
            } else if expanded.progress_fill.width() > 0.5 {
                canvas.fill_rounded(expanded.progress_fill, track_r, grad.0);
            }

            let knob_active = params.dragging_seek || params.hover == Some(IslandHit::Progress);
            let knob_r = if knob_active { 5.5 * scale } else { 4.0 * scale };
            let knob_cx = expanded
                .progress_knob_x
                .clamp(expanded.progress_track.left + knob_r, expanded.progress_track.right - knob_r);
            let knob_cy = expanded.progress_track.center_y();
            canvas.fill_rounded(
                Rect::new(knob_cx - knob_r, knob_cy - knob_r, knob_cx + knob_r, knob_cy + knob_r),
                knob_r,
                Rgba::new(1.0, 1.0, 1.0, 0.98),
            );

            // Bottom transport controls row.
            draw_expanded_controls(&canvas, &brush, &glyphs, state, &expanded, params.hover, card_glyph_scale);

            unsafe { frame.target.PopLayer() };
            let _ = std::mem::ManuallyDrop::into_inner(layer_params.geometricMask);
            let _ = std::mem::ManuallyDrop::into_inner(layer_params.opacityBrush);
            cover_res?;
        }

        canvas.end()?;

        let frame = self.frame.as_ref().expect("just ensured");
        let lock: IWICBitmapLock =
            unsafe { frame.bitmap.Lock(std::ptr::null(), WICBitmapLockRead.0 as u32)? };
        let stride = unsafe { lock.GetStride()? } as usize;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        unsafe { lock.GetDataPointer(&mut len, &mut ptr)? };
        let pixels = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
        out(pixels, stride)
    }

    fn album_gradient(&mut self, bytes: Option<&Arc<[u8]>>) -> (Rgba, Rgba) {
        if let Some((cached, grad)) = self.gradient_cache.as_ref() {
            let same = match (cached, bytes) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b) || **a == **b,
                (None, None) => true,
                _ => false,
            };
            if same {
                return *grad;
            }
        }
        let grad = match bytes {
            Some(b) => unsafe { extract_album_gradient_from_bytes(&self.wic, b) },
            None => FALLBACK_GRADIENT,
        };
        self.gradient_cache = Some((bytes.cloned(), grad));
        grad
    }

    fn ensure_frame(&mut self, size: (u32, u32)) -> Result<()> {
        let (width, height) = size;
        if (width as i64) * (height as i64) > MAX_ISLAND_PIXELS {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_INVALIDARG,
                "island window size out of range",
            ));
        }
        if let Some(f) = self.frame.as_ref() {
            if f.width == width && f.height == height {
                return Ok(());
            }
        }
        self.artwork.clear();
        self.generation = self.generation.wrapping_add(1);
        self.brush = None;

        let bitmap = unsafe {
            self.wic
                .CreateBitmap(width, height, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?
        };
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let target = unsafe { self.d2d.CreateWicBitmapRenderTarget(&bitmap, &props)? };
        let shell_layer = unsafe { target.CreateLayer(None)? };
        let cover_layer = unsafe { target.CreateLayer(None)? };
        self.frame = Some(Frame {
            width,
            height,
            bitmap,
            target,
            shell_layer,
            cover_layer,
        });
        Ok(())
    }

    fn ensure_brush(&mut self) -> Result<()> {
        if self.brush.is_some() {
            return Ok(());
        }
        let target = self.frame.as_ref().expect("frame ensured").target.clone();
        self.brush = Some(unsafe { target.CreateSolidColorBrush(&D2D1_COLOR_F::default(), None)? });
        Ok(())
    }

    fn ensure_glyphs(&mut self, scale: f32) -> Result<()> {
        if self.glyphs.is_some() && (self.glyphs_scale - scale).abs() <= f32::EPSILON {
            return Ok(());
        }
        self.glyphs = Some(Glyphs::build(&self.d2d, scale)?);
        self.glyphs_scale = scale;
        Ok(())
    }
}

/// Format `(line1, line2)` for the expanded Dynamic Island card:
/// - Line 1 shows the active timed lyric (falling back to the track title when
///   no timed lyric is currently active).
/// - Line 2 shows `歌名 - 歌手` (or `歌手` when line 1 already holds the title),
///   never including the album name.
fn expanded_header_lines(state: &WidgetState) -> (String, String) {
    let lyric = state
        .lyric_index
        .and_then(|idx| state.lyrics.lines.get(idx))
        .map(|l| l.text.trim())
        .filter(|s| !s.is_empty());
    let title = state.media.title.trim();
    let artist = state.media.artist.trim();
    let title_artist = match (title.is_empty(), artist.is_empty()) {
        (false, false) => format!("{title} - {artist}"),
        (false, true) => title.to_string(),
        (true, false) => artist.to_string(),
        (true, true) => String::new(),
    };
    match lyric {
        Some(line) => (line.to_string(), title_artist),
        None => (title.to_string(), artist.to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_cover_art(
    canvas: &Canvas<'_>,
    d2d: &ID2D1Factory,
    layer: &ID2D1Layer,
    brush: &ID2D1SolidColorBrush,
    bitmap: Option<&ID2D1Bitmap>,
    rect: Rect,
    radius: f32,
    fallback_tint: Rgba,
) -> Result<()> {
    if let Some(bmp) = bitmap {
        canvas.image_rounded(d2d, layer, bmp, rect, radius, rect)?;
    } else {
        canvas.fill_rounded(rect, radius, Rgba::new(1.0, 1.0, 1.0, 0.12));
        draw_quaver(canvas.target(), brush, rect, fallback_tint);
    }
    Ok(())
}

fn draw_expanded_controls(
    canvas: &Canvas<'_>,
    brush: &ID2D1SolidColorBrush,
    glyphs: &Glyphs,
    state: &WidgetState,
    exp: &layout::ExpandedLayout,
    hover: Option<IslandHit>,
    glyph_scale: f32,
) {
    let target = canvas.target();
    let toggle_hover = hover == Some(IslandHit::Transport(Transport::Toggle));
    let toggle_bg = if toggle_hover {
        Rgba::new(1.0, 1.0, 1.0, 0.24)
    } else {
        Rgba::new(1.0, 1.0, 1.0, 0.14)
    };
    canvas.fill_rounded(exp.toggle, exp.toggle.height() * 0.5, toggle_bg);

    for (t, rect, geom, box_w) in [
        (Transport::Previous, exp.previous, &glyphs.previous, BUTTON * glyph_scale),
        (Transport::Next, exp.next, &glyphs.next, BUTTON * glyph_scale),
    ] {
        let hovered = hover == Some(IslandHit::Transport(t));
        if hovered {
            canvas.fill_rounded(rect, rect.height() * 0.5, Rgba::new(1.0, 1.0, 1.0, 0.12));
        }
        let enabled = match t {
            Transport::Previous => state.media.can_skip_previous,
            Transport::Next => state.media.can_skip_next,
            Transport::Toggle => true,
        };
        let alpha = if !enabled {
            0.28
        } else if hovered {
            1.0
        } else {
            0.88
        };
        draw_centered_glyph(
            target,
            brush,
            geom,
            rect,
            box_w,
            BUTTON_HEIGHT * glyph_scale,
            Rgba::new(1.0, 1.0, 1.0, alpha),
        );
    }

    let playing = state.is_playing();
    let can_toggle = if playing {
        state.media.can_pause
    } else {
        state.media.can_play
    };
    let toggle_geom = if playing { &glyphs.pause } else { &glyphs.play };
    let toggle_alpha = if !can_toggle { 0.35 } else { 0.98 };
    draw_centered_glyph(
        target,
        brush,
        toggle_geom,
        exp.toggle,
        BUTTON_PRIMARY * glyph_scale,
        BUTTON_HEIGHT * glyph_scale,
        Rgba::new(1.0, 1.0, 1.0, toggle_alpha),
    );
}

fn draw_centered_glyph(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    geometry: &ID2D1Geometry,
    rect: Rect,
    box_w: f32,
    box_h: f32,
    tint: Rgba,
) {
    let translation = Matrix3x2 {
        M11: 1.0,
        M12: 0.0,
        M21: 0.0,
        M22: 1.0,
        M31: rect.center_x() - box_w * 0.5,
        M32: rect.center_y() - box_h * 0.5,
    };
    canvas::set_brush(brush, tint);
    unsafe {
        target.SetTransform(&translation);
        target.FillGeometry(geometry, brush, None);
        target.SetTransform(&Matrix3x2::identity());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use beautify_core::model::{MediaSnapshot, PlaybackStatus};

    fn tiny_artwork_bmp() -> Arc<[u8]> {
        #[rustfmt::skip]
        const BMP: [u8; 58] = [
            b'B', b'M', 58, 0, 0, 0, 0, 0, 0, 0, 54, 0, 0, 0,
            40, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 32, 0,
            0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0,
            220, 120, 40, 255,
        ];
        Arc::from(BMP.as_slice())
    }

    #[test]
    fn collapsed_pill_cover_lyric_and_spectrum_align_to_same_height() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let mut cfg = beautify_core::Config::default();
        cfg.media.enabled = true;
        cfg.media.island_mode = true;
        let mut state = WidgetState::new(cfg.clone());
        state.media = Arc::new(MediaSnapshot {
            has_session: true,
            title: "山歌好比春江水".into(),
            artist: "李健".into(),
            status: PlaybackStatus::Playing,
            artwork: Some(tiny_artwork_bmp()),
            ..Default::default()
        });

        let metrics = layout::island_metrics(&cfg, 96);
        let size = layout::window_size(&cfg, &metrics);
        let win = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
        let (shell, _) = layout::morphed_shell(win, 240.0, 0.0, &metrics);
        let col = layout::collapsed_layout(shell, true, &metrics);

        let mut painter = IslandPainter::new().expect("painter init");
        let mut lyric_h = 0usize;
        let mut spec_h = 0usize;

        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[1.0; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: 240.0,
                    expand_t: 0.0,
                    position_ms: 0,
                    hover: None,
                    dragging_seek: false,
                },
                |pixels, stride| {
                    let y_range = |r: Rect| -> usize {
                        let x0 = r.left.ceil() as usize;
                        let x1 = (r.right.floor() as usize).min(size.0 as usize);
                        let (mut min_y, mut max_y) = (usize::MAX, 0usize);
                        for y in 0..size.1 as usize {
                            for x in x0..x1 {
                                let idx = y * stride + x * 4;
                                // Non-black pixel belongs to foreground lyric/spectrum.
                                if pixels[idx] > 40 || pixels[idx + 1] > 40 || pixels[idx + 2] > 40 {
                                    min_y = min_y.min(y);
                                    max_y = max_y.max(y);
                                }
                            }
                        }
                        if min_y <= max_y { max_y - min_y + 1 } else { 0 }
                    };
                    lyric_h = y_range(col.slot);
                    spec_h = y_range(col.spectrum);
                    Ok(())
                },
            )
            .expect("render ok");

        let cover_h = col.cover.height().round() as usize;
        assert!(spec_h.abs_diff(cover_h) <= 1, "spec_h={spec_h} cover_h={cover_h}");
        assert!(
            lyric_h >= cover_h.saturating_sub(6) && lyric_h <= cover_h + 2,
            "lyric ink height={lyric_h} should closely match cover_h={cover_h}"
        );
    }

    #[test]
    fn expanded_header_shows_lyric_first_then_title_and_artist_without_album() {
        let mut cfg = beautify_core::Config::default();
        cfg.media.enabled = true;
        cfg.media.island_mode = true;
        let mut state = WidgetState::new(cfg);
        state.media = Arc::new(MediaSnapshot {
            has_session: true,
            title: "山歌好比春江水".into(),
            artist: "李健".into(),
            album: "不应该出现的专辑名称".into(),
            ..Default::default()
        });
        state.lyrics = Arc::new(beautify_core::model::Lyrics {
            lines: vec![beautify_core::model::LyricLine {
                time_ms: 1000,
                text: "唱山歌来这边唱来那边和".into(),
            }],
            source: "qq".into(),
        });
        state.lyric_index = Some(0);

        let (l1, l2) = expanded_header_lines(&state);
        assert_eq!(l1, "唱山歌来这边唱来那边和");
        assert_eq!(l2, "山歌好比春江水 - 李健");
        assert!(!l1.contains("专辑") && !l2.contains("专辑"));

        // Without timed lyrics, falls back to title + artist while still omitting album.
        state.lyric_index = None;
        let (f1, f2) = expanded_header_lines(&state);
        assert_eq!(f1, "山歌好比春江水");
        assert_eq!(f2, "李健");
        assert!(!f1.contains("专辑") && !f2.contains("专辑"));
    }

    #[test]
    fn collapsed_and_expanded_island_render_pure_black_opaque_surfaces() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let mut cfg = beautify_core::Config::default();
        cfg.media.enabled = true;
        cfg.media.island_mode = true;
        let mut state = WidgetState::new(cfg.clone());
        state.media = Arc::new(MediaSnapshot {
            has_session: true,
            title: "夜航西飞".into(),
            artist: "WinBeautify".into(),
            status: PlaybackStatus::Playing,
            position_ms: 42_000,
            duration_ms: 180_000,
            can_play: true,
            can_pause: true,
            can_skip_next: true,
            can_skip_previous: true,
            artwork: Some(tiny_artwork_bmp()),
            ..Default::default()
        });

        let metrics = layout::island_metrics(&cfg, 96);
        let size = layout::window_size(&cfg, &metrics);
        let mut painter = IslandPainter::new().expect("painter init");

        for expand_t in [0.0f32, 0.30f32, 1.0f32] {
            painter
                .render(
                    &IslandDrawParams {
                        state: &state,
                        spectrum_bars: &[0.4; crate::layout::SPECTRUM_BARS],
                        size,
                        dpi: 96,
                        pill_width: 210.0,
                        expand_t,
                        position_ms: 42_000,
                        hover: None,
                        dragging_seek: false,
                    },
                    |pixels, stride| {
                        // Sample interior point near top edge away from centered text/spectrum:
                        // must be pure opaque black `#000000`.
                        let x = size.0 as usize / 2;
                        let y = 6;
                        let idx = y * stride + x * 4;
                        assert_eq!(pixels[idx], 0);
                        assert_eq!(pixels[idx + 1], 0);
                        assert_eq!(pixels[idx + 2], 0);
                        assert_eq!(pixels[idx + 3], 255, "expand={expand_t} must be fully opaque");
                        Ok(())
                    },
                )
                .expect("render with artwork ok");
        }
    }
}
