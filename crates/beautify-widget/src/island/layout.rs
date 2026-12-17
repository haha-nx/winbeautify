//! Geometry, morph interpolation, progress formatting, and hit testing for
//! the independent top-center Media Dynamic Island.

use beautify_core::Config;

use crate::layout::{self, Metrics, Rect, Transport};

/// Scale multiplier shrinking the Dynamic Island default `100%` to 80% of
/// the prior oversized baseline.
pub const ISLAND_BASE_SCALE: f32 = 0.80;

/// Effective pixel metrics for the Dynamic Island, driven independently by
/// `media.island_scale` rather than the taskbar widget's `widget.scale`.
pub fn island_metrics(cfg: &Config, dpi: u32) -> Metrics {
    let user = if cfg.media.island_scale.is_finite() {
        cfg.media.island_scale.clamp(0.6, 1.8)
    } else {
        1.0
    };
    Metrics::with_scale(dpi, user * ISLAND_BASE_SCALE)
}

/// Outer shadow/AA margin around the island inside the layered surface.
pub const WINDOW_INSET: f32 = 4.0;
/// Collapsed capsule height in 96-DPI design pixels at `1.0x` design units.
pub const PILL_HEIGHT: f32 = 34.0;
/// Unified element height shared by collapsed cover, lyric slot, and spectrum.
pub const PILL_COVER_SIZE: f32 = 22.0;
pub const PILL_COVER_LEFT_PAD: f32 = 6.0;
pub const PILL_RIGHT_PAD: f32 = 10.0;
pub const PILL_GAP: f32 = 8.0;
pub const PILL_SLOT_MIN: f32 = 72.0;

/// Enlarged corner radius multipliers so album artwork harmonises concentrically
/// with the capsule silhouette instead of looking sharp.
pub const PILL_COVER_RADIUS_RATIO: f32 = 0.36;
pub const CARD_COVER_RADIUS_RATIO: f32 = 0.30;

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

pub const PILL_LYRIC_PX: f32 = 19.5;
pub const CARD_LINE1_PX: f32 = 16.5;
pub const CARD_LINE2_PX: f32 = 13.0;
pub const CARD_TIME_PX: f32 = 10.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IslandHit {
    Expand,
    Collapse,
    Progress,
    Transport(Transport),
    CardBody,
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

pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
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
    let spec_w = collapsed_spectrum_width(cfg.media.show_spectrum, metrics);
    let spec_part = if spec_w > 0.0 { gap + spec_w } else { 0.0 };
    left_pad + cover + gap + slot_w + spec_part + right_pad
}

pub fn max_collapsed_width(cfg: &Config, metrics: &Metrics) -> f32 {
    collapsed_width(cfg, metrics, f32::MAX, true)
}

/// Fixed backing layered window size covering both collapsed (up to max lyric width)
/// and expanded card shapes with zero runtime window resizes during animations.
pub fn window_size(cfg: &Config, metrics: &Metrics) -> (u32, u32) {
    let pad = 2.0 * inset(metrics);
    let w = (CARD_WIDTH * metrics.scale).max(max_collapsed_width(cfg, metrics)) + pad;
    let h = CARD_HEIGHT * metrics.scale + pad;
    (w.ceil().max(1.0) as u32, h.ceil().max(1.0) as u32)
}

/// Interpolated outer capsule geometry anchored horizontally centered at `window` top.
pub fn morphed_shell(window: Rect, pill_width: f32, expand_t: f32, metrics: &Metrics) -> (Rect, f32) {
    let s = metrics.scale;
    let ins = inset(metrics);
    let t = expand_t.clamp(0.0, 1.0);
    let w = lerp(pill_width, CARD_WIDTH * s, t);
    let h = lerp(PILL_HEIGHT * s, CARD_HEIGHT * s, t);
    let r = lerp(PILL_HEIGHT * s * 0.5, CARD_RADIUS * s, t);
    let cx = window.center_x();
    let top = window.top + ins;
    (Rect::new(cx - w * 0.5, top, cx + w * 0.5, top + h), r)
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
    let meta_left = cover.right + 12.0 * s;
    let meta_right = if show_spectrum {
        (spectrum.left - 10.0 * s).max(meta_left)
    } else {
        inner_right.max(meta_left)
    };
    let line1 = Rect::new(
        meta_left,
        cover.top,
        meta_right,
        cover.top + cover_w * 0.54,
    );
    let line2 = Rect::new(
        meta_left,
        line1.bottom,
        meta_right,
        cover.bottom,
    );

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
    let progress_hit = Rect::new(track_left, prog_top, track_right, prog_bottom);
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

pub fn hit_test(
    shell: Rect,
    expand_t: f32,
    show_spectrum: bool,
    x: f32,
    y: f32,
    metrics: &Metrics,
) -> Option<IslandHit> {
    if !shell.contains(x, y) {
        return None;
    }
    if expand_t < 0.5 {
        return Some(IslandHit::Expand);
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
        assert!((m.scale - 0.80).abs() < 1e-4, "default island shrinks to 80% baseline");

        // Changing widget.scale must NOT alter Dynamic Island metrics; media.island_scale does.
        cfg.widget.scale = 1.6;
        assert!((island_metrics(&cfg, 96).scale - 0.80).abs() < 1e-4);
        cfg.media.island_scale = 1.25;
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
            hit_test(shell, 1.0, true, exp.progress_hit.center_x(), exp.progress_hit.center_y(), &m),
            Some(IslandHit::Progress)
        );
        assert_eq!(
            hit_test(shell, 1.0, true, exp.toggle.center_x(), exp.toggle.center_y(), &m),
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
}
