//! Win32 message pump for the independent top-center Media Dynamic Island window.

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use beautify_taskbar::shell;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetMessageW, GetSystemMetrics, GetWindowLongW, KillTimer, LoadCursorW, PostMessageW,
    PostQuitMessage, RegisterClassExW, SetCursor, SetForegroundWindow, SetTimer, SetWindowLongW,
    SetWindowPos, SetWindowsHookExW, ShowWindow, TranslateMessage, UnhookWindowsHookEx,
    CHILDID_SELF, EVENT_OBJECT_LOCATIONCHANGE, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, GWL_EXSTYLE, HC_ACTION, HHOOK, HTCLIENT, HWND_TOPMOST, IDC_ARROW,
    IDC_HAND, MA_ACTIVATE, MA_NOACTIVATE, MSG, MSLLHOOKSTRUCT, OBJID_WINDOW, SM_CMONITORS,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SW_HIDE,
    SW_SHOWNOACTIVATE, WA_INACTIVE, WH_MOUSE_LL, WINDOW_EX_STYLE, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_ACTIVATE, WM_APP, WM_CAPTURECHANGED, WM_CLOSE, WM_DISPLAYCHANGE,
    WM_DPICHANGED, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MOUSEACTIVATE,
    WM_MOUSEMOVE, WM_NCLBUTTONDOWN, WM_NCRBUTTONDOWN, WM_RBUTTONDOWN, WM_SETCURSOR,
    WM_SETTINGCHANGE, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

use crate::island::layout::{self, IslandHit};
use crate::island::paint::{IslandDrawParams, IslandDrawSlot, IslandEntrance, IslandPainter};
use crate::layout::{screen_top_gap, Metrics, Transport};
use crate::state::{
    reconcile_island_order, IslandNotice, IslandPresentation, IslandSlotKind, WidgetState,
};
use crate::surface::LayeredSurface;
use crate::window::{easing_for, snap_bar_width, SpectrumMotion, WM_APP_DIRTY, WM_APP_SHUTDOWN};
use crate::{Shared, TransportAction, WidgetAction};
use beautify_core::model::{AgentSnapshot, AgentWorkState, AirPodsSnapshot};

const WINDOW_CLASS: PCWSTR = w!("WinBeautify.Island");
pub(crate) const WM_APP_FOREGROUND: u32 = WM_APP + 51;
pub const WM_APP_OUTSIDE_CLICK: u32 = WM_APP + 52;
pub(crate) const WM_APP_LOCATION_CHANGE: u32 = WM_APP + 53;
const WM_MOUSELEAVE: u32 = 0x02A3;

const TIMER_ANIMATE: usize = 11;
const TIMER_SAFETY: usize = 12;
const TIMER_FULLSCREEN: usize = 13;
const TIMER_TICK: usize = 14;
const TIMER_CURSOR: usize = 16;
const TIMER_AIRPODS: usize = 17;
const TIMER_NOTICE: usize = 18;
const TIMER_SURFACE_SHRINK: usize = 19;
const TIMER_IDLE_RELEASE: usize = 20;
const TIMER_AUTO_COLLAPSE: usize = 21;

const ANIMATE_MS: u32 = 12;
const SAFETY_MS: u32 = 1500;
const FULLSCREEN_DEBOUNCE_MS: u32 = 80;
const PROGRESS_TICK_MS: u32 = 125;
const PULSE_TICK_MS: u32 = 80;
const CURSOR_POLL_MS: u32 = 140;
const AIRPODS_TICK_MS: u32 = 400;
const NOTICE_TICK_MS: u32 = 250;
const SURFACE_SHRINK_DELAY_MS: u32 = 2000;
const IDLE_RELEASE_DELAY_MS: u32 = 3000;
const AUTO_COLLAPSE_DELAY_MS: u32 = 900;
const DT_SECS: f32 = 0.012;

fn should_auto_collapse_on_pointer_leave(
    visible: bool,
    expanded: bool,
    dragging_seek: bool,
    connecting: bool,
    pointer_inside: bool,
) -> bool {
    visible && expanded && !dragging_seek && !connecting && !pointer_inside
}

fn should_auto_expand_headset_popup(needs_manual_connect: bool) -> bool {
    needs_manual_connect
}

fn should_dispatch_airpods_dismiss_on_collapse(
    connecting: bool,
    has_airpods_card: bool,
    lid_open: bool,
    popup_until_ms: u64,
) -> bool {
    !connecting && (has_airpods_card || lid_open || popup_until_ms != 0)
}

#[allow(clippy::too_many_arguments)]
fn should_auto_collapse_on_airpods_end(
    has_airpods: bool,
    expanded: bool,
    airpods_auto_expanded: bool,
    has_media: bool,
    has_agents: bool,
    dragging_seek: bool,
    holding_hover: bool,
    connecting: bool,
) -> bool {
    if has_airpods || !expanded || dragging_seek || holding_hover || connecting {
        return false;
    }
    airpods_auto_expanded || (!has_media && !has_agents)
}

fn step_spring(
    val: &mut f32,
    vel: &mut f32,
    target: f32,
    stiffness: f32,
    damping: f32,
    dt: f32,
) -> bool {
    let force = (target - *val) * stiffness;
    *vel = (*vel + force * dt) * (-damping * dt).exp();
    *val += *vel * dt;
    if (target - *val).abs() <= 0.004 && vel.abs() <= 0.02 {
        *val = target;
        *vel = 0.0;
        false
    } else {
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct IslandGeometry {
    monitor_id: isize,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    dpi: u32,
}

impl IslandGeometry {
    fn window_rect(&self) -> crate::layout::Rect {
        crate::layout::Rect::new(0.0, 0.0, self.width as f32, self.height as f32)
    }
}

fn resolve_display(
    state: &WidgetState,
    pinned_monitor_id: Option<isize>,
) -> Option<shell::DisplayTarget> {
    if state.config.island.follow_cursor_monitor {
        if let Some(id) = pinned_monitor_id {
            if let Some(target) = shell::display_target_by_id(id) {
                return Some(target);
            }
        }
    }
    shell::display_target(state.config.island.follow_cursor_monitor)
}

#[allow(clippy::too_many_arguments)]
fn resolve_island_origin(
    work_left: i32,
    work_top: i32,
    work_width: i32,
    work_height: i32,
    width: u32,
    dpi: u32,
    inset_px: i32,
    pill_height_px: i32,
    offset_x: i32,
    offset_y: i32,
) -> (i32, i32) {
    let half_w = (width as i32) / 2;
    let margin_x = 80.min((work_width / 2).max(0));
    let min_x = work_left + margin_x - half_w;
    let max_x = (work_left + work_width - margin_x - half_w).max(min_x);
    let base_x = work_left + (work_width - width as i32) / 2;
    let x = (base_x + offset_x).clamp(min_x, max_x);

    let min_y = work_top - inset_px;
    let max_y = (work_top + work_height - inset_px - pill_height_px.max(1)).max(min_y);
    let base_y = work_top + screen_top_gap(dpi);
    let y = (base_y + offset_y).clamp(min_y, max_y);
    (x, y)
}

fn compute_geometry(
    state: &WidgetState,
    pinned_monitor_id: Option<isize>,
    expanded_surface: bool,
) -> Option<IslandGeometry> {
    let target = resolve_display(state, pinned_monitor_id)?;
    let metrics = layout::island_metrics(&state.config, target.dpi);
    let (raw_w, height) = if expanded_surface {
        layout::window_size(&state.config, &metrics)
    } else {
        layout::collapsed_window_size(&state.config, &metrics)
    };
    let max_win_w = (target.work.width() - 16).max(200) as u32;
    let width = raw_w.min(max_win_w);
    let inset_px = layout::inset(&metrics).round() as i32;
    let pill_height_px = (layout::PILL_HEIGHT * metrics.scale).round() as i32;
    let (x, y) = resolve_island_origin(
        target.work.left,
        target.work.top,
        target.work.width(),
        target.work.height(),
        width,
        target.dpi,
        inset_px,
        pill_height_px,
        state.config.island.offset_x,
        state.config.island.offset_y,
    );
    Some(IslandGeometry {
        monitor_id: target.monitor_id,
        x,
        y,
        width,
        height,
        dpi: target.dpi,
    })
}

#[derive(Clone)]
struct IslandSlotState {
    kind: IslandSlotKind,
    width: f32,
    target_width: f32,
    /// `0.0` = absorbed into left neighbor, `1.0` = fully separated capsule.
    presence: f32,
    presence_vel: f32,
    exiting: bool,
    retained_agents: Option<Arc<AgentSnapshot>>,
    retained_notice: Option<IslandNotice>,
    retained_headset: Option<Arc<AirPodsSnapshot>>,
}

struct IslandPump {
    hwnd: HWND,
    shared: Arc<Shared>,
    surface: Option<LayeredSurface>,
    painter: IslandPainter,
    geometry: Option<IslandGeometry>,
    /// True while the backing DIB/WIC surface is allocated at full expanded-card height.
    expanded_surface: bool,
    visible: bool,
    expanded: bool,
    card_t: f32,
    card_vel: f32,
    /// Ordered 1..=4 capsule queue; newly active islands ALWAYS append to the far right.
    slots: Vec<IslandSlotState>,
    easing: f32,
    animating: bool,
    tick_interval_ms: u32,
    cursor_timer: bool,
    airpods_timer: bool,
    notice_timer: bool,
    auto_collapse_timer: bool,
    airpods_auto_expanded: bool,
    had_airpods_card: bool,
    notice_hover_expanded: bool,
    notice_detail_lines: usize,
    last_airpods_popup_seq: u64,
    active_monitor_id: Option<isize>,
    pending_monitor: Option<(isize, Instant)>,
    enter_started_at: Option<Instant>,
    started_at: Instant,
    tracking_leave: bool,
    hover: Option<IslandHit>,
    dragging_seek: bool,
    drag_ratio: f32,
    optimistic_seek: Option<(i64, Instant)>,
    spectrum_motion: SpectrumMotion,
    target_spectrum: Vec<f32>,
    pill_cache: Option<(String, f32, f32)>,
}

impl IslandPump {
    fn effective_monitor_pin(&self, state: &WidgetState) -> Option<isize> {
        if !state.config.island.follow_cursor_monitor {
            return None;
        }
        if self.expanded || self.dragging_seek {
            return self
                .geometry
                .map(|g| g.monitor_id)
                .filter(|&id| id != 0)
                .or(self.active_monitor_id);
        }
        self.active_monitor_id.filter(|&id| id != 0)
    }

    fn should_show(state: &WidgetState, pinned_monitor_id: Option<isize>) -> bool {
        if state.island_presentation() == IslandPresentation::Hidden {
            return false;
        }
        if state.config.island.hide_on_fullscreen {
            if let Some(target) = resolve_display(state, pinned_monitor_id) {
                if shell::is_fullscreen_foreground(target.monitor) {
                    return false;
                }
            }
        }
        true
    }

    fn set_noactivate(&self, noactivate: bool) {
        unsafe {
            let cur = GetWindowLongW(self.hwnd, GWL_EXSTYLE);
            let next = if noactivate {
                cur | WS_EX_NOACTIVATE.0 as i32
            } else {
                cur & !(WS_EX_NOACTIVATE.0 as i32)
            };
            if cur != next {
                SetWindowLongW(self.hwnd, GWL_EXSTYLE, next);
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER_FLAG,
                );
            }
        }
    }

    fn replay_entrance(&mut self, state: &WidgetState, dpi: u32) {
        let metrics = layout::island_metrics(&state.config, dpi);
        let seed_w = layout::seed_pill_width(&metrics);
        self.enter_started_at = Some(Instant::now());
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            slot.width = seed_w;
            slot.presence = if idx == 0 { 1.0 } else { 0.0 };
            slot.presence_vel = 0.0;
        }
        self.card_t = 0.0;
        self.card_vel = 0.0;
    }

    fn expand(&mut self) {
        if self.expanded {
            // A manual click promotes auto-expanded AirPods or hover-expanded notice
            // into user-held expanded mode.
            self.airpods_auto_expanded = false;
            if self.notice_hover_expanded {
                self.notice_hover_expanded = false;
                self.set_noactivate(false);
                self.sync_outside_hook();
                unsafe {
                    let _ = SetForegroundWindow(self.hwnd);
                }
            }
            return;
        }
        self.begin_expand(false);
    }

    fn expand_from_notice_hover(&mut self) {
        if self.expanded {
            return;
        }
        self.begin_expand(true);
    }

    fn begin_expand(&mut self, from_hover: bool) {
        if let Some(started) = self.enter_started_at.take() {
            if let Some(g) = self.geometry {
                let state = self.shared.snapshot();
                let metrics = layout::island_metrics(&state.config, g.dpi);
                let ef = layout::entrance_frame(started.elapsed().as_secs_f32(), &metrics);
                let seed_w = layout::seed_pill_width(&metrics);
                for (idx, slot) in self.slots.iter_mut().enumerate() {
                    if idx == 0 {
                        slot.width = layout::lerp(seed_w, slot.target_width, ef.stretch);
                        slot.presence = 1.0;
                    } else {
                        slot.width = slot.target_width;
                        slot.presence = ef.split_reveal;
                    }
                }
            }
        }
        self.expanded = true;
        self.airpods_auto_expanded = false;
        self.notice_hover_expanded = from_hover;
        self.cancel_auto_collapse();
        self.promote_expanded_surface();
        if !from_hover {
            self.set_noactivate(false);
            self.sync_outside_hook();
            unsafe {
                let _ = SetForegroundWindow(self.hwnd);
            }
        }
        self.sync_notice_pause();
        self.sync_progress_timer();
        let state = self.shared.snapshot();
        self.sync_cursor_timer(&state);
        self.sync_airpods_timer(&state);
        self.sync_notice_timer(&state);
        if !self.kick_animation() {
            self.draw();
        }
    }

    fn collapse(&mut self) {
        if !self.expanded && self.card_t <= 0.004 {
            return;
        }
        self.expanded = false;
        self.airpods_auto_expanded = false;
        self.notice_hover_expanded = false;
        self.dragging_seek = false;
        self.hover = None;
        self.cancel_auto_collapse();
        unsafe {
            let _ = ReleaseCapture();
        }
        self.set_noactivate(true);
        self.sync_outside_hook();
        self.sync_notice_pause();
        self.sync_progress_timer();
        let now_ms = beautify_core::now_millis().max(0) as u64;
        let mut dispatch_dismiss = false;
        {
            let mut st = self.shared.state.write();
            if st.airpods_expand_seq > st.airpods_dismiss_seq {
                st.airpods_dismiss_seq = st.airpods_expand_seq;
                dispatch_dismiss = true;
            } else if should_dispatch_airpods_dismiss_on_collapse(
                st.airpods.connecting,
                st.has_airpods_card_at(now_ms),
                st.airpods.lid_open,
                st.airpods.popup_until_ms,
            ) {
                dispatch_dismiss = true;
            }
        }
        if dispatch_dismiss {
            self.shared.dispatch(WidgetAction::DismissAirPodsPopup);
        }
        let state = self.shared.snapshot();
        self.sync_cursor_timer(&state);
        self.sync_airpods_timer(&state);
        self.sync_notice_timer(&state);
        if !self.kick_animation() {
            self.draw();
        }
    }

    fn sync_notice_pause(&self) {
        let now_ms = beautify_core::now_millis().max(0) as u64;
        let mut st = self.shared.state.write();
        let pres = st.island_presentation_at(now_ms);
        let hovering_notice = matches!(self.hover, Some(IslandHit::NoticeBadge))
            || (self.hover == Some(IslandHit::Expand) && pres == IslandPresentation::NoticeBanner);
        let should_pause = self.visible && (self.expanded || hovering_notice);
        let Some(notice) = st.notice.as_mut() else {
            return;
        };
        if should_pause {
            if notice.paused_remaining_ms.is_none() && now_ms < notice.expires_at_ms {
                let rem = notice.expires_at_ms.saturating_sub(now_ms).max(800);
                notice.paused_remaining_ms = Some(rem);
            }
        } else if let Some(rem) = notice.paused_remaining_ms.take() {
            notice.expires_at_ms = now_ms.saturating_add(rem.max(1_200));
        }
    }

    /// Ensure the layered surface covers the full expanded-card height before an expand animation starts.
    fn promote_expanded_surface(&mut self) {
        unsafe { KillTimer(Some(self.hwnd), TIMER_SURFACE_SHRINK).ok() };
        if self.expanded_surface && self.surface.is_some() {
            return;
        }
        self.expanded_surface = true;
        let state = self.shared.snapshot();
        let pin = self.effective_monitor_pin(&state);
        if let Some(geometry) = compute_geometry(&state, pin, true) {
            let size_changed = self
                .geometry
                .map(|g| (g.width, g.height) != (geometry.width, geometry.height))
                .unwrap_or(true);
            self.geometry = Some(geometry);
            if size_changed || self.surface.is_none() {
                if let Ok(surface) = unsafe {
                    LayeredSurface::new(self.hwnd, geometry.width as i32, geometry.height as i32)
                } {
                    self.surface = Some(surface);
                }
            }
        }
    }

    fn schedule_surface_shrink(&self) {
        if self.expanded_surface && !self.expanded && self.card_t <= 0.004 && !self.animating {
            unsafe {
                SetTimer(
                    Some(self.hwnd),
                    TIMER_SURFACE_SHRINK,
                    SURFACE_SHRINK_DELAY_MS,
                    None,
                );
            }
        }
    }

    fn shrink_to_collapsed_surface(&mut self) {
        unsafe { KillTimer(Some(self.hwnd), TIMER_SURFACE_SHRINK).ok() };
        if !self.visible || self.expanded || self.card_t > 0.004 || !self.expanded_surface {
            return;
        }
        self.expanded_surface = false;
        let state = self.shared.snapshot();
        let pin = self.effective_monitor_pin(&state);
        if let Some(geometry) = compute_geometry(&state, pin, false) {
            self.geometry = Some(geometry);
            match unsafe {
                LayeredSurface::new(self.hwnd, geometry.width as i32, geometry.height as i32)
            } {
                Ok(surface) => {
                    self.surface = Some(surface);
                    self.draw();
                }
                Err(e) => {
                    tracing::error!("could not shrink island surface: {e}");
                }
            }
        }
    }

    fn release_hidden_surface(&mut self) {
        self.cancel_auto_collapse();
        unsafe {
            KillTimer(Some(self.hwnd), TIMER_IDLE_RELEASE).ok();
            KillTimer(Some(self.hwnd), TIMER_SURFACE_SHRINK).ok();
        }
        if self.visible {
            return;
        }
        self.surface = None;
        self.expanded_surface = false;
        self.painter.release_frame();
    }

    fn sync_visibility(&mut self, state: &WidgetState) -> bool {
        let pin = self.effective_monitor_pin(state);
        let want_show = Self::should_show(state, pin);
        if !want_show {
            if self.visible {
                self.visible = false;
                self.expanded = false;
                self.airpods_auto_expanded = false;
                self.had_airpods_card = false;
                self.notice_hover_expanded = false;
                self.notice_detail_lines = 0;
                self.card_t = 0.0;
                self.card_vel = 0.0;
                self.slots.clear();
                self.enter_started_at = None;
                self.dragging_seek = false;
                self.hover = None;
                self.cancel_auto_collapse();
                self.set_noactivate(true);
                self.sync_outside_hook();
                unsafe {
                    let _ = ReleaseCapture();
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                    KillTimer(Some(self.hwnd), TIMER_SURFACE_SHRINK).ok();
                    SetTimer(
                        Some(self.hwnd),
                        TIMER_IDLE_RELEASE,
                        IDLE_RELEASE_DELAY_MS,
                        None,
                    );
                }
                self.sync_progress_timer();
                self.sync_pulse_timer();
                self.sync_airpods_timer(state);
                self.sync_notice_timer(state);
            }
            self.sync_cursor_timer(state);
            return false;
        }
        unsafe { KillTimer(Some(self.hwnd), TIMER_IDLE_RELEASE).ok() };
        if !self.visible {
            self.visible = true;
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        }
        self.sync_cursor_timer(state);
        self.sync_airpods_timer(state);
        self.sync_notice_timer(state);
        true
    }

    fn measure_slot_width(
        &mut self,
        kind: IslandSlotKind,
        state: &WidgetState,
        metrics: &Metrics,
        now_ms: u64,
    ) -> f32 {
        match kind {
            IslandSlotKind::Media => {
                let show_spectrum = state.config.media.enabled && state.config.media.show_spectrum;
                let line = state.island_pill_line().unwrap_or_default();
                let text_w = if line.is_empty() {
                    0.0
                } else {
                    match self.pill_cache.as_ref() {
                        Some((cached, s, w))
                            if *cached == line && (s - metrics.scale).abs() <= f32::EPSILON =>
                        {
                            *w
                        }
                        _ => {
                            let w = self.painter.measure_pill_line(&line, metrics.scale);
                            self.pill_cache = Some((line, metrics.scale, w));
                            w
                        }
                    }
                };
                layout::collapsed_width_for(
                    &state.config,
                    metrics,
                    text_w,
                    state.lyric_width_preview,
                    show_spectrum,
                )
            }
            IslandSlotKind::Agents => {
                let chips = state.island_agent_chips();
                let specs = self.painter.measure_chip_specs(&chips, metrics);
                layout::collapsed_agent_chips_width(&specs, metrics)
            }
            IslandSlotKind::Headset => {
                let label = state.island_headset_pill_text().unwrap_or_default();
                let tw = self.painter.measure_chip_line(&label, metrics.scale);
                layout::split_airpods_pill_width(tw, metrics)
            }
            IslandSlotKind::Notice => state
                .active_notice_at(now_ms)
                .map(|n| {
                    let tw = self.painter.measure_chip_line(&n.title, metrics.scale);
                    layout::split_notice_pill_width(tw, metrics)
                })
                .unwrap_or(0.0),
        }
    }

    fn sync_slots(
        &mut self,
        state: &WidgetState,
        metrics: &Metrics,
        now_ms: u64,
        first_show: bool,
    ) {
        let active = state.active_island_kinds_at(now_ms);
        let current_live: Vec<IslandSlotKind> = self
            .slots
            .iter()
            .filter(|s| !s.exiting)
            .map(|s| s.kind)
            .collect();
        let next_order = reconcile_island_order(&current_live, &active);
        let seed_w = layout::seed_pill_width(metrics);

        // Pre-measure active slot target widths before mutating self.slots.
        let widths: Vec<(IslandSlotKind, f32)> = next_order
            .iter()
            .map(|&k| (k, self.measure_slot_width(k, state, metrics, now_ms)))
            .collect();

        // Mark existing slots exiting or refresh them in place (preserving relative order).
        for slot in &mut self.slots {
            if let Some(&(_, tw)) = widths.iter().find(|(k, _)| *k == slot.kind) {
                slot.exiting = false;
                slot.target_width = tw;
                slot.width = if first_show {
                    seed_w
                } else {
                    snap_bar_width(slot.width, tw)
                };
                match slot.kind {
                    IslandSlotKind::Agents => {
                        slot.retained_agents = Some(Arc::clone(&state.agents))
                    }
                    IslandSlotKind::Notice => {
                        slot.retained_notice = state.active_notice_at(now_ms).cloned()
                    }
                    IslandSlotKind::Headset => {
                        slot.retained_headset = Some(Arc::clone(&state.airpods))
                    }
                    IslandSlotKind::Media => {}
                }
            } else {
                slot.exiting = true;
            }
        }

        // Append newly active kinds strictly to the far right (back of `self.slots`).
        for (kind, tw) in widths {
            if self.slots.iter().any(|s| s.kind == kind) {
                continue;
            }
            let is_first_slot = self.slots.is_empty();
            self.slots.push(IslandSlotState {
                kind,
                width: if first_show || !is_first_slot {
                    seed_w
                } else {
                    tw
                },
                target_width: tw,
                presence: if first_show {
                    if is_first_slot {
                        1.0
                    } else {
                        0.0
                    }
                } else if is_first_slot {
                    1.0
                } else {
                    0.0
                },
                presence_vel: 0.0,
                exiting: false,
                retained_agents: (kind == IslandSlotKind::Agents)
                    .then(|| Arc::clone(&state.agents)),
                retained_notice: (kind == IslandSlotKind::Notice)
                    .then(|| state.active_notice_at(now_ms).cloned())
                    .flatten(),
                retained_headset: (kind == IslandSlotKind::Headset)
                    .then(|| Arc::clone(&state.airpods)),
            });
        }

        // Ensure the very first surviving slot never remains detached at 0 when others exit.
        if let Some(first) = self.slots.iter_mut().find(|s| !s.exiting) {
            if first.presence < 0.004 && !first_show {
                first.presence = 1.0;
                first.presence_vel = 0.0;
            }
        }
    }

    fn sync_state(&mut self) -> bool {
        let state = self.shared.snapshot();
        let was_visible = self.visible;
        if !self.sync_visibility(&state) {
            return false;
        }
        let pin = self.effective_monitor_pin(&state);
        let now_ms_check = beautify_core::now_millis().max(0) as u64;
        let will_auto_expand_airpods = state.airpods.popup_seq != self.last_airpods_popup_seq
            && state.has_airpods_island(now_ms_check)
            && should_auto_expand_headset_popup(state.airpods.needs_manual_connect);
        if self.expanded || self.card_t > 0.004 || will_auto_expand_airpods {
            self.expanded_surface = true;
            unsafe { KillTimer(Some(self.hwnd), TIMER_SURFACE_SHRINK).ok() };
        }
        let Some(geometry) = compute_geometry(&state, pin, self.expanded_surface) else {
            self.surface = None;
            return false;
        };
        if state.config.island.follow_cursor_monitor {
            self.active_monitor_id = Some(geometry.monitor_id);
        } else {
            self.active_monitor_id = None;
            self.pending_monitor = None;
        }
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
                    tracing::error!("could not create island surface: {e}");
                    self.surface = None;
                    return false;
                }
            }
        }

        let metrics = layout::island_metrics(&state.config, geometry.dpi);
        let now_ms = beautify_core::now_millis().max(0) as u64;
        self.notice_detail_lines = state
            .active_notice_at(now_ms)
            .map(|n| self.painter.wrap_notice_detail(n, &metrics).len())
            .unwrap_or(0);
        self.sync_slots(&state, &metrics, now_ms, !was_visible);
        if !was_visible {
            self.replay_entrance(&state, geometry.dpi);
        }
        let has_airpods_now = state.has_airpods_island(now_ms);
        let airpods_just_ended = self.had_airpods_card && !has_airpods_now;
        self.had_airpods_card = has_airpods_now;
        let still_holding_airpods_hover = state.airpods.lid_open
            && state.airpods.is_active()
            && matches!(
                self.hover,
                Some(IslandHit::AirPodsConnect | IslandHit::AirPodsIgnore)
            );
        if !has_airpods_now
            && matches!(
                self.hover,
                Some(
                    IslandHit::AirPodsConnect | IslandHit::AirPodsIgnore | IslandHit::AirPodsBadge
                )
            )
            && !still_holding_airpods_hover
        {
            self.hover = None;
        }

        if state.airpods.popup_seq != self.last_airpods_popup_seq {
            self.last_airpods_popup_seq = state.airpods.popup_seq;
            if has_airpods_now
                && should_auto_expand_headset_popup(state.airpods.needs_manual_connect)
            {
                let was_expanded = self.expanded;
                self.enter_started_at = None;
                for slot in &mut self.slots {
                    slot.width = slot.target_width;
                }
                self.expanded = true;
                self.airpods_auto_expanded = !was_expanded || self.airpods_auto_expanded;
                self.cancel_auto_collapse();
                self.set_noactivate(false);
                self.sync_outside_hook();
                self.sync_progress_timer();
                self.sync_cursor_timer(&state);
            }
        } else if should_auto_collapse_on_airpods_end(
            has_airpods_now,
            self.expanded,
            self.airpods_auto_expanded,
            state.island_has_media(),
            state.island_has_agents(),
            self.dragging_seek,
            still_holding_airpods_hover,
            state.airpods.connecting,
        ) {
            self.expanded = false;
            self.airpods_auto_expanded = false;
            self.hover = None;
            self.cancel_auto_collapse();
            unsafe {
                let _ = ReleaseCapture();
            }
            self.set_noactivate(true);
            self.sync_outside_hook();
            if state.airpods.lid_open || state.airpods.popup_until_ms != 0 {
                self.shared.dispatch(WidgetAction::DismissAirPodsPopup);
            }
        } else if airpods_just_ended
            && self.expanded
            && !self.dragging_seek
            && !state.airpods.connecting
        {
            // Even when the user had manually expanded/interacted with the island,
            // once the headset section disappears (e.g. lid closed) and the pointer
            // is not hovering the remaining card, collapse instead of staying stuck open.
            let pointer_inside =
                local_cursor(self).is_some_and(|(lx, ly)| self.hit_test(lx, ly, &state).is_some());
            if !pointer_inside {
                self.expanded = false;
                self.airpods_auto_expanded = false;
                self.hover = None;
                self.cancel_auto_collapse();
                unsafe {
                    let _ = ReleaseCapture();
                }
                self.set_noactivate(true);
                self.sync_outside_hook();
            }
        }
        self.sync_notice_pause();
        let state = self.shared.snapshot();
        self.easing = easing_for(state.config.widget.animation_ms);
        self.target_spectrum = state.spectrum_bars();
        self.sync_progress_timer();
        self.sync_pulse_timer();
        self.sync_cursor_timer(&state);
        self.sync_airpods_timer(&state);
        self.sync_notice_timer(&state);
        moved || size_changed
    }

    fn sync_outside_hook(&self) {
        if self.visible && self.expanded {
            install_island_outside_hook(self.hwnd);
        } else {
            uninstall_island_outside_hook();
        }
    }

    fn sync_cursor_timer(&mut self, state: &WidgetState) {
        let multi_monitor = unsafe { GetSystemMetrics(SM_CMONITORS) } > 1;
        let want = multi_monitor
            && state.island_presentation() != IslandPresentation::Hidden
            && state.config.island.follow_cursor_monitor
            && !self.expanded;
        if want && !self.cursor_timer {
            self.cursor_timer = true;
            unsafe { SetTimer(Some(self.hwnd), TIMER_CURSOR, CURSOR_POLL_MS, None) };
        } else if !want && self.cursor_timer {
            self.cursor_timer = false;
            unsafe { KillTimer(Some(self.hwnd), TIMER_CURSOR).ok() };
        }
    }

    fn sync_tick_timer(&mut self) {
        let state = self.shared.snapshot();
        let want_pulse = self.visible
            && state.island_has_agents()
            && state
                .agents
                .tasks
                .iter()
                .any(|t| t.state == AgentWorkState::Working);
        let want_progress = self.visible
            && self.expanded
            && !self.dragging_seek
            && state.island_has_media()
            && state.is_playing();
        let want_ms = if want_pulse {
            PULSE_TICK_MS
        } else if want_progress {
            PROGRESS_TICK_MS
        } else {
            0
        };
        if want_ms > 0 {
            if self.tick_interval_ms != want_ms {
                self.tick_interval_ms = want_ms;
                unsafe { SetTimer(Some(self.hwnd), TIMER_TICK, want_ms, None) };
            }
        } else if self.tick_interval_ms != 0 {
            self.tick_interval_ms = 0;
            unsafe { KillTimer(Some(self.hwnd), TIMER_TICK).ok() };
        }
    }

    fn sync_pulse_timer(&mut self) {
        self.sync_tick_timer();
    }

    fn sync_airpods_timer(&mut self, state: &WidgetState) {
        let now_ms = beautify_core::now_millis().max(0) as u64;
        let holding_hover = state.airpods.lid_open
            && state.airpods.is_active()
            && matches!(
                self.hover,
                Some(IslandHit::AirPodsConnect | IslandHit::AirPodsIgnore)
            );
        let want = self.visible
            && ((state.airpods.popup_until_ms > now_ms && state.has_airpods_island(now_ms))
                || (self.expanded && self.airpods_auto_expanded && holding_hover));
        if want && !self.airpods_timer {
            self.airpods_timer = true;
            unsafe { SetTimer(Some(self.hwnd), TIMER_AIRPODS, AIRPODS_TICK_MS, None) };
        } else if !want && self.airpods_timer {
            self.airpods_timer = false;
            unsafe { KillTimer(Some(self.hwnd), TIMER_AIRPODS).ok() };
        }
    }

    fn sync_notice_timer(&mut self, state: &WidgetState) {
        let want = self.visible && state.notice.is_some();
        if want && !self.notice_timer {
            self.notice_timer = true;
            unsafe { SetTimer(Some(self.hwnd), TIMER_NOTICE, NOTICE_TICK_MS, None) };
        } else if !want && self.notice_timer {
            self.notice_timer = false;
            unsafe { KillTimer(Some(self.hwnd), TIMER_NOTICE).ok() };
        }
    }

    fn sync_progress_timer(&mut self) {
        self.sync_tick_timer();
    }

    fn schedule_auto_collapse(&mut self) {
        if !self.visible || !self.expanded || self.dragging_seek || self.auto_collapse_timer {
            return;
        }
        self.auto_collapse_timer = true;
        unsafe {
            SetTimer(
                Some(self.hwnd),
                TIMER_AUTO_COLLAPSE,
                AUTO_COLLAPSE_DELAY_MS,
                None,
            );
        }
    }

    fn cancel_auto_collapse(&mut self) {
        if self.auto_collapse_timer {
            self.auto_collapse_timer = false;
            unsafe { KillTimer(Some(self.hwnd), TIMER_AUTO_COLLAPSE).ok() };
        }
    }

    fn sync_auto_collapse(&mut self, pointer_inside: bool) {
        let connecting = self.shared.snapshot().airpods.connecting;
        if should_auto_collapse_on_pointer_leave(
            self.visible,
            self.expanded,
            self.dragging_seek,
            connecting,
            pointer_inside,
        ) {
            self.schedule_auto_collapse();
        } else {
            self.cancel_auto_collapse();
        }
    }

    fn kick_animation(&mut self) -> bool {
        let target_card = if self.expanded { 1.0 } else { 0.0 };
        let needs_enter = self.enter_started_at.is_some();
        let needs_morph = (target_card - self.card_t).abs() > 0.004 || self.card_vel.abs() > 0.02;
        let needs_slots = self.slots.iter().enumerate().any(|(idx, s)| {
            let target_p = if s.exiting || (self.expanded && idx > 0) {
                0.0
            } else {
                1.0
            };
            let dw = (s.target_width - s.width).abs() > crate::layout::WIDTH_EPSILON;
            let dp = (target_p - s.presence).abs() > 0.004 || s.presence_vel.abs() > 0.02;
            s.exiting || dw || dp
        });
        let needs_spec = self.spectrum_motion.needs_step(&self.target_spectrum);
        if !needs_enter && !needs_morph && !needs_slots && !needs_spec {
            return false;
        }
        if !self.animating {
            self.animating = true;
            unsafe { SetTimer(Some(self.hwnd), TIMER_ANIMATE, ANIMATE_MS, None) };
        }
        true
    }

    fn current_position_ms(&mut self, state: &WidgetState) -> i64 {
        let duration = state.media.duration_ms.max(0);
        if self.dragging_seek && duration > 0 {
            return ((self.drag_ratio * duration as f32).round() as i64).clamp(0, duration);
        }
        if let Some((seek_ms, at)) = self.optimistic_seek {
            if at.elapsed() < Duration::from_millis(1200) {
                return seek_ms;
            }
            self.optimistic_seek = None;
        }
        let pos = self.shared.current_position_ms();
        if duration > 0 {
            pos.clamp(0, duration)
        } else {
            pos.max(0)
        }
    }

    fn current_shell_and_badge(
        &self,
        state: &WidgetState,
        geom: IslandGeometry,
    ) -> (Metrics, crate::layout::Rect, Option<crate::layout::Rect>) {
        let metrics = layout::island_metrics(&state.config, geom.dpi);
        let has_media = state.island_has_media();
        let has_airpods = state.has_airpods_card();
        let airpods_anc = state.airpods.model.supports_anc();
        let agent_count = if state.island_has_agents() {
            state.agents.tasks.len()
        } else {
            0
        };
        let primary_w = self
            .slots
            .first()
            .map(|s| s.width.max(s.target_width))
            .unwrap_or(layout::seed_pill_width(&metrics));
        let notice_lines = state.active_notice().map(|_| self.notice_detail_lines);
        let card_h = layout::expanded_card_height_with_notice(
            has_media,
            has_airpods,
            airpods_anc,
            agent_count,
            notice_lines,
            &metrics,
        );
        let (shell, _, badge) = layout::morphed_shell_liquid(
            geom.window_rect(),
            primary_w,
            0.0,
            self.card_t,
            0.0,
            card_h,
            &metrics,
        );
        (metrics, shell, badge)
    }

    fn hit_test(&self, x: f32, y: f32, state: &WidgetState) -> Option<IslandHit> {
        let geom = self.geometry?;
        let (metrics, shell, _) = self.current_shell_and_badge(state, geom);
        if self.card_t < 0.5 && !self.slots.is_empty() {
            let max_total_w = (geom.width as f32 - 2.0 * layout::inset(&metrics))
                .max(layout::PILL_HEIGHT * metrics.scale);
            let slot_geoms: Vec<layout::IslandSlotGeom> = self
                .slots
                .iter()
                .map(|s| layout::IslandSlotGeom {
                    kind: s.kind,
                    width: s.width.max(layout::seed_pill_width(&metrics)),
                    presence: s.presence,
                })
                .collect();
            let rects =
                layout::layout_island_slots(geom.window_rect(), &slot_geoms, &metrics, max_total_w);
            return layout::hit_test_collapsed_slots(&rects, x, y);
        }
        let agent_count = if state.island_has_agents() {
            state.agents.tasks.len()
        } else {
            0
        };
        let airpods_model = state.has_airpods_card().then_some(state.airpods.model);
        layout::hit_test_with_notice(
            shell,
            None,
            false,
            false,
            airpods_model,
            state.has_notice(),
            self.card_t,
            state.island_has_media(),
            state.config.media.enabled && state.config.media.show_spectrum,
            agent_count,
            x,
            y,
            &metrics,
        )
    }

    fn seek_from_local_x(&mut self, x: f32, state: &WidgetState) -> Option<i64> {
        let geom = self.geometry?;
        let (metrics, shell, _) = self.current_shell_and_badge(state, geom);
        let exp = layout::expanded_layout(
            shell,
            state.config.media.enabled && state.config.media.show_spectrum,
            self.drag_ratio,
            &metrics,
        );
        self.drag_ratio = layout::seek_ratio_at(exp.progress_track, x);
        Some(layout::seek_ms_at(
            exp.progress_track,
            x,
            state.media.duration_ms,
        ))
    }

    fn draw(&mut self) {
        if !self.visible {
            return;
        }
        let Some(geometry) = self.geometry else {
            return;
        };
        if self.surface.is_none() {
            return;
        }
        let state = self.shared.snapshot();
        if self.spectrum_motion.bars().iter().all(|&b| b == 0.0) && !self.animating {
            let _ = self.spectrum_motion.step(&self.target_spectrum);
        }
        let pos_ms = self.current_position_ms(&state);
        let metrics = layout::island_metrics(&state.config, geometry.dpi);
        let seed_w = layout::seed_pill_width(&metrics);
        let entrance = if let Some(started) = self.enter_started_at {
            let ef = layout::entrance_frame(started.elapsed().as_secs_f32(), &metrics);
            IslandEntrance {
                scale: ef.scale,
                offset_y: ef.offset_y,
                shell_alpha: ef.shell_alpha,
                content_reveal: ef.content_reveal,
            }
        } else {
            IslandEntrance::SETTLED
        };
        let draw_slots: Vec<IslandDrawSlot<'_>> = self
            .slots
            .iter()
            .enumerate()
            .map(|(idx, slot)| {
                let (w, pres) = if let Some(started) = self.enter_started_at {
                    let ef = layout::entrance_frame(started.elapsed().as_secs_f32(), &metrics);
                    let max_w = (geometry.width as f32 - 2.0 * layout::inset(&metrics)).max(seed_w);
                    if idx == 0 {
                        (
                            (seed_w + (slot.target_width - seed_w) * ef.stretch)
                                .clamp(seed_w, max_w),
                            1.0,
                        )
                    } else {
                        (slot.target_width.min(max_w), ef.split_reveal)
                    }
                } else {
                    (
                        if slot.width > 0.0 {
                            slot.width
                        } else {
                            slot.target_width
                        },
                        slot.presence,
                    )
                };
                IslandDrawSlot {
                    kind: slot.kind,
                    width: w,
                    presence: pres,
                    agents: slot.retained_agents.as_deref(),
                    notice: slot.retained_notice.as_ref(),
                    headset: slot.retained_headset.as_deref(),
                }
            })
            .collect();
        let primary_w = draw_slots.first().map(|s| s.width).unwrap_or(seed_w);
        let expand_t = self.card_t;
        let pulse = (self.started_at.elapsed().as_secs_f32() * 3.0).sin() * 0.5 + 0.5;
        let hover = self.hover;
        let dragging_seek = self.dragging_seek;
        let spectrum_bars = self.spectrum_motion.bars().to_vec();
        let surface = self.surface.as_mut().expect("just checked");

        let res = self.painter.render(
            &IslandDrawParams {
                state: &state,
                spectrum_bars: &spectrum_bars,
                size: (geometry.width, geometry.height),
                dpi: geometry.dpi,
                pill_width: primary_w,
                split_width: 0.0,
                split_sep: 0.0,
                split_agents: None,
                split_notice: None,
                slots: &draw_slots,
                expand_t,
                position_ms: pos_ms,
                pulse,
                hover,
                dragging_seek,
                entrance,
            },
            |pixels, stride| surface.present(pixels, stride, geometry.x, geometry.y),
        );
        if let Err(e) = res {
            tracing::warn!("island paint failed: {e}");
        }
    }
}

const SWP_NOZORDER_FLAG: windows::Win32::UI::WindowsAndMessaging::SET_WINDOW_POS_FLAGS =
    windows::Win32::UI::WindowsAndMessaging::SET_WINDOW_POS_FLAGS(
        windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER.0
            | SWP_NOACTIVATE.0
            | SWP_FRAMECHANGED.0,
    );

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
            w!("WinBeautify Dynamic Island"),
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

    shared.island_hwnd.store(hwnd.0 as isize, Ordering::Release);
    ISLAND_HWND.store(hwnd.0 as isize, Ordering::Release);

    let painter = match IslandPainter::new() {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("Direct2D unavailable for Dynamic Island: {e}");
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            shared.island_hwnd.store(0, Ordering::Release);
            ISLAND_HWND.store(0, Ordering::Release);
            return Ok(());
        }
    };

    let pump = IslandPump {
        hwnd,
        shared: Arc::clone(&shared),
        surface: None,
        painter,
        geometry: None,
        expanded_surface: false,
        visible: false,
        expanded: false,
        card_t: 0.0,
        card_vel: 0.0,
        slots: Vec::new(),
        easing: 0.28,
        animating: false,
        tick_interval_ms: 0,
        cursor_timer: false,
        airpods_timer: false,
        notice_timer: false,
        auto_collapse_timer: false,
        airpods_auto_expanded: false,
        had_airpods_card: false,
        notice_hover_expanded: false,
        notice_detail_lines: 0,
        last_airpods_popup_seq: 0,
        active_monitor_id: None,
        pending_monitor: None,
        enter_started_at: None,
        started_at: Instant::now(),
        tracking_leave: false,
        hover: None,
        dragging_seek: false,
        drag_ratio: 0.0,
        optimistic_seek: None,
        spectrum_motion: SpectrumMotion::new(),
        target_spectrum: vec![0.0; crate::layout::SPECTRUM_BARS],
        pill_cache: None,
    };

    ISLAND_PUMP.with(|slot| *slot.borrow_mut() = Some(pump));
    with_pump(|pump| {
        pump.sync_state();
        pump.draw();
    });

    unsafe { SetTimer(Some(hwnd), TIMER_SAFETY, SAFETY_MS, None) };
    let hooks = if shared.external_window_events.load(Ordering::Acquire) {
        Vec::new()
    } else {
        install_fullscreen_hooks()
    };

    let mut msg = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if result.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    for h in hooks {
        unsafe {
            let _ = UnhookWinEvent(h);
        }
    }
    uninstall_island_outside_hook();
    unsafe {
        KillTimer(Some(hwnd), TIMER_ANIMATE).ok();
        KillTimer(Some(hwnd), TIMER_SAFETY).ok();
        KillTimer(Some(hwnd), TIMER_FULLSCREEN).ok();
        KillTimer(Some(hwnd), TIMER_TICK).ok();
        KillTimer(Some(hwnd), TIMER_CURSOR).ok();
        KillTimer(Some(hwnd), TIMER_AIRPODS).ok();
        KillTimer(Some(hwnd), TIMER_NOTICE).ok();
        KillTimer(Some(hwnd), TIMER_SURFACE_SHRINK).ok();
        KillTimer(Some(hwnd), TIMER_IDLE_RELEASE).ok();
        KillTimer(Some(hwnd), TIMER_AUTO_COLLAPSE).ok();
    }
    ISLAND_PUMP.with(|slot| {
        if let Some(p) = slot.borrow_mut().as_mut() {
            p.surface = None;
        }
    });
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    shared.island_hwnd.store(0, Ordering::Release);
    ISLAND_HWND.store(0, Ordering::Release);
    ISLAND_PUMP.with(|slot| *slot.borrow_mut() = None);
    Ok(())
}

thread_local! {
    static ISLAND_PUMP: std::cell::RefCell<Option<IslandPump>> = const { std::cell::RefCell::new(None) };
}

static ISLAND_HWND: AtomicIsize = AtomicIsize::new(0);
static ISLAND_OUTSIDE_HOOK: AtomicIsize = AtomicIsize::new(0);
type OutsideHookHost = (fn(isize), fn());
static OUTSIDE_HOOK_HOST: parking_lot::RwLock<Option<OutsideHookHost>> =
    parking_lot::RwLock::new(None);

/// Host `WH_MOUSE_LL` on a non-rendering Win32 message thread (e.g. `app/src/host.rs`)
/// so software D2D frames can never delay global mouse input or trigger silent hook removal.
pub fn set_outside_hook_host(install: fn(isize), uninstall: fn()) {
    *OUTSIDE_HOOK_HOST.write() = Some((install, uninstall));
}

unsafe extern "system" fn island_outside_mouse_hook(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code == HC_ACTION as i32
        && matches!(
            wparam.0 as u32,
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_NCLBUTTONDOWN | WM_NCRBUTTONDOWN
        )
    {
        let raw = ISLAND_HWND.load(Ordering::Acquire);
        if raw != 0 {
            let pt = unsafe { (*(lparam.0 as *const MSLLHOOKSTRUCT)).pt };
            let hwnd = HWND(raw as *mut core::ffi::c_void);
            unsafe {
                let _ = PostMessageW(
                    Some(hwnd),
                    WM_APP_OUTSIDE_CLICK,
                    WPARAM(pt.x as isize as usize),
                    LPARAM(pt.y as isize),
                );
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn install_island_outside_hook(hwnd: HWND) {
    ISLAND_HWND.store(hwnd.0 as isize, Ordering::Release);
    if let Some((install, _)) = *OUTSIDE_HOOK_HOST.read() {
        install(hwnd.0 as isize);
        return;
    }
    if ISLAND_OUTSIDE_HOOK.load(Ordering::Acquire) != 0 {
        return;
    }
    if let Ok(hook) =
        unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(island_outside_mouse_hook), None, 0) }
    {
        ISLAND_OUTSIDE_HOOK.store(hook.0 as isize, Ordering::Release);
    }
}

fn uninstall_island_outside_hook() {
    if let Some((_, uninstall)) = *OUTSIDE_HOOK_HOST.read() {
        uninstall();
    }
    let raw = ISLAND_OUTSIDE_HOOK.swap(0, Ordering::AcqRel);
    if raw != 0 {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(raw as *mut core::ffi::c_void));
        }
    }
}

fn with_pump<R>(f: impl FnOnce(&mut IslandPump) -> R) -> Option<R> {
    ISLAND_PUMP.with(|slot| {
        let mut guard = slot.try_borrow_mut().ok()?;
        let pump = guard.as_mut()?;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(pump))) {
            Ok(result) => Some(result),
            Err(_) => {
                tracing::error!("dynamic island pump panicked while handling window message");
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
    let raw = ISLAND_HWND.load(Ordering::Acquire);
    if raw == 0 {
        return;
    }
    let island_hwnd = HWND(raw as *mut core::ffi::c_void);
    if event_hwnd == island_hwnd {
        return;
    }
    if event == EVENT_OBJECT_LOCATIONCHANGE && event_hwnd != shell::foreground_window() {
        return;
    }
    let immediate = event == EVENT_SYSTEM_FOREGROUND
        || event == EVENT_SYSTEM_MINIMIZESTART
        || event == EVENT_SYSTEM_MINIMIZEEND;
    if immediate {
        unsafe {
            let _ = PostMessageW(Some(island_hwnd), WM_APP_FOREGROUND, WPARAM(0), LPARAM(0));
        }
    } else {
        unsafe {
            SetTimer(
                Some(island_hwnd),
                TIMER_FULLSCREEN,
                FULLSCREEN_DEBOUNCE_MS,
                None,
            );
        }
    }
}

fn install_fullscreen_hooks() -> Vec<HWINEVENTHOOK> {
    let mut hooks = Vec::new();
    let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
    for (min, max) in [
        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
        (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
        (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
    ] {
        let h = unsafe { SetWinEventHook(min, max, None, Some(win_event_proc), 0, 0, flags) };
        if !h.is_invalid() {
            hooks.push(h);
        }
    }
    hooks
}

fn local_cursor(pump: &IslandPump) -> Option<(f32, f32)> {
    let g = pump.geometry?;
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    Some(((pt.x - g.x) as f32, (pt.y - g.y) as f32))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_APP_SHUTDOWN => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            LRESULT(0)
        }
        WM_APP_DIRTY | WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
            with_pump(|pump| {
                let was_visible = pump.visible;
                let moved = pump.sync_state();
                let animating = pump.kick_animation();
                if (!was_visible && pump.visible) || moved || !animating {
                    pump.draw();
                }
            });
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
                let was_visible = pump.visible;
                let moved = pump.sync_state();
                if pump.visible && (!was_visible || moved) {
                    pump.kick_animation();
                    pump.draw();
                }
            });
            LRESULT(0)
        }
        WM_APP_OUTSIDE_CLICK => {
            let sx = wparam.0 as isize as i32;
            let sy = lparam.0 as i32;
            with_pump(|pump| {
                if !pump.visible || !pump.expanded || pump.dragging_seek {
                    return;
                }
                let Some(g) = pump.geometry else {
                    pump.collapse();
                    return;
                };
                let state = pump.shared.snapshot();
                let lx = (sx - g.x) as f32;
                let ly = (sy - g.y) as f32;
                if pump.hit_test(lx, ly, &state).is_none() {
                    pump.collapse();
                }
            });
            LRESULT(0)
        }
        WM_ACTIVATE => {
            let active_flag = (wparam.0 & 0xFFFF) as u32;
            if active_flag == WA_INACTIVE {
                with_pump(|pump| pump.collapse());
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 as u16 == VK_ESCAPE.0 {
                with_pump(|pump| pump.collapse());
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_MOUSEACTIVATE => {
            let expanded = with_pump(|p| p.expanded).unwrap_or(false);
            LRESULT(if expanded {
                MA_ACTIVATE as isize
            } else {
                MA_NOACTIVATE as isize
            })
        }
        WM_SETCURSOR => {
            if (lparam.0 & 0xFFFF) as u32 != HTCLIENT {
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            }
            let interactive = with_pump(|pump| {
                let can_seek = || {
                    let st = pump.shared.snapshot();
                    st.media.can_seek && st.media.duration_ms > 0
                };
                match pump.hover {
                    Some(IslandHit::Expand)
                    | Some(IslandHit::Collapse)
                    | Some(IslandHit::Transport(_))
                    | Some(IslandHit::AgentBadge)
                    | Some(IslandHit::AgentItem(_))
                    | Some(IslandHit::AirPodsBadge)
                    | Some(IslandHit::AirPodsConnect)
                    | Some(IslandHit::AirPodsIgnore)
                    | Some(IslandHit::NoticeBadge) => true,
                    Some(IslandHit::Progress) => can_seek(),
                    _ => false,
                }
            })
            .unwrap_or(false);
            unsafe {
                if let Ok(cursor) =
                    LoadCursorW(None, if interactive { IDC_HAND } else { IDC_ARROW })
                {
                    SetCursor(Some(cursor));
                }
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            with_pump(|pump| {
                if !pump.tracking_leave {
                    let mut req = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    if unsafe { TrackMouseEvent(&mut req).is_ok() } {
                        pump.tracking_leave = true;
                    }
                }
                let Some((lx, ly)) = local_cursor(pump) else {
                    return;
                };
                let state = pump.shared.snapshot();
                if pump.dragging_seek {
                    pump.cancel_auto_collapse();
                    pump.seek_from_local_x(lx, &state);
                    pump.draw();
                    return;
                }
                let hit = pump.hit_test(lx, ly, &state);
                if pump.hover != hit {
                    pump.hover = hit;
                    let pres = state.island_presentation();
                    if !pump.expanded
                        && (hit == Some(IslandHit::NoticeBadge)
                            || (hit == Some(IslandHit::Expand)
                                && pres == IslandPresentation::NoticeBanner))
                    {
                        pump.expand_from_notice_hover();
                        return;
                    }
                    pump.sync_notice_pause();
                    pump.draw();
                }
                pump.sync_auto_collapse(hit.is_some());
            });
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with_pump(|pump| {
                pump.tracking_leave = false;
                pump.sync_auto_collapse(false);
                if pump.hover.take().is_some() && !pump.dragging_seek {
                    pump.sync_notice_pause();
                    let moved = pump.sync_state();
                    if !pump.kick_animation() || moved {
                        pump.draw();
                    }
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let mut need_capture = false;
            let outcome = with_pump(|pump| {
                let (lx, ly) = local_cursor(pump)?;
                let state = pump.shared.snapshot();
                let hit = pump.hit_test(lx, ly, &state)?;
                match hit {
                    IslandHit::Expand
                    | IslandHit::AgentBadge
                    | IslandHit::AirPodsBadge
                    | IslandHit::NoticeBadge => {
                        pump.expand();
                        None
                    }
                    IslandHit::AirPodsConnect => {
                        // Keep the current expanded/collapsed state stable throughout connect steps.
                        if pump.expanded {
                            pump.airpods_auto_expanded = false;
                            pump.cancel_auto_collapse();
                        }
                        Some(WidgetAction::ConnectAirPods)
                    }
                    IslandHit::AirPodsIgnore => {
                        pump.collapse();
                        Some(WidgetAction::DismissAirPodsPopup)
                    }
                    IslandHit::Collapse => {
                        pump.collapse();
                        None
                    }
                    IslandHit::AgentItem(idx) => {
                        let task_id = state.agents.tasks.get(idx).map(|t| t.id.clone());
                        pump.collapse();
                        task_id.map(WidgetAction::ActivateAgent)
                    }
                    IslandHit::Progress => {
                        if state.media.duration_ms > 0 && state.media.can_seek {
                            pump.airpods_auto_expanded = false;
                            pump.dragging_seek = true;
                            pump.cancel_auto_collapse();
                            pump.sync_progress_timer();
                            need_capture = true;
                            let _ = pump.seek_from_local_x(lx, &state);
                            pump.draw();
                        }
                        None
                    }
                    IslandHit::Transport(t) => {
                        pump.airpods_auto_expanded = false;
                        let act = match t {
                            Transport::Previous => TransportAction::Previous,
                            Transport::Toggle => TransportAction::Toggle,
                            Transport::Next => TransportAction::Next,
                        };
                        Some(WidgetAction::Transport(act))
                    }
                    IslandHit::CardBody => None,
                }
            })
            .flatten();

            if need_capture {
                unsafe {
                    let _ = SetCapture(hwnd);
                }
            }
            if let Some(action) = outcome {
                with_pump(|pump| pump.shared.dispatch(action));
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let mut release_capture = false;
            let commit_seek = with_pump(|pump| {
                if !pump.dragging_seek {
                    return None;
                }
                pump.dragging_seek = false;
                release_capture = true;
                let state = pump.shared.snapshot();
                let target_ms = local_cursor(pump)
                    .and_then(|(lx, _)| pump.seek_from_local_x(lx, &state))
                    .unwrap_or_else(|| {
                        ((pump.drag_ratio * state.media.duration_ms.max(0) as f32).round() as i64)
                            .clamp(0, state.media.duration_ms.max(0))
                    });
                pump.optimistic_seek = Some((target_ms, Instant::now()));
                let pointer_inside = local_cursor(pump)
                    .is_some_and(|(lx, ly)| pump.hit_test(lx, ly, &state).is_some());
                pump.sync_auto_collapse(pointer_inside);
                pump.sync_progress_timer();
                pump.draw();
                Some(WidgetAction::Seek(target_ms))
            })
            .flatten();
            if release_capture {
                unsafe {
                    let _ = ReleaseCapture();
                }
            }
            if let Some(action) = commit_seek {
                with_pump(|pump| pump.shared.dispatch(action));
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            with_pump(|pump| {
                if pump.dragging_seek {
                    pump.dragging_seek = false;
                    let state = pump.shared.snapshot();
                    let pointer_inside = local_cursor(pump)
                        .is_some_and(|(lx, ly)| pump.hit_test(lx, ly, &state).is_some());
                    pump.sync_auto_collapse(pointer_inside);
                    pump.sync_progress_timer();
                    pump.draw();
                }
            });
            LRESULT(0)
        }
        WM_TIMER => {
            match wparam.0 {
                TIMER_ANIMATE => {
                    let keep = with_pump(|pump| {
                        let mut active = false;
                        if let Some(started) = pump.enter_started_at {
                            if started.elapsed().as_secs_f32() >= layout::ENTER_DURATION_SECS {
                                pump.enter_started_at = None;
                                for (idx, slot) in pump.slots.iter_mut().enumerate() {
                                    slot.width = slot.target_width;
                                    slot.presence = if slot.exiting || (pump.expanded && idx > 0) {
                                        0.0
                                    } else {
                                        1.0
                                    };
                                    slot.presence_vel = 0.0;
                                }
                            } else {
                                active = true;
                            }
                        } else {
                            let width_ease = pump.easing.max(0.36);
                            let mut max_secondary_presence = 0.0f32;
                            for (idx, slot) in pump.slots.iter_mut().enumerate() {
                                let dw = slot.target_width - slot.width;
                                if dw.abs() <= crate::layout::WIDTH_EPSILON {
                                    slot.width = slot.target_width;
                                } else {
                                    slot.width += dw * width_ease;
                                    if (slot.target_width - slot.width).abs()
                                        <= crate::layout::WIDTH_EPSILON
                                    {
                                        slot.width = slot.target_width;
                                    } else {
                                        active = true;
                                    }
                                }
                                if pump.expanded && idx > 0 && slot.presence > 0.015 {
                                    step_spring(
                                        &mut slot.presence,
                                        &mut slot.presence_vel,
                                        0.0,
                                        620.0,
                                        42.0,
                                        DT_SECS,
                                    );
                                    slot.presence = slot.presence.max(0.0);
                                    if slot.presence <= 0.015 {
                                        slot.presence = 0.0;
                                        slot.presence_vel = 0.0;
                                    } else {
                                        max_secondary_presence =
                                            max_secondary_presence.max(slot.presence);
                                    }
                                    active = true;
                                } else if !pump.expanded && pump.card_t <= 0.30 {
                                    let target_p = if slot.exiting { 0.0 } else { 1.0 };
                                    if target_p > 0.5 {
                                        if step_spring(
                                            &mut slot.presence,
                                            &mut slot.presence_vel,
                                            1.0,
                                            420.0,
                                            26.0,
                                            DT_SECS,
                                        ) {
                                            active = true;
                                        }
                                        slot.presence = slot.presence.clamp(0.0, 1.12);
                                    } else {
                                        let moving = step_spring(
                                            &mut slot.presence,
                                            &mut slot.presence_vel,
                                            0.0,
                                            520.0,
                                            38.0,
                                            DT_SECS,
                                        );
                                        slot.presence = slot.presence.max(0.0);
                                        if !moving || slot.presence <= 0.008 {
                                            slot.presence = 0.0;
                                            slot.presence_vel = 0.0;
                                        } else {
                                            active = true;
                                        }
                                    }
                                }
                            }
                            pump.slots.retain(|s| !s.exiting || s.presence > 0.008);

                            if pump.expanded {
                                // Overlap card expansion once secondary islands have mostly merged
                                // so multi-island merge -> expand feels brisk and continuous.
                                if max_secondary_presence < 0.45 {
                                    if step_spring(
                                        &mut pump.card_t,
                                        &mut pump.card_vel,
                                        1.0,
                                        460.0,
                                        34.0,
                                        DT_SECS,
                                    ) {
                                        active = true;
                                    }
                                    pump.card_t = pump.card_t.clamp(0.0, 1.0);
                                }
                            } else if pump.card_t > 0.008 {
                                step_spring(
                                    &mut pump.card_t,
                                    &mut pump.card_vel,
                                    0.0,
                                    480.0,
                                    36.0,
                                    DT_SECS,
                                );
                                pump.card_t = pump.card_t.clamp(0.0, 1.0);
                                if pump.card_t <= 0.008 {
                                    pump.card_t = 0.0;
                                    pump.card_vel = 0.0;
                                }
                                active = true;
                            } else {
                                pump.card_t = 0.0;
                                pump.card_vel = 0.0;
                            }
                        }

                        if pump.spectrum_motion.step(&pump.target_spectrum) {
                            active = true;
                        }

                        if !active {
                            pump.animating = false;
                            unsafe { KillTimer(Some(hwnd), TIMER_ANIMATE).ok() };
                            pump.schedule_surface_shrink();
                        }
                        pump.draw();
                        active
                    })
                    .unwrap_or(false);
                    if !keep {
                        unsafe { KillTimer(Some(hwnd), TIMER_ANIMATE).ok() };
                    }
                }
                TIMER_SAFETY => {
                    let changed = with_pump(|pump| {
                        let moved = pump.sync_state();
                        if pump.visible {
                            unsafe {
                                let _ = SetWindowPos(
                                    pump.hwnd,
                                    Some(HWND_TOPMOST),
                                    0,
                                    0,
                                    0,
                                    0,
                                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                                );
                            }
                        }
                        moved
                    })
                    .unwrap_or(false);
                    if changed {
                        with_pump(|pump| pump.draw());
                    }
                }
                TIMER_FULLSCREEN => {
                    unsafe { KillTimer(Some(hwnd), TIMER_FULLSCREEN).ok() };
                    with_pump(|pump| {
                        let was_vis = pump.visible;
                        let moved = pump.sync_state();
                        if pump.visible && (!was_vis || moved) {
                            pump.kick_animation();
                            pump.draw();
                        }
                    });
                }
                TIMER_CURSOR => {
                    with_pump(|pump| {
                        if pump.expanded || pump.dragging_seek {
                            pump.pending_monitor = None;
                            return;
                        }
                        let state = pump.shared.snapshot();
                        if !state.config.island.follow_cursor_monitor {
                            pump.pending_monitor = None;
                            pump.sync_cursor_timer(&state);
                            return;
                        }
                        let Some(cur_target) = shell::cursor_display_target() else {
                            return;
                        };
                        let cur_host = pump
                            .geometry
                            .map(|g| g.monitor_id)
                            .or(pump.active_monitor_id)
                            .unwrap_or(0);
                        if cur_target.monitor_id == cur_host {
                            pump.pending_monitor = None;
                            return;
                        }
                        let delay_ms =
                            u64::from(state.config.island.monitor_switch_delay_secs.min(10)) * 1000;
                        let now = Instant::now();
                        let ready = match pump.pending_monitor {
                            Some((id, since)) if id == cur_target.monitor_id => {
                                now.saturating_duration_since(since).as_millis() as u64 >= delay_ms
                            }
                            _ => {
                                pump.pending_monitor = Some((cur_target.monitor_id, now));
                                delay_ms == 0
                            }
                        };
                        if !ready {
                            return;
                        }
                        pump.pending_monitor = None;
                        pump.active_monitor_id = Some(cur_target.monitor_id);
                        if pump.sync_state() && pump.visible {
                            if let Some(g) = pump.geometry {
                                pump.replay_entrance(&state, g.dpi);
                            }
                            pump.kick_animation();
                            pump.draw();
                        }
                    });
                }
                TIMER_TICK => {
                    with_pump(|pump| {
                        // Single frame scheduler: animation loop already redraws every frame.
                        if pump.visible && !pump.animating && !pump.dragging_seek {
                            pump.draw();
                        }
                    });
                }
                TIMER_AIRPODS => {
                    with_pump(|pump| {
                        let now_ms = beautify_core::now_millis().max(0) as u64;
                        let st = pump.shared.snapshot();
                        // Hold off auto-dismiss only while the lid is still open/active
                        // and pointer hovers AirPods action buttons.
                        if st.airpods.lid_open
                            && st.airpods.is_active()
                            && matches!(
                                pump.hover,
                                Some(IslandHit::AirPodsConnect | IslandHit::AirPodsIgnore)
                            )
                        {
                            return;
                        }
                        let still_showing = st.has_airpods_island(now_ms);
                        let was_vis = pump.visible;
                        let moved = pump.sync_state();
                        let animating = pump.kick_animation();
                        if pump.visible && (!still_showing || !was_vis || moved) && !animating {
                            pump.draw();
                        }
                    });
                }
                TIMER_NOTICE => {
                    with_pump(|pump| {
                        let now_ms = beautify_core::now_millis().max(0) as u64;
                        let expired = {
                            let mut st = pump.shared.state.write();
                            if st.notice.as_ref().is_some_and(|n| !n.is_active_at(now_ms)) {
                                st.notice = None;
                                true
                            } else {
                                false
                            }
                        };
                        if !expired {
                            return;
                        }
                        let was_vis = pump.visible;
                        let moved = pump.sync_state();
                        if pump.visible && (!pump.kick_animation() || !was_vis || moved) {
                            pump.draw();
                        }
                    });
                }
                TIMER_SURFACE_SHRINK => {
                    with_pump(|pump| pump.shrink_to_collapsed_surface());
                }
                TIMER_IDLE_RELEASE => {
                    with_pump(|pump| pump.release_hidden_surface());
                }
                TIMER_AUTO_COLLAPSE => {
                    unsafe { KillTimer(Some(hwnd), TIMER_AUTO_COLLAPSE).ok() };
                    with_pump(|pump| {
                        pump.auto_collapse_timer = false;
                        let state = pump.shared.snapshot();
                        let pointer_inside = local_cursor(pump)
                            .is_some_and(|(lx, ly)| pump.hit_test(lx, ly, &state).is_some());
                        if should_auto_collapse_on_pointer_leave(
                            pump.visible,
                            pump.expanded,
                            pump.dragging_seek,
                            state.airpods.connecting,
                            pointer_inside,
                        ) {
                            pump.collapse();
                        }
                    });
                }
                _ => {}
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reentrant_with_pump_while_borrowed_returns_none_instead_of_panicking() {
        ISLAND_PUMP.with(|slot| {
            let _held = slot.borrow_mut();
            assert!(
                with_pump(|_| ()).is_none(),
                "re-entrant Win32 callbacks (e.g. WM_CAPTURECHANGED from ReleaseCapture) must not double-borrow ISLAND_PUMP"
            );
            let res = unsafe { wndproc(HWND::default(), WM_CAPTURECHANGED, WPARAM(0), LPARAM(0)) };
            assert_eq!(res, LRESULT(0));
        });
    }

    #[test]
    fn airpods_auto_expanded_collapses_back_to_media_pill_after_popup_ends() {
        // Music playing + auto-expanded by AirPods -> must shrink once AirPods popup ends.
        assert!(should_auto_collapse_on_airpods_end(
            false, true, true, true, false, false, false, false
        ));
        // Still hovering Connect/Ignore -> hold off collapse until mouse leaves.
        assert!(!should_auto_collapse_on_airpods_end(
            false, true, true, true, false, false, true, false
        ));
        // Active connection attempt -> keep card expanded through connecting and result.
        assert!(!should_auto_collapse_on_airpods_end(
            false, true, true, true, false, false, false, true
        ));
        // User expanded music manually before AirPods arrived -> remain expanded.
        assert!(!should_auto_collapse_on_airpods_end(
            false, true, false, true, false, false, false, false
        ));
        // AirPods solo banner -> collapses when popup ends even if not tracked via flag.
        assert!(should_auto_collapse_on_airpods_end(
            false, true, false, false, false, false, false, false
        ));
    }

    #[test]
    fn pointer_leave_auto_collapse_respects_visibility_drag_and_hover() {
        assert!(should_auto_collapse_on_pointer_leave(
            true, true, false, false, false
        ));
        assert!(!should_auto_collapse_on_pointer_leave(
            true, true, false, true, false
        ));
        assert!(!should_auto_collapse_on_pointer_leave(
            true, true, false, false, true
        ));
        assert!(!should_auto_collapse_on_pointer_leave(
            true, true, true, false, false
        ));
        assert!(!should_auto_collapse_on_pointer_leave(
            true, false, false, false, false
        ));
        assert!(!should_auto_collapse_on_pointer_leave(
            false, true, false, false, false
        ));
    }

    #[test]
    fn should_auto_expand_headset_popup_only_when_manual_connect_needed() {
        assert!(should_auto_expand_headset_popup(true));
        assert!(!should_auto_expand_headset_popup(false));
    }

    #[test]
    fn collapse_dispatches_airpods_dismiss_even_right_at_popup_deadline() {
        assert!(should_dispatch_airpods_dismiss_on_collapse(
            false, true, true, 10_000
        ));
        // Even if popup_until_ms just elapsed (has_airpods_card == false), lid_open still dismisses.
        assert!(should_dispatch_airpods_dismiss_on_collapse(
            false, false, true, 10_000
        ));
        assert!(should_dispatch_airpods_dismiss_on_collapse(
            false, false, false, 10_000
        ));
        assert!(!should_dispatch_airpods_dismiss_on_collapse(
            true, true, true, 10_000
        ));
        assert!(!should_dispatch_airpods_dismiss_on_collapse(
            false, false, false, 0
        ));
    }

    #[test]
    fn resolve_island_origin_applies_offsets_and_clamps_visible_bounds() {
        // 1920x1080 work area, 900px backing window, 96 DPI (top gap = 8px, inset = 6px, pill = 30px).
        let (cx, cy) = resolve_island_origin(0, 0, 1920, 1080, 900, 96, 6, 30, 0, 0);
        assert_eq!(cx, 510);
        assert_eq!(cy, 8);

        let (nx, ny) = resolve_island_origin(0, 0, 1920, 1080, 900, 96, 6, 30, 120, 40);
        assert_eq!(nx, 630);
        assert_eq!(ny, 48);

        // Negative offset_y stops flush with work_top (y + inset == 0).
        let (_, top_clamped) = resolve_island_origin(0, 0, 1920, 1080, 900, 96, 6, 30, 0, -30);
        assert_eq!(top_clamped, -6);

        // Large horizontal offsets keep capsule center >= 80px from monitor edges.
        let (left_clamped, _) = resolve_island_origin(0, 0, 1000, 800, 900, 96, 6, 30, -800, 0);
        assert_eq!(left_clamped + 450, 80);
        let (right_clamped, _) = resolve_island_origin(0, 0, 1000, 800, 900, 96, 6, 30, 800, 0);
        assert_eq!(right_clamped + 450, 920);

        // Large positive offset_y keeps pill above monitor bottom edge.
        let (_, bottom_clamped) = resolve_island_origin(0, 0, 1920, 100, 900, 96, 6, 30, 0, 200);
        assert_eq!(bottom_clamped + 6 + 30, 100);
    }
}
