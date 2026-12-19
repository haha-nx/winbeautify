//! The widget bar's window and message pump.
//!
//! Runs on its own thread, like the taskbar and clipboard modules, because
//! mouse handling and window ownership need a thread that pumps messages. The
//! host never has to care.
//!
//! The window is created once at its widest possible size and never resized:
//! only the *pill inside it* animates. That is possible because a layered
//! window hit-tests by alpha, so the transparent margin around the pill passes
//! clicks straight through to the taskbar. Parking a wider window over the
//! taskbar therefore costs nothing and removes every resize/animation race.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use beautify_core::config::AnchorAlign;
use beautify_core::geometry::Rect;
use beautify_taskbar::shell;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, GetSystemMetricsForDpi, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    GetWindow, GetWindowLongW, KillTimer, LoadCursorW, PostMessageW, PostQuitMessage,
    RegisterClassExW, RegisterWindowMessageW, SetCursor, SetTimer, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, TranslateMessage, CHILDID_SELF, EVENT_OBJECT_LOCATIONCHANGE,
    EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, GWL_EXSTYLE,
    GWLP_HWNDPARENT, GW_HWNDPREV, HTCLIENT, HWND_TOP, HWND_TOPMOST, IDC_ARROW, IDC_HAND, MSG,
    OBJID_WINDOW, SM_CXSMICON, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SW_HIDE,
    SW_SHOWNOACTIVATE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_CLOSE,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_SETCURSOR,
    WM_SETTINGCHANGE, WM_TIMER, WNDCLASSEXW, WINDOW_EX_STYLE, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::MA_NOACTIVATE;

use crate::layout::{self, Align, Hit, Metrics, Transport, WIDTH_EPSILON};
use crate::paint::Painter;
use crate::state::WidgetState;
use crate::surface::LayeredSurface;
use crate::{Shared, TransportAction, WidgetAction};

/// Posted by the host when the displayed state changed.
pub const WM_APP_DIRTY: u32 = WM_APP + 41;
/// Posted by the host to tear the pump down.
pub const WM_APP_SHUTDOWN: u32 = WM_APP + 42;
/// Posted immediately from our foreground/minimize hook for instant fullscreen auto-hide.
pub(crate) const WM_APP_FOREGROUND: u32 = WM_APP + 43;
/// Posted by the shared host `WindowEventHub` when the foreground window moves/resizes.
pub(crate) const WM_APP_LOCATION_CHANGE: u32 = WM_APP + 44;

/// `WM_MOUSELEAVE` from `winuser.h`. Declared here because `windows-rs` files it
/// under the controls module, which this crate otherwise has no use for.
pub(crate) const WM_MOUSELEAVE: u32 = 0x02A3;

const WINDOW_CLASS: PCWSTR = w!("WinBeautify.Widget");
/// Animation tick while the bar's width is settling.
const TIMER_ANIMATE: usize = 1;
/// Safety net for taskbar moves we receive no event for.
const TIMER_SAFETY: usize = 2;
/// Coalesce foreground window resize/location events before checking fullscreen.
const TIMER_FULLSCREEN: usize = 3;
/// Drop offscreen DIB/WIC buffers once the taskbar widget stays hidden.
const TIMER_IDLE_RELEASE: usize = 4;
const ANIMATE_MS: u32 = 16;
const SAFETY_MS: u32 = 1500;
const FULLSCREEN_DEBOUNCE_MS: u32 = 80;
const IDLE_RELEASE_DELAY_MS: u32 = 3000;
/// How much of the width transition is still left after `animation_ms`.
/// Used to derive the per-tick easing from the configured duration.
const ANIMATE_REMAINDER: f32 = 0.05;
const ANIMATE_FALLBACK_EASING: f32 = 0.28;
const SPECTRUM_SETTLE_EPS: f32 = 0.003;

/// Per-frame 60fps spectrum interpolation state so bars attack crisply and glide down.
pub(crate) struct SpectrumMotion {
    bars: Vec<f32>,
}

impl SpectrumMotion {
    pub(crate) fn new() -> Self {
        Self {
            bars: vec![0.0; crate::layout::SPECTRUM_BARS],
        }
    }

    pub(crate) fn bars(&self) -> &[f32] {
        &self.bars
    }

    pub(crate) fn needs_step(&self, target: &[f32]) -> bool {
        if self.bars.len() != target.len() {
            return true;
        }
        self.bars
            .iter()
            .zip(target.iter())
            .any(|(cur, dst)| (dst.clamp(0.0, 1.0) - cur).abs() > SPECTRUM_SETTLE_EPS)
    }

    pub(crate) fn step(&mut self, target: &[f32]) -> bool {
        if self.bars.len() != target.len() {
            self.bars.resize(target.len(), 0.0);
        }
        let mut active = false;
        for (cur, &dst) in self.bars.iter_mut().zip(target.iter()) {
            let dst = dst.clamp(0.0, 1.0);
            let delta = dst - *cur;
            if delta.abs() <= SPECTRUM_SETTLE_EPS {
                *cur = dst;
            } else {
                let factor = if delta > 0.0 { 0.58 } else { 0.24 };
                *cur += delta * factor;
                if (dst - *cur).abs() <= SPECTRUM_SETTLE_EPS {
                    *cur = dst;
                } else {
                    active = true;
                }
            }
        }
        active
    }
}
/// Where the window should be for the current taskbar and configuration.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Geometry {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    align: Align,
    dpi: u32,
    bar_height: Option<i32>,
}

impl Geometry {
    /// The window rectangle in **window-local** coordinates.
    ///
    /// `layout()` works in the same space the renderer draws in — origin at the
    /// window's top-left — while `x`/`y` are screen coordinates used only for
    /// `UpdateLayeredWindow`. Feeding screen coordinates to `layout()` makes
    /// every hit test compare a local point against a screen-space pill, which
    /// silently breaks hover, clicks and the flyout anchor all at once.
    fn window(&self) -> layout::Rect {
        layout::Rect::new(0.0, 0.0, self.width as f32, self.height as f32)
    }

}

fn alignment(axis: AnchorAlign) -> Align {
    match axis {
        AnchorAlign::Start => Align::Start,
        AnchorAlign::Center => Align::Center,
        AnchorAlign::End => Align::End,
    }
}

pub(crate) fn tray_icon_px(dpi: u32) -> f32 {
    let raw = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi.max(96)) };
    if raw > 0 {
        raw as f32
    } else {
        (layout::BASE_TRAY_ICON_PX * (dpi.max(96) as f32 / 96.0)).round()
    }
}

fn metrics_for(state: &WidgetState, dpi: u32, taskbar_height: Option<i32>) -> Metrics {
    Metrics::adaptive(
        dpi,
        Some(tray_icon_px(dpi)),
        taskbar_height,
        state.config.widget.scale,
    )
}

/// Resolve the window rectangle from the configuration and the live taskbar.
fn compute_geometry(state: &WidgetState) -> Option<Geometry> {
    let cfg = &state.config;
    let taskbar = shell::primary_taskbar()?;
    let bar = shell::window_rect(taskbar)?;
    let dpi = unsafe { GetDpiForWindow(taskbar) }.max(96);
    let taskbar_h = bar.height().max(1);
    let metrics = metrics_for(
        state,
        dpi,
        cfg.widget.anchor.is_taskbar().then_some(taskbar_h),
    );
    let inset = metrics.inset();
    let margin = cfg.widget.margin;
    let offset_x = cfg.widget.offset_x;
    let offset_y = cfg.widget.offset_y;

    let content = state.content();
    let limits = state.limits(&metrics);
    let widest = layout::max_bar_width(&content, &limits, &metrics);
    let width = (widest + 2.0 * inset).ceil().max(1.0) as u32;
    let (horizontal, _) = cfg.widget.anchor.alignment();
    let align = alignment(horizontal);

    let left_gap = layout::taskbar_left_gap(margin, dpi);
    let right_gap = layout::taskbar_right_gap(margin, dpi);
    let usable_left = bar.left + left_gap;
    // The notification area is the real right-hand boundary, not the
    // taskbar's own edge: the bar must not sit under the clock.
    let usable_right = shell::tray_rect()
        .map(|t| t.left - right_gap)
        .filter(|right| *right > bar.left)
        .unwrap_or(bar.right - right_gap);

    let anchor_x = match align {
        Align::Start => usable_left,
        Align::Center => usable_left + (usable_right - usable_left) / 2,
        Align::End => usable_right,
    };

    let bar_h = bar.height().max(1);
    let min_h = (metrics.element_height() + 2.0 * metrics.pad() + 2.0 * metrics.inset())
        .ceil()
        .max(1.0) as i32;
    let height = bar_h.max(min_h);
    let y = (bar.top + bar.bottom) / 2 - height / 2 + offset_y;

    Some(Geometry {
        x: window_origin(anchor_x, width as i32, inset, align) + offset_x,
        y,
        width,
        height: height as u32,
        align,
        dpi,
        bar_height: Some(taskbar_h),
    })
}

/// Per-tick easing that covers `animation_ms` worth of travel in ~95%.
///
/// The animation runs off a 16 ms timer rather than a real clock, so the
/// configured duration has to be converted into a per-tick factor.
pub(crate) fn easing_for(animation_ms: u32) -> f32 {
    let duration = animation_ms.max(1) as f32;
    let ticks = (duration / ANIMATE_MS as f32).max(1.0);
    let easing = 1.0 - ANIMATE_REMAINDER.powf(1.0 / ticks);
    easing.clamp(0.02, 0.9)
}

/// Window origin that puts the pill's anchor edge at `anchor_x`.
fn window_origin(anchor_x: i32, width: i32, inset: f32, align: Align) -> i32 {
    let inset = inset.round() as i32;
    match align {
        Align::Start => anchor_x - inset,
        Align::Center => anchor_x - width / 2,
        Align::End => anchor_x + inset - width,
    }
}

/// Is the taskbar ahead of `hwnd` in the z-order?
///
/// Walked up from our own window: the walk ends the moment the taskbar turns up
/// (it is in front of us) or when nothing is left in front (it is behind us).
/// Everything in front of a topmost window is topmost too, so the walk is a
/// handful of steps long.
fn taskbar_is_in_front(hwnd: HWND, taskbar: HWND) -> bool {
    let mut current = hwnd;
    for _ in 0..64 {
        let Ok(previous) = (unsafe { GetWindow(current, GW_HWNDPREV) }) else {
            return false;
        };
        if previous.is_invalid() {
            return false;
        }
        if previous == taskbar {
            return true;
        }
        current = previous;
    }
    false
}

fn is_topmost(hwnd: HWND) -> bool {
    let style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) };
    (style & WS_EX_TOPMOST.0 as i32) != 0
}

/// What a frame actually contains: how many pixels have any alpha, the
/// strongest alpha, and the box the ink is in.
///
/// The one reading that separates "the bar is drawn" from "the bar is a
/// transparent window nobody can see".
#[derive(Debug, Clone, Copy)]
struct Ink {
    inked: usize,
    peak: u8,
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
}

fn frame_ink(pixels: &[u8], stride: usize) -> Ink {
    let stride = stride.max(4);
    let mut ink = Ink {
        inked: 0,
        peak: 0,
        left: usize::MAX,
        top: usize::MAX,
        right: 0,
        bottom: 0,
    };
    for (row, line) in pixels.chunks(stride).enumerate() {
        for (column, pixel) in line.chunks_exact(4).enumerate() {
            if pixel[3] != 0 {
                ink.inked += 1;
                ink.left = ink.left.min(column);
                ink.top = ink.top.min(row);
                ink.right = ink.right.max(column);
                ink.bottom = ink.bottom.max(row);
            }
            ink.peak = ink.peak.max(pixel[3]);
        }
    }
    if ink.inked == 0 {
        ink.left = 0;
        ink.top = 0;
    }
    ink
}

fn should_freeze_hover(hover: Option<Hit>, content: &layout::Content) -> bool {
    hover.is_some_and(Hit::is_audio) && content.show_lyrics && !content.show_controls
}

pub(crate) fn snap_bar_width(bar_width: f32, target_width: f32) -> f32 {
    if bar_width <= 0.0 || (target_width - bar_width).abs() <= WIDTH_EPSILON {
        target_width
    } else {
        bar_width
    }
}

/// Everything the pump thread owns.
struct Pump {
    hwnd: HWND,
    shared: Arc<Shared>,
    surface: Option<LayeredSurface>,
    geometry: Option<Geometry>,
    /// Animating bar width, in physical pixels.
    bar_width: f32,
    /// Width the bar is animating towards.
    target_width: f32,
    animating: bool,
    tracking_leave: bool,
    painter: Painter,
    /// `(line, scale, width)`. DirectWrite layout is the expensive part of a
    /// frame, and the line only changes when the track, lyric, or zoom changes.
    line_cache: Option<(String, f32, f32)>,
    lyric_width: f32,
    /// Per-tick easing of the width transition, derived from `animation_ms`.
    easing: f32,
    /// Rendered 60fps interpolated heights and latest audio targets.
    spectrum_motion: SpectrumMotion,
    target_spectrum: Vec<f32>,
    /// Set once the bar has said it has nothing to draw on, so it says it once.
    blank_reported: bool,
    /// Hidden while a fullscreen app/video runs (all modes) or an empty standby island.
    hidden: bool,
    /// Whether `GWLP_HWNDPARENT` currently binds the widget window to `Shell_TrayWnd`.
    owned_by_taskbar: bool,
}

impl Pump {
    /// Hide on foreground fullscreen apps/videos or when no content belongs on the taskbar bar
    /// (for instance when media moved to Dynamic Island while Todo and Clipboard are off).
    fn sync_visibility(&mut self, state: &WidgetState) -> bool {
        let monitor = shell::primary_taskbar().and_then(shell::monitor_rect_of);
        let fullscreen = monitor.is_some_and(shell::is_fullscreen_foreground);
        let content = state.content();
        let empty_bar = !content.show_launcher && !content.audio && !content.show_airpods;
        let should_hide = !state.config.widget.enabled || fullscreen || empty_bar;

        if should_hide {
            if !self.hidden {
                self.hidden = true;
                self.shared.hidden.store(true, Ordering::Release);
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                    SetTimer(
                        Some(self.hwnd),
                        TIMER_IDLE_RELEASE,
                        IDLE_RELEASE_DELAY_MS,
                        None,
                    );
                }
                self.shared.set_rect(None);
                self.set_hover(None);
                if fullscreen {
                    self.shared.dispatch(WidgetAction::HideFlyout);
                }
            }
            return false;
        }

        unsafe { KillTimer(Some(self.hwnd), TIMER_IDLE_RELEASE).ok() };
        if self.hidden {
            self.hidden = false;
            self.shared.hidden.store(false, Ordering::Release);
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        }
        true
    }

    fn release_hidden_surface(&mut self) {
        unsafe { KillTimer(Some(self.hwnd), TIMER_IDLE_RELEASE).ok() };
        if !self.hidden {
            return;
        }
        self.surface = None;
        self.painter.release_frame();
    }

    fn sync_ownership(&mut self, state: &WidgetState) {
        let want_taskbar = state.config.widget.anchor.is_taskbar();
        if want_taskbar && !self.owned_by_taskbar {
            adopt_by_taskbar(self.hwnd);
            self.owned_by_taskbar = true;
        } else if !want_taskbar && self.owned_by_taskbar {
            unsafe {
                SetWindowLongPtrW(self.hwnd, GWLP_HWNDPARENT, 0);
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
            self.owned_by_taskbar = false;
        }
    }

    /// Recompute geometry, reallocating the surface if the window changed size.
    /// Returns true when the window moved.
    fn sync_geometry(&mut self) -> bool {
        let state = self.shared.snapshot();
        if !self.sync_visibility(&state) {
            return false;
        }
        self.sync_ownership(&state);
        let Some(geometry) = compute_geometry(&state) else {
            // No shell yet (Explorer restarting): hide rather than draw wrong.
            self.surface = None;
            self.shared.set_rect(None);
            return false;
        };

        let size_changed = self
            .geometry
            .map(|g| (g.width, g.height) != (geometry.width, geometry.height))
            .unwrap_or(true);
        let had_surface = self.surface.is_some();
        let moved = self.geometry != Some(geometry);
        self.geometry = Some(geometry);

        if size_changed || !had_surface {
            match unsafe {
                LayeredSurface::new(self.hwnd, geometry.width as i32, geometry.height as i32)
            } {
                Ok(surface) => {
                    self.surface = Some(surface);
                    let _ = unsafe { ShowWindow(self.hwnd, SW_SHOWNOACTIVATE) };
                }
                Err(e) => {
                    tracing::error!("could not create the widget surface: {e}");
                    self.surface = None;
                    return false;
                }
            }
        }

        // Recomputed every time: a config change can widen the bar without the
        // window itself moving. While the pointer hovers the audio component
        // the width is held where the pointer found it — the lyric advancing
        // mid-hover must not slide the transport controls out from under a
        // pointer on its way to one of them — except that it may grow, once,
        // to the minimum the controls need: a bar that hugged a short lyric
        // down to one character is narrower than the buttons, and hovering is
        // what asks to see them. On the way out (see WM_MOUSELEAVE) the bar
        // re-adapts to the text.
        let metrics = metrics_for(&state, geometry.dpi, geometry.bar_height);
        let content = self.painter.resolve_content(&state, &metrics);
        let limits = state.limits(&metrics);
        if state.lyric_width_preview && content.show_lyrics {
            self.target_width =
                layout::bar_width(&content, &limits, &metrics, limits.lyric_max, false);
        } else if !should_freeze_hover(state.hover, &content) {
            let lyric = self.measure_lyric(&state, &metrics);
            self.target_width = layout::bar_width(&content, &limits, &metrics, lyric, false);
        } else {
            // Frozen measurement: hovering the audio component displays the
            // transport controls, so advancing lyrics must not slide them out
            // from under the pointer.
            let reserved = layout::bar_width(&content, &limits, &metrics, self.lyric_width, true);
            self.target_width = self.target_width.max(reserved);
        }
        self.easing = easing_for(state.config.widget.animation_ms);
        self.target_spectrum = state.spectrum_bars();
        if state.lyric_width_preview {
            self.bar_width = self.target_width;
        } else {
            self.bar_width = snap_bar_width(self.bar_width, self.target_width);
        }
        // Publish the *pill* rect rather than the window rect: the flyout
        // anchors to the visible bar, and the window carries a transparent
        // margin that would offset it.
        let pill = self
            .layout_for(&state)
            .map(|l| l.pill)
            .unwrap_or(layout::Rect::ZERO);
        self.shared.set_rect(Some(Rect::new(
            geometry.x + pill.left.round() as i32,
            geometry.y + pill.top.round() as i32,
            geometry.x + pill.right.round() as i32,
            geometry.y + pill.bottom.round() as i32,
        )));
        moved || !had_surface
    }

    /// The layout for the current frame, shared by drawing and hit-testing so
    /// they can never disagree.
    fn layout_for(&self, state: &WidgetState) -> Option<layout::Layout> {
        let geometry = self.geometry?;
        let metrics = metrics_for(state, geometry.dpi, geometry.bar_height);
        let content = self.painter.resolve_content(state, &metrics);
        Some(layout::layout(
            geometry.window(),
            self.bar_width,
            geometry.align,
            &content,
            &metrics,
        ))
    }

    fn draw(&mut self) {
        if self.hidden {
            return;
        }
        // Neither can be faked: without geometry there is no place to draw, and
        // without a surface there is nothing to draw on.
        let (Some(geometry), Some(surface)) = (self.geometry, self.surface.as_mut()) else {
            self.report_blank();
            return;
        };
        self.blank_reported = false;
        let state = self.shared.snapshot();

        // How much of the frame is actually opaque. A layer of transparent
        // pixels is a bar that is not on the screen, and nothing else in the
        // process can tell that apart from a bar that is perfectly fine.
        let debug_ink = tracing::enabled!(tracing::Level::DEBUG);
        let mut ink = Ink {
            inked: 0,
            peak: 0,
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let metrics = metrics_for(&state, geometry.dpi, geometry.bar_height);
        let result = self.painter.render_frame(
            &state,
            self.spectrum_motion.bars(),
            (geometry.width, geometry.height),
            &metrics,
            self.bar_width,
            self.target_width,
            geometry.align,
            state.hover,
            |pixels, stride| {
                if debug_ink {
                    ink = frame_ink(pixels, stride);
                }
                surface.present(pixels, stride, geometry.x, geometry.y)
            },
        );
        if debug_ink {
            tracing::debug!(
                bar_width = self.bar_width,
                target_width = self.target_width,
                frame = ?(geometry.width, geometry.height),
                audio = state.content().audio,
                opacity = state.config.widget.opacity,
                ?ink,
                "widget frame"
            );
        }
        if let Err(e) = result {
            tracing::warn!("widget frame failed: {e}");
        }
    }

    /// Put the bar back where it belongs: directly above the taskbar.
    ///
    /// # Why this is needed
    ///
    /// The shell re-raises `Shell_TrayWnd` whenever the taskbar's appearance
    /// changes, and one of those moments is a full-screen window appearing —
    /// including our own capture overlay, because the taskbar module reacts to
    /// that. Owning the taskbar is supposed to keep us in front of it, and on
    /// this build it does not: the bar ends up *behind* the taskbar, still
    /// drawing, still presenting, still `IsWindowVisible`, and completely
    /// invisible. That is the bug that could not be found by looking at the
    /// pixels: every frame succeeds and the screen does not change.
    ///
    /// # Why it is placed *above the taskbar* rather than on top of everything
    ///
    /// `HWND_TOPMOST` would put the bar at the top of the topmost band — over a
    /// full-screen capture overlay, over a pinned image, over anything else the
    /// user has deliberately put in front. What the bar is entitled to is the
    /// place immediately in front of its owner, so that is what it takes.
    fn assert_above_taskbar(&mut self) -> bool {
        if self.hidden {
            return false;
        }
        if !self.owned_by_taskbar {
            if !is_topmost(self.hwnd) {
                unsafe {
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
                return true;
            }
            return false;
        }
        let Some(taskbar) = shell::primary_taskbar() else {
            return false;
        };
        if !taskbar_is_in_front(self.hwnd, taskbar) {
            return false;
        }
        let above = unsafe { GetWindow(taskbar, GW_HWNDPREV) }.unwrap_or_default();
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_HWNDPARENT, taskbar.0 as isize);
            let after = if !above.is_invalid() && is_topmost(above) {
                above
            } else {
                HWND_TOP
            };
            let result = SetWindowPos(
                self.hwnd,
                Some(after),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
            tracing::debug!(
                taskbar = %shell::class_name(taskbar),
                above = %shell::class_name(above),
                after = ?result,
                "the widget bar was behind the taskbar; put it back in front of it"
            );
        }
        true
    }

    /// Say once that the bar has nowhere to draw.
    ///
    /// From the outside this is indistinguishable from "the bar is fine but
    /// invisible": no window error, no paint error, no pixels. One line per
    /// outage, and the flag keeps a bar that stays broken from filling the log
    /// at the safety timer's rate.
    fn report_blank(&mut self) {
        if self.blank_reported {
            return;
        }
        self.blank_reported = true;
        tracing::warn!(
            has_geometry = self.geometry.is_some(),
            has_surface = self.surface.is_some(),
            bar_width = self.bar_width,
            target_width = self.target_width,
            "the widget bar has nothing to draw on"
        );
    }

    /// Step the width and spectrum animations; returns true while either is still running.
    fn animate(&mut self) -> bool {
        let delta = self.target_width - self.bar_width;
        let width_running = if delta.abs() <= WIDTH_EPSILON {
            let settled = self.bar_width != self.target_width;
            self.bar_width = self.target_width;
            settled
        } else {
            self.bar_width += delta * self.easing;
            true
        };
        let spectrum_running = self.spectrum_motion.step(&self.target_spectrum);
        width_running || spectrum_running
    }

    /// Width the bar should hug, re-measuring only when the lines changed.
    ///
    /// Pixel width of the single display line, measured once per line change.
    fn measure_lyric(&mut self, state: &WidgetState, metrics: &Metrics) -> f32 {
        let lines = state.display_lines();
        // A separator that cannot appear in either line keeps two-line keys
        // distinct from any single-line one.
        let key = lines
            .iter()
            .map(|(line, _)| line.as_str())
            .collect::<Vec<_>>()
            .join("\u{1}");
        if let Some((cached, cached_scale, width)) = self.line_cache.as_ref() {
            if cached == &key && (cached_scale - metrics.scale).abs() < f32::EPSILON {
                self.lyric_width = *width;
                return *width;
            }
        }
        let texts: Vec<&str> = lines.iter().map(|(line, _)| line.as_str()).collect();
        let width = self.painter.measure_display(&texts, metrics.scale);
        self.line_cache = Some((key, metrics.scale, width));
        self.lyric_width = width;
        width
    }

    /// Update the hovered element. Returns true when it changed.
    fn set_hover(&mut self, hover: Option<Hit>) -> bool {
        let mut state = self.shared.state.write();
        if state.hover == hover {
            return false;
        }
        state.hover = hover;
        true
    }

    /// Hit-test a point in window-local coordinates.
    fn hit_test(&self, x: f32, y: f32, state: &WidgetState) -> Option<Hit> {
        let geometry = self.geometry?;
        let metrics = metrics_for(state, geometry.dpi, geometry.bar_height);
        self.layout_for(state).and_then(|l| l.hit(&metrics, x, y))
    }

    /// Start the animation timer if either the width or spectrum has somewhere to go.
    fn kick_animation(&mut self) -> bool {
        let needs_width = (self.target_width - self.bar_width).abs() > WIDTH_EPSILON;
        let needs_spec = self.spectrum_motion.needs_step(&self.target_spectrum);
        if !needs_width && !needs_spec {
            return false;
        }
        if !self.animating {
            self.animating = true;
            unsafe { SetTimer(Some(self.hwnd), TIMER_ANIMATE, ANIMATE_MS, None) };
        }
        true
    }
}

/// Run the pump until the host asks it to stop. Blocks the calling thread.
pub fn run(shared: Arc<Shared>) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let instance = unsafe { GetModuleHandleW(None)? };
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: instance.into(),
        // A window that never names a cursor does not get one: the pointer keeps
        // whatever it was showing when it arrived, which on this machine is the
        // busy ring the shell leaves behind while the desktop is busy. Hovering
        // the bar is enough to be stuck with it.
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        lpszClassName: WINDOW_CLASS,
        ..Default::default()
    };
    unsafe { RegisterClassExW(&class) };

    let style = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(style.0),
            WINDOW_CLASS,
            w!("WinBeautify Widget"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }?;
    let initial_taskbar = shared.snapshot().config.widget.anchor.is_taskbar();
    shared.hwnd.store(hwnd.0 as isize, Ordering::Release);
    WIDGET_HWND.store(hwnd.0 as isize, Ordering::Release);
    if initial_taskbar {
        adopt_by_taskbar(hwnd);
    }

    let painter = match Painter::new() {
        Ok(painter) => painter,
        Err(e) => {
            tracing::error!("Direct2D is unavailable; the widget bar cannot be drawn: {e}");
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            shared.hwnd.store(0, Ordering::Release);
            return Ok(());
        }
    };

    // The pump lives in a thread local so `wndproc` can reach it without the
    // `GWLP_USERDATA` dance; there is exactly one per pumping thread.
    let pump = Pump {
        hwnd,
        shared: Arc::clone(&shared),
        surface: None,
        geometry: None,
        bar_width: 0.0,
        target_width: 0.0,
        animating: false,
        tracking_leave: false,
        painter,
        line_cache: None,
        lyric_width: 0.0,
        easing: ANIMATE_FALLBACK_EASING,
        spectrum_motion: SpectrumMotion::new(),
        target_spectrum: vec![0.0; crate::layout::SPECTRUM_BARS],
        blank_reported: false,
        hidden: false,
        owned_by_taskbar: initial_taskbar,
    };
    PUMP.with(|slot| *slot.borrow_mut() = Some(pump));

    with_pump(|pump| {
        pump.sync_geometry();
        pump.draw();
    });

    let mut hooks: Vec<HWINEVENTHOOK> = Vec::new();
    if !shared.external_window_events.load(Ordering::Acquire) {
        let fg_hook = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if !fg_hook.is_invalid() {
            hooks.push(fg_hook);
        }
        let min_hook = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_MINIMIZESTART,
                EVENT_SYSTEM_MINIMIZEEND,
                None,
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if !min_hook.is_invalid() {
            hooks.push(min_hook);
        }
        let loc_hook = unsafe {
            SetWinEventHook(
                EVENT_OBJECT_LOCATIONCHANGE,
                EVENT_OBJECT_LOCATIONCHANGE,
                None,
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if !loc_hook.is_invalid() {
            hooks.push(loc_hook);
        }
    }

    unsafe {
        let msg = RegisterWindowMessageW(w!("TaskbarCreated"));
        TASKBAR_CREATED_MSG.store(msg, Ordering::Release);
        SetTimer(Some(hwnd), TIMER_SAFETY, SAFETY_MS, None);
    }

    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    for hook in hooks {
        unsafe {
            let _ = UnhookWinEvent(hook);
        }
    }
    unsafe {
        KillTimer(Some(hwnd), TIMER_ANIMATE).ok();
        KillTimer(Some(hwnd), TIMER_SAFETY).ok();
        KillTimer(Some(hwnd), TIMER_FULLSCREEN).ok();
        KillTimer(Some(hwnd), TIMER_IDLE_RELEASE).ok();
    }
    // Release the surface before the window goes away.
    PUMP.with(|slot| {
        if let Some(pump) = slot.borrow_mut().as_mut() {
            pump.surface = None;
        }
    });
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    shared.hwnd.store(0, Ordering::Release);
    WIDGET_HWND.store(0, Ordering::Release);
    shared.set_rect(None);
    PUMP.with(|slot| *slot.borrow_mut() = None);
    tracing::debug!("widget pump stopped");
    Ok(())
}

/// Make the widget an *owned* window of the taskbar.
///
/// Two topmost windows are ordered by whoever raised last, and the shell
/// re-raises `Shell_TrayWnd` whenever it repaints. An owned window is
/// structurally kept above its owner, which is exactly the relationship a
/// taskbar overlay needs and costs nothing to maintain.
fn adopt_by_taskbar(hwnd: HWND) {
    let Some(taskbar) = shell::primary_taskbar() else {
        return;
    };
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, taskbar.0 as isize);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

thread_local! {
    static PUMP: std::cell::RefCell<Option<Pump>> = const { std::cell::RefCell::new(None) };
}

static TASKBAR_CREATED_MSG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static WIDGET_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Borrow the thread-local pump safely, ignoring synchronous Win32 re-entry
/// (e.g. `WM_WINDOWPOSCHANGED` / `WM_ACTIVATE` sent inside `ShowWindow`).
fn with_pump<R>(f: impl FnOnce(&mut Pump) -> R) -> Option<R> {
    PUMP.with(|slot| {
        let mut guard = slot.try_borrow_mut().ok()?;
        let pump = guard.as_mut()?;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(pump))) {
            Ok(result) => Some(result),
            Err(_) => {
                tracing::error!("widget bar pump panicked while handling window message");
                None
            }
        }
    })
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    event_hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 {
        return;
    }
    let raw = WIDGET_HWND.load(Ordering::Acquire);
    if raw == 0 {
        return;
    }
    let widget_hwnd = HWND(raw as *mut core::ffi::c_void);
    if event == EVENT_OBJECT_LOCATIONCHANGE && event_hwnd != shell::foreground_window() {
        return;
    }
    let immediate = event == EVENT_SYSTEM_FOREGROUND
        || event == EVENT_SYSTEM_MINIMIZESTART
        || event == EVENT_SYSTEM_MINIMIZEEND;
    if immediate {
        unsafe {
            KillTimer(Some(widget_hwnd), TIMER_FULLSCREEN).ok();
            let _ = PostMessageW(Some(widget_hwnd), WM_APP_FOREGROUND, WPARAM(0), LPARAM(0));
        }
    } else {
        unsafe {
            SetTimer(
                Some(widget_hwnd),
                TIMER_FULLSCREEN,
                FULLSCREEN_DEBOUNCE_MS,
                None,
            );
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => {
            match wparam.0 {
                TIMER_ANIMATE => {
                    let running = with_pump(|pump| pump.animate()).unwrap_or(false);
                    if running {
                        with_pump(|pump| pump.draw());
                    } else {
                        // One last frame at the settled width.
                        unsafe { KillTimer(Some(hwnd), TIMER_ANIMATE).ok() };
                        with_pump(|pump| {
                            pump.animating = false;
                            pump.draw();
                        });
                    }
                }
                TIMER_SAFETY => {
                    // Only redraw on idle ticks when geometry changed, visibility changed,
                    // the surface had to be recreated, or the widget had to be re-lifted in Z-order.
                    let changed = with_pump(|pump| {
                        let moved = pump.sync_geometry();
                        let reordered = pump.assert_above_taskbar();
                        moved || reordered
                    })
                    .unwrap_or(false);
                    if changed {
                        with_pump(|pump| pump.draw());
                    }
                }
                TIMER_FULLSCREEN => {
                    unsafe { KillTimer(Some(hwnd), TIMER_FULLSCREEN).ok() };
                    with_pump(|pump| {
                        let was_hidden = pump.hidden;
                        let moved = pump.sync_geometry();
                        let reordered = pump.assert_above_taskbar();
                        if !pump.hidden && (was_hidden || moved || reordered) {
                            pump.draw();
                        }
                    });
                }
                TIMER_IDLE_RELEASE => {
                    with_pump(|pump| pump.release_hidden_surface());
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_APP_LOCATION_CHANGE => {
            unsafe {
                SetTimer(Some(hwnd), TIMER_FULLSCREEN, FULLSCREEN_DEBOUNCE_MS, None);
            }
            LRESULT(0)
        }
        WM_APP_FOREGROUND => {
            unsafe { KillTimer(Some(hwnd), TIMER_FULLSCREEN).ok() };
            with_pump(|pump| {
                let was_hidden = pump.hidden;
                let moved = pump.sync_geometry();
                let reordered = pump.assert_above_taskbar();
                if !pump.hidden && (was_hidden || moved || reordered) {
                    pump.draw();
                }
            });
            LRESULT(0)
        }
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE | WM_DPICHANGED => {
            beautify_taskbar::theme::invalidate_cache();
            with_pump(|pump| {
                pump.sync_geometry();
                pump.assert_above_taskbar();
                pump.draw();
            });
            LRESULT(0)
        }
        WM_APP_DIRTY => {
            with_pump(|pump| {
                pump.sync_geometry();
                pump.assert_above_taskbar();
                let was_animating = pump.animating;
                if pump.kick_animation() {
                    if !was_animating {
                        // Draw the initial attack step immediately so beat transients have zero delay.
                        let still_running = pump.animate();
                        pump.draw();
                        if !still_running {
                            pump.animating = false;
                            unsafe { KillTimer(Some(pump.hwnd), TIMER_ANIMATE).ok() };
                        }
                    }
                } else if !pump.animating {
                    pump.draw();
                }
            });
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;

            let state = with_pump(|pump| pump.shared.snapshot());
            let hit = state
                .as_ref()
                .and_then(|state| with_pump(|pump| pump.hit_test(x, y, state)).flatten());
            let changed = with_pump(|pump| pump.set_hover(hit)).unwrap_or(false);

            let tracking = with_pump(|pump| pump.tracking_leave).unwrap_or(true);
            if !tracking {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                unsafe {
                    let _ = TrackMouseEvent(&mut track);
                }
                with_pump(|pump| pump.tracking_leave = true);
            }
            if changed {
                // Hovering may have to widen the bar (a lyric hugged down to
                // one character is narrower than the transport controls), so
                // the hover-enter path mirrors WM_MOUSELEAVE: recompute the
                // target, animate to it, and draw once if already settled.
                with_pump(|pump| {
                    pump.sync_geometry();
                    pump.kick_animation();
                    if !pump.animating {
                        pump.draw();
                    }
                });
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with_pump(|pump| pump.tracking_leave = false);
            if with_pump(|pump| pump.set_hover(None)).unwrap_or(false) {
                // The pointer is off the bar, so the width is free to follow the
                // lyric again — this is the "and then it adapts" half of "the
                // bar does not move while you are reaching for a control".
                with_pump(|pump| {
                    pump.sync_geometry();
                    pump.kick_animation();
                    if !pump.animating {
                        pump.draw();
                    }
                });
            }
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => {
            // Non-negotiable for a non-activating overlay: the default handler
            // answers MA_ACTIVATE, Windows then finds the window cannot be
            // activated, and the click that triggered it is discarded. Answering
            // MA_NOACTIVATE keeps the click and still refuses the focus.
            LRESULT(MA_NOACTIVATE as isize)
        }
        WM_SETCURSOR => {
            // Only the client area is ours; the frame belongs to Windows.
            if (lparam.0 & 0xFFFF) as u32 != HTCLIENT {
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            }
            // A hand over the things that can be clicked, the arrow elsewhere —
            // the same rule the panel uses.
            let id = if with_pump(|pump| {
                let state = pump.shared.snapshot();
                matches!(
                    state.hover,
                    Some(Hit::Launcher) | Some(Hit::AirPods) | Some(Hit::Transport(_))
                )
            })
            .unwrap_or(false)
            {
                IDC_HAND
            } else {
                IDC_ARROW
            };
            unsafe {
                if let Ok(cursor) = LoadCursorW(None, id) {
                    SetCursor(Some(cursor));
                }
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            // A layered window passes clicks through wherever the pill is
            // transparent, so any click arriving here is on the pill.
            let action = with_pump(|pump| {
                let mut point = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut point);
                }
                let geometry = pump.geometry?;
                let state = pump.shared.snapshot();
                // `GetCursorPos` is in screen coordinates; the layout is local.
                pump.hit_test(
                    (point.x - geometry.x) as f32,
                    (point.y - geometry.y) as f32,
                    &state,
                )
            })
            .flatten();

            tracing::debug!(?action, "widget click");
            let action = match action {
                Some(Hit::Launcher) => WidgetAction::ToggleFlyout,
                Some(Hit::AirPods) => WidgetAction::ToggleAirPodsFlyout,
                Some(Hit::Transport(Transport::Previous)) => {
                    WidgetAction::Transport(TransportAction::Previous)
                }
                Some(Hit::Transport(Transport::Toggle)) => {
                    WidgetAction::Transport(TransportAction::Toggle)
                }
                Some(Hit::Transport(Transport::Next)) => {
                    WidgetAction::Transport(TransportAction::Next)
                }
                // Anywhere else on the bar dismisses an open flyout, matching
                // the "click outside closes it" contract.
                _ => WidgetAction::HideFlyout,
            };
            with_pump(|pump| pump.shared.dispatch(action));
            LRESULT(0)
        }
        0x0205 /* WM_RBUTTONUP */ => {
            let hit_airpods = with_pump(|pump| {
                let mut point = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut point);
                }
                let geometry = pump.geometry?;
                let state = pump.shared.snapshot();
                pump.hit_test(
                    (point.x - geometry.x) as f32,
                    (point.y - geometry.y) as f32,
                    &state,
                )
            })
            .flatten()
                == Some(Hit::AirPods);
            if hit_airpods {
                with_pump(|pump| pump.shared.dispatch(WidgetAction::SwitchAudioToAirPods));
            }
            LRESULT(0)
        }
        WM_APP_SHUTDOWN | WM_CLOSE => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        other => {
            let taskbar_created = TASKBAR_CREATED_MSG.load(Ordering::Acquire);
            if taskbar_created != 0 && other == taskbar_created {
                with_pump(|pump| {
                    pump.sync_geometry();
                    pump.assert_above_taskbar();
                    pump.draw();
                });
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, other, wparam, lparam) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spectrum_motion_attacks_fast_falls_smoothly_and_settles() {
        let mut motion = SpectrumMotion::new();
        let target = vec![0.1, 0.3, 1.0, 0.8, 0.3, 0.1];
        assert!(motion.needs_step(&target));
        assert!(motion.step(&target));
        assert!(
            motion.bars()[2] > 0.5,
            "60fps attack should leap quickly on tick 1, got {}",
            motion.bars()[2]
        );

        let mut ticks = 0;
        while motion.step(&target) {
            ticks += 1;
            assert!(ticks < 120, "attack must converge smoothly");
        }
        assert!(!motion.needs_step(&target));
        assert!((motion.bars()[2] - 1.0).abs() <= 0.005);

        let silence = vec![0.0; 6];
        assert!(motion.step(&silence));
        let after_one_release = motion.bars()[2];
        assert!(
            after_one_release > 0.5 && after_one_release < 0.9,
            "release tick should glide smoothly rather than snap to zero, got {after_one_release}"
        );
        while motion.step(&silence) {
            ticks += 1;
            assert!(ticks < 240, "release must settle cleanly to silence");
        }
        assert!(!motion.needs_step(&silence));
        assert_eq!(motion.bars()[2], 0.0);
    }

    #[test]
    fn launcher_hover_never_freezes_lyrics_and_small_deltas_snap() {
        let lyrics_content = layout::Content {
            show_launcher: true,
            audio: true,
            show_airpods: false,
            airpods_slots: [None; 3],
            show_spectrum: true,
            show_lyrics: true,
            show_controls: false,
            show_badge: false,
            launcher_trailing: false,
        };
        assert!(!should_freeze_hover(None, &lyrics_content));
        assert!(!should_freeze_hover(Some(Hit::Launcher), &lyrics_content));
        assert!(should_freeze_hover(Some(Hit::Slot), &lyrics_content));
        assert!(should_freeze_hover(Some(Hit::Cover), &lyrics_content));

        // Deltas within WIDTH_EPSILON snap straight to target so kick_animation's
        // threshold cannot trap bar_width 0.1..=2.0 px narrower than the text.
        assert_eq!(snap_bar_width(0.0, 180.0), 180.0);
        assert_eq!(snap_bar_width(180.0, 181.5), 181.5);
        assert_eq!(snap_bar_width(180.0, 200.0), 180.0);
    }
}
