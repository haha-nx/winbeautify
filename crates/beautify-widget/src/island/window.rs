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
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    GetWindowLongW, KillTimer, LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassExW,
    SetCursor, SetForegroundWindow, SetTimer, SetWindowLongW, SetWindowPos, ShowWindow,
    TranslateMessage, CHILDID_SELF, EVENT_OBJECT_LOCATIONCHANGE, EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, GWL_EXSTYLE, HTCLIENT, HWND_TOPMOST,
    IDC_ARROW, IDC_HAND, MA_ACTIVATE, MA_NOACTIVATE, MSG, OBJID_WINDOW, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE,
    WA_INACTIVE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_ACTIVATE, WM_APP,
    WM_CAPTURECHANGED, WM_CLOSE, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_SETCURSOR, WM_SETTINGCHANGE, WM_TIMER,
    WINDOW_EX_STYLE, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

use crate::island::layout::{self, IslandHit};
use crate::island::paint::{IslandDrawParams, IslandPainter};
use crate::layout::{screen_top_gap, Metrics, Transport};
use crate::state::WidgetState;
use crate::surface::LayeredSurface;
use crate::window::{easing_for, snap_bar_width, SpectrumMotion, WM_APP_DIRTY, WM_APP_SHUTDOWN};
use crate::{Shared, TransportAction, WidgetAction};

const WINDOW_CLASS: PCWSTR = w!("WinBeautify.Island");
const WM_APP_FOREGROUND: u32 = WM_APP + 51;
const WM_MOUSELEAVE: u32 = 0x02A3;

const TIMER_ANIMATE: usize = 11;
const TIMER_SAFETY: usize = 12;
const TIMER_FULLSCREEN: usize = 13;
const TIMER_PROGRESS: usize = 14;

const ANIMATE_MS: u32 = 16;
const SAFETY_MS: u32 = 1500;
const FULLSCREEN_DEBOUNCE_MS: u32 = 80;
const PROGRESS_TICK_MS: u32 = 125;
const MORPH_EPSILON: f32 = 0.008;
const MORPH_EASING: f32 = 0.28;

#[derive(Debug, Clone, Copy, PartialEq)]
struct IslandGeometry {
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

fn compute_geometry(state: &WidgetState) -> Option<IslandGeometry> {
    let taskbar = shell::primary_taskbar()?;
    let dpi = unsafe { GetDpiForWindow(taskbar) }.max(96);
    let monitor = shell::monitor_rect_of(taskbar)?;
    let work = shell::work_area_of(taskbar).unwrap_or(monitor);
    let metrics = layout::island_metrics(&state.config, dpi);
    let (width, height) = layout::window_size(&state.config, &metrics);
    let x = work.left + (work.width() - width as i32) / 2 + state.config.widget.offset_x;
    let y = work.top + screen_top_gap(dpi) + state.config.widget.offset_y;
    Some(IslandGeometry {
        x,
        y,
        width,
        height,
        dpi,
    })
}

struct IslandPump {
    hwnd: HWND,
    shared: Arc<Shared>,
    surface: Option<LayeredSurface>,
    painter: IslandPainter,
    geometry: Option<IslandGeometry>,
    visible: bool,
    expanded: bool,
    target_expand: f32,
    expand_t: f32,
    pill_width: f32,
    target_pill_width: f32,
    easing: f32,
    animating: bool,
    progress_timer: bool,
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
    fn should_show(state: &WidgetState) -> bool {
        let cfg = &state.config;
        if !cfg.widget.enabled || !cfg.media.enabled || !cfg.media.island_mode {
            return false;
        }
        let has_content = state.media.has_session || state.lyric_width_preview;
        if !has_content {
            return false;
        }
        let monitor = shell::primary_taskbar().and_then(shell::monitor_rect_of);
        !monitor.is_some_and(shell::is_fullscreen_foreground)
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

    fn expand(&mut self) {
        if self.expanded {
            return;
        }
        self.expanded = true;
        self.target_expand = 1.0;
        self.set_noactivate(false);
        unsafe {
            let _ = SetForegroundWindow(self.hwnd);
        }
        self.sync_progress_timer();
        if !self.kick_animation() {
            self.draw();
        }
    }

    fn collapse(&mut self) {
        if !self.expanded && self.target_expand <= 0.0 {
            return;
        }
        self.expanded = false;
        self.target_expand = 0.0;
        self.dragging_seek = false;
        self.hover = None;
        unsafe {
            let _ = ReleaseCapture();
        }
        self.set_noactivate(true);
        self.sync_progress_timer();
        if !self.kick_animation() {
            self.draw();
        }
    }

    fn sync_visibility(&mut self, state: &WidgetState) -> bool {
        let want_show = Self::should_show(state);
        if !want_show {
            if self.visible {
                self.visible = false;
                self.expanded = false;
                self.target_expand = 0.0;
                self.expand_t = 0.0;
                self.dragging_seek = false;
                self.hover = None;
                self.set_noactivate(true);
                unsafe {
                    let _ = ReleaseCapture();
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
                self.sync_progress_timer();
            }
            return false;
        }
        if !self.visible {
            self.visible = true;
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        }
        true
    }

    fn measure_pill(&mut self, state: &WidgetState, metrics: &Metrics) -> f32 {
        let line = state.island_pill_line().unwrap_or_default();
        if line.is_empty() {
            return layout::collapsed_width(&state.config, metrics, 0.0, state.lyric_width_preview);
        }
        let text_w = match self.pill_cache.as_ref() {
            Some((cached, s, w)) if *cached == line && (s - metrics.scale).abs() <= f32::EPSILON => *w,
            _ => {
                let w = self.painter.measure_pill_line(&line, metrics.scale);
                self.pill_cache = Some((line, metrics.scale, w));
                w
            }
        };
        layout::collapsed_width(&state.config, metrics, text_w, state.lyric_width_preview)
    }

    fn sync_state(&mut self) -> bool {
        let state = self.shared.snapshot();
        let was_visible = self.visible;
        if !self.sync_visibility(&state) {
            return false;
        }
        let Some(geometry) = compute_geometry(&state) else {
            self.surface = None;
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
            match unsafe { LayeredSurface::new(self.hwnd, geometry.width as i32, geometry.height as i32) } {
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
        self.target_pill_width = self.measure_pill(&state, &metrics);
        if !was_visible {
            self.pill_width = self.target_pill_width;
        } else {
            self.pill_width = snap_bar_width(self.pill_width, self.target_pill_width);
        }
        self.easing = easing_for(state.config.widget.animation_ms);
        self.target_spectrum = state.spectrum_bars();
        self.sync_progress_timer();
        moved || size_changed
    }

    fn sync_progress_timer(&mut self) {
        let state = self.shared.snapshot();
        let want = self.visible
            && self.expanded
            && !self.dragging_seek
            && state.media.has_session
            && state.is_playing();
        if want && !self.progress_timer {
            self.progress_timer = true;
            unsafe { SetTimer(Some(self.hwnd), TIMER_PROGRESS, PROGRESS_TICK_MS, None) };
        } else if !want && self.progress_timer {
            self.progress_timer = false;
            unsafe { KillTimer(Some(self.hwnd), TIMER_PROGRESS).ok() };
        }
    }

    fn kick_animation(&mut self) -> bool {
        let needs_morph = (self.target_expand - self.expand_t).abs() > MORPH_EPSILON;
        let needs_width = (self.target_pill_width - self.pill_width).abs() > crate::layout::WIDTH_EPSILON;
        let needs_spec = self.spectrum_motion.needs_step(&self.target_spectrum);
        if !needs_morph && !needs_width && !needs_spec {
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
            if at.elapsed() < Duration::from_millis(650) {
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

    fn hit_test(&self, x: f32, y: f32, state: &WidgetState) -> Option<IslandHit> {
        let geom = self.geometry?;
        let metrics = layout::island_metrics(&state.config, geom.dpi);
        let (shell, _) =
            layout::morphed_shell(geom.window_rect(), self.pill_width, self.expand_t, &metrics);
        layout::hit_test(
            shell,
            self.expand_t,
            state.config.media.enabled && state.config.media.show_spectrum,
            x,
            y,
            &metrics,
        )
    }

    fn seek_from_local_x(&mut self, x: f32, state: &WidgetState) -> Option<i64> {
        let geom = self.geometry?;
        let metrics = layout::island_metrics(&state.config, geom.dpi);
        let (shell, _) =
            layout::morphed_shell(geom.window_rect(), self.pill_width, self.expand_t, &metrics);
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
        let pill_w = if self.pill_width > 0.0 {
            self.pill_width
        } else {
            self.target_pill_width
        };
        let expand_t = self.expand_t;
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
                pill_width: pill_w,
                expand_t,
                position_ms: pos_ms,
                hover,
                dragging_seek,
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
        visible: false,
        expanded: false,
        target_expand: 0.0,
        expand_t: 0.0,
        pill_width: 0.0,
        target_pill_width: 0.0,
        easing: 0.28,
        animating: false,
        progress_timer: false,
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
    let hooks = install_fullscreen_hooks();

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
    unsafe {
        KillTimer(Some(hwnd), TIMER_ANIMATE).ok();
        KillTimer(Some(hwnd), TIMER_SAFETY).ok();
        KillTimer(Some(hwnd), TIMER_FULLSCREEN).ok();
        KillTimer(Some(hwnd), TIMER_PROGRESS).ok();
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

fn with_pump<R>(f: impl FnOnce(&mut IslandPump) -> R) -> Option<R> {
    ISLAND_PUMP.with(|slot| slot.borrow_mut().as_mut().map(f))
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
                if (!was_visible && pump.visible) || moved || !pump.kick_animation() {
                    pump.draw();
                } else {
                    pump.kick_animation();
                }
            });
            LRESULT(0)
        }
        WM_APP_FOREGROUND => {
            unsafe { KillTimer(Some(hwnd), TIMER_FULLSCREEN).ok() };
            with_pump(|pump| {
                let was_visible = pump.visible;
                pump.sync_state();
                if pump.visible && !was_visible {
                    pump.draw();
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
                matches!(
                    pump.hover,
                    Some(IslandHit::Expand)
                        | Some(IslandHit::Collapse)
                        | Some(IslandHit::Progress)
                        | Some(IslandHit::Transport(_))
                )
            })
            .unwrap_or(false);
            unsafe {
                if let Ok(cursor) = LoadCursorW(None, if interactive { IDC_HAND } else { IDC_ARROW })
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
                    pump.seek_from_local_x(lx, &state);
                    pump.draw();
                    return;
                }
                let hit = pump.hit_test(lx, ly, &state);
                if pump.hover != hit {
                    pump.hover = hit;
                    pump.draw();
                }
            });
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with_pump(|pump| {
                pump.tracking_leave = false;
                if pump.hover.take().is_some() && !pump.dragging_seek {
                    pump.draw();
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let outcome = with_pump(|pump| {
                let (lx, ly) = local_cursor(pump)?;
                let state = pump.shared.snapshot();
                let hit = pump.hit_test(lx, ly, &state)?;
                match hit {
                    IslandHit::Expand => {
                        pump.expand();
                        None
                    }
                    IslandHit::Collapse => {
                        pump.collapse();
                        None
                    }
                    IslandHit::Progress => {
                        if state.media.duration_ms > 0 {
                            pump.dragging_seek = true;
                            pump.sync_progress_timer();
                            let _ = unsafe { SetCapture(hwnd) };
                            let _ = pump.seek_from_local_x(lx, &state);
                            pump.draw();
                        }
                        None
                    }
                    IslandHit::Transport(t) => {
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

            if let Some(action) = outcome {
                with_pump(|pump| pump.shared.dispatch(action));
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let commit_seek = with_pump(|pump| {
                if !pump.dragging_seek {
                    return None;
                }
                pump.dragging_seek = false;
                unsafe {
                    let _ = ReleaseCapture();
                }
                let state = pump.shared.snapshot();
                let target_ms = local_cursor(pump)
                    .and_then(|(lx, _)| pump.seek_from_local_x(lx, &state))
                    .unwrap_or_else(|| {
                        ((pump.drag_ratio * state.media.duration_ms.max(0) as f32).round() as i64)
                            .clamp(0, state.media.duration_ms.max(0))
                    });
                pump.optimistic_seek = Some((target_ms, Instant::now()));
                pump.sync_progress_timer();
                pump.draw();
                Some(WidgetAction::Seek(target_ms))
            })
            .flatten();
            if let Some(action) = commit_seek {
                with_pump(|pump| pump.shared.dispatch(action));
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            with_pump(|pump| {
                if pump.dragging_seek {
                    pump.dragging_seek = false;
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

                        let d_exp = pump.target_expand - pump.expand_t;
                        if d_exp.abs() <= MORPH_EPSILON {
                            pump.expand_t = pump.target_expand;
                        } else {
                            pump.expand_t += d_exp * MORPH_EASING;
                            if (pump.target_expand - pump.expand_t).abs() <= MORPH_EPSILON {
                                pump.expand_t = pump.target_expand;
                            } else {
                                active = true;
                            }
                        }

                        let dw = pump.target_pill_width - pump.pill_width;
                        if dw.abs() <= crate::layout::WIDTH_EPSILON {
                            pump.pill_width = pump.target_pill_width;
                        } else {
                            pump.pill_width += dw * pump.easing;
                            if (pump.target_pill_width - pump.pill_width).abs()
                                <= crate::layout::WIDTH_EPSILON
                            {
                                pump.pill_width = pump.target_pill_width;
                            } else {
                                active = true;
                            }
                        }

                        if pump.spectrum_motion.step(&pump.target_spectrum) {
                            active = true;
                        }

                        if !active {
                            pump.animating = false;
                            unsafe { KillTimer(Some(hwnd), TIMER_ANIMATE).ok() };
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
                        pump.sync_state();
                        if pump.visible && !was_vis {
                            pump.draw();
                        }
                    });
                }
                TIMER_PROGRESS => {
                    with_pump(|pump| {
                        if pump.visible && pump.expanded && !pump.dragging_seek {
                            pump.draw();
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
