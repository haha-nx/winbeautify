//! Widget bar geometry.
//!
//! Pure arithmetic, no Windows types and no drawing: given a configuration,
//! some measured text metrics and a DPI, produce every rectangle the renderer
//! and the hit-tester need. Keeping it separate is what makes the adaptive
//! width — the fiddliest part of the whole widget — testable without a screen.
//!
//! All inputs and outputs are **physical pixels**. The logical sizes below are
//! the design's 96-DPI dimensions and get scaled by [`Metrics::new`].

/// Vertical gap between the pill and the taskbar's top/bottom edge.
pub const BAR_INSET: f32 = 2.0;
/// Windows standard small tray icon baseline (`SM_CXSMICON` at 96 DPI = 16 px).
pub const BASE_TRAY_ICON_PX: f32 = 16.0;
/// Base height of the taskbar widget band (and square album cover) at 1.0x
/// design scale in 96-DPI pixels. Scaled adaptively by [`adaptive_scale`] so a
/// standard 48 px taskbar renders a ~28 px album cover with clear artwork.
pub const ELEMENT_HEIGHT: f32 = 24.0;
/// Horizontal/vertical padding inside the optional background pill.
pub const BAR_PAD: f32 = 6.0;
/// Launcher button width (`20 × 24` box framing the 2×2 bento icon).
pub const LAUNCHER: f32 = 20.0;
/// Gap between the launcher and the audio component.
pub const LAUNCHER_GAP: f32 = 10.0;
/// Gap between the elements inside the audio component.
pub const AUDIO_GAP: f32 = 10.0;
/// Album art edge length (`ELEMENT_HEIGHT × ELEMENT_HEIGHT`).
pub const COVER: f32 = ELEMENT_HEIGHT;
/// Width of the side transport buttons (`Previous` / `Next`).
pub const BUTTON: f32 = 18.0;
/// Width of the primary transport button (`Toggle`).
pub const BUTTON_PRIMARY: f32 = 18.0;
/// Height shared by all three transport button hit boxes.
pub const BUTTON_HEIGHT: f32 = ELEMENT_HEIGHT;
/// Horizontal gap between adjacent bare transport buttons.
pub const BUTTON_GAP: f32 = 10.0;
/// Spectrum canvas height (`87.5%` of cover height for clean optical alignment).
pub const SPECTRUM_HEIGHT: f32 = 21.0;
/// The spectrum always shows this many bands. It is not a setting: the bar is
/// small enough that a different count only ever makes it look worse.
///
/// Aliased to the analyser's constant rather than repeated, so a change cannot
/// leave the renderer drawing bars no frame ever fills.
pub const SPECTRUM_BARS: usize = beautify_core::model::SPECTRUM_BANDS;
/// Width of one capsule band (`6 × 2.8 + 5 × 2.2 = 27.8` wide × `21.0` tall).
const SPECTRUM_BAR_WIDTH: f32 = 2.8;
/// Gap between capsule bands.
const SPECTRUM_BAR_GAP: f32 = 2.2;
/// Single-line lyric font size relative to [`ELEMENT_HEIGHT`], keeping CJK
/// glyph ink legible while noticeably lighter/smaller than the album cover.
pub const LYRIC_PX: f32 = 16.5;
/// Minimum height of the pill, so a 1-px taskbar cannot produce a 0-px window.
pub const MIN_BAR_HEIGHT: f32 = 26.0;
/// Bar width is only recomputed when it changes by at least this much.
pub const WIDTH_EPSILON: f32 = 2.0;

/// Left-hand gap inside the taskbar for `WidgetAnchor::TaskbarLeft`, keeping a
/// crisp inset from the screen corner at any DPI.
pub fn taskbar_left_gap(margin: i32, dpi: u32) -> i32 {
    let scale = dpi.max(96) as f32 / 96.0;
    (margin.max(0) + (14.0 * scale).round() as i32).max(16)
}

/// Right-hand gap inside the taskbar before `TrayNotifyWnd` for `TaskbarRight`.
pub fn taskbar_right_gap(margin: i32, dpi: u32) -> i32 {
    let scale = dpi.max(96) as f32 / 96.0;
    (margin.max(0) + (6.0 * scale).round() as i32).max(8)
}

/// Vertical breathing room from monitor work-area top for `ScreenTop` ("Dynamic Island").
pub fn screen_top_gap(dpi: u32) -> i32 {
    let scale = dpi.max(96) as f32 / 96.0;
    (8.0 * scale).round() as i32
}

/// Which edge of the window the pill is pinned to.
///
/// The bar animates its width, so "which way does it grow" is really "which
/// edge stays put" — the anchor edge. `End` is the `bottom-right` case from the
/// spec, where the bar grows leftwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Start,
    Center,
    End,
}

pub use beautify_ui::Rect;

/// DPI scaling, applied once to the 96-DPI design constants.
#[derive(Debug, Clone, Copy)]
pub struct Metrics {
    pub scale: f32,
}

/// Compute the effective scale relative to [`ELEMENT_HEIGHT`] (`24 px` @ 96 DPI),
/// adapting smoothly to Windows DPI scaling (`SM_CXSMICON`), taskbar height, and
/// user-configured `widget.scale` so the album cover stays crisp and substantial.
pub fn adaptive_scale(
    dpi: u32,
    tray_icon_px: Option<f32>,
    taskbar_height_px: Option<i32>,
    widget_scale: f32,
) -> f32 {
    let dpi_scale = dpi.max(96) as f32 / 96.0;
    let user = if widget_scale.is_finite() {
        widget_scale.clamp(0.6, 1.8)
    } else {
        1.0
    };
    let tray_px = tray_icon_px
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(BASE_TRAY_ICON_PX * dpi_scale);

    // 1.12x tray icon gives crisp prominence at 80% of the prior oversized
    // default (~17.9 px @ 100%, ~22.4 px @ 125% on a 48 px taskbar), while
    // scaling up proportionally on tall taskbars and capping cleanly.
    let tray_driven = tray_px * 1.12;
    let base_px = match taskbar_height_px.filter(|h| *h > 0) {
        Some(h) => {
            let h_f = h as f32;
            let tall_target = if h_f > 52.0 * dpi_scale {
                h_f * 0.36
            } else {
                0.0
            };
            let desired = tray_driven.max(tall_target);
            let bar_cap = (h_f * 0.58).max(tray_px.min((h_f - 4.0 * dpi_scale).max(12.0)));
            desired
                .min(bar_cap)
                .max(tray_px.min((h_f - 4.0 * dpi_scale).max(12.0)))
        }
        None => tray_driven,
    };

    let scaled_px = match taskbar_height_px.filter(|h| *h > 0) {
        Some(h) => (base_px * user).min((h as f32 - 4.0 * dpi_scale).max(12.0)),
        None => base_px * user,
    };
    scaled_px / ELEMENT_HEIGHT
}

impl Metrics {
    pub fn new(dpi: u32) -> Self {
        Self {
            scale: dpi as f32 / 96.0,
        }
    }

    pub fn with_scale(dpi: u32, widget_scale: f32) -> Self {
        let user = if widget_scale.is_finite() {
            widget_scale.clamp(0.6, 1.8)
        } else {
            1.0
        };
        Self {
            scale: (dpi as f32 / 96.0) * user,
        }
    }

    pub fn adaptive(
        dpi: u32,
        tray_icon_px: Option<f32>,
        taskbar_height_px: Option<i32>,
        widget_scale: f32,
    ) -> Self {
        Self {
            scale: adaptive_scale(dpi, tray_icon_px, taskbar_height_px, widget_scale),
        }
    }

    fn px(&self, logical: f32) -> f32 {
        logical * self.scale
    }

    pub fn inset(&self) -> f32 {
        self.px(BAR_INSET)
    }

    pub fn pad(&self) -> f32 {
        self.px(BAR_PAD)
    }

    pub fn launcher(&self) -> f32 {
        self.px(LAUNCHER)
    }

    pub fn gap(&self) -> f32 {
        self.px(LAUNCHER_GAP)
    }

    pub fn audio_gap(&self) -> f32 {
        self.px(AUDIO_GAP)
    }

    pub fn element_height(&self) -> f32 {
        self.px(ELEMENT_HEIGHT)
    }

    pub fn cover(&self) -> f32 {
        self.px(COVER)
    }

    pub fn button(&self) -> f32 {
        self.px(BUTTON)
    }

    pub fn button_primary(&self) -> f32 {
        self.px(BUTTON_PRIMARY)
    }

    pub fn button_height(&self) -> f32 {
        self.px(BUTTON_HEIGHT)
    }

    pub fn button_gap(&self) -> f32 {
        self.px(BUTTON_GAP)
    }

    pub fn spectrum_height(&self) -> f32 {
        self.px(SPECTRUM_HEIGHT)
    }
}

/// What the widget currently has to show. Drives which parts are laid out.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Content {
    /// True when at least one of todo or clipboard is enabled.
    pub show_launcher: bool,
    /// A media session exists and the media module is enabled.
    pub audio: bool,
    /// Connected or nearby AirPods compact badge is shown.
    pub show_airpods: bool,
    /// Ordered battery units shown in the taskbar AirPods strip (Left / Right / Case or Headset).
    pub airpods_slots: [Option<AirPodsSlotKind>; 3],
    pub show_spectrum: bool,
    pub show_lyrics: bool,
    /// Always render transport controls in the slot instead of lyrics.
    pub show_controls: bool,
    pub show_badge: bool,
    /// Put the launcher — the button that opens the flyout — at the bar's
    /// trailing end instead of its leading one.
    ///
    /// A bar anchored to the right of the screen, or to the notification area,
    /// has its button on the right, next to the tray the pointer is already
    /// near; a left-hand bar keeps it on the left. See
    /// [`beautify_core::config::WidgetAnchor::flyout_button_trailing`].
    pub launcher_trailing: bool,
}

impl Content {
    pub const fn has_slot(&self) -> bool {
        self.show_lyrics || self.show_controls
    }

    pub fn airpods_slot_count(&self) -> usize {
        self.airpods_slots.iter().filter(|s| s.is_some()).count()
    }
}

/// Widths the layout needs from outside.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Ceiling on the whole audio component.
    pub audio_max: f32,
    /// Ceiling on the measured text. The component hugs the text between the
    /// one-character floor and this, which is what makes the bar grow and
    /// shrink with the song.
    pub lyric_max: f32,
}

impl Limits {
    pub fn from_config(cfg: &beautify_core::Config) -> Self {
        Self::scaled(cfg, &Metrics { scale: 1.0 })
    }

    /// Resolve width ceilings in physical pixels for the current widget `metrics`
    /// so user-configured limits preserve character capacity across DPI and
    /// `widget.scale` changes.
    pub fn scaled(cfg: &beautify_core::Config, metrics: &Metrics) -> Self {
        let w = &cfg.widget;
        let s = metrics.scale.max(0.01);
        let lyric_max = w.lyric_max_width as f32 * s;
        // Keep `audio_max` large enough for `lyric_max` plus cover/gaps/spectrum
        // so raising "歌词最大宽度" in settings expands freely even when a
        // legacy `audio_max_width = 420` sits in `config.toml`.
        let min_audio_for_lyric =
            lyric_max + metrics.cover() + metrics.audio_gap() * 2.0 + spectrum_width(metrics, true);
        Self {
            audio_max: (w.audio_max_width as f32 * s).max(min_audio_for_lyric),
            lyric_max,
        }
    }
}

/// Every rectangle the widget draws into or reacts to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    /// The pill itself, inside the window.
    pub pill: Rect,
    pub launcher: Rect,
    /// Compact AirPods status badge when connected/visible.
    pub airpods: Option<AirPodsLayout>,
    /// Present only when there is an audio session to show.
    pub audio: Option<AudioLayout>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AirPodsSlotKind {
    Left,
    Right,
    Case,
    Headset,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AirPodsUnitLayout {
    pub kind: AirPodsSlotKind,
    pub ring: Rect,
    pub icon: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AirPodsLayout {
    pub bounds: Rect,
    pub units: [Option<AirPodsUnitLayout>; 3],
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioLayout {
    pub cover: Rect,
    /// The lyric / transport-control slot. Both states share it, so hovering
    /// never resizes the bar.
    pub slot: Rect,
    pub spectrum: Rect,
}

/// The three transport buttons, in hit-test order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Previous,
    Toggle,
    Next,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ControlRects {
    pub previous: Rect,
    pub toggle: Rect,
    pub next: Rect,
}

impl Layout {
    /// Centre of the audio slot, where the transport controls live.
    pub fn controls(&self, metrics: &Metrics) -> Option<ControlRects> {
        let audio = self.audio?;
        if audio.slot.width() <= 0.0 {
            return None;
        }
        let gap = metrics.button_gap();
        let button = metrics.button();
        let primary = metrics.button_primary();
        let height = metrics.button_height();
        let total = controls_width(metrics);
        let left = audio.slot.left + (audio.slot.width() - total) * 0.5;
        let center_y = audio.slot.center_y();

        let make = |x: f32, width: f32| {
            Rect::new(
                x,
                center_y - height * 0.5,
                x + width,
                center_y + height * 0.5,
            )
        };
        let previous = make(left, button);
        let toggle = make(previous.right + gap, primary);
        let next = make(toggle.right + gap, button);
        Some(ControlRects {
            previous,
            toggle,
            next,
        })
    }

    /// Which element is under the pointer. `None` for the pill's own body.
    pub fn hit(&self, metrics: &Metrics, x: f32, y: f32) -> Option<Hit> {
        if self.launcher.contains(x, y) {
            return Some(Hit::Launcher);
        }
        if let Some(airpods) = self.airpods {
            if airpods.bounds.contains(x, y) {
                return Some(Hit::AirPods);
            }
        }
        let audio = self.audio?;
        if let Some(controls) = self.controls(metrics) {
            if controls.previous.contains(x, y) {
                return Some(Hit::Transport(Transport::Previous));
            }
            if controls.toggle.contains(x, y) {
                return Some(Hit::Transport(Transport::Toggle));
            }
            if controls.next.contains(x, y) {
                return Some(Hit::Transport(Transport::Next));
            }
        }
        if audio.cover.contains(x, y) {
            return Some(Hit::Cover);
        }
        if audio.slot.contains(x, y) {
            return Some(Hit::Slot);
        }
        if audio.spectrum.contains(x, y) {
            return Some(Hit::Spectrum);
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Launcher,
    AirPods,
    Cover,
    Slot,
    Spectrum,
    Transport(Transport),
}

impl Hit {
    /// Is this anywhere inside the audio component?
    ///
    /// The component swaps its lyric for the transport controls as one unit —
    /// entering over the cover or the spectrum has to count too, or the
    /// controls only ever appear when the pointer happens to arrive over the
    /// text.
    pub const fn is_audio(self) -> bool {
        matches!(
            self,
            Hit::Cover | Hit::Slot | Hit::Spectrum | Hit::Transport(_)
        )
    }
}

/// Width of the three transport buttons side by side, including their gaps —
/// the least a slot must be for hovering to show them whole.
pub fn controls_width(metrics: &Metrics) -> f32 {
    metrics.button() * 2.0 + metrics.button_primary() + metrics.button_gap() * 2.0
}

/// Width of the slot (`lyrics`, fixed `controls`, or zero when `off`).
pub fn slot_width(
    content: &Content,
    limits: &Limits,
    metrics: &Metrics,
    lyric_width: f32,
    reserve_controls: bool,
) -> f32 {
    if content.show_controls {
        return controls_width(metrics);
    }
    if !content.show_lyrics {
        return 0.0;
    }
    let min = if reserve_controls {
        controls_width(metrics)
    } else {
        metrics.px(LYRIC_PX)
    };
    // Raise to the floor, cap at the configured ceiling, and raise again —
    // `f32::clamp` would panic if a hand-edited ceiling sat below the floor.
    lyric_width.max(min).min(limits.lyric_max).max(min)
}

/// Width the audio component wants, before clamping.
fn natural_audio_width(
    content: &Content,
    limits: &Limits,
    metrics: &Metrics,
    lyric_width: f32,
    spectrum_width: f32,
    reserve_controls: bool,
) -> f32 {
    if !content.audio {
        return 0.0;
    }
    let mut width = metrics.cover();
    let slot_w = slot_width(content, limits, metrics, lyric_width, reserve_controls);
    if slot_w > 0.0 {
        width += metrics.audio_gap() + slot_w;
    }
    if content.show_spectrum && spectrum_width > 0.0 {
        width += metrics.audio_gap() + spectrum_width;
    }
    width
}

/// Widest the spectrum ever gets: a fixed number of slim bands.
pub fn spectrum_width(metrics: &Metrics, shown: bool) -> f32 {
    if !shown {
        return 0.0;
    }
    let logical =
        SPECTRUM_BARS as f32 * SPECTRUM_BAR_WIDTH + (SPECTRUM_BARS - 1) as f32 * SPECTRUM_BAR_GAP;
    logical * metrics.scale
}

/// Width and gap of a single band, so the renderer and the layout agree.
pub fn spectrum_band(metrics: &Metrics) -> (f32, f32) {
    (
        SPECTRUM_BAR_WIDTH * metrics.scale,
        SPECTRUM_BAR_GAP * metrics.scale,
    )
}

/// Width of one compact unit (`Left`, `Right`, `Case`, or `Headset`) in the
/// taskbar AirPods battery strip (`element_height × element_height`).
pub const AIRPODS_SLOT_GAP: f32 = 3.0;

/// Width occupied by `slot_count` circular AirPods battery gauges side by side.
pub fn airpods_width_for(metrics: &Metrics, slot_count: usize) -> f32 {
    if slot_count == 0 {
        return 0.0;
    }
    let count = slot_count.min(3);
    let unit = metrics.element_height();
    let gap = AIRPODS_SLOT_GAP * metrics.scale;
    count as f32 * unit + (count.saturating_sub(1) as f32) * gap
}

/// Worst-case width reserved for 3 circular AirPods gauges (`Left + Right + Case`).
pub fn airpods_max_width(metrics: &Metrics) -> f32 {
    airpods_width_for(metrics, 3)
}

/// Battery ring stroke thickness scaled against the circular ring diameter.
pub fn battery_ring_stroke(diameter: f32, scale: f32) -> f32 {
    (diameter * 0.10).clamp(1.6 * scale.max(0.5), 2.8 * scale.max(0.5))
}

/// Total bar width, in physical pixels, for the current content.
pub fn bar_width(
    content: &Content,
    limits: &Limits,
    metrics: &Metrics,
    content_width: f32,
    reserve_controls: bool,
) -> f32 {
    let h_pad = metrics.pad();
    let mut width = 2.0 * h_pad;

    let spect = spectrum_width(metrics, content.audio && content.show_spectrum);
    let natural = natural_audio_width(
        content,
        limits,
        metrics,
        content_width,
        spect,
        reserve_controls,
    );
    // Hug: the natural width already carries the one-character floor, so the
    // only bound left is the configured ceiling.
    let audio = if content.audio {
        natural.min(limits.audio_max)
    } else {
        0.0
    };

    let airpods_count = if content.show_airpods {
        content.airpods_slot_count().max(1)
    } else {
        0
    };
    let airpods_w = airpods_width_for(metrics, airpods_count);

    if content.show_launcher {
        width += metrics.launcher();
    }
    if content.show_airpods {
        if content.show_launcher {
            width += metrics.gap();
        }
        width += airpods_w;
    }
    if content.audio {
        if content.show_launcher || content.show_airpods {
            width += metrics.gap();
        }
        width += audio;
    }
    width
}

/// The widest the bar can ever get, used to size the window once.
///
/// The window is created at this width and never resized: the pill is drawn
/// aligned inside it and animates its own width. Because a layered window
/// hit-tests by alpha, the transparent margin passes clicks straight through to
/// the taskbar, so parking a wider window over it costs nothing.
pub fn max_bar_width(content: &Content, limits: &Limits, metrics: &Metrics) -> f32 {
    let h_pad = metrics.pad();
    let mut audio_room = 2.0 * h_pad;
    if content.show_launcher {
        audio_room += metrics.launcher();
    }
    if content.show_airpods {
        if content.show_launcher {
            audio_room += metrics.gap();
        }
        audio_room += airpods_max_width(metrics);
    }
    if content.audio {
        if content.show_launcher || content.show_airpods {
            audio_room += metrics.gap();
        }
        audio_room += limits.audio_max;
    }
    audio_room
}

/// Lay out the pill and its contents inside `window`.
///
/// `bar_width` is the animating width; the pill's anchor edge is pinned to the
/// corresponding edge of `window`, so the bar grows away from the anchor.
pub fn layout(
    window: Rect,
    bar_width: f32,
    align: Align,
    content: &Content,
    metrics: &Metrics,
) -> Layout {
    let inset = metrics.inset();
    let v_pad = metrics.pad();
    let h_pad = metrics.pad();
    let gap = metrics.audio_gap();
    let cover_w = metrics.cover();

    let usable = (window.width() - 2.0 * inset).max(0.0);
    let width = bar_width.min(usable);
    let left = match align {
        Align::Start => window.left + inset,
        Align::Center => window.left + (window.width() - width) * 0.5,
        Align::End => window.right - inset - width,
    };
    let usable_h = (window.height() - 2.0 * inset).max(0.0);
    let desired_pill_h = (metrics.element_height() + 2.0 * v_pad).min(usable_h);
    let pill = Rect::new(
        left,
        window.center_y() - desired_pill_h * 0.5,
        left + width,
        window.center_y() + desired_pill_h * 0.5,
    );

    // The launcher sits at whichever end of the pill the anchor asks for: the
    // bar's own edge when it is anchored right, so the button lands beside the
    // tray rather than at the far side of the bar. Zero internal padding: its
    // height equals `element_height()` directly.
    let launcher_w = metrics.launcher();
    let launcher_h = metrics.element_height();
    let launcher = if !content.show_launcher {
        Rect::ZERO
    } else if content.launcher_trailing {
        Rect::new(
            pill.right - h_pad - launcher_w,
            pill.center_y() - launcher_h * 0.5,
            pill.right - h_pad,
            pill.center_y() + launcher_h * 0.5,
        )
    } else {
        Rect::new(
            pill.left + h_pad,
            pill.center_y() - launcher_h * 0.5,
            pill.left + h_pad + launcher_w,
            pill.center_y() + launcher_h * 0.5,
        )
    };

    let elem_h = metrics.element_height();
    let airpods = if !content.show_airpods {
        None
    } else {
        let mut active_slots = [None; 3];
        let mut slot_count = 0usize;
        for slot in content.airpods_slots.into_iter().flatten() {
            if slot_count < 3 {
                active_slots[slot_count] = Some(slot);
                slot_count += 1;
            }
        }
        if slot_count == 0 {
            active_slots[0] = Some(AirPodsSlotKind::Headset);
            slot_count = 1;
        }
        let ap_w = airpods_width_for(metrics, slot_count);
        let slot_gap = AIRPODS_SLOT_GAP * metrics.scale;
        let (ap_left, ap_right) = if content.launcher_trailing {
            let right = if content.show_launcher {
                launcher.left - metrics.gap()
            } else {
                pill.right - h_pad
            };
            ((right - ap_w).max(pill.left + h_pad), right)
        } else {
            let left = if content.show_launcher {
                launcher.right + metrics.gap()
            } else {
                pill.left + h_pad
            };
            (left, (left + ap_w).min(pill.right - h_pad))
        };
        let bounds = Rect::new(
            ap_left,
            pill.center_y() - elem_h * 0.5,
            ap_right,
            pill.center_y() + elem_h * 0.5,
        );
        let ring_pad = (0.8 * metrics.scale).min(elem_h * 0.10);
        let ring_sample = elem_h - 2.0 * ring_pad;
        let stroke = battery_ring_stroke(ring_sample, metrics.scale);
        let icon_inset = stroke * 0.8 + 1.8 * metrics.scale;
        let mut units = [None; 3];
        for (idx, maybe_kind) in active_slots.into_iter().enumerate() {
            let Some(kind) = maybe_kind else { continue };
            let cx_left = bounds.left + idx as f32 * (elem_h + slot_gap);
            let cx_right = (cx_left + elem_h).min(bounds.right);
            if cx_right - cx_left <= 2.0 {
                continue;
            }
            let cell = Rect::new(cx_left, bounds.top, cx_right, bounds.bottom);
            let ring = cell.inset_by(ring_pad, ring_pad);
            let icon = ring.inset_by(icon_inset, icon_inset);
            units[idx] = Some(AirPodsUnitLayout { kind, ring, icon });
        }
        Some(AirPodsLayout { bounds, units })
    };

    if !content.audio {
        return Layout {
            pill,
            launcher,
            airpods,
            audio: None,
        };
    }

    // Whatever launcher + airpods left behind, on the opposite side of the anchor end.
    let (audio_left, audio_right) = if content.launcher_trailing {
        let trailing_limit = if let Some(ap) = airpods {
            ap.bounds.left - metrics.gap()
        } else if content.show_launcher {
            launcher.left - metrics.gap()
        } else {
            pill.right - h_pad
        };
        (pill.left + h_pad, trailing_limit.max(pill.left + h_pad))
    } else {
        let leading_limit = if let Some(ap) = airpods {
            ap.bounds.right + metrics.gap()
        } else if content.show_launcher {
            launcher.right + metrics.gap()
        } else {
            pill.left + h_pad
        };
        (leading_limit, (pill.right - h_pad).max(leading_limit))
    };
    let audio_width = (audio_right - audio_left).max(0.0);

    let has_slot = content.has_slot();
    let requested = spectrum_width(metrics, content.show_spectrum);
    let min_gaps = if has_slot { 2.0 * gap } else { gap };
    let spectrum_w = requested.min((audio_width - cover_w - min_gaps).max(0.0));
    let spectrum_span = if spectrum_w > 0.0 {
        gap + spectrum_w
    } else {
        0.0
    };
    let slot_gap = if has_slot { gap } else { 0.0 };
    let slot_w = if has_slot {
        (audio_width - cover_w - gap - spectrum_span).max(0.0)
    } else {
        0.0
    };

    let span = cover_w + slot_gap + slot_w + spectrum_span;
    let origin = if content.launcher_trailing {
        (audio_right - span).max(audio_left)
    } else {
        audio_left
    };
    let (cover_left, slot_left, spectrum_left) = if content.launcher_trailing {
        let spectrum_left = origin;
        let slot_left = spectrum_left + spectrum_span;
        let cover_left = slot_left + slot_w + slot_gap;
        (cover_left, slot_left, spectrum_left)
    } else {
        let cover_left = origin;
        let slot_left = cover_left + cover_w + slot_gap;
        let spectrum_left = slot_left + slot_w + if spectrum_w > 0.0 { gap } else { 0.0 };
        (cover_left, slot_left, spectrum_left)
    };

    let elem_h = metrics.element_height();
    let slot_top = pill.center_y() - elem_h * 0.5;
    let slot_bottom = pill.center_y() + elem_h * 0.5;
    let cover = Rect::new(
        cover_left,
        pill.center_y() - cover_w * 0.5,
        cover_left + cover_w,
        pill.center_y() + cover_w * 0.5,
    );
    let slot_right = slot_left + slot_w;
    let spectrum = if spectrum_w > 0.0 {
        Rect::new(
            spectrum_left,
            pill.center_y() - metrics.spectrum_height() * 0.5,
            spectrum_left + spectrum_w,
            pill.center_y() + metrics.spectrum_height() * 0.5,
        )
    } else {
        Rect::new(
            spectrum_left,
            pill.center_y(),
            spectrum_left,
            pill.center_y(),
        )
    };

    Layout {
        pill,
        launcher,
        airpods,
        audio: Some(AudioLayout {
            cover,
            slot: Rect::new(slot_left, slot_top, slot_right, slot_bottom),
            spectrum,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics() -> Metrics {
        Metrics::new(96)
    }

    fn limits() -> Limits {
        Limits {
            audio_max: 420.0,
            lyric_max: 280.0,
        }
    }

    fn content(audio: bool) -> Content {
        Content {
            show_launcher: true,
            audio,
            show_airpods: false,
            airpods_slots: [None; 3],
            show_spectrum: true,
            show_lyrics: true,
            show_controls: false,
            show_badge: true,
            launcher_trailing: false,
        }
    }

    /// The same content with the launcher moved to the trailing end, which is
    /// what a right-hand or notification-area anchor asks for.
    fn content_trailing(audio: bool) -> Content {
        Content {
            launcher_trailing: true,
            ..content(audio)
        }
    }

    /// Lay `c` out inside a window sized for the widest possible bar, the way
    /// the real window is created once and never resized.
    fn lay(c: &Content, lyric: f32) -> (Layout, Metrics, Limits, f32) {
        lay_aligned(c, lyric, Align::End)
    }

    fn lay_aligned(c: &Content, lyric: f32, align: Align) -> (Layout, Metrics, Limits, f32) {
        let m = metrics();
        let l = limits();
        let width = bar_width(c, &l, &m, lyric, false);
        let window = Rect::new(0.0, 0.0, max_bar_width(c, &l, &m) + 2.0 * BAR_INSET, 44.0);
        (layout(window, width, align, c, &m), m, l, width)
    }

    /// The same, but with the transport controls' width reserved — the state
    /// the bar is in while the pointer hovers the audio component.
    fn lay_reserved(c: &Content, lyric: f32) -> (Layout, Metrics, Limits, f32) {
        let m = metrics();
        let l = limits();
        let width = bar_width(c, &l, &m, lyric, true);
        let window = Rect::new(0.0, 0.0, max_bar_width(c, &l, &m) + 2.0 * BAR_INSET, 44.0);
        (layout(window, width, Align::End, c, &m), m, l, width)
    }

    #[test]
    fn no_audio_shows_only_the_launcher() {
        let (l, _, _, width) = lay(&content(false), 0.0);
        assert!(l.audio.is_none());
        assert_eq!(l.launcher.width(), LAUNCHER);
        assert!((width - (LAUNCHER + 2.0 * BAR_PAD)).abs() < 0.01);
    }

    #[test]
    fn the_spectrum_is_a_fixed_number_of_slim_bands() {
        let m = metrics();
        let width = spectrum_width(&m, true);
        let (bar, gap) = spectrum_band(&m);
        let expected = SPECTRUM_BARS as f32 * bar + (SPECTRUM_BARS - 1) as f32 * gap;
        assert!((width - expected).abs() < 0.01);
        assert!(bar <= 4.0, "a band this wide reads as a block, not a level");
        assert_eq!(spectrum_width(&m, false), 0.0);
    }

    #[test]
    fn the_slot_absorbs_the_spectrum_so_it_reaches_the_right_edge() {
        let (l, _, _, _) = lay(&content(true), 40.0);
        let audio = l.audio.unwrap();

        // Dead space between the spectrum and the pill's inner edge is exactly
        // the defect this layout exists to avoid.
        let slack = l.pill.right - BAR_PAD - audio.spectrum.right;
        assert!(slack.abs() < 0.51, "unexpected slack of {slack}");
    }

    #[test]
    fn rectangle_slicing_cannot_invert() {
        let rect = Rect::new(0.0, 0.0, 100.0, 50.0);
        assert_eq!(rect.take_left(30.0).right, 30.0);
        assert_eq!(rect.right_part(40.0).left, 60.0);
        assert_eq!(rect.take_top(10.0).bottom, 10.0);
        // Asking for more than there is clamps rather than inverting.
        assert_eq!(rect.take_left(500.0).right, 100.0);
        assert_eq!(rect.right_part(500.0).left, 0.0);
        assert_eq!(rect.take_top(500.0).bottom, 50.0);
        assert_eq!(rect.inset_by(200.0, 200.0).width(), 0.0);
    }

    #[test]
    fn clipping_bounds_a_rectangle_to_a_window() {
        let window = Rect::new(0.0, 0.0, 100.0, 100.0);
        let partly = Rect::new(-20.0, -10.0, 30.0, 40.0).clipped_to(window);
        assert_eq!(
            (partly.left, partly.top, partly.right, partly.bottom),
            (0.0, 0.0, 30.0, 40.0)
        );
        assert!(Rect::new(0.0, 200.0, 10.0, 300.0)
            .clipped_to(window)
            .is_empty());
        assert!(Rect::EMPTY.is_empty());
    }

    #[test]
    fn a_long_lyric_is_clamped_to_the_configured_maximum() {
        let (_, _, l, width) = lay(&content(true), 5000.0);
        assert!(width <= l.audio_max + LAUNCHER + 2.0 * BAR_PAD + 1.0);
    }

    #[test]
    fn the_bar_follows_the_lyric() {
        // The whole point of the adaptive width: a longer line makes a wider
        // bar, up to the configured maximum.
        let (_, _, _, short) = lay(&content(true), 100.0);
        let (_, _, _, long) = lay(&content(true), 240.0);
        assert!(
            long > short,
            "a 240px lyric should widen the bar over a 100px one, got {short} -> {long}"
        );
    }

    /// A short (or absent) lyric hugs down to **one character** of the lyric
    /// font and nothing more — the floor is no longer the transport controls'
    /// width, so the left-aligned text sits against the cover with no blank
    /// field beside it.
    #[test]
    fn a_very_short_lyric_hugs_down_to_one_character() {
        let (l, _, _, _) = lay(&content(true), 0.0);
        let slot = l.audio.unwrap().slot;
        assert!(
            (slot.width() - LYRIC_PX).abs() < 0.01,
            "slot {} is not the one-character floor",
            slot.width()
        );
        let m = metrics();
        let controls = l.controls(&m).unwrap();
        assert!(
            slot.width() < controls.next.right - controls.previous.left,
            "the floor must be below the controls' width; reserving those is the hover's job"
        );
    }

    /// Hovering asks for the transport controls, and a bar that hugged a
    /// short lyric grows to fit them: the reservation is the one case where
    /// hovering may change the width.
    #[test]
    fn hovering_a_short_lyric_reserves_the_controls_width() {
        let (l, _, _, _) = lay_reserved(&content(true), 0.0);
        let slot = l.audio.unwrap().slot;
        let controls = l.controls(&metrics()).unwrap();
        assert!(
            slot.width() >= controls.next.right - controls.previous.left - 0.01,
            "slot {} is narrower than the controls",
            slot.width()
        );
    }

    /// A lyric wider than the controls is unaffected by hovering: both states
    /// share the slot, so reaching for a button never resizes the bar. Only
    /// the narrow case grows (see the reservation test above).
    #[test]
    fn hovering_a_wide_lyric_changes_nothing() {
        let m = metrics();
        let l = limits();
        let plain = bar_width(&content(true), &l, &m, 120.0, false);
        let reserved = bar_width(&content(true), &l, &m, 120.0, true);
        assert!((plain - reserved).abs() < 0.01);
    }

    #[test]
    fn hit_testing_finds_each_element() {
        let (layout, m, _, _) = lay(&content(true), 120.0);

        let launcher_center = (
            (layout.launcher.left + layout.launcher.right) * 0.5,
            layout.launcher.center_y(),
        );
        assert_eq!(
            layout.hit(&m, launcher_center.0, launcher_center.1),
            Some(Hit::Launcher)
        );

        let audio = layout.audio.unwrap();
        assert_eq!(
            layout.hit(&m, audio.cover.left + 1.0, audio.cover.center_y()),
            Some(Hit::Cover)
        );
        assert_eq!(
            layout.hit(&m, audio.spectrum.left + 1.0, audio.spectrum.center_y()),
            Some(Hit::Spectrum)
        );

        let controls = layout.controls(&m).unwrap();
        assert_eq!(
            layout.hit(&m, controls.toggle.left + 1.0, controls.toggle.center_y()),
            Some(Hit::Transport(Transport::Toggle))
        );
        assert_eq!(
            layout.hit(&m, controls.next.left + 1.0, controls.next.center_y()),
            Some(Hit::Transport(Transport::Next))
        );
        assert_eq!(
            layout.hit(
                &m,
                controls.previous.left + 1.0,
                controls.previous.center_y()
            ),
            Some(Hit::Transport(Transport::Previous))
        );

        // A point inside the pill but not on anything in particular.
        assert_eq!(
            layout.hit(&m, layout.pill.left + 1.0, layout.pill.top + 1.0),
            None
        );
    }

    #[test]
    fn every_part_of_the_audio_component_counts_as_hovering_it() {
        let (l, m, _, _) = lay(&content(true), 120.0);
        let audio = l.audio.unwrap();

        for (x, y) in [
            (audio.cover.left + 1.0, audio.cover.center_y()),
            (audio.slot.left + 1.0, audio.slot.center_y()),
            (audio.spectrum.left + 1.0, audio.spectrum.center_y()),
        ] {
            let hit = l.hit(&m, x, y).expect("inside the component");
            assert!(hit.is_audio(), "{hit:?} should count as audio hover");
        }

        let controls = l.controls(&m).unwrap();
        assert!(l
            .hit(&m, controls.toggle.left + 1.0, controls.toggle.center_y())
            .unwrap()
            .is_audio());

        // The launcher is not part of it.
        assert!(!Hit::Launcher.is_audio());
    }

    #[test]
    fn clicking_the_transparent_margin_hits_nothing() {
        let (l, m, _, _) = lay(&content(true), 40.0);
        // Left of the pill is the window's transparent margin; a missed hit
        // there is what lets the click fall through to the taskbar.
        assert_eq!(l.hit(&m, l.pill.left - 1.0, l.pill.center_y()), None);
    }

    #[test]
    fn content_never_overflows_even_when_the_bar_is_squeezed() {
        let m = metrics();
        let c = content(true);
        let window = Rect::new(0.0, 0.0, 200.0, 44.0);
        let layout = layout(window, 120.0, Align::End, &c, &m);
        let audio = layout.audio.unwrap();

        assert!(layout.pill.left >= window.left + BAR_INSET - 0.01);
        assert!(audio.slot.width() >= 0.0, "slot must not invert");
        assert!(
            audio.spectrum.right <= layout.pill.right - BAR_PAD + 0.51,
            "spectrum must stay inside the pill, got {} vs {}",
            audio.spectrum.right,
            layout.pill.right
        );
    }

    fn growth(align: Align, narrow: f32, wide: f32) -> (Layout, Layout) {
        let m = metrics();
        let c = content(true);
        let window = Rect::new(0.0, 0.0, 900.0, 44.0);
        (
            layout(window, narrow, align, &c, &m),
            layout(window, wide, align, &c, &m),
        )
    }

    #[test]
    fn an_end_anchor_grows_leftwards() {
        let (narrow, wide) = growth(Align::End, 200.0, 400.0);
        assert_eq!(
            narrow.pill.right, wide.pill.right,
            "the right edge is pinned"
        );
        assert!(wide.pill.left < narrow.pill.left);
    }

    #[test]
    fn a_start_anchor_grows_rightwards() {
        let (narrow, wide) = growth(Align::Start, 200.0, 400.0);
        assert_eq!(narrow.pill.left, wide.pill.left, "the left edge is pinned");
        assert!(wide.pill.right > narrow.pill.right);
    }

    #[test]
    fn a_centre_anchor_grows_symmetrically() {
        let (narrow, wide) = growth(Align::Center, 200.0, 400.0);
        let centre = |l: &Layout| (l.pill.left + l.pill.right) * 0.5;
        assert!((centre(&narrow) - centre(&wide)).abs() < 0.01);
        assert!(wide.pill.left < narrow.pill.left);
        assert!(wide.pill.right > narrow.pill.right);
    }

    /// Lay one content variant out in the same window, so the two can be
    /// compared rectangle for rectangle.
    fn lay_content(c: &Content, lyric: f32) -> Layout {
        let m = metrics();
        let l = limits();
        let width = bar_width(c, &l, &m, lyric, false);
        let window = Rect::new(0.0, 0.0, 900.0, 44.0);
        layout(window, width, Align::End, c, &m)
    }

    #[test]
    fn a_right_hand_anchor_puts_the_launcher_beside_the_tray() {
        let trailing = lay_content(&content_trailing(true), 120.0);
        let leading = lay_content(&content(true), 120.0);

        // Same bar, opposite ends for the button.
        assert!((trailing.pill.left - leading.pill.left).abs() < 0.01);
        assert!((trailing.pill.right - leading.pill.right).abs() < 0.01);
        assert!(
            trailing.launcher.right > trailing.pill.right - BAR_PAD - 0.01
                && trailing.launcher.right < trailing.pill.right,
            "the button sits against the bar's trailing edge, got {:?}",
            trailing.launcher
        );
        assert!(
            leading.launcher.left < leading.pill.left + BAR_PAD + 0.01,
            "the leading layout is unchanged"
        );

        // The audio component takes the other side, and the spectrum ends up
        // against the far edge — the mirror of the leading case.
        let audio = trailing.audio.unwrap();
        assert!(audio.spectrum.right < trailing.launcher.left);
        assert!(
            (audio.spectrum.left - (trailing.pill.left + BAR_PAD)).abs() < 0.51,
            "the reversed component should start at the pill's leading edge, got {}",
            audio.spectrum.left
        );
        // The gap between the launcher and the component is the *launcher* gap,
        // not the one used between the component's own parts — the leading case
        // has always used the narrower of the two, and the reversed one has to
        // keep it or the two orders are not mirror images.
        assert_eq!(
            LAUNCHER_GAP, 10.0,
            "the launcher gap stays compact and symmetric"
        );
        assert!(
            (audio.cover.right - (trailing.launcher.left - LAUNCHER_GAP)).abs() < 0.51,
            "the cover belongs beside the button, got {}",
            audio.cover.right
        );
    }

    #[test]
    fn the_reversed_layout_is_the_mirror_of_the_leading_one() {
        let leading = lay_content(&content(true), 120.0);
        let trailing = lay_content(&content_trailing(true), 120.0);
        let pill = leading.pill;
        let mirror = |rect: Rect| {
            Rect::new(
                pill.left + pill.right - rect.right,
                rect.top,
                pill.left + pill.right - rect.left,
                rect.bottom,
            )
        };
        let close = |a: Rect, b: Rect| {
            (a.left - b.left).abs() < 0.01
                && (a.right - b.right).abs() < 0.01
                && (a.top - b.top).abs() < 0.01
                && (a.bottom - b.bottom).abs() < 0.01
        };

        let (a, b) = (leading.audio.unwrap(), trailing.audio.unwrap());
        assert!(close(mirror(leading.launcher), trailing.launcher));
        assert!(
            close(mirror(a.cover), b.cover),
            "{:?} vs {:?}",
            mirror(a.cover),
            b.cover
        );
        assert!(close(mirror(a.spectrum), b.spectrum));
        assert!(close(mirror(a.slot), b.slot));
    }

    #[test]
    fn a_reversed_component_still_fits_inside_its_pill() {
        let m = metrics();
        let c = content_trailing(true);
        let window = Rect::new(0.0, 0.0, 200.0, 44.0);
        let layout = layout(window, 120.0, Align::End, &c, &m);
        let audio = layout.audio.unwrap();
        assert!(audio.slot.width() >= 0.0, "slot must not invert");
        assert!(audio.cover.left >= layout.pill.left - 0.01);
        assert!(
            audio.spectrum.left >= layout.pill.left + BAR_PAD - 0.51,
            "spectrum escaped the pill's leading edge, got {} vs {}",
            audio.spectrum.left,
            layout.pill.left
        );
        assert!(audio.cover.right <= layout.launcher.left + 0.01);
    }

    #[test]
    fn hit_testing_still_finds_the_launcher_when_it_is_on_the_right() {
        let layout = lay_content(&content_trailing(true), 120.0);
        let m = metrics();
        let centre = (
            (layout.launcher.left + layout.launcher.right) * 0.5,
            layout.launcher.center_y(),
        );
        assert_eq!(layout.hit(&m, centre.0, centre.1), Some(Hit::Launcher));
        let audio = layout.audio.unwrap();
        assert_eq!(
            layout.hit(&m, audio.cover.left + 1.0, audio.cover.center_y()),
            Some(Hit::Cover)
        );
    }

    #[test]
    fn dpi_scales_every_dimension() {
        let m = Metrics::new(120); // 125%
        let l = limits();
        let c = content(false);
        let width = bar_width(&c, &l, &m, 0.0, false);
        let expected = (LAUNCHER + 2.0 * BAR_PAD) * 1.25;
        assert!((width - expected).abs() < 0.01);
    }

    #[test]
    fn unified_element_heights_and_proportional_widths_match() {
        for dpi in [96u32, 144] {
            for user_scale in [0.75f32, 1.0, 1.5] {
                let m = Metrics::with_scale(dpi, user_scale);
                let expected_h = ELEMENT_HEIGHT * m.scale;
                let l = limits();
                let c = content(true);
                let width = bar_width(&c, &l, &m, 140.0 * m.scale, false);
                let window = Rect::new(
                    0.0,
                    0.0,
                    max_bar_width(&c, &l, &m) + 2.0 * m.inset(),
                    64.0 * m.scale,
                );
                let lay = layout(window, width, Align::End, &c, &m);
                let audio = lay.audio.unwrap();
                let controls = lay.controls(&m).unwrap();

                assert!((lay.launcher.height() - expected_h).abs() < 0.01);
                assert!((audio.cover.height() - expected_h).abs() < 0.01);
                assert!((audio.slot.height() - expected_h).abs() < 0.01);
                assert!((audio.spectrum.height() - m.spectrum_height()).abs() < 0.01);
                assert!((controls.previous.height() - expected_h).abs() < 0.01);
                assert!((controls.toggle.height() - expected_h).abs() < 0.01);
                assert!((controls.next.height() - expected_h).abs() < 0.01);

                // Elements share the horizontal centre line cleanly inside the pill.
                assert!((lay.launcher.center_y() - audio.cover.center_y()).abs() < 0.01);
                assert!((audio.slot.center_y() - audio.cover.center_y()).abs() < 0.01);
                assert!((audio.spectrum.center_y() - audio.cover.center_y()).abs() < 0.01);
                assert!((controls.toggle.center_y() - audio.cover.center_y()).abs() < 0.01);
            }
        }
    }

    #[test]
    fn hiding_launcher_removes_its_width_and_hit_area() {
        let m = metrics();
        let l = limits();
        let with_launcher = content(true);
        let without_launcher = Content {
            show_launcher: false,
            ..content(true)
        };
        let w_with = bar_width(&with_launcher, &l, &m, 100.0, false);
        let w_without = bar_width(&without_launcher, &l, &m, 100.0, false);
        assert!(
            ((w_with - w_without) - (LAUNCHER + LAUNCHER_GAP)).abs() < 0.01,
            "expected width reduction of LAUNCHER + LAUNCHER_GAP, got {} vs {}",
            w_with,
            w_without
        );

        let lay = layout(
            Rect::new(0.0, 0.0, 600.0, 44.0),
            w_without,
            Align::End,
            &without_launcher,
            &m,
        );
        assert!(lay.launcher.is_empty());
        let audio = lay.audio.unwrap();
        assert!((audio.cover.left - (lay.pill.left + BAR_PAD)).abs() < 0.01);
        assert_eq!(lay.hit(&m, lay.pill.left + 1.0, lay.pill.center_y()), None);
    }

    #[test]
    fn controls_and_off_slot_modes_lay_out_cleanly() {
        let m = metrics();
        let l = limits();
        let controls_content = Content {
            show_lyrics: false,
            show_controls: true,
            ..content(true)
        };
        let controls_w = bar_width(&controls_content, &l, &m, 0.0, false);
        let controls_lay = layout(
            Rect::new(0.0, 0.0, 600.0, 44.0),
            controls_w,
            Align::End,
            &controls_content,
            &m,
        );
        let ctrl_rects = controls_lay.controls(&m).expect("controls present");
        assert!((controls_lay.audio.unwrap().slot.width() - controls_width(&m)).abs() < 0.01);
        assert!((ctrl_rects.previous.width() - BUTTON).abs() < 0.01);
        assert!((ctrl_rects.toggle.width() - BUTTON_PRIMARY).abs() < 0.01);

        let off_content = Content {
            show_lyrics: false,
            show_controls: false,
            ..content(true)
        };
        let off_w = bar_width(&off_content, &l, &m, 140.0, true);
        let off_lay = layout(
            Rect::new(0.0, 0.0, 600.0, 44.0),
            off_w,
            Align::End,
            &off_content,
            &m,
        );
        let off_audio = off_lay.audio.unwrap();
        assert_eq!(off_audio.slot.width(), 0.0);
        assert!(off_lay.controls(&m).is_none());
        assert!(
            (off_audio.spectrum.left - (off_audio.cover.right + AUDIO_GAP)).abs() < 0.01,
            "off mode places spectrum one AUDIO_GAP after cover"
        );
    }

    #[test]
    fn airpods_badge_aligns_beside_launcher_and_hit_tests() {
        let m = metrics();
        let l = limits();
        let c = Content {
            show_airpods: true,
            airpods_slots: [
                Some(AirPodsSlotKind::Left),
                Some(AirPodsSlotKind::Right),
                Some(AirPodsSlotKind::Case),
            ],
            ..content_trailing(true)
        };
        let w = bar_width(&c, &l, &m, 100.0, false);
        let lay = layout(Rect::new(0.0, 0.0, 600.0, 44.0), w, Align::End, &c, &m);
        let ap = lay.airpods.expect("airpods badge laid out");
        assert!((ap.bounds.height() - m.element_height()).abs() < 0.01);
        assert!((ap.bounds.width() - airpods_width_for(&m, 3)).abs() < 0.01);
        let u0 = ap.units[0].expect("left unit laid out");
        let u1 = ap.units[1].expect("right unit laid out");
        let u2 = ap.units[2].expect("case unit laid out");
        assert_eq!(u0.kind, AirPodsSlotKind::Left);
        assert_eq!(u1.kind, AirPodsSlotKind::Right);
        assert_eq!(u2.kind, AirPodsSlotKind::Case);
        assert!(u0.ring.right < u1.ring.left && u1.ring.right < u2.ring.left);
        assert!(u0.icon.width() < u0.ring.width());
        assert!(ap.bounds.right <= lay.launcher.left - m.gap() + 0.01);
        let audio = lay.audio.expect("audio laid out");
        assert!(audio.cover.right <= ap.bounds.left - m.gap() + 0.01);
        assert_eq!(
            lay.hit(&m, ap.bounds.center_x(), ap.bounds.center_y()),
            Some(Hit::AirPods)
        );
    }

    #[test]
    fn adaptive_scale_matches_tray_icon_and_adapts_to_taskbar_height() {
        // 125% DPI (120) with Windows SM_CXSMICON=20 and 48px taskbar -> ~22.4px cover
        // (80% of the prior ~28px baseline).
        let m_125 = Metrics::adaptive(120, Some(20.0), Some(48), 1.0);
        assert!(
            m_125.cover() >= 21.8 && m_125.cover() <= 23.0,
            "got cover {}px",
            m_125.cover()
        );

        // 150% DPI (144) with SM_CXSMICON=24 and 72px taskbar -> ~26.88px cover.
        let m_150 = Metrics::adaptive(144, Some(24.0), Some(72), 1.0);
        assert!(
            (m_150.cover() - 26.88).abs() < 0.25,
            "got cover {}px",
            m_150.cover()
        );

        // Enlarged 96 DPI taskbar (72px tall) scales cover up to ~25.9px.
        let m_tall = Metrics::adaptive(96, Some(16.0), Some(72), 1.0);
        assert!(m_tall.cover() >= 25.0, "got cover {}px", m_tall.cover());

        // Compact 26px taskbar clamps gracefully without clipping.
        let m_compact = Metrics::adaptive(96, Some(16.0), Some(26), 1.0);
        assert!(m_compact.cover() <= 20.0);
    }

    #[test]
    fn scaled_limits_preserve_character_budget_across_scales() {
        let cfg = beautify_core::Config::default();
        let m_100 = Metrics::new(96);
        let m_150 = Metrics::new(144);
        let l_100 = Limits::scaled(&cfg, &m_100);
        let l_150 = Limits::scaled(&cfg, &m_150);

        assert!((l_100.lyric_max - cfg.widget.lyric_max_width as f32).abs() < 0.01);
        assert!((l_150.lyric_max - cfg.widget.lyric_max_width as f32 * 1.5).abs() < 0.01);
        assert!((l_150.audio_max - cfg.widget.audio_max_width as f32 * 1.5).abs() < 0.01);

        let mut wide = cfg;
        wide.widget.lyric_max_width = 560;
        let l_wide = Limits::scaled(&wide, &m_150);
        assert!((l_wide.lyric_max - 560.0 * 1.5).abs() < 0.01);
        assert!(
            l_wide.audio_max >= l_wide.lyric_max + m_150.cover() + m_150.audio_gap() * 2.0,
            "raising lyric_max_width must expand audio_max cleanly"
        );
    }

    #[test]
    fn taskbar_and_screen_top_gaps_scale_with_dpi() {
        assert!(taskbar_left_gap(8, 96) >= 20);
        assert!(taskbar_left_gap(8, 144) > taskbar_left_gap(8, 96));
        assert!(taskbar_right_gap(8, 96) >= 12);
        assert!(screen_top_gap(96) >= 8);
    }
}
