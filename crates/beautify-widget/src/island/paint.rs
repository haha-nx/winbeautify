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
use windows_numerics::{Matrix3x2, Vector2};

use beautify_ui::canvas::{self, Canvas, TextEngine};
use beautify_ui::colors::{extract_album_gradient_from_bytes, FALLBACK_GRADIENT};
use beautify_ui::images::{self, ArtworkCache};
use beautify_ui::theme::Rgba;

use crate::island::icons::AgentIconCache;
use crate::island::layout::{self, IslandHit};
use crate::layout::{Metrics, Rect, Transport, BUTTON, BUTTON_HEIGHT, BUTTON_PRIMARY};
use crate::paint::{draw_quaver, draw_spectrum_gradient, Glyphs};
use crate::state::{agent_state_tag, AgentChip, IslandPresentation, WidgetState};
use beautify_core::model::{AgentSnapshot, AgentSource, AgentTask, AgentWorkState};

const MAX_ISLAND_PIXELS: i64 = 2048 * 512;
const AGENT_CHIP_PX: f32 = 13.5;
/// Pure black opaque island fill + subtle perimeter hairline for dark wallpapers.
const ISLAND_BG: Rgba = Rgba::new(0.0, 0.0, 0.0, 1.0);
const ISLAND_RIM: Rgba = Rgba::new(1.0, 1.0, 1.0, 0.09);

pub struct IslandPainter {
    d2d: ID2D1Factory,
    wic: IWICImagingFactory,
    frame: Option<Frame>,
    generation: u64,
    artwork: ArtworkCache,
    agent_icons: AgentIconCache,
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
    enter_layer: ID2D1Layer,
    shell_layer: ID2D1Layer,
    cover_layer: ID2D1Layer,
}

/// Visual transform and staggered reveal factors for the Dynamic Island entrance animation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IslandEntrance {
    pub scale: f32,
    pub offset_y: f32,
    pub shell_alpha: f32,
    pub content_reveal: f32,
}

impl IslandEntrance {
    pub const SETTLED: Self = Self {
        scale: 1.0,
        offset_y: 0.0,
        shell_alpha: 1.0,
        content_reveal: 1.0,
    };
}

impl Default for IslandEntrance {
    fn default() -> Self {
        Self::SETTLED
    }
}

pub struct IslandDrawParams<'a> {
    pub state: &'a WidgetState,
    pub spectrum_bars: &'a [f32],
    pub size: (u32, u32),
    pub dpi: u32,
    pub pill_width: f32,
    pub split_width: f32,
    pub split_sep: f32,
    pub split_agents: Option<&'a AgentSnapshot>,
    pub expand_t: f32,
    pub position_ms: i64,
    pub pulse: f32,
    pub hover: Option<IslandHit>,
    pub dragging_seek: bool,
    pub entrance: IslandEntrance,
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
                agent_icons: AgentIconCache::new(),
                gradient_cache: None,
                glyphs: None,
                glyphs_scale: 0.0,
                text: TextEngine::new()?,
                brush: None,
            })
        }
    }

    pub fn measure_pill_line(&self, text: &str, scale: f32) -> f32 {
        self.measure_sized(text, layout::PILL_LYRIC_PX, DWRITE_FONT_WEIGHT_NORMAL, scale)
    }

    pub fn measure_chip_line(&self, text: &str, scale: f32) -> f32 {
        self.measure_sized(text, AGENT_CHIP_PX, DWRITE_FONT_WEIGHT_SEMI_BOLD, scale)
    }

    pub fn measure_chip_specs(
        &self,
        chips: &[AgentChip<'_>],
        metrics: &Metrics,
    ) -> Vec<layout::AgentChipSpec> {
        chips
            .iter()
            .map(|chip| {
                let text_w = self.measure_chip_line(&chip.label, metrics.scale);
                let count_w = if chip.count > 1 {
                    let s = chip.count.to_string();
                    let cw = self.measure_sized(
                        &s,
                        layout::CHIP_COUNT_PX,
                        DWRITE_FONT_WEIGHT_BOLD,
                        metrics.scale,
                    );
                    layout::count_badge_width(chip.count, cw, metrics)
                } else {
                    0.0
                };
                layout::AgentChipSpec { text_w, count_w }
            })
            .collect()
    }

    fn measure_sized(
        &self,
        text: &str,
        px: f32,
        weight: DWRITE_FONT_WEIGHT,
        scale: f32,
    ) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let Ok(fmt) = self
            .text
            .format_aligned((px * scale).max(1.0), weight, DWRITE_TEXT_ALIGNMENT_LEADING)
        else {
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

        let presentation = state.island_presentation();
        let has_media = state.island_has_media();
        let agent_count = if state.island_has_agents() {
            state.agents.tasks.len()
        } else {
            0
        };
        let split_badge_w = if params.split_width > 0.0
            && params.split_sep > 0.002
            && (presentation == IslandPresentation::MediaWithAgentSplit || params.split_agents.is_some())
        {
            params.split_width
        } else {
            0.0
        };
        let card_height = layout::expanded_card_height(has_media, agent_count, &metrics);

        let window = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
        let (shell, shell_r, split_badge) = layout::morphed_shell_liquid(
            window,
            params.pill_width,
            split_badge_w,
            params.expand_t,
            params.split_sep,
            card_height,
            &metrics,
        );
        let show_pill_spectrum = presentation != IslandPresentation::AgentBanner
            && state.config.media.enabled
            && state.config.media.show_spectrum;
        let show_card_spectrum = has_media && state.config.media.enabled && state.config.media.show_spectrum;
        let collapsed = layout::collapsed_layout(shell, show_pill_spectrum, &metrics);
        let duration_ms = state.media.duration_ms;
        let ratio = if duration_ms > 0 {
            (params.position_ms as f32 / duration_ms as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let expanded = layout::expanded_layout(shell, show_card_spectrum, ratio, &metrics);

        let scale = metrics.scale;
        let pill_align = if presentation == IslandPresentation::AgentBanner {
            DWRITE_TEXT_ALIGNMENT_LEADING
        } else {
            DWRITE_TEXT_ALIGNMENT_CENTER
        };
        let pill_fmt = self.text.format_aligned(
            (layout::PILL_LYRIC_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_NORMAL,
            pill_align,
        )?;
        let line1_fmt = self.text.format_aligned(
            (layout::CARD_LINE1_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_CENTER,
        )?;
        let line2_fmt = self.text.format_aligned(
            (layout::CARD_LINE2_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_CENTER,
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
        let solo_hdr_fmt = self.text.format_aligned(
            (layout::AGENT_SOLO_HEADER_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        )?;
        let solo_hint_fmt = self.text.format_aligned(
            (layout::AGENT_ROW_META_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
        )?;
        let agent_title_fmt = self.text.format_aligned(
            (layout::AGENT_ROW_TITLE_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_MEDIUM,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        )?;
        let agent_tag_fmt = self.text.format_aligned(
            (layout::AGENT_ROW_META_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_CENTER,
        )?;
        let agent_chip_fmt = self.text.format_aligned(
            (AGENT_CHIP_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        )?;
        let chip_count_fmt = self.text.format_aligned(
            (layout::CHIP_COUNT_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_BOLD,
            DWRITE_TEXT_ALIGNMENT_CENTER,
        )?;

        let pill_raw = state.island_collapsed_text().unwrap_or_default();
        let pill_text = if (presentation != IslandPresentation::AgentBanner && state.lyric_width_preview)
            || pill_raw.is_empty()
        {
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

        let artwork = if has_media {
            let frame = self.frame.as_ref().expect("just ensured");
            self.artwork
                .get(&frame.target, &self.wic, self.generation, state.media.artwork.as_ref())
                .cloned()
        } else {
            None
        };
        let chips = state.island_agent_chips();
        let chip_specs = self.measure_chip_specs(&chips, &metrics);
        let chip_bitmaps: Vec<Option<ID2D1Bitmap>> = if !chips.is_empty() {
            let frame = self.frame.as_ref().expect("just ensured");
            chips
                .iter()
                .map(|c| unsafe {
                    self.agent_icons
                        .get(&frame.target, &self.wic, self.generation, c.task)
                        .cloned()
                })
                .collect()
        } else {
            Vec::new()
        };
        let split_source = params.split_agents.unwrap_or(&state.agents);
        let split_chips = if split_badge.is_some() {
            state.island_agent_chips_for(split_source)
        } else {
            Vec::new()
        };
        let split_chip_specs = self.measure_chip_specs(&split_chips, &metrics);
        let split_chip_bitmaps: Vec<Option<ID2D1Bitmap>> = if !split_chips.is_empty() {
            let frame = self.frame.as_ref().expect("just ensured");
            split_chips
                .iter()
                .map(|c| unsafe {
                    self.agent_icons
                        .get(&frame.target, &self.wic, self.generation, c.task)
                        .cloned()
                })
                .collect()
        } else {
            Vec::new()
        };
        let agent_bitmaps: Vec<Option<ID2D1Bitmap>> = if state.island_has_agents() {
            let frame = self.frame.as_ref().expect("just ensured");
            state
                .agents
                .tasks
                .iter()
                .take(4)
                .map(|task| unsafe {
                    self.agent_icons
                        .get(&frame.target, &self.wic, self.generation, task)
                        .cloned()
                })
                .collect()
        } else {
            Vec::new()
        };

        let follow_bg = state.config.island.agent_bg_follow_state;
        // Media Dynamic Island background is ALWAYS pure black `#000000`; only the
        // standalone Agent island or detached right-side Agent split pill tints with status.
        let (shell_bg, shell_rim, banner_text_override) =
            if presentation == IslandPresentation::AgentBanner {
                if let Some(primary) = state.agents.primary() {
                    agent_shell_colors(primary.state, follow_bg)
                } else {
                    (ISLAND_BG, ISLAND_RIM, None)
                }
            } else {
                (ISLAND_BG, ISLAND_RIM, None)
            };

        let card_glyph_scale = (scale * 1.35).max(0.5);
        self.ensure_glyphs(card_glyph_scale)?;
        let glyphs = self.glyphs.as_ref().expect("just ensured").clone();
        let brush = self.brush.as_ref().expect("just ensured").clone();
        let frame = self.frame.as_ref().expect("just ensured");
        let canvas = Canvas::with_brush(&frame.target, brush.clone());

        canvas.begin();
        canvas.clear(Rgba::TRANSPARENT);

        let ent = params.entrance;
        let has_ent_transform = (ent.scale - 1.0).abs() > 0.001 || ent.offset_y.abs() > 0.05;
        let has_ent_alpha = ent.shell_alpha < 0.999;

        if has_ent_transform {
            let px = window.center_x();
            let py = window.top + layout::inset(&metrics) + layout::PILL_HEIGHT * scale * 0.5;
            let sc = ent.scale.max(0.05);
            let mat = Matrix3x2 {
                M11: sc,
                M12: 0.0,
                M21: 0.0,
                M22: sc,
                M31: px * (1.0 - sc),
                M32: py * (1.0 - sc) + ent.offset_y,
            };
            unsafe { frame.target.SetTransform(&mat) };
        }
        let ent_layer_params = has_ent_alpha.then(|| {
            let lp = D2D1_LAYER_PARAMETERS {
                contentBounds: canvas::rect_f(window),
                geometricMask: std::mem::ManuallyDrop::new(None),
                maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                maskTransform: Matrix3x2::identity(),
                opacity: ent.shell_alpha.clamp(0.0, 1.0),
                opacityBrush: std::mem::ManuallyDrop::new(None),
                layerOptions: D2D1_LAYER_OPTIONS_NONE,
            };
            unsafe { frame.target.PushLayer(&lp, Some(&frame.enter_layer)) };
            lp
        });

        let draw_res: Result<()> = (|| {
            let t = params.expand_t.clamp(0.0, 1.0);
            let primary_geom: ID2D1Geometry = unsafe {
                self.d2d
                    .CreateRoundedRectangleGeometry(&canvas::rounded(shell, shell_r))?
            }
            .cast()?;

            let (unified_geom, split_geom) = if let Some(badge) = split_badge {
                let badge_r = badge.height() * 0.5;
                let badge_geom: ID2D1Geometry = unsafe {
                    self.d2d
                        .CreateRoundedRectangleGeometry(&canvas::rounded(badge, badge_r))?
                }
                .cast()?;
                let mut parts = vec![primary_geom.clone(), badge_geom.clone()];
                if let Some(bridge) =
                    build_liquid_bridge(&self.d2d, shell, shell_r, badge, badge_r, scale)?
                {
                    parts.push(bridge);
                }
                (combine_union(&self.d2d, &parts)?, Some(badge_geom))
            } else {
                (primary_geom.clone(), None)
            };

            canvas::set_brush(&brush, shell_bg);
            unsafe { frame.target.FillGeometry(&unified_geom, &brush, None) };

            if let (Some(badge), Some(badge_geom)) = (split_badge, split_geom.as_ref()) {
                let (badge_bg, badge_rim, split_text_override) =
                    if let Some(primary) = split_source.primary() {
                        agent_shell_colors(primary.state, follow_bg)
                    } else {
                        (ISLAND_BG, ISLAND_RIM, None)
                    };
                let sep_t = params.split_sep.clamp(0.0, 1.0);
                let fill_alpha = sep_t * (1.0 - t * 2.5).clamp(0.0, 1.0);
                if follow_bg && fill_alpha > 0.01 {
                    let layer_params = D2D1_LAYER_PARAMETERS {
                        contentBounds: canvas::rect_f(window),
                        geometricMask: std::mem::ManuallyDrop::new(Some(unified_geom.clone())),
                        maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                        maskTransform: Matrix3x2::identity(),
                        opacity: 1.0,
                        opacityBrush: std::mem::ManuallyDrop::new(None),
                        layerOptions: D2D1_LAYER_OPTIONS_NONE,
                    };
                    unsafe {
                        frame.target.PushLayer(&layer_params, Some(&frame.shell_layer));
                    }
                    canvas::set_brush(&brush, badge_bg.with_alpha(fill_alpha));
                    unsafe { frame.target.FillGeometry(badge_geom, &brush, None) };
                    unsafe { frame.target.PopLayer() };
                    let _ = std::mem::ManuallyDrop::into_inner(layer_params.geometricMask);
                    let _ = std::mem::ManuallyDrop::into_inner(layer_params.opacityBrush);
                }
                if params.hover == Some(IslandHit::AgentBadge) && sep_t > 0.35 {
                    let badge_r = badge.height() * 0.5;
                    canvas.fill_rounded(
                        badge,
                        badge_r,
                        Rgba::new(1.0, 1.0, 1.0, 0.12 * fill_alpha),
                    );
                }

                // Draw unified perimeter rim cleanly across merged metaball or separated droplets.
                let gap = badge.left - shell.right;
                if gap >= layout::BRIDGE_MAX_GAP * scale && follow_bg {
                    let rim_w = (1.0 * scale).max(1.0);
                    canvas::set_brush(&brush, shell_rim);
                    unsafe { frame.target.DrawGeometry(&primary_geom, &brush, rim_w, None) };
                    canvas::set_brush(&brush, badge_rim.with_alpha(badge_rim.a * fill_alpha));
                    unsafe { frame.target.DrawGeometry(badge_geom, &brush, rim_w, None) };
                } else {
                    canvas::set_brush(&brush, shell_rim);
                    unsafe {
                        frame
                            .target
                            .DrawGeometry(&unified_geom, &brush, (1.0 * scale).max(1.0), None);
                    }
                }

                let chip_alpha = layout::smoothstep(0.32, 0.92, sep_t) * (1.0 - t * 2.5).clamp(0.0, 1.0);
                if chip_alpha > 0.01 && !split_chips.is_empty() {
                    let clip_params = D2D1_LAYER_PARAMETERS {
                        contentBounds: canvas::rect_f(badge),
                        geometricMask: std::mem::ManuallyDrop::new(Some(badge_geom.clone())),
                        maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                        maskTransform: Matrix3x2::identity(),
                        opacity: 1.0,
                        opacityBrush: std::mem::ManuallyDrop::new(None),
                        layerOptions: D2D1_LAYER_OPTIONS_NONE,
                    };
                    unsafe {
                        frame.target.PushLayer(&clip_params, Some(&frame.shell_layer));
                    }
                    let chip_res = draw_agent_chip_strip(
                        &canvas,
                        &self.d2d,
                        &frame.cover_layer,
                        &self.text,
                        &agent_chip_fmt,
                        &chip_count_fmt,
                        badge,
                        &split_chips,
                        &split_chip_specs,
                        &split_chip_bitmaps,
                        &metrics,
                        chip_alpha,
                        ent.content_reveal,
                        split_text_override,
                    );
                    unsafe { frame.target.PopLayer() };
                    let _ = std::mem::ManuallyDrop::into_inner(clip_params.geometricMask);
                    let _ = std::mem::ManuallyDrop::into_inner(clip_params.opacityBrush);
                    chip_res?;
                }
            } else {
                canvas::set_brush(&brush, shell_rim);
                unsafe {
                    frame
                        .target
                        .DrawGeometry(&unified_geom, &brush, (1.0 * scale).max(1.0), None);
                }
            }

            // Clip all interior layers to the primary shell while morphing.
            let mask_d2d = primary_geom;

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

                let mut cover_res = Ok(());
                if presentation == IslandPresentation::AgentBanner {
                    if !chips.is_empty() {
                        cover_res = draw_agent_chip_strip(
                            &canvas,
                            &self.d2d,
                            &frame.cover_layer,
                            &self.text,
                            &agent_chip_fmt,
                            &chip_count_fmt,
                            shell,
                            &chips,
                            &chip_specs,
                            &chip_bitmaps,
                            &metrics,
                            1.0,
                            ent.content_reveal,
                            banner_text_override,
                        );
                    }
                } else {
                    cover_res = draw_cover_art(
                        &canvas,
                        &self.d2d,
                        &frame.cover_layer,
                        &brush,
                        artwork.as_ref(),
                        collapsed.cover,
                        collapsed.cover_radius,
                        grad.0,
                    );

                    let reveal = ent.content_reveal.clamp(0.0, 1.0);
                    let text_alpha = layout::smoothstep(0.0, 0.72, reveal);
                    let slide_x = -(1.0 - layout::ease_out_cubic(reveal)) * 7.0 * scale;
                    let text_slot = Rect::new(
                        collapsed.slot.left + slide_x,
                        collapsed.slot.top,
                        collapsed.slot.right + slide_x,
                        collapsed.slot.bottom,
                    );
                    if state.lyric_width_preview {
                        if text_alpha > 0.01 {
                            let preview_r = (text_slot.height() * 0.35).min(6.0 * scale);
                            canvas.fill_rounded(
                                text_slot,
                                preview_r,
                                grad.0.with_alpha(0.32 * text_alpha),
                            );
                        }
                    } else if !pill_text.is_empty()
                        && text_slot.width() > 2.0
                        && text_alpha > 0.01
                    {
                        let off = self.text.vertical_correction(&pill_fmt);
                        let text_box = Rect::new(
                            text_slot.left,
                            text_slot.top - 4.0 * scale,
                            text_slot.right,
                            text_slot.bottom + 4.0 * scale,
                        );
                        canvas.text_gradient(
                            &pill_text,
                            &pill_fmt,
                            text_box,
                            grad.0.with_alpha(grad.0.a * text_alpha),
                            grad.1.with_alpha(grad.1.a * text_alpha),
                            off,
                        );
                    }

                    let spec_alpha = layout::smoothstep(0.18, 0.92, reveal);
                    if show_pill_spectrum
                        && collapsed.spectrum.width() >= 2.0
                        && spec_alpha > 0.01
                    {
                        let spec_scale = 0.25 + 0.75 * layout::ease_out_cubic(spec_alpha);
                        let anim_bars: Vec<f32> = params
                            .spectrum_bars
                            .iter()
                            .map(|&v| v * spec_scale)
                            .collect();
                        draw_spectrum_gradient(
                            &frame.target,
                            &brush,
                            collapsed.spectrum,
                            &anim_bars,
                            grad.0.with_alpha(grad.0.a * spec_alpha),
                            grad.1.with_alpha(grad.1.a * spec_alpha),
                            &metrics,
                            state.config.media.spectrum_style,
                        );
                    }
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

            let mut cover_res = Ok(());
            if has_media {
                cover_res = draw_cover_art(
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
                if show_card_spectrum && expanded.spectrum.width() >= 2.0 {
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

                // Transport controls row.
                draw_expanded_controls(
                    &canvas,
                    &brush,
                    &glyphs,
                    state,
                    &expanded,
                    params.hover,
                    card_glyph_scale,
                );

                if agent_count > 0 {
                    let div_y = shell.top + (layout::CARD_HEIGHT - 8.0) * scale;
                    canvas.fill_rounded(
                        Rect::new(
                            shell.left + layout::CARD_PAD * scale,
                            div_y,
                            shell.right - layout::CARD_PAD * scale,
                            div_y + (1.0 * scale).max(1.0),
                        ),
                        0.5,
                        Rgba::new(1.0, 1.0, 1.0, 0.08),
                    );
                }
            } else if agent_count > 0 {
                let hdr = layout::solo_agent_header_rect(shell, &metrics);
                let title_rect = Rect::new(
                    hdr.left,
                    hdr.top,
                    (hdr.right - 90.0 * scale).max(hdr.left),
                    hdr.bottom,
                );
                let hdr_off = self.text.vertical_correction(&solo_hdr_fmt);
                canvas.text(
                    "AI Agent 状态",
                    &solo_hdr_fmt,
                    title_rect,
                    Rgba::new(1.0, 1.0, 1.0, 0.94),
                    hdr_off,
                );
                let hint_off = self.text.vertical_correction(&solo_hint_fmt);
                canvas.text(
                    "点击跳转窗口",
                    &solo_hint_fmt,
                    hdr,
                    Rgba::new(1.0, 1.0, 1.0, 0.45),
                    hint_off,
                );
            }

            if agent_count > 0 {
                let rows = layout::agent_rows_in_card(shell, has_media, agent_count, &metrics);
                draw_agent_rows(
                    &canvas,
                    &self.d2d,
                    &frame.cover_layer,
                    &self.text,
                    &agent_title_fmt,
                    &agent_tag_fmt,
                    &state.agents.tasks,
                    &agent_bitmaps,
                    &rows,
                    params.hover,
                    scale,
                );
            }

            unsafe { frame.target.PopLayer() };
            let _ = std::mem::ManuallyDrop::into_inner(layer_params.geometricMask);
            let _ = std::mem::ManuallyDrop::into_inner(layer_params.opacityBrush);
            cover_res?;
        }
        Ok(())
        })();

        if let Some(lp) = ent_layer_params {
            unsafe { frame.target.PopLayer() };
            let _ = std::mem::ManuallyDrop::into_inner(lp.geometricMask);
            let _ = std::mem::ManuallyDrop::into_inner(lp.opacityBrush);
        }
        if has_ent_transform {
            unsafe { frame.target.SetTransform(&Matrix3x2::identity()) };
        }

        canvas.end()?;
        draw_res?;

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
        let enter_layer = unsafe { target.CreateLayer(None)? };
        let shell_layer = unsafe { target.CreateLayer(None)? };
        let cover_layer = unsafe { target.CreateLayer(None)? };
        self.frame = Some(Frame {
            width,
            height,
            bitmap,
            target,
            enter_layer,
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

fn agent_accent_color(task: &AgentTask) -> Rgba {
    match task.state {
        AgentWorkState::WaitingApproval => Rgba::new(0.96, 0.62, 0.04, 1.0),
        AgentWorkState::Completed => Rgba::new(0.13, 0.77, 0.37, 1.0),
        AgentWorkState::Stopped => Rgba::new(0.60, 0.66, 0.75, 1.0),
        AgentWorkState::Error => Rgba::new(0.94, 0.27, 0.27, 1.0),
        AgentWorkState::Working => match task.source {
            AgentSource::Antigravity => Rgba::new(0.38, 0.65, 0.98, 1.0),
            AgentSource::Dsh => Rgba::new(0.30, 0.72, 1.00, 1.0),
            AgentSource::ChatGpt => Rgba::new(0.06, 0.73, 0.51, 1.0),
            AgentSource::Codex => Rgba::new(0.22, 0.80, 0.62, 1.0),
            AgentSource::Claude => Rgba::new(0.85, 0.47, 0.34, 1.0),
            AgentSource::Cursor => Rgba::new(0.65, 0.55, 0.98, 1.0),
            AgentSource::Custom => Rgba::new(0.62, 0.68, 0.76, 1.0),
        },
    }
}

fn agent_shell_colors(state: AgentWorkState, follow_state: bool) -> (Rgba, Rgba, Option<Rgba>) {
    if !follow_state {
        return (ISLAND_BG, ISLAND_RIM, None);
    }
    match state {
        AgentWorkState::Working => (
            Rgba::new(0.05, 0.14, 0.28, 1.0),
            Rgba::new(0.38, 0.65, 0.98, 0.50),
            Some(Rgba::new(0.92, 0.96, 1.0, 1.0)),
        ),
        AgentWorkState::WaitingApproval => (
            Rgba::new(0.24, 0.15, 0.03, 1.0),
            Rgba::new(0.96, 0.62, 0.04, 0.55),
            Some(Rgba::new(1.0, 0.95, 0.80, 1.0)),
        ),
        AgentWorkState::Completed => (
            Rgba::new(0.04, 0.20, 0.12, 1.0),
            Rgba::new(0.13, 0.77, 0.37, 0.52),
            Some(Rgba::new(0.86, 0.99, 0.92, 1.0)),
        ),
        AgentWorkState::Stopped => (
            Rgba::new(0.14, 0.16, 0.21, 1.0),
            Rgba::new(0.60, 0.66, 0.75, 0.45),
            Some(Rgba::new(0.90, 0.93, 0.97, 1.0)),
        ),
        AgentWorkState::Error => (
            Rgba::new(0.25, 0.05, 0.07, 1.0),
            Rgba::new(0.94, 0.27, 0.27, 0.55),
            Some(Rgba::new(1.0, 0.89, 0.89, 1.0)),
        ),
    }
}

fn agent_gradient(accent: Rgba) -> (Rgba, Rgba) {
    let highlight = Rgba::new(
        accent.r + (1.0 - accent.r) * 0.42,
        accent.g + (1.0 - accent.g) * 0.42,
        accent.b + (1.0 - accent.b) * 0.42,
        accent.a,
    );
    (accent, highlight)
}

fn combine_union(d2d: &ID2D1Factory, parts: &[ID2D1Geometry]) -> Result<ID2D1Geometry> {
    let mut acc = parts[0].clone();
    for next in &parts[1..] {
        let path = unsafe { d2d.CreatePathGeometry()? };
        let sink = unsafe { path.Open()? };
        let simplified: ID2D1SimplifiedGeometrySink = sink.cast()?;
        unsafe {
            acc.CombineWithGeometry(next, D2D1_COMBINE_MODE_UNION, None, 0.25, &simplified)?;
            sink.Close()?;
        }
        acc = path.cast()?;
    }
    Ok(acc)
}

fn build_liquid_bridge(
    d2d: &ID2D1Factory,
    shell: Rect,
    shell_r: f32,
    badge: Rect,
    badge_r: f32,
    scale: f32,
) -> Result<Option<ID2D1Geometry>> {
    let r = shell_r.min(badge_r).max(2.0);
    let cx_a = shell.right - r;
    let cx_b = badge.left + r;
    let cy = badge.center_y();
    let dx = cx_b - cx_a;
    if dx <= 1.0 {
        return Ok(None);
    }
    let gap = badge.left - shell.right;
    if gap <= -r * 0.85 || gap >= layout::BRIDGE_MAX_GAP * scale {
        return Ok(None);
    }
    let span = ((layout::BRIDGE_MAX_GAP * scale) + 0.85 * r).max(1.0);
    let u = ((gap + 0.85 * r) / span).clamp(0.0, 1.0);
    let waist_half = r * (0.96 - 0.82 * u * u.sqrt()).clamp(0.12, 0.98);
    let mx = 0.5 * (cx_a + cx_b);
    let half_dx = 0.5 * dx;

    let path = unsafe { d2d.CreatePathGeometry()? };
    let sink = unsafe { path.Open()? };
    unsafe {
        sink.BeginFigure(Vector2 { X: cx_a, Y: cy - r }, D2D1_FIGURE_BEGIN_FILLED);
        sink.AddBezier(&D2D1_BEZIER_SEGMENT {
            point1: Vector2 {
                X: cx_a + half_dx * 0.42,
                Y: cy - r,
            },
            point2: Vector2 {
                X: mx - half_dx * 0.34,
                Y: cy - waist_half,
            },
            point3: Vector2 {
                X: mx,
                Y: cy - waist_half,
            },
        });
        sink.AddBezier(&D2D1_BEZIER_SEGMENT {
            point1: Vector2 {
                X: mx + half_dx * 0.34,
                Y: cy - waist_half,
            },
            point2: Vector2 {
                X: cx_b - half_dx * 0.42,
                Y: cy - r,
            },
            point3: Vector2 {
                X: cx_b,
                Y: cy - r,
            },
        });
        sink.AddLine(Vector2 { X: cx_b, Y: cy + r });
        sink.AddBezier(&D2D1_BEZIER_SEGMENT {
            point1: Vector2 {
                X: cx_b - half_dx * 0.42,
                Y: cy + r,
            },
            point2: Vector2 {
                X: mx + half_dx * 0.34,
                Y: cy + waist_half,
            },
            point3: Vector2 {
                X: mx,
                Y: cy + waist_half,
            },
        });
        sink.AddBezier(&D2D1_BEZIER_SEGMENT {
            point1: Vector2 {
                X: mx - half_dx * 0.34,
                Y: cy + waist_half,
            },
            point2: Vector2 {
                X: cx_a + half_dx * 0.42,
                Y: cy + r,
            },
            point3: Vector2 {
                X: cx_a,
                Y: cy + r,
            },
        });
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
        sink.Close()?;
    }
    Ok(Some(path.cast()?))
}

#[allow(clippy::too_many_arguments)]
fn draw_agent_chip_strip(
    canvas: &Canvas<'_>,
    d2d: &ID2D1Factory,
    layer: &ID2D1Layer,
    text: &TextEngine,
    chip_fmt: &IDWriteTextFormat,
    count_fmt: &IDWriteTextFormat,
    capsule: Rect,
    chips: &[AgentChip<'_>],
    specs: &[layout::AgentChipSpec],
    bitmaps: &[Option<ID2D1Bitmap>],
    metrics: &Metrics,
    alpha: f32,
    content_reveal: f32,
    text_override: Option<Rgba>,
) -> Result<()> {
    if chips.is_empty() {
        return Ok(());
    }
    let scale = metrics.scale;
    let reveal = content_reveal.clamp(0.0, 1.0);
    let slots = layout::collapsed_agent_chips_layout(capsule, specs, metrics);
    let chip_off = text.vertical_correction(chip_fmt);
    let count_off = text.vertical_correction(count_fmt);
    let slide_x = -(1.0 - layout::ease_out_cubic(reveal)) * 7.0 * scale;
    for (i, (chip, slot)) in chips.iter().zip(slots.iter()).enumerate() {
        let chip_item_reveal = if i == 0 {
            1.0
        } else {
            let start = 0.20 + 0.14 * (i as f32 - 1.0);
            layout::smoothstep(start, (start + 0.56).min(1.0), reveal)
        };
        let icon_alpha = alpha * chip_item_reveal;
        if icon_alpha <= 0.01 {
            continue;
        }
        if i > 0 {
            let sep_x = slot.icon.left + slide_x - layout::CHIP_SEP_GAP * scale * 0.5;
            let div_h = 12.0 * scale;
            canvas.fill_rounded(
                Rect::new(
                    sep_x,
                    capsule.center_y() - div_h * 0.5,
                    sep_x + (1.0 * scale).max(1.0),
                    capsule.center_y() + div_h * 0.5,
                ),
                0.5,
                Rgba::new(1.0, 1.0, 1.0, 0.16 * icon_alpha),
            );
        }
        let icon_rect = if i == 0 {
            slot.icon
        } else {
            Rect::new(
                slot.icon.left + slide_x,
                slot.icon.top,
                slot.icon.right + slide_x,
                slot.icon.bottom,
            )
        };
        draw_agent_app_icon(
            canvas,
            d2d,
            layer,
            icon_rect,
            bitmaps.get(i).and_then(|o| o.as_ref()),
            chip.task,
            scale,
            icon_alpha,
        )?;

        let text_alpha = if i == 0 {
            alpha * layout::smoothstep(0.0, 0.72, reveal)
        } else {
            icon_alpha
        };
        if text_alpha > 0.01 {
            let text_rect = Rect::new(
                slot.text.left + slide_x,
                slot.text.top,
                slot.text.right + slide_x,
                slot.text.bottom,
            );
            let fitted = text.fit(&chip.label, chip_fmt, text_rect.width());
            let (a0, a1) = match text_override {
                Some(c) => (
                    c.with_alpha(c.a * text_alpha),
                    c.with_alpha(c.a * text_alpha),
                ),
                None => {
                    let (s0, s1) = agent_gradient(agent_accent_color(chip.task));
                    (
                        s0.with_alpha(s0.a * text_alpha),
                        s1.with_alpha(s1.a * text_alpha),
                    )
                }
            };
            let tbox = Rect::new(
                text_rect.left,
                text_rect.top - 3.0 * scale,
                text_rect.right,
                text_rect.bottom + 3.0 * scale,
            );
            canvas.text_gradient(&fitted, chip_fmt, tbox, a0, a1, chip_off);

            if let Some(badge_rect) = slot.count_badge {
                let badge_alpha = alpha * layout::smoothstep(0.24, 0.88, reveal);
                if badge_alpha > 0.01 {
                    let br = Rect::new(
                        badge_rect.left + slide_x,
                        badge_rect.top,
                        badge_rect.right + slide_x,
                        badge_rect.bottom,
                    );
                    let count_str = chip.count.to_string();
                    let badge_r = (br.height() * 0.34).min(br.width() * 0.45);
                    let (badge_bg, badge_fg) = match text_override {
                        Some(fg) => (
                            Rgba::new(1.0, 1.0, 1.0, 0.20 * badge_alpha),
                            fg.with_alpha(fg.a * badge_alpha),
                        ),
                        None => {
                            let accent = agent_accent_color(chip.task);
                            let fg = Rgba::new(
                                accent.r + (1.0 - accent.r) * 0.65,
                                accent.g + (1.0 - accent.g) * 0.65,
                                accent.b + (1.0 - accent.b) * 0.65,
                                badge_alpha,
                            );
                            (accent.with_alpha(0.28 * badge_alpha), fg)
                        }
                    };
                    canvas.fill_rounded(br, badge_r, badge_bg);
                    canvas.text(&count_str, count_fmt, br, badge_fg, count_off);
                }
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn draw_agent_app_icon(
    canvas: &Canvas<'_>,
    d2d: &ID2D1Factory,
    layer: &ID2D1Layer,
    rect: Rect,
    bitmap: Option<&ID2D1Bitmap>,
    task: &AgentTask,
    scale: f32,
    alpha: f32,
) -> Result<()> {
    let accent = agent_accent_color(task);
    let d = rect.width().min(rect.height());
    // Use the same generous rounded-square mask ratio as collapsed album artwork
    // (< 0.50 circle) so app icons clear the capsule perimeter cleanly.
    let radius = d * layout::PILL_COVER_RADIUS_RATIO;

    if let Some(bmp) = bitmap {
        canvas.image_rounded(d2d, layer, bmp, rect, radius, rect)?;
    } else {
        canvas.fill_rounded(rect, radius, accent.with_alpha(0.28 * alpha));
    }

    if task.state == AgentWorkState::WaitingApproval {
        let dot_r = (2.4 * scale).max(1.8);
        let dx = rect.right - dot_r * 0.7;
        let dy = rect.top + dot_r * 0.7;
        canvas.fill_rounded(
            Rect::new(dx - dot_r, dy - dot_r, dx + dot_r, dy + dot_r),
            dot_r,
            Rgba::new(0.98, 0.72, 0.12, alpha),
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn draw_agent_rows(
    canvas: &Canvas<'_>,
    d2d: &ID2D1Factory,
    layer: &ID2D1Layer,
    text: &TextEngine,
    title_fmt: &IDWriteTextFormat,
    tag_fmt: &IDWriteTextFormat,
    tasks: &[AgentTask],
    bitmaps: &[Option<ID2D1Bitmap>],
    rows: &[Rect],
    hover: Option<IslandHit>,
    scale: f32,
) {
    let title_off = text.vertical_correction(title_fmt);
    let tag_off = text.vertical_correction(tag_fmt);
    for (idx, (row, task)) in rows.iter().zip(tasks.iter()).enumerate() {
        let hovered = hover == Some(IslandHit::AgentItem(idx));
        let row_bg = if hovered {
            Rgba::new(1.0, 1.0, 1.0, 0.14)
        } else {
            Rgba::new(1.0, 1.0, 1.0, 0.06)
        };
        let r = (9.0 * scale).min(row.height() * 0.45);
        canvas.fill_rounded(*row, r, row_bg);

        let accent = agent_accent_color(task);
        let orb_d = 18.0 * scale;
        let orb = Rect::new(
            row.left + 7.0 * scale,
            row.center_y() - orb_d * 0.5,
            row.left + 7.0 * scale + orb_d,
            row.center_y() + orb_d * 0.5,
        );
        let _ = draw_agent_app_icon(
            canvas,
            d2d,
            layer,
            orb,
            bitmaps.get(idx).and_then(|o| o.as_ref()),
            task,
            scale,
            1.0,
        );

        let tag_label = agent_state_tag(task.state);
        let tag_w = (46.0 * scale).min(row.width() * 0.28);
        let tag_h = 20.0 * scale;
        let tag_rect = Rect::new(
            (row.right - 8.0 * scale - tag_w).max(orb.right + 6.0 * scale),
            row.center_y() - tag_h * 0.5,
            row.right - 8.0 * scale,
            row.center_y() + tag_h * 0.5,
        );
        canvas.fill_rounded(tag_rect, tag_h * 0.5, accent.with_alpha(0.22));
        canvas.text(tag_label, tag_fmt, tag_rect, accent, tag_off);

        let text_left = orb.right + 7.0 * scale;
        let text_right = (tag_rect.left - 8.0 * scale).max(text_left);
        if text_right > text_left + 4.0 {
            let label = if task.label.trim().is_empty() {
                task.source.display_name()
            } else {
                task.label.trim()
            };
            let title = task.title.trim();
            let raw = if title.is_empty() || title.eq_ignore_ascii_case(label) {
                label.to_string()
            } else {
                format!("{label} · {title}")
            };
            let fitted = text.fit(&raw, title_fmt, text_right - text_left);
            canvas.text(
                &fitted,
                title_fmt,
                Rect::new(text_left, row.top, text_right, row.bottom),
                Rgba::new(1.0, 1.0, 1.0, 0.94),
                title_off,
            );
        }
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
        cfg.island.enabled = true;
        cfg.island.show_media = true;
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
                    split_width: 0.0,
                    split_sep: 1.0,
                    split_agents: None,
                    expand_t: 0.0,
                    position_ms: 0,
                    hover: None,
                    pulse: 0.5,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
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
        cfg.island.enabled = true;
        cfg.island.show_media = true;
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
        cfg.island.enabled = true;
        cfg.island.show_media = true;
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
                        split_width: 0.0,
                        split_sep: 1.0,
                        split_agents: None,
                        expand_t,
                        position_ms: 42_000,
                        hover: None,
                        pulse: 0.5,
                        dragging_seek: false,
                        entrance: IslandEntrance::SETTLED,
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

    #[test]
    fn agent_banner_and_split_badge_render_on_pure_black_capsules() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let mut cfg = beautify_core::Config::default();
        cfg.island.enabled = true;
        cfg.island.show_media = true;
        cfg.island.agent_enabled = true;
        cfg.media.enabled = true;

        let mut state = WidgetState::new(cfg.clone());
        state.agents = Arc::new(beautify_core::model::AgentSnapshot {
            tasks: vec![AgentTask {
                id: "antigravity:s1".into(),
                source: AgentSource::Antigravity,
                label: "Antigravity".into(),
                title: "winbeautify".into(),
                detail: String::new(),
                state: AgentWorkState::Working,
                updated_at_ms: 1000,
                hwnd_raw: 0,
                pid: 0,
            }],
        });

        let metrics = layout::island_metrics(&cfg, 96);
        let size = layout::window_size(&cfg, &metrics);
        let mut painter = IslandPainter::new().expect("painter init");

        // Case 1: Agent-only (no media) collapsed pill & expanded card.
        assert_eq!(state.island_presentation(), IslandPresentation::AgentBanner);
        for expand_t in [0.0f32, 1.0f32] {
            painter
                .render(
                    &IslandDrawParams {
                        state: &state,
                        spectrum_bars: &[0.0; crate::layout::SPECTRUM_BARS],
                        size,
                        dpi: 96,
                        pill_width: 190.0,
                        split_width: 0.0,
                        split_sep: 1.0,
                        split_agents: None,
                        expand_t,
                        position_ms: 0,
                        pulse: 0.7,
                        hover: None,
                        dragging_seek: false,
                        entrance: IslandEntrance::SETTLED,
                    },
                    |pixels, stride| {
                        let any_lit = (0..size.1 as usize).any(|y| {
                            (0..size.0 as usize).any(|x| {
                                let i = y * stride + x * 4;
                                pixels[i + 3] > 200
                            })
                        });
                        assert!(any_lit);
                        Ok(())
                    },
                )
                .expect("agent-only render ok");
        }

        // Case 2: Media + Working Agent -> dual-island split badge.
        state.media = Arc::new(MediaSnapshot {
            has_session: true,
            title: "夜航西飞".into(),
            artist: "WinBeautify".into(),
            status: PlaybackStatus::Playing,
            ..Default::default()
        });
        assert_eq!(
            state.island_presentation(),
            IslandPresentation::MediaWithAgentSplit
        );
        let card_h = layout::expanded_card_height(true, 1, &metrics);
        let win = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
        let split_specs = [layout::AgentChipSpec {
            text_w: 42.0 * metrics.scale,
            count_w: 0.0,
        }];
        let split_w = layout::collapsed_agent_chips_width(&split_specs, &metrics);
        let (_, _, badge) =
            layout::morphed_shell_with_split(win, 200.0, split_w, 0.0, card_h, &metrics);
        let badge = badge.expect("badge present");

        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.5; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: 200.0,
                    split_width: split_w,
                    split_sep: 1.0,
                    split_agents: None,
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.8,
                    hover: Some(IslandHit::AgentBadge),
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    // Center of detached badge should contain opaque pixels from the capsule/icon.
                    let cx = badge.center_x().round() as usize;
                    let cy = badge.center_y().round() as usize;
                    let i = cy * stride + cx * 4;
                    assert_eq!(pixels[i + 3], 255);
                    Ok(())
                },
            )
            .expect("split render ok");
    }

    #[test]
    fn agent_background_follows_state_only_for_agent_capsules_leaving_media_black() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let mut cfg = beautify_core::Config::default();
        cfg.island.enabled = true;
        cfg.island.show_media = true;
        cfg.island.agent_enabled = true;
        cfg.island.agent_bg_follow_state = true;
        cfg.media.enabled = true;

        let mut state = WidgetState::new(cfg.clone());
        state.agents = Arc::new(beautify_core::model::AgentSnapshot {
            tasks: vec![AgentTask {
                id: "dsh:s1".into(),
                source: AgentSource::Dsh,
                label: "dsh".into(),
                title: "Repo".into(),
                detail: String::new(),
                state: AgentWorkState::Completed,
                updated_at_ms: 1000,
                hwnd_raw: 0,
                pid: 0,
            }],
        });

        let metrics = layout::island_metrics(&cfg, 96);
        let size = layout::window_size(&cfg, &metrics);
        let mut painter = IslandPainter::new().expect("painter init");

        // 1. Standalone AgentBanner follows Completed emerald background tint.
        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.0; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: 190.0,
                    split_width: 0.0,
                    split_sep: 1.0,
                    split_agents: None,
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    let x = size.0 as usize / 2;
                    let y = 7;
                    let i = y * stride + x * 4;
                    assert!(
                        pixels[i + 1] > pixels[i + 2] && pixels[i + 1] > 30,
                        "Completed agent banner bg must tint emerald green when agent_bg_follow_state=true"
                    );
                    Ok(())
                },
            )
            .expect("follow-state agent banner ok");

        // 2. Media + Working split keeps main media island pure #000000 black while
        //    detached right Agent split capsule tints blue!
        state.media = Arc::new(MediaSnapshot {
            has_session: true,
            title: "夜航西飞".into(),
            artist: "WinBeautify".into(),
            status: PlaybackStatus::Playing,
            ..Default::default()
        });
        Arc::make_mut(&mut state.agents).tasks[0].state = AgentWorkState::Working;

        let win = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
        let split_specs = [layout::AgentChipSpec {
            text_w: 42.0 * metrics.scale,
            count_w: 0.0,
        }];
        let split_w = layout::collapsed_agent_chips_width(&split_specs, &metrics);
        let card_h = layout::expanded_card_height(true, 1, &metrics);
        let (media_shell, _, badge) =
            layout::morphed_shell_with_split(win, 200.0, split_w, 0.0, card_h, &metrics);
        let badge = badge.expect("split badge present");

        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.4; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: 200.0,
                    split_width: split_w,
                    split_sep: 1.0,
                    split_agents: None,
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    // Main media capsule top edge must remain pure #000000 opaque black!
                    let mx = media_shell.center_x().round() as usize;
                    let my = (media_shell.top + 3.0).round() as usize;
                    let mi = my * stride + mx * 4;
                    assert_eq!((pixels[mi], pixels[mi + 1], pixels[mi + 2], pixels[mi + 3]), (0, 0, 0, 255));

                    // Right split agent capsule top edge must follow Working blue tint!
                    let ax = badge.center_x().round() as usize;
                    let ay = (badge.top + 3.0).round() as usize;
                    let ai = ay * stride + ax * 4;
                    assert!(
                        pixels[ai] > pixels[ai + 2] && pixels[ai] > 35,
                        "split agent badge bg must follow Working blue tint (BGRA={:?})",
                        &pixels[ai..ai + 4]
                    );
                    Ok(())
                },
            )
            .expect("media pure black + agent tinted split ok");
    }

    #[test]
    fn island_lyrics_center_horizontally_in_collapsed_and_expanded_states() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let mut cfg = beautify_core::Config::default();
        cfg.media.enabled = true;
        cfg.island.enabled = true;
        cfg.island.show_media = true;

        let mut state = WidgetState::new(cfg.clone());
        state.media = Arc::new(MediaSnapshot {
            has_session: true,
            title: "晴天".into(),
            artist: "周杰伦".into(),
            status: PlaybackStatus::Playing,
            artwork: Some(tiny_artwork_bmp()),
            ..Default::default()
        });
        state.lyrics = Arc::new(beautify_core::model::Lyrics {
            lines: vec![beautify_core::model::LyricLine {
                time_ms: 0,
                text: "晴天".into(),
            }],
            source: "qq".into(),
        });
        state.lyric_index = Some(0);

        let metrics = layout::island_metrics(&cfg, 96);
        let size = layout::window_size(&cfg, &metrics);
        let win = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
        let mut painter = IslandPainter::new().expect("painter init");

        // 1. Collapsed pill short lyric centered inside slot.
        let pill_w = 220.0;
        let (pill_shell, _) = layout::morphed_shell(win, pill_w, 0.0, &metrics);
        let col = layout::collapsed_layout(pill_shell, true, &metrics);
        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.0; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: pill_w,
                    split_width: 0.0,
                    split_sep: 1.0,
                    split_agents: None,
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    let (mut min_x, mut max_x) = (usize::MAX, 0usize);
                    for y in (col.slot.top.ceil() as usize)..=(col.slot.bottom.floor() as usize) {
                        for x in (col.slot.left.ceil() as usize)..(col.slot.right.floor() as usize)
                        {
                            let i = y * stride + x * 4;
                            if pixels[i] > 40 || pixels[i + 1] > 40 || pixels[i + 2] > 40 {
                                min_x = min_x.min(x);
                                max_x = max_x.max(x);
                            }
                        }
                    }
                    assert!(min_x < max_x, "collapsed lyric should render inside slot");
                    let mid_x = (min_x + max_x) as f32 * 0.5;
                    assert!(
                        (mid_x - col.slot.center_x()).abs() <= 2.5,
                        "collapsed mid_x={mid_x} should center around slot.center_x={}",
                        col.slot.center_x()
                    );
                    Ok(())
                },
            )
            .expect("collapsed centered render ok");

        // 2. Expanded card line1 lyric centered inside line1 box.
        let (exp_shell, _) = layout::morphed_shell(win, pill_w, 1.0, &metrics);
        let exp = layout::expanded_layout(exp_shell, true, 0.0, &metrics);
        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.0; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: pill_w,
                    split_width: 0.0,
                    split_sep: 1.0,
                    split_agents: None,
                    expand_t: 1.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    let (mut min_x, mut max_x) = (usize::MAX, 0usize);
                    for y in (exp.line1.top.ceil() as usize)..=(exp.line1.bottom.floor() as usize) {
                        for x in
                            (exp.line1.left.ceil() as usize)..(exp.line1.right.floor() as usize)
                        {
                            let i = y * stride + x * 4;
                            if pixels[i] > 40 || pixels[i + 1] > 40 || pixels[i + 2] > 40 {
                                min_x = min_x.min(x);
                                max_x = max_x.max(x);
                            }
                        }
                    }
                    assert!(min_x < max_x, "expanded line1 lyric should render");
                    let mid_x = (min_x + max_x) as f32 * 0.5;
                    assert!(
                        (mid_x - exp.line1.center_x()).abs() <= 2.5,
                        "expanded line1 mid_x={mid_x} should center around line1.center_x={}",
                        exp.line1.center_x()
                    );
                    Ok(())
                },
            )
            .expect("expanded centered render ok");
    }

    #[test]
    fn multi_agent_chips_and_split_icons_render_distinctly() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let mut cfg = beautify_core::Config::default();
        cfg.island.enabled = true;
        cfg.island.show_media = true;
        cfg.island.agent_enabled = true;
        cfg.media.enabled = true;

        let mut state = WidgetState::new(cfg.clone());
        state.agents = Arc::new(beautify_core::model::AgentSnapshot {
            tasks: vec![
                AgentTask {
                    id: "antigravity:a1".into(),
                    source: AgentSource::Antigravity,
                    label: "Antigravity".into(),
                    title: "Project A".into(),
                    detail: String::new(),
                    state: AgentWorkState::Working,
                    updated_at_ms: 1000,
                    hwnd_raw: 0,
                    pid: 0,
                },
                AgentTask {
                    id: "dsh:d1".into(),
                    source: AgentSource::Dsh,
                    label: "dsh".into(),
                    title: "Repo B".into(),
                    detail: String::new(),
                    state: AgentWorkState::WaitingApproval,
                    updated_at_ms: 1001,
                    hwnd_raw: 0,
                    pid: 0,
                },
                AgentTask {
                    id: "claude:c1".into(),
                    source: AgentSource::Claude,
                    label: "Claude Code".into(),
                    title: "Repo C".into(),
                    detail: String::new(),
                    state: AgentWorkState::Completed,
                    updated_at_ms: 1002,
                    hwnd_raw: 0,
                    pid: 0,
                },
            ],
        });

        let metrics = layout::island_metrics(&cfg, 96);
        let size = layout::window_size(&cfg, &metrics);
        let mut painter = IslandPainter::new().expect("painter init");

        // 1. Multi-agent standalone chips render distinctly across 3 icon chips.
        let chips = state.island_agent_chips();
        assert_eq!(chips.len(), 3);
        let specs = painter.measure_chip_specs(&chips, &metrics);
        let pill_w = layout::collapsed_agent_chips_width(&specs, &metrics);
        let win = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
        let (shell, _) = layout::morphed_shell(win, pill_w, 0.0, &metrics);
        let chip_rects = layout::collapsed_agent_chips_layout(shell, &specs, &metrics);
        assert_eq!(chip_rects.len(), 3);

        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.0; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: pill_w,
                    split_width: 0.0,
                    split_sep: 1.0,
                    split_agents: None,
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.6,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    for slot in &chip_rects {
                        let any_icon_px = ((slot.icon.top.ceil() as usize)
                            ..(slot.icon.bottom.floor() as usize))
                            .any(|y| {
                                ((slot.icon.left.ceil() as usize)
                                    ..(slot.icon.right.floor() as usize))
                                    .any(|x| {
                                        let i = y * stride + x * 4;
                                        pixels[i] > 35 || pixels[i + 1] > 35 || pixels[i + 2] > 35
                                    })
                            });
                        let any_text_px = ((slot.text.top.ceil() as usize)
                            ..(slot.text.bottom.floor() as usize))
                            .any(|y| {
                                ((slot.text.left.ceil() as usize)
                                    ..(slot.text.right.floor() as usize))
                                    .any(|x| {
                                        let i = y * stride + x * 4;
                                        pixels[i] > 35 || pixels[i + 1] > 35 || pixels[i + 2] > 35
                                    })
                            });
                        assert!(any_icon_px, "every multi-agent chip icon must render colored pixels");
                        assert!(any_text_px, "every multi-agent chip must render status label pixels");
                    }
                    Ok(())
                },
            )
            .expect("multi-agent chip banner ok");

        // 2. Media + 3 working agents renders 3 real icons + status texts inside detached split capsule.
        state.media = Arc::new(MediaSnapshot {
            has_session: true,
            title: "夜航西飞".into(),
            artist: "WinBeautify".into(),
            status: PlaybackStatus::Playing,
            ..Default::default()
        });
        for t in &mut Arc::make_mut(&mut state.agents).tasks {
            t.state = AgentWorkState::Working;
        }
        let card_h = layout::expanded_card_height(true, 3, &metrics);
        let split_chips_data = state.island_agent_chips();
        let split_specs = painter.measure_chip_specs(&split_chips_data, &metrics);
        let split_w = layout::collapsed_agent_chips_width(&split_specs, &metrics);
        let (_, _, split_badge) =
            layout::morphed_shell_with_split(win, 200.0, split_w, 0.0, card_h, &metrics);
        let split_badge = split_badge.expect("split badge present");
        let split_chips = layout::collapsed_agent_chips_layout(split_badge, &split_specs, &metrics);
        assert_eq!(split_chips.len(), 3);

        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.4; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: 200.0,
                    split_width: split_w,
                    split_sep: 1.0,
                    split_agents: None,
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    for slot in &split_chips {
                        let any_icon_lit = ((slot.icon.top.ceil() as usize)..(slot.icon.bottom.floor() as usize))
                            .any(|y| {
                                ((slot.icon.left.ceil() as usize)..(slot.icon.right.floor() as usize)).any(|x| {
                                    let i = y * stride + x * 4;
                                    pixels[i] > 35 || pixels[i + 1] > 35 || pixels[i + 2] > 35
                                })
                            });
                        let any_text_lit = ((slot.text.top.ceil() as usize)..(slot.text.bottom.floor() as usize))
                            .any(|y| {
                                ((slot.text.left.ceil() as usize)..(slot.text.right.floor() as usize)).any(|x| {
                                    let i = y * stride + x * 4;
                                    pixels[i] > 35 || pixels[i + 1] > 35 || pixels[i + 2] > 35
                                })
                            });
                        assert!(any_icon_lit, "each split agent icon slot must draw real app icon");
                        assert!(any_text_lit, "each split agent chip must also draw status label");
                    }
                    Ok(())
                },
            )
            .expect("multi-agent split badge render ok");
    }

    #[test]
    fn agent_icons_render_without_outer_stroke_border() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let mut cfg = beautify_core::Config::default();
        cfg.island.enabled = true;
        cfg.island.show_media = false;
        cfg.island.agent_enabled = true;
        cfg.island.agent_bg_follow_state = false;

        let mut state = WidgetState::new(cfg.clone());
        state.agents = Arc::new(beautify_core::model::AgentSnapshot {
            tasks: vec![AgentTask {
                id: "chatgpt:c1".into(),
                source: AgentSource::ChatGpt,
                label: "ChatGPT".into(),
                title: "Ask".into(),
                detail: String::new(),
                state: AgentWorkState::Working,
                updated_at_ms: 1000,
                hwnd_raw: 0,
                pid: 0,
            }],
        });

        let metrics = layout::island_metrics(&cfg, 96);
        let size = layout::window_size(&cfg, &metrics);
        let mut painter = IslandPainter::new().expect("painter init");
        let win = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
        let pill_w = 180.0;
        let (shell, _) = layout::morphed_shell(win, pill_w, 0.0, &metrics);
        let collapsed = layout::collapsed_layout(shell, false, &metrics);

        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.0; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: pill_w,
                    split_width: 0.0,
                    split_sep: 1.0,
                    split_agents: None,
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 1.0,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    // Top-left perimeter of Codex/ChatGPT transparent icon must stay pure black
                    // (no colored accent border stroke), while icon pixels render cleanly.
                    let px = collapsed.cover.left.round() as usize;
                    let py = collapsed.cover.top.round() as usize;
                    let i = py * stride + px * 4;
                    assert!(
                        pixels[i] <= 5 && pixels[i + 1] <= 5 && pixels[i + 2] <= 5,
                        "expected borderless icon perimeter at ({px},{py}), got bgra={:?}",
                        &pixels[i..i + 4]
                    );
                    Ok(())
                },
            )
            .expect("borderless agent icon render ok");
    }

    #[test]
    fn solo_agent_collapsed_uses_compact_icon_and_state_only_and_expanded_header_has_no_icon() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let mut cfg = beautify_core::Config::default();
        cfg.island.enabled = true;
        cfg.island.show_media = false;
        cfg.island.agent_enabled = true;

        let mut state = WidgetState::new(cfg.clone());
        state.agents = Arc::new(beautify_core::model::AgentSnapshot {
            tasks: vec![AgentTask {
                id: "claude:c1".into(),
                source: AgentSource::Claude,
                label: "Claude Code".into(),
                title: "VeryLongRepositoryTitleThatShouldNotShowInCollapsedPill".into(),
                detail: String::new(),
                state: AgentWorkState::Working,
                updated_at_ms: 1000,
                hwnd_raw: 0,
                pid: 0,
            }],
        });

        let metrics = layout::island_metrics(&cfg, 96);
        let size = layout::window_size(&cfg, &metrics);
        let mut painter = IslandPainter::new().expect("painter init");
        let win = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);

        // 1. Collapsed single-agent capsule shows only [icon] + state text cleanly.
        let chips = state.island_agent_chips();
        assert_eq!(chips.len(), 1);
        assert_eq!(chips[0].label, "运行中");
        let specs = painter.measure_chip_specs(&chips, &metrics);
        let pill_w = layout::collapsed_agent_chips_width(&specs, &metrics);
        assert!(
            pill_w < 100.0 * metrics.scale,
            "single agent collapsed width should tightly hug icon + state text, got {pill_w}"
        );
        let (shell, _) = layout::morphed_shell(win, pill_w, 0.0, &metrics);
        let chip_rects = layout::collapsed_agent_chips_layout(shell, &specs, &metrics);
        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.0; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: pill_w,
                    split_width: 0.0,
                    split_sep: 1.0,
                    split_agents: None,
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    let slot = chip_rects[0];
                    assert!(slot.count_badge.is_none());
                    let any_icon_lit = ((slot.icon.top.ceil() as usize)..(slot.icon.bottom.floor() as usize))
                        .any(|y| {
                            ((slot.icon.left.ceil() as usize)..(slot.icon.right.floor() as usize)).any(|x| {
                                let i = y * stride + x * 4;
                                pixels[i] > 35 || pixels[i + 1] > 35 || pixels[i + 2] > 35
                            })
                        });
                    let any_text_lit = ((slot.text.top.ceil() as usize)..(slot.text.bottom.floor() as usize))
                        .any(|y| {
                            ((slot.text.left.ceil() as usize)..(slot.text.right.floor() as usize)).any(|x| {
                                let i = y * stride + x * 4;
                                pixels[i] > 35 || pixels[i + 1] > 35 || pixels[i + 2] > 35
                            })
                        });
                    assert!(any_icon_lit, "single collapsed agent must draw app icon");
                    assert!(any_text_lit, "single collapsed agent must draw state label");
                    Ok(())
                },
            )
            .expect("single collapsed agent render ok");

        // 2. Expanded top header row must not render icon next to "AI Agent 状态".
        let card_h = layout::expanded_card_height(false, 1, &metrics);
        let (exp_shell, _, _) =
            layout::morphed_shell_with_split(win, pill_w, 0.0, 1.0, card_h, &metrics);
        let hdr = layout::solo_agent_header_rect(exp_shell, &metrics);
        let rows = layout::agent_rows_in_card(exp_shell, false, 1, &metrics);

        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.0; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: pill_w,
                    split_width: 0.0,
                    split_sep: 1.0,
                    split_agents: None,
                    expand_t: 1.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    let any_orange_in_hdr = ((hdr.top.ceil() as usize)..(hdr.bottom.floor() as usize))
                        .any(|y| {
                            ((hdr.left.ceil() as usize)..(hdr.right.floor() as usize)).any(|x| {
                                let i = y * stride + x * 4;
                                u16::from(pixels[i + 2]) > u16::from(pixels[i]) + 30
                            })
                        });
                    assert!(
                        !any_orange_in_hdr,
                        "expanded agent header row must not render app icon next to title"
                    );

                    let row = rows[0];
                    let any_orange_in_row = ((row.top.ceil() as usize)..(row.bottom.floor() as usize))
                        .any(|y| {
                            ((row.left.ceil() as usize)..((row.left + 28.0).floor() as usize))
                                .any(|x| {
                                    let i = y * stride + x * 4;
                                    u16::from(pixels[i + 2]) > u16::from(pixels[i]) + 30
                                })
                        });
                    assert!(
                        any_orange_in_row,
                        "expanded task row below header should still render agent app icon"
                    );
                    Ok(())
                },
            )
            .expect("solo agent expanded render ok");
    }

    #[test]
    fn merged_same_state_tasks_draw_rounded_count_badge_and_distinct_states_stay_split() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let mut cfg = beautify_core::Config::default();
        cfg.island.enabled = true;
        cfg.island.show_media = false;
        cfg.island.agent_enabled = true;

        let mut state = WidgetState::new(cfg.clone());
        state.agents = Arc::new(beautify_core::model::AgentSnapshot {
            tasks: vec![
                AgentTask {
                    id: "agy:1".into(),
                    source: AgentSource::Antigravity,
                    label: "Antigravity".into(),
                    title: "Repo A".into(),
                    detail: String::new(),
                    state: AgentWorkState::Working,
                    updated_at_ms: 2000,
                    hwnd_raw: 0,
                    pid: 0,
                },
                AgentTask {
                    id: "agy:2".into(),
                    source: AgentSource::Antigravity,
                    label: "Antigravity".into(),
                    title: "Repo B".into(),
                    detail: String::new(),
                    state: AgentWorkState::Working,
                    updated_at_ms: 1900,
                    hwnd_raw: 0,
                    pid: 0,
                },
                AgentTask {
                    id: "agy:3".into(),
                    source: AgentSource::Antigravity,
                    label: "Antigravity".into(),
                    title: "Repo C".into(),
                    detail: String::new(),
                    state: AgentWorkState::Completed,
                    updated_at_ms: 1800,
                    hwnd_raw: 0,
                    pid: 0,
                },
            ],
        });

        let metrics = layout::island_metrics(&cfg, 96);
        let size = layout::window_size(&cfg, &metrics);
        let mut painter = IslandPainter::new().expect("painter init");
        let win = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);

        let chips = state.island_agent_chips();
        assert_eq!(chips.len(), 2);
        assert_eq!(chips[0].count, 2);
        assert_eq!(chips[1].count, 1);

        let specs = painter.measure_chip_specs(&chips, &metrics);
        let pill_w = layout::collapsed_agent_chips_width(&specs, &metrics);
        let (shell, _) = layout::morphed_shell(win, pill_w, 0.0, &metrics);
        let slots = layout::collapsed_agent_chips_layout(shell, &specs, &metrics);
        assert_eq!(slots.len(), 2);
        let badge0 = slots[0].count_badge.expect("merged group has count badge");
        assert!(slots[1].count_badge.is_none());

        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.0; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: pill_w,
                    split_width: 0.0,
                    split_sep: 1.0,
                    split_agents: None,
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    // Count badge rounded square interior must show tinted backdrop & bright digit pixels.
                    let cx = badge0.center_x().round() as usize;
                    let cy = badge0.center_y().round() as usize;
                    let ci = cy * stride + cx * 4;
                    assert!(
                        pixels[ci] > 20 || pixels[ci + 1] > 20 || pixels[ci + 2] > 20,
                        "count badge center should render tinted fill / digit pixels"
                    );
                    let any_bright_digit = ((badge0.top.ceil() as usize)..(badge0.bottom.floor() as usize))
                        .any(|y| {
                            ((badge0.left.ceil() as usize)..(badge0.right.floor() as usize)).any(|x| {
                                let i = y * stride + x * 4;
                                pixels[i] > 140 && pixels[i + 1] > 140 && pixels[i + 2] > 140
                            })
                        });
                    assert!(any_bright_digit, "count badge must draw crisp bright digit '2'");
                    Ok(())
                },
            )
            .expect("merged count badge render ok");
    }

    #[test]
    fn collapsed_cover_keeps_capsule_breathing_room_and_non_circular_squircle_mask() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let mut cfg = beautify_core::Config::default();
        cfg.media.enabled = true;
        cfg.island.enabled = true;
        cfg.island.show_media = true;

        let mut state = WidgetState::new(cfg.clone());
        state.media = Arc::new(MediaSnapshot {
            has_session: true,
            title: "Squircle".into(),
            artist: "Test".into(),
            status: PlaybackStatus::Playing,
            artwork: Some(tiny_artwork_bmp()),
            ..Default::default()
        });

        let metrics = layout::island_metrics(&cfg, 96);
        let size = layout::window_size(&cfg, &metrics);
        let win = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
        let pill_w = 180.0;
        let (shell, _) = layout::morphed_shell(win, pill_w, 0.0, &metrics);
        let col = layout::collapsed_layout(shell, true, &metrics);
        assert!(col.cover.left - shell.left >= 6.5 * metrics.scale);
        assert!(col.cover.top - shell.top >= 5.5 * metrics.scale);
        let r_ratio = col.cover_radius / col.cover.width();
        assert!((0.36..=0.45).contains(&r_ratio), "expected large rounded-square ratio, got {r_ratio}");

        let mut painter = IslandPainter::new().expect("painter init");
        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.0; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: pill_w,
                    split_width: 0.0,
                    split_sep: 1.0,
                    split_agents: None,
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    // Corner vertex masked out to black while center-top flat edge remains colored (not circular).
                    let cx_corner = col.cover.left.floor() as usize;
                    let cy_corner = col.cover.top.floor() as usize;
                    let ci = cy_corner * stride + cx_corner * 4;
                    assert!(
                        pixels[ci] < 15 && pixels[ci + 1] < 15 && pixels[ci + 2] < 15,
                        "rounded-square corner at ({cx_corner},{cy_corner}) should be clipped black, got bgra={:?}",
                        &pixels[ci..ci + 4]
                    );

                    let mx = col.cover.center_x().round() as usize;
                    let my = (col.cover.top + 1.0).round() as usize;
                    let mi = my * stride + mx * 4;
                    assert!(
                        pixels[mi] > 150,
                        "top flat edge must stay unclipped (B={}) so mask is rounded-square rather than circle",
                        pixels[mi]
                    );
                    Ok(())
                },
            )
            .expect("squircle cover mask render ok");
    }

    #[test]
    fn entrance_stage_one_shows_only_seed_icon_and_stage_two_stretches_content() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let mut cfg = beautify_core::Config::default();
        cfg.media.enabled = true;
        cfg.media.show_spectrum = true;
        cfg.island.enabled = true;
        cfg.island.show_media = true;

        let mut state = WidgetState::new(cfg.clone());
        state.media = Arc::new(MediaSnapshot {
            has_session: true,
            title: "晴天".into(),
            artist: "周杰伦".into(),
            status: PlaybackStatus::Playing,
            artwork: Some(tiny_artwork_bmp()),
            ..Default::default()
        });
        state.lyrics = Arc::new(beautify_core::model::Lyrics {
            lines: vec![beautify_core::model::LyricLine {
                time_ms: 0,
                text: "故事的小黄花从出生那年就飘着".into(),
            }],
            source: "qq".into(),
        });
        state.lyric_index = Some(0);

        let metrics = layout::island_metrics(&cfg, 96);
        let size = layout::window_size(&cfg, &metrics);
        let win = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
        let mut painter = IslandPainter::new().expect("painter init");

        // Stage 1: seed pill width shows cover only, zero text/spectrum revealed.
        let seed_w = layout::seed_pill_width(&metrics);
        let ef1 = layout::entrance_frame(0.05, &metrics);
        assert_eq!(ef1.content_reveal, 0.0);
        let (seed_shell, _) = layout::morphed_shell(win, seed_w, 0.0, &metrics);

        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.9; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: seed_w,
                    split_width: 0.0,
                    split_sep: 1.0,
                    split_agents: None,
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance {
                        scale: ef1.scale,
                        offset_y: ef1.offset_y,
                        shell_alpha: ef1.shell_alpha,
                        content_reveal: ef1.content_reveal,
                    },
                },
                |pixels, stride| {
                    // Outside seed capsule (where stretched text/spectrum will go) must stay transparent.
                    let rx = (seed_shell.right + 16.0).round() as usize;
                    let ry = seed_shell.center_y().round() as usize;
                    let ri = ry * stride + rx * 4;
                    assert_eq!(pixels[ri + 3], 0, "stage 1 must keep outer capsule space clear");

                    // Seed center must contain visible cover art pixels.
                    let cx = seed_shell.center_x().round() as usize;
                    let cy = seed_shell.center_y().round() as usize;
                    let ci = cy * stride + cx * 4;
                    assert!(pixels[ci + 3] > 20, "stage 1 seed cover must be visible");
                    Ok(())
                },
            )
            .expect("stage 1 entrance render ok");

        // Settled frame: full width shows both cover, lyric text, and spectrum.
        let full_w = 240.0;
        let (full_shell, _) = layout::morphed_shell(win, full_w, 0.0, &metrics);
        let col = layout::collapsed_layout(full_shell, true, &metrics);
        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.9; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: full_w,
                    split_width: 0.0,
                    split_sep: 1.0,
                    split_agents: None,
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    let any_spec_lit = ((col.spectrum.top.ceil() as usize)
                        ..(col.spectrum.bottom.floor() as usize))
                        .any(|y| {
                            ((col.spectrum.left.ceil() as usize)
                                ..(col.spectrum.right.floor() as usize))
                                .any(|x| {
                                    let i = y * stride + x * 4;
                                    pixels[i] > 20 || pixels[i + 1] > 20 || pixels[i + 2] > 20
                                })
                        });
                    assert!(any_spec_lit, "settled stretched pill must render spectrum");
                    Ok(())
                },
            )
            .expect("settled entrance render ok");
    }

    #[test]
    fn liquid_metaball_bridge_unifies_two_pills_mid_merge_and_clears_when_detached() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let mut cfg = beautify_core::Config::default();
        cfg.media.enabled = true;
        cfg.island.enabled = true;
        cfg.island.show_media = true;
        cfg.island.agent_enabled = true;

        let mut state = WidgetState::new(cfg.clone());
        state.media = Arc::new(MediaSnapshot {
            has_session: true,
            title: "夜航西飞".into(),
            artist: "WinBeautify".into(),
            status: PlaybackStatus::Playing,
            ..Default::default()
        });
        state.agents = Arc::new(beautify_core::model::AgentSnapshot {
            tasks: vec![AgentTask {
                id: "agy:1".into(),
                source: AgentSource::Antigravity,
                label: "Antigravity".into(),
                title: "Repo".into(),
                detail: String::new(),
                state: AgentWorkState::Working,
                updated_at_ms: 1000,
                hwnd_raw: 0,
                pid: 0,
            }],
        });

        let metrics = layout::island_metrics(&cfg, 96);
        let size = layout::window_size(&cfg, &metrics);
        let win = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
        let mut painter = IslandPainter::new().expect("painter init");
        let chips = state.island_agent_chips();
        let specs = painter.measure_chip_specs(&chips, &metrics);
        let split_w = layout::collapsed_agent_chips_width(&specs, &metrics);
        let card_h = layout::expanded_card_height(true, 1, &metrics);

        // 1. Mid-merge/detach (`split_sep = 0.65`): gap is inside (0 .. BRIDGE_MAX_GAP) so midpoint
        //    between the two capsules contains opaque liquid meniscus pixels (`alpha == 255`).
        let sep_mid = 0.65;
        let (shell_mid, _, badge_mid) =
            layout::morphed_shell_liquid(win, 190.0, split_w, 0.0, sep_mid, card_h, &metrics);
        let badge_mid = badge_mid.expect("badge present mid-merge");
        let gap_mid = badge_mid.left - shell_mid.right;
        assert!(gap_mid > 0.5 && gap_mid < layout::BRIDGE_MAX_GAP * metrics.scale);

        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.0; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: 190.0,
                    split_width: split_w,
                    split_sep: sep_mid,
                    split_agents: None,
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    let gx = (0.5 * (shell_mid.right + badge_mid.left)).round() as usize;
                    let gy = shell_mid.center_y().round() as usize;
                    let i = gy * stride + gx * 4;
                    assert_eq!(pixels[i + 3], 255, "liquid bridge must fill gap center during merge");
                    Ok(())
                },
            )
            .expect("mid-merge liquid bridge render ok");

        // 2. Settled detached (`split_sep = 1.0`): meniscus snapped off, gap midpoint is transparent.
        let (shell_end, _, badge_end) =
            layout::morphed_shell_liquid(win, 190.0, split_w, 0.0, 1.0, card_h, &metrics);
        let badge_end = badge_end.expect("badge present at rest");
        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.0; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: 190.0,
                    split_width: split_w,
                    split_sep: 1.0,
                    split_agents: None,
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    let gx = (0.5 * (shell_end.right + badge_end.left)).round() as usize;
                    let gy = shell_end.center_y().round() as usize;
                    let i = gy * stride + gx * 4;
                    assert_eq!(pixels[i + 3], 0, "settled gap must be cleanly transparent");
                    Ok(())
                },
            )
            .expect("settled detached dual island render ok");
    }

    #[test]
    fn media_island_keeps_artwork_and_lyric_when_agent_becomes_completed_or_waiting() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let mut cfg = beautify_core::Config::default();
        cfg.media.enabled = true;
        cfg.media.show_spectrum = true;
        cfg.island.enabled = true;
        cfg.island.show_media = true;
        cfg.island.agent_enabled = true;
        cfg.island.agent_bg_follow_state = true;

        let mut state = WidgetState::new(cfg.clone());
        state.media = Arc::new(MediaSnapshot {
            has_session: true,
            title: "夜航西飞".into(),
            artist: "WinBeautify".into(),
            status: PlaybackStatus::Playing,
            artwork: Some(tiny_artwork_bmp()),
            ..Default::default()
        });
        state.agents = Arc::new(beautify_core::model::AgentSnapshot {
            tasks: vec![AgentTask {
                id: "agy:done".into(),
                source: AgentSource::Antigravity,
                label: "Antigravity".into(),
                title: "winbeautify".into(),
                detail: String::new(),
                state: AgentWorkState::Completed,
                updated_at_ms: 1000,
                hwnd_raw: 0,
                pid: 0,
            }],
        });

        assert_eq!(state.island_presentation(), IslandPresentation::MediaWithAgentSplit);

        let metrics = layout::island_metrics(&cfg, 96);
        let size = layout::window_size(&cfg, &metrics);
        let win = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
        let mut painter = IslandPainter::new().expect("painter init");
        let chips = state.island_agent_chips();
        let specs = painter.measure_chip_specs(&chips, &metrics);
        let split_w = layout::collapsed_agent_chips_width(&specs, &metrics);
        let card_h = layout::expanded_card_height(true, 1, &metrics);
        let pill_w = 210.0;
        let (media_shell, _, badge) =
            layout::morphed_shell_with_split(win, pill_w, split_w, 0.0, card_h, &metrics);
        let badge = badge.expect("split badge present when media plays with completed agent");
        let col = layout::collapsed_layout(media_shell, true, &metrics);

        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.8; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: pill_w,
                    split_width: split_w,
                    split_sep: 1.0,
                    split_agents: None,
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    // Left media capsule must render album cover artwork pixels.
                    let cx = col.cover.center_x().round() as usize;
                    let cy = col.cover.center_y().round() as usize;
                    let ci = cy * stride + cx * 4;
                    assert!(
                        pixels[ci] > 100 && pixels[ci + 3] == 255,
                        "media cover art must remain visible in left capsule, got bgra={:?}",
                        &pixels[ci..ci + 4]
                    );
                    // Right split agent capsule must remain visible and tinted emerald for Completed.
                    let ax = badge.center_x().round() as usize;
                    let ay = (badge.top + 3.0).round() as usize;
                    let ai = ay * stride + ax * 4;
                    assert!(
                        pixels[ai + 1] > pixels[ai + 2] && pixels[ai + 3] == 255,
                        "right split agent badge must render Completed emerald tint, got bgra={:?}",
                        &pixels[ai..ai + 4]
                    );
                    Ok(())
                },
            )
            .expect("media + completed agent split render ok");
    }
}
