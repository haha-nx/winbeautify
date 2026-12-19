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
    GUID_WICPixelFormat32bppPBGRA, IWICBitmap, IWICBitmapLock, IWICImagingFactory,
    WICBitmapCacheOnLoad, WICBitmapLockRead,
};
use windows_numerics::{Matrix3x2, Vector2};

use beautify_ui::canvas::{self, Canvas, OwnedLayerParams, TextEngine};
use beautify_ui::colors::{extract_album_gradient_from_bytes, FALLBACK_GRADIENT};
use beautify_ui::images::{self, ArtworkCache};
use beautify_ui::theme::Rgba;

use crate::island::icons::AgentIconCache;
use crate::island::layout::{self, IslandHit};
use crate::layout::{Metrics, Rect, Transport, BUTTON, BUTTON_HEIGHT, BUTTON_PRIMARY};
use crate::paint::{draw_airpods_icon, draw_quaver, draw_spectrum_gradient, Glyphs};
use crate::state::{
    agent_state_tag, AgentChip, IslandNotice, IslandPresentation, IslandSlotKind, NoticeIconKind,
    WidgetState,
};
use beautify_core::model::{
    AgentSnapshot, AgentSource, AgentTask, AgentWorkState, AirPodsSnapshot, BatterySlotKind,
};

const MAX_ISLAND_PIXELS: i64 = 2048 * 512;
const AGENT_CHIP_PX: f32 = layout::PILL_LYRIC_PX;
/// Pure black opaque island fill + subtle perimeter hairline for dark wallpapers.
const ISLAND_BG: Rgba = Rgba::new(0.0, 0.0, 0.0, 1.0);
const ISLAND_RIM: Rgba = Rgba::new(1.0, 1.0, 1.0, 0.09);

type GradientCacheEntry = (Option<Arc<[u8]>>, (Rgba, Rgba));

pub struct IslandPainter {
    d2d: ID2D1Factory,
    wic: IWICImagingFactory,
    frame: Option<Frame>,
    generation: u64,
    artwork: ArtworkCache,
    agent_icons: AgentIconCache,
    gradient_cache: Option<GradientCacheEntry>,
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

pub struct IslandDrawSlot<'a> {
    pub kind: IslandSlotKind,
    pub width: f32,
    pub presence: f32,
    pub agents: Option<&'a AgentSnapshot>,
    pub notice: Option<&'a IslandNotice>,
    pub headset: Option<&'a AirPodsSnapshot>,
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
    pub split_notice: Option<&'a IslandNotice>,
    /// Ordered 1..=4 capsule slots rendered strictly left-to-right (new slots append right).
    /// When empty, legacy `pill_width` + `split_*` fields are used.
    pub slots: &'a [IslandDrawSlot<'a>],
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
        self.measure_sized(
            text,
            layout::PILL_LYRIC_PX,
            DWRITE_FONT_WEIGHT_NORMAL,
            scale,
        )
    }

    pub fn measure_chip_line(&self, text: &str, scale: f32) -> f32 {
        self.measure_sized(text, AGENT_CHIP_PX, DWRITE_FONT_WEIGHT_SEMI_BOLD, scale)
    }

    pub fn wrap_notice_detail(&self, notice: &IslandNotice, metrics: &Metrics) -> Vec<String> {
        let trimmed_detail = notice.detail.trim();
        if trimmed_detail.is_empty() || trimmed_detail == notice.title.trim() {
            return Vec::new();
        }
        let scale = metrics.scale;
        let max_w = (layout::CARD_WIDTH - layout::CARD_PAD * 2.0 - 16.0) * scale;
        let Ok(fmt) = self.text.format_aligned(
            (layout::NOTICE_DETAIL_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        ) else {
            return notice
                .detail_lines()
                .into_iter()
                .take(layout::NOTICE_MAX_DETAIL_LINES)
                .map(str::to_string)
                .collect();
        };
        let mut out = Vec::new();
        for raw in notice.detail_lines() {
            let wrapped = self.text.wrap(raw, &fmt, max_w.max(24.0 * scale));
            if wrapped.is_empty() {
                continue;
            }
            for line in wrapped {
                if out.len() == layout::NOTICE_MAX_DETAIL_LINES {
                    if let Some(last) = out.last_mut() {
                        *last = self
                            .text
                            .fit(&format!("{last}…"), &fmt, max_w.max(24.0 * scale));
                    }
                    return out;
                }
                out.push(line);
            }
        }
        out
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

    fn measure_sized(&self, text: &str, px: f32, weight: DWRITE_FONT_WEIGHT, scale: f32) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let Ok(fmt) =
            self.text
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
        let has_airpods = state.has_airpods_card();
        let airpods_anc = state.airpods.model.supports_anc();
        let airpods_h =
            layout::airpods_section_height(has_media, has_airpods, airpods_anc, &metrics);
        let agent_count = if state.island_has_agents() {
            state.agents.tasks.len()
        } else {
            0
        };
        let split_notice = params.split_notice;
        let active_notice = state.active_notice();
        let has_other_content = has_media || has_airpods || agent_count > 0;
        let notice_detail_wrapped = active_notice
            .map(|n| self.wrap_notice_detail(n, &metrics))
            .unwrap_or_default();
        let notice_lines_opt = active_notice.map(|_| notice_detail_wrapped.len());
        let split_badge_w = if params.split_width > 0.0
            && params.split_sep > 0.002
            && (split_notice.is_some()
                || presentation == IslandPresentation::MediaWithAgentSplit
                || presentation == IslandPresentation::MediaWithAirPodsSplit
                || params.split_agents.is_some())
        {
            params.split_width
        } else {
            0.0
        };
        let card_height = layout::expanded_card_height_with_notice(
            has_media,
            has_airpods,
            airpods_anc,
            agent_count,
            notice_lines_opt,
            &metrics,
        );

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
        let show_pill_spectrum = !matches!(
            presentation,
            IslandPresentation::AgentBanner
                | IslandPresentation::AirPodsBanner
                | IslandPresentation::NoticeBanner
        ) && state.config.media.enabled
            && state.config.media.show_spectrum;
        let show_card_spectrum =
            has_media && state.config.media.enabled && state.config.media.show_spectrum;
        let collapsed = layout::collapsed_layout(shell, show_pill_spectrum, &metrics);
        let duration_ms = state.media.duration_ms;
        let ratio = if duration_ms > 0 {
            (params.position_ms as f32 / duration_ms as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let expanded = layout::expanded_layout(shell, show_card_spectrum, ratio, &metrics);

        let scale = metrics.scale;
        let pill_align = match presentation {
            IslandPresentation::AgentBanner => DWRITE_TEXT_ALIGNMENT_LEADING,
            _ => DWRITE_TEXT_ALIGNMENT_CENTER,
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
        let notice_title_fmt = self.text.format_aligned(
            (layout::NOTICE_TITLE_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        )?;
        let notice_detail_fmt = self.text.format_aligned(
            (layout::NOTICE_DETAIL_PX * scale).max(1.0),
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_LEADING,
        )?;

        let pill_raw = state.island_collapsed_text().unwrap_or_default();
        let pill_text = if (!matches!(
            presentation,
            IslandPresentation::AgentBanner
                | IslandPresentation::AirPodsBanner
                | IslandPresentation::NoticeBanner
        ) && state.lyric_width_preview)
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
                .get(
                    &frame.target,
                    &self.wic,
                    self.generation,
                    state.media.artwork.as_ref(),
                )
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
        let ordered_agent_slot = params
            .slots
            .iter()
            .find(|s| s.kind == IslandSlotKind::Agents);
        let ordered_agent_src = ordered_agent_slot
            .and_then(|s| s.agents)
            .unwrap_or(&state.agents);
        let ordered_chips = if ordered_agent_slot.is_some() {
            state.island_agent_chips_for(ordered_agent_src)
        } else {
            Vec::new()
        };
        let ordered_chip_specs = self.measure_chip_specs(&ordered_chips, &metrics);
        let ordered_chip_bitmaps: Vec<Option<ID2D1Bitmap>> = if !ordered_chips.is_empty() {
            let frame = self.frame.as_ref().expect("just ensured");
            ordered_chips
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
        let split_chips = if split_badge.is_some() && split_notice.is_none() {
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
        let ent_layer_guard = if has_ent_alpha {
            let enter_layer = unsafe { frame.target.CreateLayer(None)? };
            let lp = OwnedLayerParams::new(window, None, ent.shell_alpha.clamp(0.0, 1.0));
            unsafe { frame.target.PushLayer(lp.as_raw(), Some(&enter_layer)) };
            Some((enter_layer, lp))
        } else {
            None
        };

        let draw_res: Result<()> = (|| {
            let t = params.expand_t.clamp(0.0, 1.0);
            let use_ordered_slots = !params.slots.is_empty() && t < 0.38;
            let primary_geom: ID2D1Geometry = unsafe {
                self.d2d
                    .CreateRoundedRectangleGeometry(&canvas::rounded(shell, shell_r))?
            }
            .cast()?;

            if use_ordered_slots {
                let geoms: Vec<layout::IslandSlotGeom> = params
                    .slots
                    .iter()
                    .map(|sl| layout::IslandSlotGeom {
                        kind: sl.kind,
                        width: sl.width,
                        presence: sl.presence,
                    })
                    .collect();
                let max_total_w = (window.width() - 2.0 * layout::inset(&metrics))
                    .max(layout::PILL_HEIGHT * scale);
                let placed = layout::layout_island_slots(window, &geoms, &metrics, max_total_w);
                let pill_alpha = (1.0 - t / 0.38).clamp(0.0, 1.0);
                let rim_w = (1.0 * scale).max(1.0);

                // First pass: draw fills and liquid meniscus bridges between adjacent touching slots.
                struct DrawnSlot {
                    kind: IslandSlotKind,
                    rect: Rect,
                    geom: ID2D1Geometry,
                    sep_t: f32,
                    txt_ovr: Option<Rgba>,
                }
                let mut prev_rect: Option<(Rect, f32)> = None;
                let mut slot_geoms: Vec<DrawnSlot> = Vec::with_capacity(placed.len());
                for (kind, rect) in placed {
                    let Some(slot_data) = params.slots.iter().find(|s| s.kind == kind) else {
                        continue;
                    };
                    let r = rect.height() * 0.5;
                    let geom: ID2D1Geometry = unsafe {
                        self.d2d
                            .CreateRoundedRectangleGeometry(&canvas::rounded(rect, r))?
                    }
                    .cast()?;
                    let is_first = prev_rect.is_none();
                    let sep_t = if is_first {
                        1.0
                    } else {
                        slot_data.presence.clamp(0.0, 1.0)
                    };
                    let (bg, rim, txt_ovr) = match kind {
                        IslandSlotKind::Agents => {
                            let src = slot_data.agents.unwrap_or(&state.agents);
                            if let Some(primary) = src.primary() {
                                agent_shell_colors(primary.state, follow_bg)
                            } else {
                                (ISLAND_BG, ISLAND_RIM, None)
                            }
                        }
                        _ => (ISLAND_BG, ISLAND_RIM, None),
                    };
                    if let Some((pr, pr_r)) = prev_rect {
                        if let Some(bridge) =
                            build_liquid_bridge(&self.d2d, pr, pr_r, rect, r, scale)?
                        {
                            canvas::set_brush(&brush, ISLAND_BG.with_alpha(pill_alpha));
                            unsafe { frame.target.FillGeometry(&bridge, &brush, None) };
                        }
                    }
                    canvas::set_brush(&brush, bg.with_alpha(bg.a * pill_alpha));
                    unsafe { frame.target.FillGeometry(&geom, &brush, None) };
                    let hovered = matches!(
                        (kind, params.hover),
                        (IslandSlotKind::Media, Some(IslandHit::Expand))
                            | (IslandSlotKind::Agents, Some(IslandHit::AgentBadge))
                            | (IslandSlotKind::Headset, Some(IslandHit::AirPodsBadge))
                            | (IslandSlotKind::Notice, Some(IslandHit::NoticeBadge))
                    );
                    if hovered && sep_t > 0.35 {
                        canvas.fill_rounded(
                            rect,
                            r,
                            Rgba::new(1.0, 1.0, 1.0, 0.12 * sep_t * pill_alpha),
                        );
                    }
                    canvas::set_brush(&brush, rim.with_alpha(rim.a * pill_alpha));
                    unsafe { frame.target.DrawGeometry(&geom, &brush, rim_w, None) };
                    prev_rect = Some((rect, r));
                    slot_geoms.push(DrawnSlot {
                        kind,
                        rect,
                        geom,
                        sep_t,
                        txt_ovr,
                    });
                }

                // Second pass: clip and draw interior content for each ordered slot.
                for DrawnSlot {
                    kind,
                    rect,
                    geom,
                    sep_t,
                    txt_ovr,
                } in slot_geoms
                {
                    let Some(slot_data) = params.slots.iter().find(|s| s.kind == kind) else {
                        continue;
                    };
                    let content_alpha = layout::smoothstep(0.28, 0.90, sep_t) * pill_alpha;
                    if content_alpha <= 0.01 {
                        continue;
                    }
                    let clip_params = OwnedLayerParams::new(rect, Some(geom), content_alpha);
                    unsafe {
                        frame
                            .target
                            .PushLayer(clip_params.as_raw(), Some(&frame.shell_layer));
                    }
                    let slot_res: Result<()> = (|| match kind {
                        IslandSlotKind::Media => {
                            let media_spec =
                                state.config.media.enabled && state.config.media.show_spectrum;
                            let mc = layout::collapsed_layout(rect, media_spec, &metrics);
                            draw_cover_art(
                                &canvas,
                                &brush,
                                artwork.as_ref(),
                                mc.cover,
                                mc.cover_radius,
                                grad.0,
                            )?;
                            let reveal = ent.content_reveal.clamp(0.0, 1.0);
                            let line = state.island_pill_line().unwrap_or_default();
                            if state.lyric_width_preview {
                                let preview_r = (mc.slot.height() * 0.35).min(6.0 * scale);
                                canvas.fill_rounded(
                                    mc.slot,
                                    preview_r,
                                    grad.0.with_alpha(0.32 * reveal),
                                );
                            } else if !line.is_empty() && mc.slot.width() > 2.0 {
                                let fitted = self.text.fit(&line, &pill_fmt, mc.slot.width());
                                let off = self.text.vertical_correction(&pill_fmt);
                                let text_box = Rect::new(
                                    mc.slot.left,
                                    mc.slot.top - 4.0 * scale,
                                    mc.slot.right,
                                    mc.slot.bottom + 4.0 * scale,
                                );
                                canvas.text_gradient(
                                    fitted.as_ref(),
                                    &pill_fmt,
                                    text_box,
                                    grad.0.with_alpha(grad.0.a * reveal),
                                    grad.1.with_alpha(grad.1.a * reveal),
                                    off,
                                );
                            }
                            if media_spec && mc.spectrum.width() >= 2.0 {
                                draw_spectrum_gradient(
                                    &frame.target,
                                    &brush,
                                    mc.spectrum,
                                    params.spectrum_bars,
                                    grad.0,
                                    grad.1,
                                    &metrics,
                                    state.config.media.spectrum_style,
                                );
                            }
                            Ok(())
                        }
                        IslandSlotKind::Agents => {
                            if !ordered_chips.is_empty() {
                                draw_agent_chip_strip(
                                    &canvas,
                                    &self.text,
                                    &agent_chip_fmt,
                                    &chip_count_fmt,
                                    rect,
                                    &ordered_chips,
                                    &ordered_chip_specs,
                                    &ordered_chip_bitmaps,
                                    &metrics,
                                    1.0,
                                    ent.content_reveal,
                                    txt_ovr,
                                )?;
                            }
                            Ok(())
                        }
                        IslandSlotKind::Headset => {
                            let hs = slot_data.headset.unwrap_or(&state.airpods);
                            draw_airpods_split_pill(
                                &frame.target,
                                &brush,
                                &self.text,
                                &agent_chip_fmt,
                                rect,
                                hs,
                                1.0,
                                &metrics,
                            );
                            Ok(())
                        }
                        IslandSlotKind::Notice => {
                            if let Some(notice) = slot_data.notice.or(active_notice) {
                                draw_notice_pill(
                                    &frame.target,
                                    &self.d2d,
                                    &canvas,
                                    &brush,
                                    &self.text,
                                    &agent_chip_fmt,
                                    rect,
                                    notice,
                                    1.0,
                                    ent.content_reveal,
                                    &metrics,
                                );
                            }
                            Ok(())
                        }
                    })();
                    unsafe { frame.target.PopLayer() };
                    slot_res?;
                }
            } else {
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
                    let (badge_bg, badge_rim, split_text_override) = if split_notice.is_some() {
                        (ISLAND_BG, ISLAND_RIM, None)
                    } else if let Some(primary) = split_source.primary() {
                        agent_shell_colors(primary.state, follow_bg)
                    } else {
                        (ISLAND_BG, ISLAND_RIM, None)
                    };
                    let sep_t = params.split_sep.clamp(0.0, 1.0);
                    let fill_alpha = sep_t * (1.0 - t * 2.5).clamp(0.0, 1.0);
                    if follow_bg && fill_alpha > 0.01 && split_notice.is_none() {
                        let layer_params =
                            OwnedLayerParams::new(window, Some(unified_geom.clone()), 1.0);
                        unsafe {
                            frame
                                .target
                                .PushLayer(layer_params.as_raw(), Some(&frame.shell_layer));
                        }
                        canvas::set_brush(&brush, badge_bg.with_alpha(fill_alpha));
                        unsafe { frame.target.FillGeometry(badge_geom, &brush, None) };
                        unsafe { frame.target.PopLayer() };
                    }
                    if matches!(
                        params.hover,
                        Some(
                            IslandHit::AgentBadge
                                | IslandHit::AirPodsBadge
                                | IslandHit::NoticeBadge
                        )
                    ) && sep_t > 0.35
                    {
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
                        unsafe {
                            frame
                                .target
                                .DrawGeometry(&primary_geom, &brush, rim_w, None)
                        };
                        canvas::set_brush(&brush, badge_rim.with_alpha(badge_rim.a * fill_alpha));
                        unsafe { frame.target.DrawGeometry(badge_geom, &brush, rim_w, None) };
                    } else {
                        canvas::set_brush(&brush, shell_rim);
                        unsafe {
                            frame.target.DrawGeometry(
                                &unified_geom,
                                &brush,
                                (1.0 * scale).max(1.0),
                                None,
                            );
                        }
                    }

                    let chip_alpha =
                        layout::smoothstep(0.32, 0.92, sep_t) * (1.0 - t * 2.5).clamp(0.0, 1.0);
                    let show_airpods_split = chip_alpha > 0.01
                        && split_notice.is_none()
                        && split_chips.is_empty()
                        && (presentation == IslandPresentation::MediaWithAirPodsSplit
                            || state.airpods.is_active());
                    if chip_alpha > 0.01 {
                        if let Some(notice) = split_notice {
                            let clip_params =
                                OwnedLayerParams::new(badge, Some(badge_geom.clone()), 1.0);
                            unsafe {
                                frame
                                    .target
                                    .PushLayer(clip_params.as_raw(), Some(&frame.shell_layer));
                            }
                            draw_notice_pill(
                                &frame.target,
                                &self.d2d,
                                &canvas,
                                &brush,
                                &self.text,
                                &agent_chip_fmt,
                                badge,
                                notice,
                                chip_alpha,
                                ent.content_reveal,
                                &metrics,
                            );
                            unsafe { frame.target.PopLayer() };
                        } else if !split_chips.is_empty() {
                            let clip_params =
                                OwnedLayerParams::new(badge, Some(badge_geom.clone()), 1.0);
                            unsafe {
                                frame
                                    .target
                                    .PushLayer(clip_params.as_raw(), Some(&frame.shell_layer));
                            }
                            let chip_res = draw_agent_chip_strip(
                                &canvas,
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
                            chip_res?;
                        } else if show_airpods_split {
                            draw_airpods_split_pill(
                                &frame.target,
                                &brush,
                                &self.text,
                                &agent_chip_fmt,
                                badge,
                                &state.airpods,
                                chip_alpha,
                                &metrics,
                            );
                        }
                    }
                } else {
                    canvas::set_brush(&brush, shell_rim);
                    unsafe {
                        frame.target.DrawGeometry(
                            &unified_geom,
                            &brush,
                            (1.0 * scale).max(1.0),
                            None,
                        );
                    }
                }

                // Clip all interior layers to the primary shell while morphing.
                let mask_d2d = &primary_geom;

                if t < 0.38 {
                    let pill_alpha = (1.0 - t / 0.38).clamp(0.0, 1.0);
                    let layer_params =
                        OwnedLayerParams::new(shell, Some(mask_d2d.clone()), pill_alpha);
                    unsafe {
                        frame
                            .target
                            .PushLayer(layer_params.as_raw(), Some(&frame.shell_layer));
                    }

                    let mut cover_res = Ok(());
                    if presentation == IslandPresentation::AgentBanner {
                        if !chips.is_empty() {
                            cover_res = draw_agent_chip_strip(
                                &canvas,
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
                    } else if presentation == IslandPresentation::NoticeBanner {
                        if let Some(notice) = active_notice {
                            draw_notice_pill(
                                &frame.target,
                                &self.d2d,
                                &canvas,
                                &brush,
                                &self.text,
                                &agent_chip_fmt,
                                shell,
                                notice,
                                1.0,
                                ent.content_reveal,
                                &metrics,
                            );
                        }
                    } else if presentation == IslandPresentation::AirPodsBanner {
                        let reveal = ent.content_reveal.clamp(0.0, 1.0);
                        let tint = airpods_accent_color(&state.airpods);
                        draw_airpods_icon(
                            &frame.target,
                            &brush,
                            collapsed.cover,
                            tint,
                            state.airpods.model,
                            state.airpods.any_charging(),
                        );
                        let text_alpha = layout::smoothstep(0.0, 0.72, reveal);
                        if !pill_text.is_empty()
                            && collapsed.slot.width() > 2.0
                            && text_alpha > 0.01
                        {
                            let off = self.text.vertical_correction(&pill_fmt);
                            let text_box = Rect::new(
                                collapsed.slot.left,
                                collapsed.slot.top - 4.0 * scale,
                                collapsed.slot.right,
                                collapsed.slot.bottom + 4.0 * scale,
                            );
                            canvas.text(
                                &pill_text,
                                &pill_fmt,
                                text_box,
                                Rgba::new(1.0, 1.0, 1.0, 0.94 * text_alpha),
                                off,
                            );
                        }
                    } else {
                        cover_res = draw_cover_art(
                            &canvas,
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
                    cover_res?;
                }
            }

            // Clip all interior layers to the primary shell while expanding.
            let mask_d2d = primary_geom;

            if t > 0.22 {
                let card_alpha = ((t - 0.22) / 0.78).clamp(0.0, 1.0);
                let layer_params = OwnedLayerParams::new(shell, Some(mask_d2d), card_alpha);
                unsafe {
                    frame
                        .target
                        .PushLayer(layer_params.as_raw(), Some(&frame.shell_layer));
                }

                let mut cover_res = Ok(());
                if has_media {
                    cover_res = draw_cover_art(
                        &canvas,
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
                        canvas.text_gradient(
                            &line1_fitted,
                            &line1_fmt,
                            l1_box,
                            grad.0,
                            grad.1,
                            off,
                        );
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
                    canvas.text(
                        &elapsed_str,
                        &elapsed_fmt,
                        expanded.elapsed,
                        time_color,
                        time_off,
                    );
                    canvas.text(
                        &duration_str,
                        &duration_fmt,
                        expanded.duration,
                        time_color,
                        time_off,
                    );

                    let track_r = expanded.progress_track.height() * 0.5;
                    canvas.fill_rounded(
                        expanded.progress_track,
                        track_r,
                        Rgba::new(1.0, 1.0, 1.0, 0.18),
                    );
                    if expanded.progress_fill.width() >= track_r * 2.0 {
                        canvas.fill_rounded_gradient(
                            expanded.progress_fill,
                            track_r,
                            grad.0,
                            grad.1,
                        );
                    } else if expanded.progress_fill.width() > 0.5 {
                        canvas.fill_rounded(expanded.progress_fill, track_r, grad.0);
                    }

                    if state.media.can_seek && duration_ms > 0 {
                        let knob_active =
                            params.dragging_seek || params.hover == Some(IslandHit::Progress);
                        let knob_r = if knob_active {
                            5.5 * scale
                        } else {
                            4.0 * scale
                        };
                        let knob_cx = expanded.progress_knob_x.clamp(
                            expanded.progress_track.left + knob_r,
                            expanded.progress_track.right - knob_r,
                        );
                        let knob_cy = expanded.progress_track.center_y();
                        canvas.fill_rounded(
                            Rect::new(
                                knob_cx - knob_r,
                                knob_cy - knob_r,
                                knob_cx + knob_r,
                                knob_cy + knob_r,
                            ),
                            knob_r,
                            Rgba::new(1.0, 1.0, 1.0, 0.98),
                        );
                    } else if params.hover == Some(IslandHit::Progress) {
                        let tip_w = (128.0 * scale).min(expanded.progress_hit.width());
                        let tip_h = (17.0 * scale).min(expanded.progress_hit.height());
                        let tip = Rect::new(
                            expanded.progress_hit.center_x() - tip_w * 0.5,
                            expanded.progress_hit.center_y() - tip_h * 0.5,
                            expanded.progress_hit.center_x() + tip_w * 0.5,
                            expanded.progress_hit.center_y() + tip_h * 0.5,
                        );
                        canvas.fill_rounded(tip, tip_h * 0.5, Rgba::new(0.18, 0.19, 0.23, 0.96));
                        let tip_off = self.text.vertical_correction(&agent_tag_fmt);
                        canvas.text(
                            "不支持调节进度",
                            &agent_tag_fmt,
                            tip,
                            Rgba::new(1.0, 1.0, 1.0, 0.88),
                            tip_off,
                        );
                    }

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

                    if has_airpods {
                        let ap_layout = layout::airpods_card_layout_slots(
                            shell,
                            true,
                            state.airpods.battery_slots().len(),
                            &metrics,
                        );
                        draw_airpods_card(
                            &frame.target,
                            &canvas,
                            &brush,
                            &self.text,
                            &agent_title_fmt,
                            &agent_tag_fmt,
                            &solo_hint_fmt,
                            &state.airpods,
                            &ap_layout,
                            true,
                            params.hover,
                            scale,
                        );
                    }

                    if agent_count > 0 {
                        let div_y = shell.top + (layout::CARD_HEIGHT - 8.0) * scale + airpods_h;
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
                } else if has_airpods {
                    let ap_layout = layout::airpods_card_layout_slots(
                        shell,
                        false,
                        state.airpods.battery_slots().len(),
                        &metrics,
                    );
                    draw_airpods_card(
                        &frame.target,
                        &canvas,
                        &brush,
                        &self.text,
                        &solo_hdr_fmt,
                        &agent_tag_fmt,
                        &solo_hint_fmt,
                        &state.airpods,
                        &ap_layout,
                        false,
                        params.hover,
                        scale,
                    );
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
                    let rows = layout::agent_rows_in_card_with_airpods(
                        shell,
                        has_media,
                        airpods_h,
                        agent_count,
                        &metrics,
                    );
                    draw_agent_rows(
                        &canvas,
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

                if let Some(notice) = active_notice {
                    let box_rect = layout::notice_banner_box(
                        shell,
                        has_other_content,
                        notice_detail_wrapped.len(),
                        &metrics,
                    );
                    draw_notice_card(
                        &frame.target,
                        &self.d2d,
                        &canvas,
                        &brush,
                        &self.text,
                        &notice_title_fmt,
                        &notice_detail_fmt,
                        box_rect,
                        notice,
                        &notice_detail_wrapped,
                        has_other_content,
                        scale,
                    );
                }

                unsafe { frame.target.PopLayer() };
                cover_res?;
            }
            Ok(())
        })();

        if let Some(_guard) = ent_layer_guard {
            unsafe { frame.target.PopLayer() };
        }
        if has_ent_transform {
            unsafe { frame.target.SetTransform(&Matrix3x2::identity()) };
        }

        canvas.end()?;
        draw_res?;

        let frame = self.frame.as_ref().expect("just ensured");
        let lock: IWICBitmapLock = unsafe {
            frame
                .bitmap
                .Lock(std::ptr::null(), WICBitmapLockRead.0 as u32)?
        };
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
            self.wic.CreateBitmap(
                width,
                height,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapCacheOnLoad,
            )?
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
        self.frame = Some(Frame {
            width,
            height,
            bitmap,
            target,
            shell_layer,
        });
        Ok(())
    }

    /// Release offscreen WIC/D2D buffers and cached bitmaps while the island is hidden.
    pub fn release_frame(&mut self) {
        if self.frame.take().is_some() {
            self.artwork.clear();
            self.brush = None;
            self.generation = self.generation.wrapping_add(1);
        }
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

fn airpods_accent_color(airpods: &AirPodsSnapshot) -> Rgba {
    if airpods.any_charging() {
        Rgba::new(0.24, 0.88, 0.52, 1.0)
    } else if airpods.primary_battery().is_some_and(|p| p <= 20) {
        Rgba::new(0.98, 0.45, 0.30, 1.0)
    } else {
        Rgba::new(0.95, 0.96, 0.98, 1.0)
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_airpods_split_pill(
    target: &ID2D1RenderTarget,
    brush: &ID2D1SolidColorBrush,
    text: &TextEngine,
    chip_fmt: &IDWriteTextFormat,
    badge: Rect,
    airpods: &AirPodsSnapshot,
    alpha: f32,
    metrics: &Metrics,
) {
    let s = metrics.scale;
    let icon_d = layout::PILL_COVER_SIZE * s;
    let icon_rect = Rect::new(
        badge.left + 7.0 * s,
        badge.center_y() - icon_d * 0.5,
        badge.left + 7.0 * s + icon_d,
        badge.center_y() + icon_d * 0.5,
    );
    let accent = airpods_accent_color(airpods);
    draw_airpods_icon(
        target,
        brush,
        icon_rect,
        accent.with_alpha(accent.a * alpha),
        airpods.model,
        airpods.any_charging(),
    );

    let status = if airpods.connecting {
        "连接中".to_string()
    } else if airpods.connected {
        airpods
            .primary_battery()
            .map(|p| format!("{p}%"))
            .unwrap_or_else(|| "已连接".to_string())
    } else if airpods.paired {
        "待连接".to_string()
    } else {
        airpods.compact_label()
    };
    let label = format!("{} · {status}", airpods.display_name());
    let label_rect = Rect::new(
        icon_rect.right + 5.0 * s,
        badge.top,
        (badge.right - 7.0 * s).max(icon_rect.right),
        badge.bottom,
    );
    if label_rect.width() > 2.0 {
        let fitted = text.fit(&label, chip_fmt, label_rect.width());
        let off = text.vertical_correction(chip_fmt);
        let shifted = Rect::new(
            label_rect.left,
            label_rect.top + off,
            label_rect.right,
            label_rect.bottom + off,
        );
        canvas::set_brush(brush, Rgba::new(1.0, 1.0, 1.0, 0.92 * alpha));
        let utf16: Vec<u16> = fitted.encode_utf16().collect();
        unsafe {
            target.DrawText(
                &utf16,
                chip_fmt,
                &canvas::rect_f(shifted),
                brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_airpods_card(
    target: &ID2D1RenderTarget,
    canvas: &Canvas<'_>,
    brush: &ID2D1SolidColorBrush,
    text: &TextEngine,
    hdr_fmt: &IDWriteTextFormat,
    pill_fmt: &IDWriteTextFormat,
    hint_fmt: &IDWriteTextFormat,
    airpods: &AirPodsSnapshot,
    layout_rect: &layout::AirPodsCardLayout,
    compact_strip: bool,
    hover: Option<IslandHit>,
    scale: f32,
) {
    let accent = airpods_accent_color(airpods);
    if compact_strip {
        canvas.fill_rounded(
            layout_rect.bounds,
            10.0 * scale,
            Rgba::new(1.0, 1.0, 1.0, 0.06),
        );
        let icon_d = 18.0 * scale;
        let icon_rect = Rect::new(
            layout_rect.header.left,
            layout_rect.header.center_y() - icon_d * 0.5,
            layout_rect.header.left + icon_d,
            layout_rect.header.center_y() + icon_d * 0.5,
        );
        draw_airpods_icon(
            target,
            brush,
            icon_rect,
            accent,
            airpods.model,
            airpods.any_charging(),
        );
        let mut summary = format!("{} · {}", airpods.display_name(), airpods.compact_label());
        if airpods.model.has_case() {
            if let Some(c) = airpods.case.battery {
                summary.push_str(&format!(" · 盒{c}%"));
            }
        }
        let text_rect = Rect::new(
            icon_rect.right + 7.0 * scale,
            layout_rect.header.top,
            layout_rect.header.right,
            layout_rect.header.bottom,
        );
        let off = text.vertical_correction(hdr_fmt);
        let fitted = text.fit(&summary, hdr_fmt, text_rect.width());
        canvas.text(
            fitted.as_ref(),
            hdr_fmt,
            text_rect,
            Rgba::new(1.0, 1.0, 1.0, 0.92),
            off,
        );
    } else {
        let icon_d = 26.0 * scale;
        let icon_rect = Rect::new(
            layout_rect.header.left,
            layout_rect.header.center_y() - icon_d * 0.5,
            layout_rect.header.left + icon_d,
            layout_rect.header.center_y() + icon_d * 0.5,
        );
        draw_airpods_icon(
            target,
            brush,
            icon_rect,
            accent,
            airpods.model,
            airpods.any_charging(),
        );
        let status_tag = if airpods.connecting {
            "正在连接…"
        } else if airpods.connected {
            "蓝牙已连接"
        } else if airpods.paired {
            "已配对 · 待连接"
        } else {
            "在附近打开"
        };
        let status_w = 96.0 * scale;
        let name_rect = Rect::new(
            icon_rect.right + 10.0 * scale,
            layout_rect.header.top,
            (layout_rect.header.right - status_w - 6.0 * scale).max(icon_rect.right + 10.0 * scale),
            layout_rect.header.bottom,
        );
        let status_rect = Rect::new(
            (layout_rect.header.right - status_w).max(name_rect.right),
            layout_rect.header.top,
            layout_rect.header.right,
            layout_rect.header.bottom,
        );
        let off = text.vertical_correction(hdr_fmt);
        let fitted = text.fit(airpods.display_name(), hdr_fmt, name_rect.width());
        canvas.text(
            fitted.as_ref(),
            hdr_fmt,
            name_rect,
            Rgba::new(1.0, 1.0, 1.0, 0.96),
            off,
        );
        let tag_off = text.vertical_correction(hint_fmt);
        canvas.text(
            status_tag,
            hint_fmt,
            status_rect,
            Rgba::new(1.0, 1.0, 1.0, 0.55),
            tag_off,
        );

        let slots = airpods.battery_slots();
        let display_slots: &[BatterySlotKind] = if slots.is_empty() {
            &[BatterySlotKind::Overall]
        } else {
            slots
        };
        for (i, &slot_kind) in display_slots.iter().take(3).enumerate() {
            let Some(cell) = layout_rect.meters[i] else {
                continue;
            };
            canvas.fill_rounded(cell, 11.0 * scale, Rgba::new(1.0, 1.0, 1.0, 0.07));
            let pod = if airpods.is_active() {
                airpods.slot_state(slot_kind)
            } else {
                Default::default()
            };
            let lbl_text = match slot_kind {
                BatterySlotKind::Left => "左耳",
                BatterySlotKind::Right => "右耳",
                BatterySlotKind::Case => "充电盒",
                BatterySlotKind::Overall => {
                    if airpods.model.is_over_ear() {
                        airpods.model.short_name()
                    } else {
                        "整机电量"
                    }
                }
            };
            let label_r = Rect::new(
                cell.left + 8.0 * scale,
                cell.top + 5.0 * scale,
                cell.right - 8.0 * scale,
                cell.top + 20.0 * scale,
            );
            let lbl_off = text.vertical_correction(hint_fmt);
            canvas::set_brush(brush, Rgba::new(1.0, 1.0, 1.0, 0.62));
            let lbl_utf16: Vec<u16> = lbl_text.encode_utf16().collect();
            unsafe {
                target.DrawText(
                    &lbl_utf16,
                    hint_fmt,
                    &canvas::rect_f(Rect::new(
                        label_r.left,
                        label_r.top + lbl_off,
                        label_r.right,
                        label_r.bottom + lbl_off,
                    )),
                    brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }

            let val_str = pod
                .battery
                .map(|b| {
                    if pod.charging {
                        format!("{b}% ⚡")
                    } else {
                        format!("{b}%")
                    }
                })
                .unwrap_or_else(|| "--".to_string());
            let val_r = Rect::new(
                cell.left + 8.0 * scale,
                cell.top + 20.0 * scale,
                cell.right - 8.0 * scale,
                cell.bottom - 12.0 * scale,
            );
            let val_color = if pod.charging {
                Rgba::new(0.24, 0.88, 0.52, 1.0)
            } else if pod.battery.is_some_and(|p| p <= 20) {
                Rgba::new(0.98, 0.45, 0.30, 1.0)
            } else {
                Rgba::new(1.0, 1.0, 1.0, 0.94)
            };
            let val_off = text.vertical_correction(pill_fmt);
            canvas.text(&val_str, pill_fmt, val_r, val_color, val_off);

            let bar_track = Rect::new(
                cell.left + 8.0 * scale,
                cell.bottom - 9.0 * scale,
                cell.right - 8.0 * scale,
                cell.bottom - 5.0 * scale,
            );
            canvas.fill_rounded(
                bar_track,
                bar_track.height() * 0.5,
                Rgba::new(1.0, 1.0, 1.0, 0.14),
            );
            if let Some(pct) = pod.battery {
                let fw =
                    (bar_track.width() * (pct.min(100) as f32 / 100.0)).max(bar_track.height());
                let fill = Rect::new(
                    bar_track.left,
                    bar_track.top,
                    (bar_track.left + fw).min(bar_track.right),
                    bar_track.bottom,
                );
                canvas.fill_rounded(fill, bar_track.height() * 0.5, val_color);
            }
        }
    }

    // Bottom Action Buttons: Connect (primary blue/green) & Ignore (neutral dark).
    let connect_hovered = hover == Some(IslandHit::AirPodsConnect);
    let connect_bg = if airpods.connecting {
        Rgba::new(0.16, 0.56, 1.0, 0.55)
    } else if airpods.connected && airpods.is_default_audio {
        Rgba::new(0.18, 0.74, 0.46, if connect_hovered { 0.96 } else { 0.82 })
    } else {
        Rgba::new(0.16, 0.54, 1.0, if connect_hovered { 1.0 } else { 0.88 })
    };
    let connect_label = if airpods.connecting {
        "连接中"
    } else if airpods.connected && airpods.is_default_audio {
        "已连接"
    } else if airpods.connected {
        "切输出"
    } else if airpods.paired {
        "连接"
    } else {
        "配对连接"
    };
    let radius = layout_rect.connect_btn.height() * 0.48;
    canvas.fill_rounded(layout_rect.connect_btn, radius, connect_bg);
    let p_off = text.vertical_correction(pill_fmt);
    canvas.text(
        connect_label,
        pill_fmt,
        layout_rect.connect_btn,
        Rgba::new(1.0, 1.0, 1.0, 0.98),
        p_off,
    );

    let ignore_hovered = hover == Some(IslandHit::AirPodsIgnore);
    let ignore_bg = Rgba::new(1.0, 1.0, 1.0, if ignore_hovered { 0.22 } else { 0.12 });
    canvas.fill_rounded(layout_rect.ignore_btn, radius, ignore_bg);
    canvas.text(
        "忽略",
        pill_fmt,
        layout_rect.ignore_btn,
        Rgba::new(1.0, 1.0, 1.0, 0.86),
        p_off,
    );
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
            point3: Vector2 { X: cx_b, Y: cy - r },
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
            point3: Vector2 { X: cx_a, Y: cy + r },
        });
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
        sink.Close()?;
    }
    Ok(Some(path.cast()?))
}

#[allow(clippy::too_many_arguments)]
fn draw_agent_chip_strip(
    canvas: &Canvas<'_>,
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

fn draw_notice_accent(kind: NoticeIconKind) -> Rgba {
    match kind {
        NoticeIconKind::Audio => Rgba::new(0.32, 0.66, 1.0, 1.0),
        NoticeIconKind::AirPods => Rgba::new(0.34, 0.80, 0.98, 1.0),
        NoticeIconKind::Update => Rgba::new(0.24, 0.86, 0.58, 1.0),
        NoticeIconKind::Error => Rgba::new(1.0, 0.39, 0.36, 1.0),
        NoticeIconKind::Info => Rgba::new(0.64, 0.78, 1.0, 1.0),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_notice_icon(
    target: &ID2D1RenderTarget,
    d2d: &ID2D1Factory,
    canvas: &Canvas<'_>,
    brush: &ID2D1SolidColorBrush,
    rect: Rect,
    kind: NoticeIconKind,
    scale: f32,
    alpha: f32,
) {
    let side = rect.width().min(rect.height());
    let radius = side * layout::PILL_COVER_RADIUS_RATIO;
    let accent = draw_notice_accent(kind);
    canvas.fill_rounded(rect, radius, accent.with_alpha(0.22 * alpha));
    let fg = accent.with_alpha(0.98 * alpha);
    let cx = rect.center_x();
    let cy = rect.center_y();
    let sw = (1.35 * scale).max(1.0);

    match kind {
        NoticeIconKind::AirPods => {
            let inner = Rect::new(
                cx - side * 0.40,
                cy - side * 0.40,
                cx + side * 0.40,
                cy + side * 0.40,
            );
            draw_airpods_icon(
                target,
                brush,
                inner,
                fg,
                beautify_core::model::AirPodsModel::AirPodsPro2,
                false,
            );
        }
        NoticeIconKind::Audio => {
            canvas::set_brush(brush, fg);
            let box_r = Rect::new(
                cx - side * 0.28,
                cy - side * 0.14,
                cx - side * 0.10,
                cy + side * 0.14,
            );
            canvas.fill_rounded(box_r, 0.8 * scale, fg);
            let cone = [
                (cx - side * 0.12, cy - side * 0.12),
                (cx + side * 0.05, cy - side * 0.26),
                (cx + side * 0.05, cy + side * 0.26),
                (cx - side * 0.12, cy + side * 0.12),
            ];
            let _ = canvas.fill_polygon(d2d, &cone, (0.0, 0.0), fg);
            unsafe {
                target.DrawLine(
                    Vector2 {
                        X: cx + side * 0.14,
                        Y: cy - side * 0.13,
                    },
                    Vector2 {
                        X: cx + side * 0.17,
                        Y: cy,
                    },
                    brush,
                    sw,
                    None,
                );
                target.DrawLine(
                    Vector2 {
                        X: cx + side * 0.17,
                        Y: cy,
                    },
                    Vector2 {
                        X: cx + side * 0.14,
                        Y: cy + side * 0.13,
                    },
                    brush,
                    sw,
                    None,
                );
                target.DrawLine(
                    Vector2 {
                        X: cx + side * 0.24,
                        Y: cy - side * 0.22,
                    },
                    Vector2 {
                        X: cx + side * 0.29,
                        Y: cy,
                    },
                    brush,
                    sw,
                    None,
                );
                target.DrawLine(
                    Vector2 {
                        X: cx + side * 0.29,
                        Y: cy,
                    },
                    Vector2 {
                        X: cx + side * 0.24,
                        Y: cy + side * 0.22,
                    },
                    brush,
                    sw,
                    None,
                );
            }
        }
        NoticeIconKind::Update => {
            canvas::set_brush(brush, fg);
            unsafe {
                target.DrawLine(
                    Vector2 {
                        X: cx,
                        Y: cy - side * 0.26,
                    },
                    Vector2 {
                        X: cx,
                        Y: cy + side * 0.12,
                    },
                    brush,
                    sw,
                    None,
                );
                target.DrawLine(
                    Vector2 {
                        X: cx - side * 0.18,
                        Y: cy - side * 0.04,
                    },
                    Vector2 {
                        X: cx,
                        Y: cy + side * 0.14,
                    },
                    brush,
                    sw,
                    None,
                );
                target.DrawLine(
                    Vector2 {
                        X: cx + side * 0.18,
                        Y: cy - side * 0.04,
                    },
                    Vector2 {
                        X: cx,
                        Y: cy + side * 0.14,
                    },
                    brush,
                    sw,
                    None,
                );
                target.DrawLine(
                    Vector2 {
                        X: cx - side * 0.22,
                        Y: cy + side * 0.24,
                    },
                    Vector2 {
                        X: cx + side * 0.22,
                        Y: cy + side * 0.24,
                    },
                    brush,
                    sw,
                    None,
                );
            }
        }
        NoticeIconKind::Error => {
            let bar = Rect::new(
                cx - side * 0.075,
                cy - side * 0.27,
                cx + side * 0.075,
                cy + side * 0.08,
            );
            canvas.fill_rounded(bar, bar.width() * 0.5, fg);
            let dot_r = side * 0.085;
            canvas.fill_rounded(
                Rect::new(
                    cx - dot_r,
                    cy + side * 0.14,
                    cx + dot_r,
                    cy + side * 0.14 + dot_r * 2.0,
                ),
                dot_r,
                fg,
            );
        }
        NoticeIconKind::Info => {
            let dot_r = side * 0.08;
            canvas.fill_rounded(
                Rect::new(
                    cx - dot_r,
                    cy - side * 0.27,
                    cx + dot_r,
                    cy - side * 0.27 + dot_r * 2.0,
                ),
                dot_r,
                fg,
            );
            let bar = Rect::new(
                cx - side * 0.07,
                cy - side * 0.04,
                cx + side * 0.07,
                cy + side * 0.26,
            );
            canvas.fill_rounded(bar, bar.width() * 0.5, fg);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_notice_pill(
    target: &ID2D1RenderTarget,
    d2d: &ID2D1Factory,
    canvas: &Canvas<'_>,
    brush: &ID2D1SolidColorBrush,
    text: &TextEngine,
    chip_fmt: &IDWriteTextFormat,
    rect: Rect,
    notice: &IslandNotice,
    alpha: f32,
    reveal: f32,
    metrics: &Metrics,
) {
    let s = metrics.scale;
    let icon_d = (layout::PILL_COVER_SIZE * s)
        .min(rect.height() - 6.0 * s)
        .max(8.0);
    let cy = rect.center_y();
    let icon_rect = Rect::new(
        rect.left + 7.0 * s,
        cy - icon_d * 0.5,
        rect.left + 7.0 * s + icon_d,
        cy + icon_d * 0.5,
    );
    draw_notice_icon(target, d2d, canvas, brush, icon_rect, notice.icon, s, alpha);

    let text_alpha = alpha * layout::smoothstep(0.08, 0.78, reveal);
    if text_alpha <= 0.01 {
        return;
    }
    let slide_x = -(1.0 - layout::ease_out_cubic(reveal.clamp(0.0, 1.0))) * 5.0 * s;
    let text_l = icon_rect.right + 5.0 * s + slide_x;
    let text_r = (rect.right - 9.0 * s).max(text_l);
    if text_r - text_l <= 4.0 {
        return;
    }
    let fitted = text.fit(&notice.title, chip_fmt, text_r - text_l);
    let off = text.vertical_correction(chip_fmt);
    let tbox = Rect::new(text_l, rect.top, text_r, rect.bottom);
    let fg = if notice.icon == NoticeIconKind::Error {
        Rgba::new(1.0, 0.72, 0.70, 0.96 * text_alpha)
    } else {
        Rgba::new(1.0, 1.0, 1.0, 0.94 * text_alpha)
    };
    canvas.text(&fitted, chip_fmt, tbox, fg, off);
}

#[allow(clippy::too_many_arguments)]
fn draw_notice_card(
    target: &ID2D1RenderTarget,
    d2d: &ID2D1Factory,
    canvas: &Canvas<'_>,
    brush: &ID2D1SolidColorBrush,
    text: &TextEngine,
    title_fmt: &IDWriteTextFormat,
    detail_fmt: &IDWriteTextFormat,
    bounds: Rect,
    notice: &IslandNotice,
    detail_lines: &[String],
    embedded: bool,
    scale: f32,
) {
    let accent = draw_notice_accent(notice.icon);
    let inner_l = if embedded {
        let r = 11.0 * scale;
        canvas.fill_rounded(bounds, r, Rgba::new(1.0, 1.0, 1.0, 0.08));
        canvas.stroke_rounded(bounds, r, accent.with_alpha(0.30), (1.0 * scale).max(1.0));
        bounds.left + 9.0 * scale
    } else {
        bounds.left
    };
    let inner_r = if embedded {
        (bounds.right - 9.0 * scale).max(inner_l)
    } else {
        bounds.right
    };
    let top_pad = if embedded {
        layout::NOTICE_EMBED_PAD_Y * scale
    } else {
        0.0
    };
    let hdr_h = layout::NOTICE_HEADER_H * scale;
    let icon_d = (18.0 * scale).min(hdr_h).max(10.0);
    let hdr_top = bounds.top + top_pad;
    let hdr_cy = hdr_top + hdr_h * 0.5;
    let icon_rect = Rect::new(
        inner_l,
        hdr_cy - icon_d * 0.5,
        inner_l + icon_d,
        hdr_cy + icon_d * 0.5,
    );
    draw_notice_icon(
        target,
        d2d,
        canvas,
        brush,
        icon_rect,
        notice.icon,
        scale,
        1.0,
    );

    let title_l = icon_rect.right + 7.0 * scale;
    let title_w = (inner_r - title_l).max(8.0);
    let title_fitted = text.fit(&notice.title, title_fmt, title_w);
    let title_off = text.vertical_correction(title_fmt);
    canvas.text(
        &title_fitted,
        title_fmt,
        Rect::new(title_l, hdr_top, inner_r, hdr_top + hdr_h),
        Rgba::new(1.0, 1.0, 1.0, 0.96),
        title_off,
    );

    if !detail_lines.is_empty() {
        let line_h = layout::NOTICE_DETAIL_LINE_H * scale;
        let detail_off = text.vertical_correction(detail_fmt);
        let start_y = hdr_top + hdr_h + if embedded { 4.0 * scale } else { 5.0 * scale };
        let max_w = (inner_r - inner_l).max(8.0);
        for (i, line) in detail_lines.iter().enumerate() {
            let y = start_y + i as f32 * line_h;
            let fitted = text.fit(line, detail_fmt, max_w);
            canvas.text(
                &fitted,
                detail_fmt,
                Rect::new(inner_l, y, inner_r, y + line_h),
                Rgba::new(1.0, 1.0, 1.0, 0.78),
                detail_off,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_agent_app_icon(
    canvas: &Canvas<'_>,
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
        canvas.fill_image_rounded(bmp, rect, radius)?;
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
    brush: &ID2D1SolidColorBrush,
    bitmap: Option<&ID2D1Bitmap>,
    rect: Rect,
    radius: f32,
    fallback_tint: Rgba,
) -> Result<()> {
    if let Some(bmp) = bitmap {
        canvas.fill_image_rounded(bmp, rect, radius)?;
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
        (
            Transport::Previous,
            exp.previous,
            &glyphs.previous,
            BUTTON * glyph_scale,
        ),
        (
            Transport::Next,
            exp.next,
            &glyphs.next,
            BUTTON * glyph_scale,
        ),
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
                    split_notice: None,
                    slots: &[],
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
                                if pixels[idx] > 40 || pixels[idx + 1] > 40 || pixels[idx + 2] > 40
                                {
                                    min_y = min_y.min(y);
                                    max_y = max_y.max(y);
                                }
                            }
                        }
                        if min_y <= max_y {
                            max_y - min_y + 1
                        } else {
                            0
                        }
                    };
                    lyric_h = y_range(col.slot);
                    spec_h = y_range(col.spectrum);
                    Ok(())
                },
            )
            .expect("render ok");

        let cover_h = col.cover.height().round() as usize;
        assert!(
            spec_h.abs_diff(cover_h) <= 1,
            "spec_h={spec_h} cover_h={cover_h}"
        );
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
                        split_notice: None,
                        slots: &[],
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
                        assert_eq!(
                            pixels[idx + 3],
                            255,
                            "expand={expand_t} must be fully opaque"
                        );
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
                        split_notice: None,
                        slots: &[],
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
                    split_notice: None,
                    slots: &[],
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
                    split_notice: None,
                    slots: &[],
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
                    split_notice: None,
                    slots: &[],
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
                    assert_eq!(
                        (pixels[mi], pixels[mi + 1], pixels[mi + 2], pixels[mi + 3]),
                        (0, 0, 0, 255)
                    );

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
                    split_notice: None,
                    slots: &[],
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
                    split_notice: None,
                    slots: &[],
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
                    split_notice: None,
                    slots: &[],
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
                        assert!(
                            any_icon_px,
                            "every multi-agent chip icon must render colored pixels"
                        );
                        assert!(
                            any_text_px,
                            "every multi-agent chip must render status label pixels"
                        );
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
                    split_notice: None,
                    slots: &[],
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    for slot in &split_chips {
                        let any_icon_lit = ((slot.icon.top.ceil() as usize)
                            ..(slot.icon.bottom.floor() as usize))
                            .any(|y| {
                                ((slot.icon.left.ceil() as usize)
                                    ..(slot.icon.right.floor() as usize))
                                    .any(|x| {
                                        let i = y * stride + x * 4;
                                        pixels[i] > 35 || pixels[i + 1] > 35 || pixels[i + 2] > 35
                                    })
                            });
                        let any_text_lit = ((slot.text.top.ceil() as usize)
                            ..(slot.text.bottom.floor() as usize))
                            .any(|y| {
                                ((slot.text.left.ceil() as usize)
                                    ..(slot.text.right.floor() as usize))
                                    .any(|x| {
                                        let i = y * stride + x * 4;
                                        pixels[i] > 35 || pixels[i + 1] > 35 || pixels[i + 2] > 35
                                    })
                            });
                        assert!(
                            any_icon_lit,
                            "each split agent icon slot must draw real app icon"
                        );
                        assert!(
                            any_text_lit,
                            "each split agent chip must also draw status label"
                        );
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
                    split_notice: None,
                    slots: &[],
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
                    split_notice: None,
                    slots: &[],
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
                    let any_icon_lit = ((slot.icon.top.ceil() as usize)
                        ..(slot.icon.bottom.floor() as usize))
                        .any(|y| {
                            ((slot.icon.left.ceil() as usize)..(slot.icon.right.floor() as usize))
                                .any(|x| {
                                    let i = y * stride + x * 4;
                                    pixels[i] > 35 || pixels[i + 1] > 35 || pixels[i + 2] > 35
                                })
                        });
                    let any_text_lit = ((slot.text.top.ceil() as usize)
                        ..(slot.text.bottom.floor() as usize))
                        .any(|y| {
                            ((slot.text.left.ceil() as usize)..(slot.text.right.floor() as usize))
                                .any(|x| {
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
                    split_notice: None,
                    slots: &[],
                    expand_t: 1.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    let any_orange_in_hdr =
                        ((hdr.top.ceil() as usize)..(hdr.bottom.floor() as usize)).any(|y| {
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
                    let any_orange_in_row =
                        ((row.top.ceil() as usize)..(row.bottom.floor() as usize)).any(|y| {
                            ((row.left.ceil() as usize)..((row.left + 28.0).floor() as usize)).any(
                                |x| {
                                    let i = y * stride + x * 4;
                                    u16::from(pixels[i + 2]) > u16::from(pixels[i]) + 30
                                },
                            )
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
                    split_notice: None,
                    slots: &[],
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
                    let any_bright_digit =
                        ((badge0.top.ceil() as usize)..(badge0.bottom.floor() as usize)).any(|y| {
                            ((badge0.left.ceil() as usize)..(badge0.right.floor() as usize)).any(
                                |x| {
                                    let i = y * stride + x * 4;
                                    pixels[i] > 140 && pixels[i + 1] > 140 && pixels[i + 2] > 140
                                },
                            )
                        });
                    assert!(
                        any_bright_digit,
                        "count badge must draw crisp bright digit '2'"
                    );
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
        assert!(
            (0.36..=0.45).contains(&r_ratio),
            "expected large rounded-square ratio, got {r_ratio}"
        );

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
                    split_notice: None,
                    slots: &[],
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
                    split_notice: None,
                    slots: &[],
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
                    assert_eq!(
                        pixels[ri + 3],
                        0,
                        "stage 1 must keep outer capsule space clear"
                    );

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
                    split_notice: None,
                    slots: &[],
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
                    split_notice: None,
                    slots: &[],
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
                    assert_eq!(
                        pixels[i + 3],
                        255,
                        "liquid bridge must fill gap center during merge"
                    );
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
                    split_notice: None,
                    slots: &[],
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

        assert_eq!(
            state.island_presentation(),
            IslandPresentation::MediaWithAgentSplit
        );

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
                    split_notice: None,
                    slots: &[],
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

    #[test]
    fn expanded_progress_shows_knob_only_when_seekable_and_hover_notice_when_unsupported() {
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
            position_ms: 90_000,
            duration_ms: 180_000,
            can_seek: false,
            artwork: Some(tiny_artwork_bmp()),
            ..Default::default()
        });

        let metrics = layout::island_metrics(&cfg, 96);
        let size = layout::window_size(&cfg, &metrics);
        let win = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
        let mut painter = IslandPainter::new().expect("painter init");
        let (shell, _) = layout::morphed_shell(win, 210.0, 1.0, &metrics);
        let exp = layout::expanded_layout(shell, true, 0.5, &metrics);

        // 1. Non-seekable session hides the white grabber knob above the 4px track.
        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.0; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: 210.0,
                    split_width: 0.0,
                    split_sep: 0.0,
                    split_agents: None,
                    split_notice: None,
                    slots: &[],
                    expand_t: 1.0,
                    position_ms: 90_000,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    let kx = exp.progress_knob_x.round() as usize;
                    let above_y =
                        (exp.progress_track.center_y() - 2.5 * metrics.scale).round() as usize;
                    let i = above_y * stride + kx * 4;
                    assert!(
                        pixels[i] < 40 && pixels[i + 1] < 40 && pixels[i + 2] < 40,
                        "non-seekable track must not draw white knob above track, got bgra={:?}",
                        &pixels[i..i + 4]
                    );
                    Ok(())
                },
            )
            .expect("non-seekable progress render ok");

        // 2. Hovering non-seekable progress shows subtle explanation pill.
        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.0; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: 210.0,
                    split_width: 0.0,
                    split_sep: 0.0,
                    split_agents: None,
                    split_notice: None,
                    slots: &[],
                    expand_t: 1.0,
                    position_ms: 90_000,
                    pulse: 0.5,
                    hover: Some(IslandHit::Progress),
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    let cx = exp.progress_hit.center_x().round() as usize;
                    let cy = exp.progress_hit.center_y().round() as usize;
                    let i = cy * stride + cx * 4;
                    assert!(
                        pixels[i] > 30 || pixels[i + 1] > 30 || pixels[i + 2] > 30,
                        "hovering non-seekable progress must show notice badge, got bgra={:?}",
                        &pixels[i..i + 4]
                    );
                    Ok(())
                },
            )
            .expect("non-seekable hover notice render ok");

        // 3. Seekable session draws the bright white grabber knob cleanly.
        Arc::make_mut(&mut state.media).can_seek = true;
        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.0; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: 210.0,
                    split_width: 0.0,
                    split_sep: 0.0,
                    split_agents: None,
                    split_notice: None,
                    slots: &[],
                    expand_t: 1.0,
                    position_ms: 90_000,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    let kx = exp.progress_knob_x.round() as usize;
                    let above_y =
                        (exp.progress_track.center_y() - 2.5 * metrics.scale).round() as usize;
                    let i = above_y * stride + kx * 4;
                    assert!(
                        pixels[i] > 180 && pixels[i + 1] > 180 && pixels[i + 2] > 180,
                        "seekable track must draw bright white knob, got bgra={:?}",
                        &pixels[i..i + 4]
                    );
                    Ok(())
                },
            )
            .expect("seekable progress knob render ok");
    }

    #[test]
    fn airpods_banner_and_media_split_render_battery_meters_and_anc_pills() {
        use beautify_core::model::{AirPodsModel, AirPodsPodState, AirPodsSnapshot};
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let mut cfg = beautify_core::Config::default();
        cfg.island.enabled = true;
        cfg.island.show_media = true;
        cfg.airpods.enabled = true;
        cfg.airpods.show_in_island = true;

        let mut state = WidgetState::new(cfg.clone());
        let future_ms = (beautify_core::now_millis().max(0) as u64) + 30_000;
        state.airpods = Arc::new(AirPodsSnapshot {
            model: AirPodsModel::AirPodsPro2,
            device_name: "Pro 2".into(),
            connected: false,
            paired: true,
            ble_visible: true,
            lid_open: true,
            popup_seq: 1,
            popup_until_ms: future_ms,
            left: AirPodsPodState {
                battery: Some(80),
                charging: false,
            },
            right: AirPodsPodState {
                battery: Some(90),
                charging: true,
            },
            case: AirPodsPodState {
                battery: Some(100),
                charging: false,
            },
            ..Default::default()
        });

        assert_eq!(
            state.island_presentation(),
            IslandPresentation::AirPodsBanner
        );
        let mut painter = IslandPainter::new().expect("IslandPainter available");
        let metrics = layout::island_metrics(&cfg, 96);
        let size = layout::window_size(&cfg, &metrics);

        // 1. Expanded solo AirPods lid-open card draws meters + Connect & Ignore buttons cleanly.
        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.0; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: 190.0,
                    split_width: 0.0,
                    split_sep: 0.0,
                    split_agents: None,
                    split_notice: None,
                    slots: &[],
                    expand_t: 1.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: Some(IslandHit::AirPodsConnect),
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    let card_h = layout::expanded_card_height_full(false, true, true, 0, &metrics);
                    let window = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
                    let (shell, _, _) = layout::morphed_shell_liquid(
                        window, 190.0, 0.0, 1.0, 0.0, card_h, &metrics,
                    );
                    let ap = layout::airpods_card_layout(
                        shell,
                        false,
                        AirPodsModel::AirPodsPro2,
                        &metrics,
                    );
                    assert_eq!(
                        layout::hit_test_with_airpods(
                            shell,
                            None,
                            false,
                            Some(AirPodsModel::AirPodsPro2),
                            1.0,
                            false,
                            false,
                            0,
                            ap.connect_btn.center_x(),
                            ap.connect_btn.center_y(),
                            &metrics,
                        ),
                        Some(IslandHit::AirPodsConnect)
                    );
                    assert_eq!(
                        layout::hit_test_with_airpods(
                            shell,
                            None,
                            false,
                            Some(AirPodsModel::AirPodsPro2),
                            1.0,
                            false,
                            false,
                            0,
                            ap.ignore_btn.center_x(),
                            ap.ignore_btn.center_y(),
                            &metrics,
                        ),
                        Some(IslandHit::AirPodsIgnore)
                    );

                    let cx = ap.connect_btn.center_x() as usize;
                    let cy = ap.connect_btn.center_y() as usize;
                    let bgra = &pixels[cy * stride + cx * 4..cy * stride + cx * 4 + 4];
                    assert!(
                        bgra[3] > 200 && bgra[0] > 100,
                        "connect button must draw blue accent"
                    );
                    Ok(())
                },
            )
            .expect("AirPodsBanner expanded render ok");

        // 2. Playing Media + AirPods lid open shows split badge without losing media.
        cfg.media.enabled = true;
        state.config = Arc::new(cfg.clone());
        state.media = Arc::new(MediaSnapshot {
            has_session: true,
            title: "Track".into(),
            artist: "Artist".into(),
            status: PlaybackStatus::Playing,
            ..Default::default()
        });
        assert_eq!(
            state.island_presentation(),
            IslandPresentation::MediaWithAirPodsSplit
        );

        let split_w = layout::split_airpods_pill_width(44.0, &metrics);
        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.2; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: 190.0,
                    split_width: split_w,
                    split_sep: 1.0,
                    split_agents: None,
                    split_notice: None,
                    slots: &[],
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.5,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    let window = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
                    let card_h = layout::expanded_card_height_full(true, true, true, 0, &metrics);
                    let (_, _, badge) = layout::morphed_shell_liquid(
                        window, 190.0, split_w, 0.0, 1.0, card_h, &metrics,
                    );
                    let badge = badge.expect("AirPods split droplet present");
                    let cx = badge.center_x() as usize;
                    let cy = badge.center_y() as usize;
                    let px = &pixels[cy * stride + cx * 4..cy * stride + cx * 4 + 4];
                    assert_eq!(px[3], 255, "split AirPods droplet must be opaque");
                    Ok(())
                },
            )
            .expect("MediaWithAirPodsSplit render ok");
    }

    #[test]
    fn renders_notice_solo_right_split_liquid_bridge_and_expanded_detail_card() {
        use crate::state::{IslandNotice, NoticeIconKind};
        use beautify_core::model::MediaSnapshot;
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let mut cfg = beautify_core::Config::default();
        cfg.island.enabled = true;
        cfg.island.show_media = true;
        cfg.media.enabled = true;
        let future_ms = beautify_core::now_millis().max(0) as u64 + 30_000;
        let notice = IslandNotice {
            seq: 1,
            title: "已切换到".into(),
            detail: "扬声器 (Realtek Audio)\n麦克风 (USB)".into(),
            icon: NoticeIconKind::Audio,
            expires_at_ms: future_ms,
            paused_remaining_ms: None,
        };

        let mut state = WidgetState::new(cfg.clone());
        state.notice = Some(notice.clone());
        assert_eq!(
            state.island_presentation(),
            IslandPresentation::NoticeBanner
        );

        let mut painter = IslandPainter::new().expect("IslandPainter available");
        let metrics = layout::island_metrics(&cfg, 96);
        let size = layout::window_size(&cfg, &metrics);
        let pill_w = layout::split_notice_pill_width(
            painter.measure_chip_line(&notice.title, metrics.scale),
            &metrics,
        );

        // 1. Solo collapsed notice pill.
        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.0; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: pill_w,
                    split_width: 0.0,
                    split_sep: 0.0,
                    split_agents: None,
                    split_notice: None,
                    slots: &[],
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.0,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |_, _| Ok(()),
            )
            .expect("solo notice pill renders cleanly");

        // 2. Mid-separation liquid bridge + settled right-side detached notice pill.
        state.media = Arc::new(MediaSnapshot {
            has_session: true,
            title: "Song".into(),
            artist: "Artist".into(),
            ..Default::default()
        });
        assert!(state.has_notice_split());
        let window = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
        let card_h =
            layout::expanded_card_height_with_notice(true, false, false, 0, Some(2), &metrics);
        let sep_mid = 0.65;
        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.2; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: 180.0,
                    split_width: pill_w,
                    split_sep: sep_mid,
                    split_agents: None,
                    split_notice: Some(&notice),
                    slots: &[],
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.0,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    let (sm, _, bm) = layout::morphed_shell_liquid(
                        window, 180.0, pill_w, 0.0, sep_mid, card_h, &metrics,
                    );
                    let bm = bm.expect("mid-separation notice droplet present");
                    let gx = ((sm.right + bm.left) * 0.5) as usize;
                    let gy = bm.center_y() as usize;
                    assert_eq!(
                        pixels[gy * stride + gx * 4 + 3],
                        255,
                        "liquid meniscus must bridge gap"
                    );
                    Ok(())
                },
            )
            .expect("mid-separation notice split renders cleanly");

        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.2; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: 180.0,
                    split_width: pill_w,
                    split_sep: 1.0,
                    split_agents: None,
                    split_notice: Some(&notice),
                    slots: &[],
                    expand_t: 0.0,
                    position_ms: 0,
                    pulse: 0.0,
                    hover: Some(IslandHit::NoticeBadge),
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |pixels, stride| {
                    let (_, _, b1) = layout::morphed_shell_liquid(
                        window, 180.0, pill_w, 0.0, 1.0, card_h, &metrics,
                    );
                    let b1 = b1.expect("settled notice droplet present");
                    let cx = b1.center_x() as usize;
                    let cy = b1.center_y() as usize;
                    assert_eq!(
                        pixels[cy * stride + cx * 4 + 3],
                        255,
                        "settled notice droplet opaque"
                    );
                    Ok(())
                },
            )
            .expect("settled notice split renders cleanly");

        // 3. Expanded media card with embedded multi-line notice banner.
        painter
            .render(
                &IslandDrawParams {
                    state: &state,
                    spectrum_bars: &[0.2; crate::layout::SPECTRUM_BARS],
                    size,
                    dpi: 96,
                    pill_width: 180.0,
                    split_width: pill_w,
                    split_sep: 0.0,
                    split_agents: None,
                    split_notice: None,
                    slots: &[],
                    expand_t: 1.0,
                    position_ms: 0,
                    pulse: 0.0,
                    hover: None,
                    dragging_seek: false,
                    entrance: IslandEntrance::SETTLED,
                },
                |_, _| Ok(()),
            )
            .expect("expanded media + embedded notice renders cleanly");
    }
}
