//! Geometry, morph interpolation, progress formatting, and hit testing for
//! the independent top-center Media Dynamic Island.

use beautify_core::model::AirPodsModel;
use beautify_core::Config;

use crate::layout::{self, Metrics, Rect, Transport};
use crate::state::IslandSlotKind;

/// Scale multiplier shrinking the Dynamic Island default `100%` to 80% of
/// the prior oversized baseline.
pub const ISLAND_BASE_SCALE: f32 = 0.80;

/// Effective pixel metrics for the Dynamic Island, driven independently by
/// `island.scale` rather than the taskbar widget's `widget.scale`.
pub fn island_metrics(cfg: &Config, dpi: u32) -> Metrics {
    let user = if cfg.island.scale.is_finite() {
        cfg.island.scale.clamp(0.6, 1.8)
    } else {
        1.0
    };
    Metrics::with_scale(dpi, user * ISLAND_BASE_SCALE)
}

/// Outer shadow/AA margin around the island inside the layered surface.
pub const WINDOW_INSET: f32 = 5.5;
/// Total duration of the two-stage spring entrance choreography (cover/icon bloom -> stretch).
pub const ENTER_DURATION_SECS: f32 = 0.50;
/// Collapsed capsule height in 96-DPI design pixels at `1.0x` design units.
pub const PILL_HEIGHT: f32 = 30.0;
/// Unified element height shared by collapsed cover, lyric slot, and spectrum.
pub const PILL_COVER_SIZE: f32 = 18.0;
pub const PILL_COVER_LEFT_PAD: f32 = 7.0;
pub const PILL_RIGHT_PAD: f32 = 9.0;
pub const PILL_GAP: f32 = 7.0;
pub const PILL_SLOT_MIN: f32 = 72.0;

/// Detached secondary capsule shown beside the music pill when AI agents work.
pub const SPLIT_GAP: f32 = 6.0;
pub const SPLIT_BADGE_SIZE: f32 = 30.0;
/// Maximum surface gap (`badge.left - shell.right` in 96-DPI design units) at which
/// a concave metaball liquid meniscus bridge links the primary and split capsules.
/// Strictly smaller than `SPLIT_GAP` so settled dual sub-islands separate cleanly.
pub const BRIDGE_MAX_GAP: f32 = 4.8;

/// Collapsed multi-agent chip strip metrics.
pub const CHIP_GAP: f32 = 5.0;
pub const CHIP_SEP_GAP: f32 = 12.0;
pub const CHIP_COUNT_H: f32 = 16.0;
pub const CHIP_COUNT_GAP: f32 = 4.0;
pub const CHIP_COUNT_PX: f32 = 10.5;

/// Expanded card AI agent task rows.
pub const AGENT_ROW_H: f32 = 30.0;
pub const AGENT_ROW_GAP: f32 = 6.0;
pub const AGENT_MAX_ROWS_WITH_MEDIA: usize = 3;
pub const AGENT_MAX_ROWS_SOLO: usize = 4;
pub const AGENT_SOLO_HEADER_H: f32 = 26.0;

pub const AIRPODS_SOLO_HDR_H: f32 = 34.0;
pub const AIRPODS_METERS_H: f32 = 58.0;
pub const AIRPODS_ACTION_BAR_H: f32 = 32.0;
pub const AIRPODS_STRIP_H: f32 = 42.0;
pub const AIRPODS_STRIP_GAP: f32 = 8.0;

/// Transient notification capsule & expanded banner metrics.
pub const HEADSET_SPLIT_MAX_W: f32 = 168.0;
pub const NOTICE_SPLIT_MAX_W: f32 = 168.0;
pub const NOTICE_TEXT_MAX_W: f32 = 128.0;
pub const NOTICE_HEADER_H: f32 = 22.0;
pub const NOTICE_DETAIL_LINE_H: f32 = 15.5;
pub const NOTICE_MAX_DETAIL_LINES: usize = 4;
pub const NOTICE_TITLE_PX: f32 = 13.0;
pub const NOTICE_DETAIL_PX: f32 = 11.5;
pub const NOTICE_EMBED_PAD_Y: f32 = 9.0;

/// Enlarged rounded-square corner ratios (squircle silhouette, intentionally < 0.50
/// circle) keeping covers & agent icons safely inset from the capsule rim.
pub const PILL_COVER_RADIUS_RATIO: f32 = 0.38;
pub const CARD_COVER_RADIUS_RATIO: f32 = 0.36;

/// Expanded card geometry in 96-DPI design units (scaled by `island_metrics`).
pub const CARD_WIDTH: f32 = 384.0;
pub const CARD_HEIGHT: f32 = 144.0;
pub const CARD_RADIUS: f32 = 24.0;
pub const CARD_PAD: f32 = 14.0;
/// Top-row height shared by expanded cover and its 2-line text block.
pub const CARD_COVER_SIZE: f32 = 48.0;
pub const CARD_PROGRESS_H: f32 = 20.0;
pub const CARD_PROGRESS_TRACK_H: f32 = 4.0;
pub const CARD_TIME_W: f32 = 38.0;
pub const CARD_TIME_GAP: f32 = 8.0;
/// Balanced compact spectrum height centered vertically in the expanded header.
pub const CARD_SPECTRUM_W: f32 = 32.0;
pub const CARD_SPECTRUM_H: f32 = 26.0;

pub const CTRL_SIDE_W: f32 = 32.0;
pub const CTRL_TOGGLE_W: f32 = 46.0;
pub const CTRL_H: f32 = 30.0;
pub const CTRL_GAP: f32 = 18.0;

pub const PILL_LYRIC_PX: f32 = 13.5;
pub const CARD_LINE1_PX: f32 = 16.5;
pub const CARD_LINE2_PX: f32 = 13.0;
pub const CARD_TIME_PX: f32 = 10.5;
pub const AGENT_SOLO_HEADER_PX: f32 = 14.0;
pub const AGENT_ROW_TITLE_PX: f32 = 13.0;
pub const AGENT_ROW_META_PX: f32 = 11.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IslandHit {
    Expand,
    Collapse,
    Progress,
    Transport(Transport),
    CardBody,
    AgentBadge,
    AgentItem(usize),
    AirPodsBadge,
    AirPodsConnect,
    AirPodsIgnore,
    NoticeBadge,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AirPodsCardLayout {
    pub bounds: Rect,
    pub header: Rect,
    /// Left, Right, Case meter boxes (`None` when compact strip or over-ear).
    pub meters: [Option<Rect>; 3],
    pub connect_btn: Rect,
    pub ignore_btn: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CollapsedLayout {
    pub shell: Rect,
    pub radius: f32,
    pub cover: Rect,
    pub cover_radius: f32,
    pub slot: Rect,
    pub spectrum: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExpandedLayout {
    pub shell: Rect,
    pub radius: f32,
    pub cover: Rect,
    pub cover_radius: f32,
    /// First row beside album cover: live timed lyric (or track title fallback).
    pub line1: Rect,
    /// Second row beside album cover: `歌名 - 歌手` (album name excluded).
    pub line2: Rect,
    pub spectrum: Rect,
    pub elapsed: Rect,
    pub duration: Rect,
    pub progress_hit: Rect,
    pub progress_track: Rect,
    pub progress_fill: Rect,
    pub progress_knob_x: f32,
    pub previous: Rect,
    pub toggle: Rect,
    pub next: Rect,
}

/// Two-stage elastic entrance choreography state computed at `elapsed_secs`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EntranceFrame {
    pub scale: f32,
    pub offset_y: f32,
    pub shell_alpha: f32,
    pub stretch: f32,
    pub content_reveal: f32,
    pub split_reveal: f32,
    pub settled: bool,
}

pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
}

pub fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let span = edge1 - edge0;
    if span <= 1e-6 {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((x - edge0) / span).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

pub fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

/// Damped spring starting at `start` (`t=0`), overshooting slightly past `1.0`,
/// and smoothly settling to exact `1.0` at `t=1`.
fn damped_spring(t: f32, start: f32, decay: f32, freq: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t <= 0.0 {
        return start;
    }
    if t >= 1.0 {
        return 1.0;
    }
    let raw = 1.0 - (1.0 - start) * (-decay * t).exp() * (freq * t).cos();
    let tail = smoothstep(0.82, 1.0, t);
    raw + (1.0 - raw) * tail
}

/// Stage-1 tight capsule width cradling only the album cover or first AI tool icon.
pub fn seed_pill_width(metrics: &Metrics) -> f32 {
    let s = metrics.scale;
    (PILL_COVER_SIZE * s + 2.0 * PILL_COVER_LEFT_PAD * s).max(PILL_HEIGHT * s)
}

/// Compute the lively two-stage spring entrance at `elapsed_secs`:
/// - `0.00s..0.11s`: Cover / AI tool icon blooms in at `seed_pill_width` with spring scale & drop.
/// - `0.11s..0.50s`: Capsule stretches with subtle elastic overshoot, revealing text, badges,
///   spectrum bars, and split agent pill.
pub fn entrance_frame(elapsed_secs: f32, metrics: &Metrics) -> EntranceFrame {
    let sec = elapsed_secs.max(0.0);
    if sec >= ENTER_DURATION_SECS {
        return EntranceFrame {
            scale: 1.0,
            offset_y: 0.0,
            shell_alpha: 1.0,
            stretch: 1.0,
            content_reveal: 1.0,
            split_reveal: 1.0,
            settled: true,
        };
    }
    let t_alpha = (sec / 0.10).clamp(0.0, 1.0);
    let shell_alpha = ease_out_cubic(t_alpha);

    let t1 = (sec / 0.24).clamp(0.0, 1.0);
    let scale = damped_spring(t1, 0.45, 7.5, 10.5);
    let offset_y = -4.5 * metrics.scale * (1.0 - ease_out_cubic(t1));

    let t2 = ((sec - 0.11) / (ENTER_DURATION_SECS - 0.11)).clamp(0.0, 1.0);
    let stretch = if t2 <= 0.0 {
        0.0
    } else {
        damped_spring(t2, 0.0, 5.6, 6.04)
    };
    let content_reveal = smoothstep(0.10, 0.74, t2);
    let split_reveal = smoothstep(0.28, 0.92, t2);

    EntranceFrame {
        scale,
        offset_y,
        shell_alpha,
        stretch,
        content_reveal,
        split_reveal,
        settled: false,
    }
}

pub fn inset(metrics: &Metrics) -> f32 {
    (WINDOW_INSET * metrics.scale).round().max(2.0)
}

pub fn collapsed_spectrum_width(show_spectrum: bool, metrics: &Metrics) -> f32 {
    layout::spectrum_width(metrics, show_spectrum)
}

pub fn collapsed_width(
    cfg: &Config,
    metrics: &Metrics,
    text_width: f32,
    preview_width: bool,
) -> f32 {
    collapsed_width_for(
        cfg,
        metrics,
        text_width,
        preview_width,
        cfg.media.show_spectrum,
    )
}

pub fn collapsed_width_for(
    cfg: &Config,
    metrics: &Metrics,
    text_width: f32,
    preview_width: bool,
    show_spectrum: bool,
) -> f32 {
    let s = metrics.scale;
    let cover = PILL_COVER_SIZE * s;
    let gap = PILL_GAP * s;
    let left_pad = PILL_COVER_LEFT_PAD * s;
    let right_pad = PILL_RIGHT_PAD * s;
    let slot_max = (cfg.widget.lyric_max_width as f32 * s).max(PILL_SLOT_MIN * s);
    let slot_w = if preview_width {
        slot_max
    } else {
        text_width.clamp(PILL_SLOT_MIN * s, slot_max)
    };
    let spec_w = collapsed_spectrum_width(show_spectrum, metrics);
    let spec_part = if spec_w > 0.0 { gap + spec_w } else { 0.0 };
    left_pad + cover + gap + slot_w + spec_part + right_pad
}

pub fn max_collapsed_width(cfg: &Config, metrics: &Metrics) -> f32 {
    collapsed_width_for(cfg, metrics, f32::MAX, true, true)
}

pub fn visible_agent_rows(has_media: bool, agent_count: usize) -> usize {
    let cap = if has_media {
        AGENT_MAX_ROWS_WITH_MEDIA
    } else {
        AGENT_MAX_ROWS_SOLO
    };
    agent_count.min(cap)
}

pub fn airpods_section_height(
    has_media: bool,
    has_airpods_card: bool,
    _supports_anc: bool,
    metrics: &Metrics,
) -> f32 {
    if !has_airpods_card {
        return 0.0;
    }
    let s = metrics.scale;
    if has_media {
        (AIRPODS_STRIP_GAP + AIRPODS_STRIP_H) * s
    } else {
        (CARD_PAD * 2.0 + AIRPODS_SOLO_HDR_H + 8.0 + AIRPODS_METERS_H + 10.0 + AIRPODS_ACTION_BAR_H)
            * s
    }
}

pub fn expanded_card_height(has_media: bool, agent_count: usize, metrics: &Metrics) -> f32 {
    expanded_card_height_full(has_media, false, false, agent_count, metrics)
}

pub fn notice_inner_height(detail_lines: usize, metrics: &Metrics) -> f32 {
    let s = metrics.scale;
    let lines = detail_lines.min(NOTICE_MAX_DETAIL_LINES);
    let detail_h = if lines == 0 {
        0.0
    } else {
        4.0 + lines as f32 * NOTICE_DETAIL_LINE_H
    };
    (NOTICE_EMBED_PAD_Y * 2.0 + NOTICE_HEADER_H + detail_h) * s
}

pub fn expanded_card_height_full(
    has_media: bool,
    has_airpods_card: bool,
    supports_anc: bool,
    agent_count: usize,
    metrics: &Metrics,
) -> f32 {
    expanded_card_height_with_notice(
        has_media,
        has_airpods_card,
        supports_anc,
        agent_count,
        None,
        metrics,
    )
}

pub fn expanded_card_height_with_notice(
    has_media: bool,
    has_airpods_card: bool,
    supports_anc: bool,
    agent_count: usize,
    notice_detail_lines: Option<usize>,
    metrics: &Metrics,
) -> f32 {
    let s = metrics.scale;
    let rows = visible_agent_rows(has_media, agent_count);
    let has_other = has_media || has_airpods_card || rows > 0;
    let notice_extra = match notice_detail_lines {
        Some(lines) if has_other => notice_inner_height(lines, metrics) + 8.0 * s,
        Some(lines) => {
            let capped = lines.min(NOTICE_MAX_DETAIL_LINES);
            let detail_h = if capped == 0 {
                0.0
            } else {
                5.0 + capped as f32 * NOTICE_DETAIL_LINE_H
            };
            return (CARD_PAD * 2.0 + NOTICE_HEADER_H + detail_h) * s;
        }
        None => 0.0,
    };
    let rows_h = if rows == 0 {
        0.0
    } else {
        rows as f32 * AGENT_ROW_H * s + (rows - 1) as f32 * AGENT_ROW_GAP * s
    };
    let airpods_h = airpods_section_height(has_media, has_airpods_card, supports_anc, metrics);
    let base = if has_media {
        let agent_sep = if rows > 0 { 10.0 * s } else { 0.0 };
        CARD_HEIGHT * s + airpods_h + agent_sep + rows_h
    } else if has_airpods_card && rows == 0 {
        airpods_h
    } else {
        let solo_extra = airpods_h;
        let rows = rows.max(1);
        let rows_h = rows as f32 * AGENT_ROW_H * s + (rows - 1) as f32 * AGENT_ROW_GAP * s;
        let hdr = if solo_extra > 0.0 {
            solo_extra + 10.0 * s
        } else {
            (CARD_PAD * 2.0 + AGENT_SOLO_HEADER_H + 8.0) * s
        };
        hdr + rows_h
    };
    base + notice_extra
}

pub fn notice_banner_box(
    shell: Rect,
    has_other_content: bool,
    detail_lines: usize,
    metrics: &Metrics,
) -> Rect {
    let s = metrics.scale;
    let pad = CARD_PAD * s;
    let left = shell.left + pad;
    let right = (shell.right - pad).max(left);
    if has_other_content {
        let h = notice_inner_height(detail_lines, metrics);
        let bottom = shell.bottom - 10.0 * s;
        Rect::new(left, (bottom - h).max(shell.top + pad), right, bottom)
    } else {
        Rect::new(
            left,
            shell.top + pad,
            right,
            (shell.bottom - pad).max(shell.top + pad),
        )
    }
}

pub fn split_notice_pill_width(text_w: f32, metrics: &Metrics) -> f32 {
    let s = metrics.scale;
    let icon_d = PILL_COVER_SIZE * s;
    let left_pad = 7.0 * s;
    let gap = 5.0 * s;
    let right_pad = 9.0 * s;
    let clamped_tw = text_w.clamp(12.0 * s, NOTICE_TEXT_MAX_W * s);
    (left_pad + icon_d + gap + clamped_tw + right_pad)
        .clamp(SPLIT_BADGE_SIZE * s, NOTICE_SPLIT_MAX_W * s)
}

pub fn split_airpods_pill_width(text_w: f32, metrics: &Metrics) -> f32 {
    let s = metrics.scale;
    let icon_d = PILL_COVER_SIZE * s;
    let left_pad = 7.0 * s;
    let gap = 5.0 * s;
    let right_pad = 8.0 * s;
    let clamped_tw = text_w.clamp(12.0 * s, (HEADSET_SPLIT_MAX_W - 38.0) * s);
    (left_pad + icon_d + gap + clamped_tw + right_pad)
        .clamp(SPLIT_BADGE_SIZE * s, HEADSET_SPLIT_MAX_W * s)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IslandSlotGeom {
    pub kind: IslandSlotKind,
    pub width: f32,
    pub presence: f32,
}

/// Lay out 1..=4 independent island capsules left-to-right, centered within `window`
/// and clamped inside `max_total_w` so settled capsules never overlap or overflow the screen.
pub fn layout_island_slots(
    window: Rect,
    slots: &[IslandSlotGeom],
    metrics: &Metrics,
    max_total_w: f32,
) -> Vec<(IslandSlotKind, Rect)> {
    let s = metrics.scale;
    let pill_h = PILL_HEIGHT * s;
    let top = window.top + inset(metrics);
    let cy = top + pill_h * 0.5;
    let d = SPLIT_BADGE_SIZE * s;
    let max_w = max_total_w.max(pill_h);

    let mut items: Vec<(IslandSlotKind, f32, f32)> = Vec::with_capacity(slots.len());
    for (idx, slot) in slots.iter().enumerate() {
        let sep = slot.presence.clamp(0.0, 1.12);
        if idx > 0 && sep <= 0.002 {
            continue;
        }
        let bw = if idx == 0 {
            slot.width.max(pill_h)
        } else {
            lerp(pill_h, slot.width.max(pill_h), (sep * 1.18).clamp(0.0, 1.0))
        };
        let gap = if idx == 0 {
            0.0
        } else if sep <= 0.44 {
            let k = smoothstep(0.0, 0.44, sep);
            lerp(-bw, -1.5 * s, k)
        } else if sep <= 0.88 {
            let k = (sep - 0.44) / 0.44;
            lerp(-1.5 * s, BRIDGE_MAX_GAP * s, k)
        } else {
            let k = (sep - 0.88) / 0.12;
            BRIDGE_MAX_GAP * s + (SPLIT_GAP - BRIDGE_MAX_GAP) * s * k
        };
        items.push((slot.kind, bw, gap));
    }
    if items.is_empty() {
        return Vec::new();
    }

    // Clamp total settled span inside `max_w` by compressing flexible widths first.
    let gap_sum: f32 = items.iter().skip(1).map(|(_, _, g)| g.max(0.0)).sum();
    let width_sum: f32 = items.iter().map(|(_, w, _)| *w).sum();
    if width_sum + gap_sum > max_w {
        let avail = (max_w - gap_sum).max(items.len() as f32 * (pill_h * 0.6));
        let flex_sum: f32 = items.iter().map(|(_, w, _)| (*w - pill_h).max(0.0)).sum();
        if avail >= items.len() as f32 * pill_h && flex_sum > 0.0 {
            let excess = (width_sum - avail).min(flex_sum);
            for item in &mut items {
                let flex = (item.1 - pill_h).max(0.0);
                item.1 -= excess * (flex / flex_sum);
            }
        } else {
            let scale_f = (avail / width_sum.max(1.0)).clamp(0.2, 1.0);
            for item in &mut items {
                item.1 *= scale_f;
            }
        }
    }

    let mut rects = Vec::with_capacity(items.len());
    let mut prev_right = 0.0f32;
    let mut min_left = f32::MAX;
    let mut max_right = f32::MIN;
    for (idx, (kind, w, gap)) in items.into_iter().enumerate() {
        let left = if idx == 0 { 0.0 } else { prev_right + gap };
        let right = left + w;
        min_left = min_left.min(left);
        max_right = max_right.max(right);
        prev_right = right;
        rects.push((kind, Rect::new(left, cy - d * 0.5, right, cy + d * 0.5)));
    }
    let group_w = (max_right - min_left).max(0.0);
    let ins = inset(metrics);
    let target_left = (window.center_x() - group_w * 0.5)
        .max(window.left + ins)
        .min((window.right - ins - group_w).max(window.left + ins));
    let shift = target_left - min_left;
    for (_, r) in &mut rects {
        r.left += shift;
        r.right += shift;
    }
    rects
}

pub fn hit_test_collapsed_slots(
    rects: &[(IslandSlotKind, Rect)],
    x: f32,
    y: f32,
) -> Option<IslandHit> {
    for &(kind, rect) in rects.iter().rev() {
        if rect.contains(x, y) {
            return Some(match kind {
                IslandSlotKind::Media => IslandHit::Expand,
                IslandSlotKind::Agents => IslandHit::AgentBadge,
                IslandSlotKind::Headset => IslandHit::AirPodsBadge,
                IslandSlotKind::Notice => IslandHit::NoticeBadge,
            });
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AgentChipSpec {
    pub text_w: f32,
    pub count_w: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AgentChipSlot {
    pub icon: Rect,
    pub text: Rect,
    pub count_badge: Option<Rect>,
}

pub fn count_badge_width(count: usize, count_text_w: f32, metrics: &Metrics) -> f32 {
    if count <= 1 {
        return 0.0;
    }
    let s = metrics.scale;
    let h = CHIP_COUNT_H * s;
    (count_text_w + 7.0 * s).max(h)
}

pub fn collapsed_agent_chips_width(specs: &[AgentChipSpec], metrics: &Metrics) -> f32 {
    let s = metrics.scale;
    let k = specs.len().min(3);
    if k == 0 {
        return PILL_SLOT_MIN * s;
    }
    let icon_d = PILL_COVER_SIZE * s;
    let chip_gap = CHIP_GAP * s;
    let count_gap = CHIP_COUNT_GAP * s;
    let sep_gap = CHIP_SEP_GAP * s;
    let sum_chips: f32 = specs
        .iter()
        .take(k)
        .map(|spec| {
            let badge_part = if spec.count_w > 0.0 {
                count_gap + spec.count_w
            } else {
                0.0
            };
            icon_d + chip_gap + spec.text_w + badge_part
        })
        .sum();
    let raw = PILL_COVER_LEFT_PAD * s
        + sum_chips
        + (k.saturating_sub(1) as f32) * sep_gap
        + PILL_RIGHT_PAD * s;
    raw.min(CARD_WIDTH * s)
}

/// Lay out `(icon, text, count_badge)` slots for 1..=3 grouped agents inside
/// the collapsed capsule, keeping count badges unsqueezed alongside status labels.
pub fn collapsed_agent_chips_layout(
    shell: Rect,
    specs: &[AgentChipSpec],
    metrics: &Metrics,
) -> Vec<AgentChipSlot> {
    let s = metrics.scale;
    let k = specs.len().min(3);
    if k == 0 {
        return Vec::new();
    }
    let icon_d = PILL_COVER_SIZE * s;
    let chip_gap = CHIP_GAP * s;
    let count_gap = CHIP_COUNT_GAP * s;
    let sep_gap = CHIP_SEP_GAP * s;
    let left_pad = PILL_COVER_LEFT_PAD * s;
    let right_pad = PILL_RIGHT_PAD * s;
    let badge_h = CHIP_COUNT_H * s;

    let badge_sum: f32 = specs
        .iter()
        .take(k)
        .map(|sp| {
            if sp.count_w > 0.0 {
                count_gap + sp.count_w
            } else {
                0.0
            }
        })
        .sum();
    let fixed = left_pad
        + right_pad
        + k as f32 * (icon_d + chip_gap)
        + badge_sum
        + (k.saturating_sub(1) as f32) * sep_gap;
    let avail_text = (shell.width() - fixed).max(k as f32 * 16.0 * s);
    let desired_total: f32 = specs.iter().take(k).map(|sp| sp.text_w.max(12.0 * s)).sum();
    let ratio = if desired_total > avail_text && desired_total > 0.0 {
        avail_text / desired_total
    } else {
        1.0
    };

    let cy = shell.center_y();
    let mut x = shell.left + left_pad;
    let mut out = Vec::with_capacity(k);
    for spec in specs.iter().take(k) {
        let icon = Rect::new(x, cy - icon_d * 0.5, x + icon_d, cy + icon_d * 0.5);
        x = icon.right + chip_gap;
        let tw = (spec.text_w.max(12.0 * s) * ratio).max(8.0 * s);
        let text = Rect::new(x, cy - icon_d * 0.5, x + tw, cy + icon_d * 0.5);
        x = text.right;
        let count_badge = if spec.count_w > 0.0 {
            x += count_gap;
            let b = Rect::new(x, cy - badge_h * 0.5, x + spec.count_w, cy + badge_h * 0.5);
            x = b.right;
            Some(b)
        } else {
            None
        };
        out.push(AgentChipSlot {
            icon,
            text,
            count_badge,
        });
        x += sep_gap;
    }
    out
}

/// Compact backing layered window size for the settled collapsed capsule state
fn max_island_strip_width(cfg: &Config, metrics: &Metrics) -> f32 {
    let s = metrics.scale;
    let agents_w = 240.0 * s;
    let headset_w = HEADSET_SPLIT_MAX_W * s;
    let notice_w = NOTICE_SPLIT_MAX_W * s;
    let gaps = SPLIT_GAP * s * 3.0;
    (CARD_WIDTH * s).max(max_collapsed_width(cfg, metrics) + gaps + agents_w + headset_w + notice_w)
}

/// Steady-state backing layered window size covering collapsed multi-island strips.
pub fn collapsed_window_size(cfg: &Config, metrics: &Metrics) -> (u32, u32) {
    let s = metrics.scale;
    let pad = 2.0 * inset(metrics);
    let w = max_island_strip_width(cfg, metrics) + pad;
    let h = PILL_HEIGHT.max(SPLIT_BADGE_SIZE) * s + pad + 14.0 * s;
    (w.ceil().max(1.0) as u32, h.ceil().max(1.0) as u32)
}

/// Fixed backing layered window size covering both collapsed multi-island strips
/// and expanded card shapes with zero runtime window resizes during animations.
pub fn window_size(cfg: &Config, metrics: &Metrics) -> (u32, u32) {
    let pad = 2.0 * inset(metrics);
    let w = max_island_strip_width(cfg, metrics) + pad;
    let h = expanded_card_height_with_notice(
        true,
        cfg.airpods.enabled && cfg.airpods.show_in_island,
        true,
        AGENT_MAX_ROWS_WITH_MEDIA,
        Some(NOTICE_MAX_DETAIL_LINES),
        metrics,
    ) + pad;
    (w.ceil().max(1.0) as u32, h.ceil().max(1.0) as u32)
}

/// Interpolated outer capsule geometry anchored horizontally centered at `window` top.
pub fn morphed_shell(
    window: Rect,
    pill_width: f32,
    expand_t: f32,
    metrics: &Metrics,
) -> (Rect, f32) {
    let (shell, radius, _) = morphed_shell_with_split(
        window,
        pill_width,
        0.0,
        expand_t,
        CARD_HEIGHT * metrics.scale,
        metrics,
    );
    (shell, radius)
}

/// Interpolated outer capsule plus optional detached/merging secondary capsule.
///
/// - `card_t` (`0.0..=1.0`): collapsed pill (`0`) vs expanded card (`1`).
/// - `split_sep` (`0.0..=1.12`): merged inside primary pill (`0`) vs detached sub-island (`1`).
pub fn morphed_shell_liquid(
    window: Rect,
    pill_width: f32,
    split_badge_w: f32,
    card_t: f32,
    split_sep: f32,
    card_height: f32,
    metrics: &Metrics,
) -> (Rect, f32, Option<Rect>) {
    let s = metrics.scale;
    let ins = inset(metrics);
    let t = card_t.clamp(0.0, 1.0);
    let sep = split_sep.clamp(0.0, 1.12);
    let w = lerp(pill_width, CARD_WIDTH * s, t);
    let h = lerp(PILL_HEIGHT * s, card_height, t);
    let r = lerp(PILL_HEIGHT * s * 0.5, CARD_RADIUS * s, t);
    let pill_h = PILL_HEIGHT * s;

    let badge_w = if split_badge_w > 0.0 && sep > 0.002 && t < 0.08 {
        lerp(
            pill_h,
            split_badge_w.max(pill_h),
            (sep * 1.18).clamp(0.0, 1.0),
        )
    } else {
        0.0
    };
    let cx = window.center_x();
    let top = window.top + ins;
    let shell = Rect::new(cx - w * 0.5, top, cx + w * 0.5, top + h);

    let badge = if badge_w > 0.0 {
        // Map `sep` so any split capsule width (`1..=3` chips) emerges into view smoothly,
        // lingers visibly across `gap ∈ [-1*s .. BRIDGE_MAX_GAP*s]` for liquid meniscus drawing,
        // and snaps off cleanly to `SPLIT_GAP * s` at rest (`sep = 1.0`).
        let gap = if sep <= 0.44 {
            let k = smoothstep(0.0, 0.44, sep);
            lerp(-badge_w, -1.5 * s, k)
        } else if sep <= 0.88 {
            let k = (sep - 0.44) / 0.44;
            lerp(-1.5 * s, BRIDGE_MAX_GAP * s, k)
        } else {
            let k = (sep - 0.88) / 0.12;
            BRIDGE_MAX_GAP * s + (SPLIT_GAP - BRIDGE_MAX_GAP) * s * k
        };
        let b_left = shell.right + gap;
        let cy = shell.top + pill_h * 0.5;
        let d = SPLIT_BADGE_SIZE * s;
        Some(Rect::new(
            b_left,
            cy - d * 0.5,
            b_left + badge_w,
            cy + d * 0.5,
        ))
    } else {
        None
    };

    let (shell, badge) = if let Some(b) = badge {
        let protrusion = (b.right - shell.right).max(0.0);
        let shift = 0.5 * protrusion * (1.0 - t);
        let recentered_shell = Rect::new(
            shell.left - shift,
            shell.top,
            shell.right - shift,
            shell.bottom,
        );
        let recentered_badge = Rect::new(b.left - shift, b.top, b.right - shift, b.bottom);
        (recentered_shell, Some(recentered_badge))
    } else {
        (shell, None)
    };

    (shell, r, badge)
}

/// Interpolated outer capsule plus optional detached secondary capsule (width `split_badge_w`)
/// for 1..=3 active AI agent chips when music plays alongside running agents.
pub fn morphed_shell_with_split(
    window: Rect,
    pill_width: f32,
    split_badge_w: f32,
    expand_t: f32,
    card_height: f32,
    metrics: &Metrics,
) -> (Rect, f32, Option<Rect>) {
    let sep = if expand_t < 0.38 {
        1.0 - (expand_t / 0.38).clamp(0.0, 1.0)
    } else {
        0.0
    };
    morphed_shell_liquid(
        window,
        pill_width,
        split_badge_w,
        expand_t,
        sep,
        card_height,
        metrics,
    )
}

pub fn collapsed_layout(shell: Rect, show_spectrum: bool, metrics: &Metrics) -> CollapsedLayout {
    let s = metrics.scale;
    let cover_w = PILL_COVER_SIZE * s;
    let left_pad = PILL_COVER_LEFT_PAD * s;
    let right_pad = PILL_RIGHT_PAD * s;
    let gap = PILL_GAP * s;
    let cy = shell.center_y();

    let cover = Rect::new(
        shell.left + left_pad,
        cy - cover_w * 0.5,
        shell.left + left_pad + cover_w,
        cy + cover_w * 0.5,
    );
    let spec_w = collapsed_spectrum_width(show_spectrum, metrics);
    let spec_h = cover_w;
    let spectrum = if spec_w > 0.0 {
        Rect::new(
            (shell.right - right_pad - spec_w).max(cover.right + gap),
            cy - spec_h * 0.5,
            (shell.right - right_pad).max(cover.right + gap),
            cy + spec_h * 0.5,
        )
    } else {
        Rect::new(shell.right - right_pad, cy, shell.right - right_pad, cy)
    };
    let slot_left = cover.right + gap;
    let slot_right = if spec_w > 0.0 {
        (spectrum.left - gap).max(slot_left)
    } else {
        (shell.right - right_pad).max(slot_left)
    };
    let slot = Rect::new(slot_left, cover.top, slot_right, cover.bottom);
    CollapsedLayout {
        shell,
        radius: shell.height() * 0.5,
        cover,
        cover_radius: cover_w * PILL_COVER_RADIUS_RATIO,
        slot,
        spectrum,
    }
}

pub fn expanded_layout(
    shell: Rect,
    show_spectrum: bool,
    progress_ratio: f32,
    metrics: &Metrics,
) -> ExpandedLayout {
    let s = metrics.scale;
    let pad = CARD_PAD * s;
    let cover_w = CARD_COVER_SIZE * s;
    let inner_left = shell.left + pad;
    let inner_right = (shell.right - pad).max(inner_left);

    let cover = Rect::new(
        inner_left,
        shell.top + pad,
        inner_left + cover_w,
        shell.top + pad + cover_w,
    );
    let spec_w = if show_spectrum {
        CARD_SPECTRUM_W * s
    } else {
        0.0
    };
    let spec_h = CARD_SPECTRUM_H * s;
    let spectrum = if show_spectrum {
        Rect::new(
            (inner_right - spec_w).max(cover.right + 8.0 * s),
            cover.center_y() - spec_h * 0.5,
            inner_right,
            cover.center_y() + spec_h * 0.5,
        )
    } else {
        Rect::new(inner_right, cover.center_y(), inner_right, cover.center_y())
    };
    let meta_left = cover.right + 10.0 * s;
    let meta_right = if show_spectrum {
        (spectrum.left - 10.0 * s).max(meta_left)
    } else {
        (inner_right - 10.0 * s).max(meta_left)
    };
    let line1 = Rect::new(meta_left, cover.top, meta_right, cover.top + cover_w * 0.54);
    let line2 = Rect::new(meta_left, line1.bottom, meta_right, cover.bottom);

    let prog_top = cover.bottom + 12.0 * s;
    let prog_bottom = prog_top + CARD_PROGRESS_H * s;
    let prog_cy = (prog_top + prog_bottom) * 0.5;
    let time_w = CARD_TIME_W * s;
    let time_gap = CARD_TIME_GAP * s;

    let elapsed = Rect::new(inner_left, prog_top, inner_left + time_w, prog_bottom);
    let duration = Rect::new(
        (inner_right - time_w).max(elapsed.right),
        prog_top,
        inner_right,
        prog_bottom,
    );
    let track_left = (elapsed.right + time_gap).min(duration.left);
    let track_right = (duration.left - time_gap).max(track_left);
    let track_h = CARD_PROGRESS_TRACK_H * s;
    let progress_hit = Rect::new(
        (track_left - 5.0 * s).max(elapsed.right),
        prog_top,
        (track_right + 5.0 * s).min(duration.left),
        prog_bottom,
    );
    let progress_track = Rect::new(
        track_left,
        prog_cy - track_h * 0.5,
        track_right,
        prog_cy + track_h * 0.5,
    );
    let ratio = progress_ratio.clamp(0.0, 1.0);
    let progress_knob_x = progress_track.left + progress_track.width() * ratio;
    let progress_fill = Rect::new(
        progress_track.left,
        progress_track.top,
        progress_knob_x,
        progress_track.bottom,
    );

    let ctrl_top = prog_bottom + 8.0 * s;
    let ctrl_h = CTRL_H * s;
    let side_w = CTRL_SIDE_W * s;
    let toggle_w = CTRL_TOGGLE_W * s;
    let ctrl_gap = CTRL_GAP * s;
    let total_ctrl_w = side_w * 2.0 + toggle_w + ctrl_gap * 2.0;
    let ctrl_left = shell.center_x() - total_ctrl_w * 0.5;

    let previous = Rect::new(ctrl_left, ctrl_top, ctrl_left + side_w, ctrl_top + ctrl_h);
    let toggle = Rect::new(
        previous.right + ctrl_gap,
        ctrl_top,
        previous.right + ctrl_gap + toggle_w,
        ctrl_top + ctrl_h,
    );
    let next = Rect::new(
        toggle.right + ctrl_gap,
        ctrl_top,
        toggle.right + ctrl_gap + side_w,
        ctrl_top + ctrl_h,
    );

    ExpandedLayout {
        shell,
        radius: CARD_RADIUS * s,
        cover,
        cover_radius: cover_w * CARD_COVER_RADIUS_RATIO,
        line1,
        line2,
        spectrum,
        elapsed,
        duration,
        progress_hit,
        progress_track,
        progress_fill,
        progress_knob_x,
        previous,
        toggle,
        next,
    }
}

/// Divide the battery meter row evenly into 3 (L/R/Case), 2 (L/R), or 1 (overall) card.
pub fn headset_card_meters(
    left: f32,
    right: f32,
    top: f32,
    height: f32,
    gap: f32,
    slot_count: usize,
) -> [Option<Rect>; 3] {
    match slot_count {
        3.. => {
            let cell_w = ((right - left - gap * 2.0) / 3.0).max(24.0);
            [
                Some(Rect::new(left, top, left + cell_w, top + height)),
                Some(Rect::new(
                    left + cell_w + gap,
                    top,
                    left + cell_w * 2.0 + gap,
                    top + height,
                )),
                Some(Rect::new(
                    left + (cell_w + gap) * 2.0,
                    top,
                    right,
                    top + height,
                )),
            ]
        }
        2 => {
            let cell_w = ((right - left - gap) * 0.5).max(24.0);
            [
                Some(Rect::new(left, top, left + cell_w, top + height)),
                Some(Rect::new(left + cell_w + gap, top, right, top + height)),
                None,
            ]
        }
        _ => [Some(Rect::new(left, top, right, top + height)), None, None],
    }
}

pub fn airpods_card_layout(
    shell: Rect,
    has_media: bool,
    model: AirPodsModel,
    metrics: &Metrics,
) -> AirPodsCardLayout {
    airpods_card_layout_slots(
        shell,
        has_media,
        if model.is_over_ear() { 1 } else { 3 },
        metrics,
    )
}

pub fn airpods_card_layout_slots(
    shell: Rect,
    has_media: bool,
    slot_count: usize,
    metrics: &Metrics,
) -> AirPodsCardLayout {
    let s = metrics.scale;
    let pad = CARD_PAD * s;
    let left = shell.left + pad;
    let right = (shell.right - pad).max(left);

    if has_media {
        let top = shell.top + (CARD_HEIGHT - 2.0) * s + AIRPODS_STRIP_GAP * s;
        let strip_h = AIRPODS_STRIP_H * s;
        let bounds = Rect::new(left, top, right, top + strip_h);
        let btn_w = 56.0 * s;
        let btn_gap = 6.0 * s;
        let btn_h = 26.0 * s;
        let btn_top = bounds.center_y() - btn_h * 0.5;
        let ignore_btn = Rect::new(
            (right - 8.0 * s - btn_w).max(left),
            btn_top,
            (right - 8.0 * s).max(left),
            btn_top + btn_h,
        );
        let connect_btn = Rect::new(
            (ignore_btn.left - btn_gap - btn_w).max(left),
            btn_top,
            (ignore_btn.left - btn_gap).max(left),
            btn_top + btn_h,
        );
        let header = Rect::new(
            left + 8.0 * s,
            bounds.top,
            (connect_btn.left - 8.0 * s).max(left + 8.0 * s),
            bounds.bottom,
        );
        return AirPodsCardLayout {
            bounds,
            header,
            meters: [None, None, None],
            connect_btn,
            ignore_btn,
        };
    }

    // Standalone popup card: Name + adaptive 3/2/1 Battery cards + Connect / Ignore buttons.
    let hdr_top = shell.top + pad;
    let hdr_h = AIRPODS_SOLO_HDR_H * s;
    let header = Rect::new(left, hdr_top, right, hdr_top + hdr_h);

    let meters_top = hdr_top + hdr_h + 8.0 * s;
    let meters_h = AIRPODS_METERS_H * s;
    let meter_gap = 8.0 * s;
    let meters = headset_card_meters(left, right, meters_top, meters_h, meter_gap, slot_count);

    let act_top = meters_top + meters_h + 10.0 * s;
    let act_h = AIRPODS_ACTION_BAR_H * s;
    let act_gap = 8.0 * s;
    let act_w = ((right - left - act_gap) * 0.5).max(40.0);
    let connect_btn = Rect::new(left, act_top, left + act_w, act_top + act_h);
    let ignore_btn = Rect::new(
        (connect_btn.right + act_gap).min(right),
        act_top,
        right,
        act_top + act_h,
    );
    let bounds = Rect::new(left, hdr_top, right, ignore_btn.bottom);

    AirPodsCardLayout {
        bounds,
        header,
        meters,
        connect_btn,
        ignore_btn,
    }
}

pub fn solo_agent_header_rect(shell: Rect, metrics: &Metrics) -> Rect {
    let s = metrics.scale;
    let pad = CARD_PAD * s;
    Rect::new(
        shell.left + pad,
        shell.top + pad,
        (shell.right - pad).max(shell.left + pad),
        shell.top + pad + AGENT_SOLO_HEADER_H * s,
    )
}

pub fn agent_rows_in_card(
    shell: Rect,
    has_media: bool,
    agent_count: usize,
    metrics: &Metrics,
) -> Vec<Rect> {
    agent_rows_in_card_with_airpods(shell, has_media, 0.0, agent_count, metrics)
}

pub fn agent_rows_in_card_with_airpods(
    shell: Rect,
    has_media: bool,
    airpods_h: f32,
    agent_count: usize,
    metrics: &Metrics,
) -> Vec<Rect> {
    let rows = visible_agent_rows(has_media, agent_count);
    if rows == 0 {
        return Vec::new();
    }
    let s = metrics.scale;
    let pad = CARD_PAD * s;
    let left = shell.left + pad;
    let right = (shell.right - pad).max(left);
    let start_y = if has_media {
        shell.top + (CARD_HEIGHT - 4.0) * s + airpods_h
    } else if airpods_h > 0.0 {
        shell.top + airpods_h + 8.0 * s
    } else {
        shell.top + (CARD_PAD + AGENT_SOLO_HEADER_H + 8.0) * s
    };
    let row_h = AGENT_ROW_H * s;
    let gap = AGENT_ROW_GAP * s;
    (0..rows)
        .map(|i| {
            let top = start_y + i as f32 * (row_h + gap);
            Rect::new(left, top, right, top + row_h)
        })
        .collect()
}

pub fn hit_test(
    shell: Rect,
    expand_t: f32,
    show_spectrum: bool,
    x: f32,
    y: f32,
    metrics: &Metrics,
) -> Option<IslandHit> {
    hit_test_full(shell, None, expand_t, true, show_spectrum, 0, x, y, metrics)
}

#[allow(clippy::too_many_arguments)]
pub fn hit_test_full(
    shell: Rect,
    badge: Option<Rect>,
    expand_t: f32,
    has_media: bool,
    show_spectrum: bool,
    agent_count: usize,
    x: f32,
    y: f32,
    metrics: &Metrics,
) -> Option<IslandHit> {
    hit_test_with_airpods(
        shell,
        badge,
        false,
        None,
        expand_t,
        has_media,
        show_spectrum,
        agent_count,
        x,
        y,
        metrics,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn hit_test_with_airpods(
    shell: Rect,
    badge: Option<Rect>,
    badge_is_airpods: bool,
    airpods_model: Option<AirPodsModel>,
    expand_t: f32,
    has_media: bool,
    show_spectrum: bool,
    agent_count: usize,
    x: f32,
    y: f32,
    metrics: &Metrics,
) -> Option<IslandHit> {
    hit_test_with_notice(
        shell,
        badge,
        badge_is_airpods,
        false,
        airpods_model,
        false,
        expand_t,
        has_media,
        show_spectrum,
        agent_count,
        x,
        y,
        metrics,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn hit_test_with_notice(
    shell: Rect,
    badge: Option<Rect>,
    badge_is_airpods: bool,
    badge_is_notice: bool,
    airpods_model: Option<AirPodsModel>,
    has_notice: bool,
    expand_t: f32,
    has_media: bool,
    show_spectrum: bool,
    agent_count: usize,
    x: f32,
    y: f32,
    metrics: &Metrics,
) -> Option<IslandHit> {
    if expand_t < 0.5 {
        if badge.is_some_and(|b| b.contains(x, y)) {
            return Some(if badge_is_notice {
                IslandHit::NoticeBadge
            } else if badge_is_airpods {
                IslandHit::AirPodsBadge
            } else {
                IslandHit::AgentBadge
            });
        }
        return if shell.contains(x, y) {
            Some(IslandHit::Expand)
        } else {
            None
        };
    }
    if !shell.contains(x, y) {
        return None;
    }

    if let Some(model) = airpods_model {
        let ap = airpods_card_layout(shell, has_media, model, metrics);
        if ap.connect_btn.contains(x, y) {
            return Some(IslandHit::AirPodsConnect);
        }
        if ap.ignore_btn.contains(x, y) {
            return Some(IslandHit::AirPodsIgnore);
        }
        if !has_media && ap.header.contains(x, y) {
            return Some(IslandHit::Collapse);
        }
    }

    let ap_h = airpods_model
        .map(|m| airpods_section_height(has_media, true, m.supports_anc(), metrics))
        .unwrap_or(0.0);
    for (idx, row) in agent_rows_in_card_with_airpods(shell, has_media, ap_h, agent_count, metrics)
        .into_iter()
        .enumerate()
    {
        if row.contains(x, y) {
            return Some(IslandHit::AgentItem(idx));
        }
    }
    if !has_media {
        if airpods_model.is_none()
            && agent_count > 0
            && solo_agent_header_rect(shell, metrics).contains(x, y)
        {
            return Some(IslandHit::Collapse);
        }
        if airpods_model.is_none() && agent_count == 0 && has_notice {
            let hdr = Rect::new(
                shell.left + CARD_PAD * metrics.scale,
                shell.top + CARD_PAD * metrics.scale,
                shell.right - CARD_PAD * metrics.scale,
                shell.top + (CARD_PAD + NOTICE_HEADER_H) * metrics.scale,
            );
            if hdr.contains(x, y) {
                return Some(IslandHit::Collapse);
            }
        }
        return Some(IslandHit::CardBody);
    }
    let exp = expanded_layout(shell, show_spectrum, 0.0, metrics);
    if exp.previous.contains(x, y) {
        return Some(IslandHit::Transport(Transport::Previous));
    }
    if exp.toggle.contains(x, y) {
        return Some(IslandHit::Transport(Transport::Toggle));
    }
    if exp.next.contains(x, y) {
        return Some(IslandHit::Transport(Transport::Next));
    }
    if exp.progress_hit.contains(x, y) {
        return Some(IslandHit::Progress);
    }
    if exp.cover.contains(x, y) {
        return Some(IslandHit::Collapse);
    }
    Some(IslandHit::CardBody)
}

pub fn seek_ratio_at(track: Rect, x: f32) -> f32 {
    let w = track.width();
    if w <= 1.0 {
        return 0.0;
    }
    ((x - track.left) / w).clamp(0.0, 1.0)
}

pub fn seek_ms_at(track: Rect, x: f32, duration_ms: i64) -> i64 {
    if duration_ms <= 0 {
        return 0;
    }
    let ratio = seek_ratio_at(track, x);
    ((duration_ms as f64) * ratio as f64)
        .round()
        .clamp(0.0, duration_ms as f64) as i64
}

pub fn format_mm_ss(ms: i64, show_unknown_zero: bool) -> String {
    if show_unknown_zero && ms <= 0 {
        return "--:--".to_string();
    }
    let total_secs = (ms.max(0) / 1000) as u64;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins:02}:{secs:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn island_album_cover_rounding_and_independent_80_percent_scale() {
        let mut cfg = Config::default();
        let m = island_metrics(&cfg, 96);
        assert!(
            (m.scale - 0.80).abs() < 1e-4,
            "default island shrinks to 80% baseline"
        );
        assert!(
            (PILL_LYRIC_PX - 13.5).abs() < f32::EPSILON,
            "collapsed pill lyric font size must unify with chip text at 13.5"
        );
        const { assert!(CARD_LINE1_PX >= PILL_LYRIC_PX) };

        // Changing widget.scale must NOT alter Dynamic Island metrics; island.scale does.
        cfg.widget.scale = 1.6;
        assert!((island_metrics(&cfg, 96).scale - 0.80).abs() < 1e-4);
        cfg.island.scale = 1.25;
        assert!((island_metrics(&cfg, 96).scale - 1.0).abs() < 1e-4);

        let (win_w, win_h) = window_size(&cfg, &m);
        let win = Rect::new(0.0, 0.0, win_w as f32, win_h as f32);
        let (pill, _) = morphed_shell(win, 180.0, 0.0, &m);
        let collapsed = collapsed_layout(pill, true, &m);
        assert!(
            collapsed.cover_radius / collapsed.cover.width() >= 0.34,
            "island cover must enlarge corner radius relative to cover width"
        );
        assert!(collapsed.cover_radius < collapsed.cover.width() * 0.49);
        assert!((collapsed.cover.height() - collapsed.slot.height()).abs() < 0.01);
        assert!((collapsed.cover.height() - collapsed.spectrum.height()).abs() < 0.01);
    }

    #[test]
    fn split_agent_badge_is_horizontally_balanced_and_hit_testable() {
        let cfg = Config::default();
        let m = island_metrics(&cfg, 96);
        let (win_w, win_h) = window_size(&cfg, &m);
        let win = Rect::new(0.0, 0.0, win_w as f32, win_h as f32);
        let card_h = expanded_card_height(true, 2, &m);
        let specs = [
            AgentChipSpec {
                text_w: 40.0 * m.scale,
                count_w: count_badge_width(2, 7.0 * m.scale, &m),
            },
            AgentChipSpec {
                text_w: 40.0 * m.scale,
                count_w: 0.0,
            },
        ];
        let badge_w = collapsed_agent_chips_width(&specs, &m);
        let (shell, _, badge) = morphed_shell_with_split(win, 180.0, badge_w, 0.0, card_h, &m);
        let badge = badge.expect("split badge present while collapsed");
        let chips = collapsed_agent_chips_layout(badge, &specs, &m);
        assert_eq!(chips.len(), 2);
        let b0 = chips[0]
            .count_badge
            .expect("count > 1 gets rounded square badge");
        assert!(b0.left > chips[0].text.right);
        assert!(chips[1].count_badge.is_none());
        assert!(chips[1].icon.left > b0.right);

        let left_margin = shell.left - win.left;
        let right_margin = win.right - badge.right;
        assert!(
            (left_margin - right_margin).abs() < 0.5,
            "combined media pill + split badge should sit centered in window"
        );
        assert_eq!(
            hit_test_full(
                shell,
                Some(badge),
                0.0,
                true,
                true,
                2,
                badge.center_x(),
                badge.center_y(),
                &m
            ),
            Some(IslandHit::AgentBadge)
        );

        let (exp_shell, _, exp_badge) =
            morphed_shell_with_split(win, 180.0, badge_w, 1.0, card_h, &m);
        assert!(exp_badge.is_none());
        let rows = agent_rows_in_card(exp_shell, true, 2, &m);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            hit_test_full(
                exp_shell,
                None,
                1.0,
                true,
                true,
                2,
                rows[1].center_x(),
                rows[1].center_y(),
                &m
            ),
            Some(IslandHit::AgentItem(1))
        );
    }

    #[test]
    fn expanded_card_places_progress_and_controls_cleanly_inside_card() {
        let cfg = Config::default();
        let m = island_metrics(&cfg, 96);
        let (win_w, win_h) = window_size(&cfg, &m);
        let win = Rect::new(0.0, 0.0, win_w as f32, win_h as f32);
        let (shell, _) = morphed_shell(win, 180.0, 1.0, &m);
        let exp = expanded_layout(shell, true, 0.5, &m);

        assert!(exp.spectrum.height() > 0.0 && exp.spectrum.height() < exp.cover.height());
        assert!((exp.spectrum.center_y() - exp.cover.center_y()).abs() < 0.01);
        assert!(((exp.line2.bottom - exp.line1.top) - exp.cover.height()).abs() < 0.01);
        assert!(exp.line2.top >= exp.line1.bottom);
        assert!(exp.progress_hit.top >= exp.cover.bottom);
        assert!(exp.toggle.top >= exp.progress_hit.bottom);
        assert!(exp.toggle.bottom <= shell.bottom);
        assert_eq!(
            hit_test(
                shell,
                1.0,
                true,
                exp.progress_hit.center_x(),
                exp.progress_hit.center_y(),
                &m
            ),
            Some(IslandHit::Progress)
        );
        assert_eq!(
            hit_test(
                shell,
                1.0,
                true,
                exp.toggle.center_x(),
                exp.toggle.center_y(),
                &m
            ),
            Some(IslandHit::Transport(Transport::Toggle))
        );
    }

    #[test]
    fn seek_calculation_clamps_to_track_bounds_and_formats_timestamps() {
        let track = Rect::new(100.0, 10.0, 300.0, 14.0);
        assert_eq!(seek_ms_at(track, 50.0, 180_000), 0);
        assert_eq!(seek_ms_at(track, 200.0, 180_000), 90_000);
        assert_eq!(seek_ms_at(track, 450.0, 180_000), 180_000);
        assert_eq!(format_mm_ss(0, true), "--:--");
        assert_eq!(format_mm_ss(0, false), "00:00");
        assert_eq!(format_mm_ss(84_000, true), "01:24");
    }

    #[test]
    fn entrance_choreography_blooms_seed_first_then_elastically_stretches_to_rest() {
        let cfg = Config::default();
        let m = island_metrics(&cfg, 96);
        let seed_w = seed_pill_width(&m);
        assert!(seed_w >= PILL_HEIGHT * m.scale && seed_w <= 36.0 * m.scale);

        // Stage 1 (50ms): only seed pill is shown, zero horizontal stretch or inner text reveal.
        let stage1 = entrance_frame(0.05, &m);
        assert!(!stage1.settled);
        assert!(stage1.scale > 0.45 && stage1.scale < 1.10);
        assert_eq!(stage1.stretch, 0.0);
        assert_eq!(stage1.content_reveal, 0.0);
        assert_eq!(stage1.split_reveal, 0.0);

        // Stage 2 mid-stretch (~310ms): capsule stretches with lively elastic overshoot past 1.0.
        let mid = entrance_frame(0.31, &m);
        assert!(!mid.settled);
        assert!(
            mid.stretch > 1.01,
            "expected elastic stretch overshoot, got {}",
            mid.stretch
        );
        assert!(mid.content_reveal > 0.4);

        // End of entrance: cleanly settled to exact identity resting values.
        let end = entrance_frame(ENTER_DURATION_SECS, &m);
        assert!(end.settled);
        assert_eq!(end.scale, 1.0);
        assert_eq!(end.offset_y, 0.0);
        assert_eq!(end.shell_alpha, 1.0);
        assert_eq!(end.stretch, 1.0);
        assert_eq!(end.content_reveal, 1.0);
        assert_eq!(end.split_reveal, 1.0);
    }

    #[test]
    fn liquid_split_keeps_center_of_mass_balanced_across_merge_and_detach() {
        let cfg = Config::default();
        let m = island_metrics(&cfg, 96);
        let (win_w, win_h) = window_size(&cfg, &m);
        let win = Rect::new(0.0, 0.0, win_w as f32, win_h as f32);
        let card_h = expanded_card_height(true, 1, &m);
        let split_w = 68.0 * m.scale;

        let (s0, _, b0) = morphed_shell_liquid(win, 180.0, split_w, 0.0, 0.0, card_h, &m);
        assert!(b0.is_none());
        assert!(((s0.left - win.left) - (win.right - s0.right)).abs() < 0.5);

        let (sm, _, bm) = morphed_shell_liquid(win, 180.0, split_w, 0.0, 0.45, card_h, &m);
        let bm = bm.expect("mid-separation badge present");
        let gap_mid = bm.left - sm.right;
        assert!(gap_mid < BRIDGE_MAX_GAP * m.scale);
        let span_right = bm.right.max(sm.right);
        assert!(((sm.left - win.left) - (win.right - span_right)).abs() < 0.5);

        let (s1, _, b1) = morphed_shell_liquid(win, 180.0, split_w, 0.0, 1.0, card_h, &m);
        let b1 = b1.expect("settled badge present");
        let gap_end = b1.left - s1.right;
        assert!(gap_end > BRIDGE_MAX_GAP * m.scale);
        assert!(((s1.left - win.left) - (win.right - b1.right)).abs() < 0.5);
    }

    #[test]
    fn notice_split_pill_centers_on_right_and_embedded_banner_clears_media() {
        let cfg = Config::default();
        let m = island_metrics(&cfg, 96);
        let (win_w, win_h) = window_size(&cfg, &m);
        let win = Rect::new(0.0, 0.0, win_w as f32, win_h as f32);

        let notice_w = split_notice_pill_width(64.0 * m.scale, &m);
        assert!(notice_w >= SPLIT_BADGE_SIZE * m.scale && notice_w <= NOTICE_SPLIT_MAX_W * m.scale);

        let card_h = expanded_card_height_with_notice(true, false, false, 0, Some(2), &m);
        assert!(card_h > expanded_card_height(true, 0, &m));
        assert!(card_h <= win.height());

        let (shell, _, badge) = morphed_shell_liquid(win, 180.0, notice_w, 0.0, 1.0, card_h, &m);
        let badge = badge.expect("right-side notice badge present when collapsed");
        assert!(badge.left > shell.right);
        assert!(((shell.left - win.left) - (win.right - badge.right)).abs() < 0.5);
        assert_eq!(
            hit_test_with_notice(
                shell,
                Some(badge),
                false,
                true,
                None,
                true,
                0.0,
                true,
                true,
                0,
                badge.center_x(),
                badge.center_y(),
                &m,
            ),
            Some(IslandHit::NoticeBadge)
        );

        let (exp_shell, _, exp_badge) =
            morphed_shell_liquid(win, 180.0, notice_w, 1.0, 0.0, card_h, &m);
        assert!(exp_badge.is_none());
        let exp = expanded_layout(exp_shell, true, 0.4, &m);
        let box_r = notice_banner_box(exp_shell, true, 2, &m);
        assert!(box_r.top >= exp.toggle.bottom);
        assert!(box_r.bottom <= exp_shell.bottom);
    }

    #[test]
    fn collapsed_window_size_keeps_full_width_with_much_smaller_height() {
        let cfg = Config::default();
        let metrics = island_metrics(&cfg, 144);
        let (cw, ch) = collapsed_window_size(&cfg, &metrics);
        let (ew, eh) = window_size(&cfg, &metrics);
        assert_eq!(
            cw, ew,
            "horizontal animations must never need window resizes"
        );
        assert!(
            ch * 4 < eh,
            "collapsed backing height ({ch}) should be at least 4x smaller than expanded ({eh})"
        );
    }

    #[test]
    fn layout_island_slots_orders_left_to_right_without_overlap_and_clamps_to_screen() {
        let cfg = Config::default();
        let m = island_metrics(&cfg, 96);
        let win = Rect::new(0.0, 0.0, 520.0, 60.0);
        let max_total = win.width() - 2.0 * inset(&m);
        let specs = [
            IslandSlotGeom {
                kind: IslandSlotKind::Agents,
                width: 180.0,
                presence: 1.0,
            },
            IslandSlotGeom {
                kind: IslandSlotKind::Headset,
                width: 168.0,
                presence: 1.0,
            },
            IslandSlotGeom {
                kind: IslandSlotKind::Media,
                width: 240.0,
                presence: 1.0,
            },
            IslandSlotGeom {
                kind: IslandSlotKind::Notice,
                width: 168.0,
                presence: 1.0,
            },
        ];
        let rects = layout_island_slots(win, &specs, &m, max_total);
        assert_eq!(rects.len(), 4);
        assert_eq!(rects[0].0, IslandSlotKind::Agents);
        assert_eq!(rects[1].0, IslandSlotKind::Headset);
        assert_eq!(rects[2].0, IslandSlotKind::Media);
        assert_eq!(rects[3].0, IslandSlotKind::Notice);
        for pair in rects.windows(2) {
            assert!(
                pair[0].1.right < pair[1].1.left,
                "capsules must not overlap"
            );
        }
        assert!(rects[0].1.left >= win.left + inset(&m) - 0.5);
        assert!(rects[3].1.right <= win.right - inset(&m) + 0.5);
    }

    #[test]
    fn headset_card_meters_handles_3_2_and_1_slots() {
        let m3 = headset_card_meters(10.0, 310.0, 0.0, 50.0, 10.0, 3);
        assert!(m3.iter().all(Option::is_some));
        assert!((m3[0].unwrap().width() - m3[1].unwrap().width()).abs() < 0.5);
        assert!((m3[2].unwrap().right - 310.0).abs() < 0.5);

        let m2 = headset_card_meters(10.0, 310.0, 0.0, 50.0, 10.0, 2);
        assert!(m2[0].is_some() && m2[1].is_some() && m2[2].is_none());
        assert!((m2[0].unwrap().width() - m2[1].unwrap().width()).abs() < 0.5);
        assert!((m2[1].unwrap().right - 310.0).abs() < 0.5);

        let m1 = headset_card_meters(10.0, 310.0, 0.0, 50.0, 10.0, 1);
        assert!(m1[0].is_some() && m1[1].is_none() && m1[2].is_none());
        assert!((m1[0].unwrap().width() - 300.0).abs() < 0.5);
    }
}
