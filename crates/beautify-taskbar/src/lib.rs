//! Taskbar transparency module.
//!
//! # Why a dedicated thread
//!
//! Both `SetWinEventHook` callbacks and the `TaskbarCreated` broadcast require a
//! thread that owns a window and pumps messages. Rather than impose that on the
//! host, the module spawns one thread with a hidden top-level window and a
//! classic `GetMessage` loop, and exposes a lock-free "please re-apply" poke to
//! the outside world.
//!
//! # Why the debounce
//!
//! `EVENT_OBJECT_LOCATIONCHANGE` fires for every window drag, so reacting
//! inline would mean thousands of `EnumWindows` sweeps per second. Instead the
//! hook only sets a dirty flag and arms a short one-shot timer; the expensive
//! recomputation happens once the user stops moving things.

pub mod accent;
pub mod ffi;
pub mod inject;
pub mod restart;
pub mod shell;
pub mod theme;
pub mod winver;

use accent::{AccentApplicator, Backdrop};
// The shell restart is the one piece of this crate other modules call for
// directly (the update helper); keep it reachable without naming the module.
pub use restart::restart_explorer;
use beautify_core::config::{Config, TaskbarMode};
use beautify_core::event::Event;
use beautify_core::geometry::Rect;
use beautify_core::model::{TaskbarState, TaskbarVisualState};
use beautify_core::module::{Module, ModuleContext, ModuleResult};
use beautify_taskbar_tap::protocol::{BrushKind, CommandKind, TapCommand};
use parking_lot::{Mutex, RwLock};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    PostMessageW, PostQuitMessage, RegisterClassExW, SetTimer, KillTimer, TranslateMessage,
    HMENU, MSG, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_NCCREATE, WM_TIMER,
    WNDCLASSEXW, WS_POPUP, GWLP_USERDATA, SetWindowLongPtrW,
    EVENT_OBJECT_LOCATIONCHANGE, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, OBJID_WINDOW, CHILDID_SELF, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

/// Posted to the pump window when the config changed and the backdrop should be
/// re-evaluated right away.
const WM_APP_REAPPLY: u32 = WM_APP + 1;
/// Posted to tear the pump down.
const WM_APP_SHUTDOWN: u32 = WM_APP + 2;
/// Posted by the shared host `WindowEventHub` on foreground/window state changes.
const WM_APP_WIN_EVENT: u32 = WM_APP + 3;
/// One-shot debounce timer.
const TIMER_DEBOUNCE: usize = 1;
/// Safety-net timer that catches shell changes we have no hook for.
const TIMER_SAFETY: usize = 2;
const DEBOUNCE_MS: u32 = 120;
const SAFETY_MS: u32 = 3000;

/// Minimum spacing between TAP injection attempts; each attempt can block its
/// own thread for up to the ready timeout, so this must stay above it or
/// attempts would pile up.
const INJECT_RETRY_INTERVAL: Duration = Duration::from_secs(30);

const WINDOW_CLASS: PCWSTR = w!("WinBeautify.TaskbarHost");

/// Configuration the pump thread reads. Written by [`TaskbarModule::apply`] on
/// the host thread, read on the pump thread.
#[derive(Debug, Clone, PartialEq)]
struct Desired {
    enabled: bool,
    mode: TaskbarMode,
    color: beautify_core::geometry::Color,
    opacity: f32,
    show_hairline: bool,
    apply_secondary: bool,
    dynamic_mode: bool,
    dynamic_override: TaskbarMode,
    hide_on_fullscreen: bool,
    restore_on_exit: bool,
}

impl Default for Desired {
    fn default() -> Self {
        let d = beautify_core::config::TaskbarConfig::default();
        Self {
            enabled: false,
            mode: d.mode,
            color: d.color,
            opacity: d.opacity,
            show_hairline: d.show_hairline,
            apply_secondary: d.apply_to_secondary,
            dynamic_mode: d.dynamic_mode,
            dynamic_override: d.dynamic_mode_override,
            hide_on_fullscreen: d.hide_on_fullscreen,
            restore_on_exit: d.restore_on_exit,
        }
    }
}

impl Desired {
    fn from_config(cfg: &Config) -> Self {
        Self {
            enabled: cfg.taskbar.enabled,
            mode: cfg.taskbar.mode,
            color: cfg.taskbar.color,
            opacity: cfg.taskbar.opacity,
            show_hairline: cfg.taskbar.show_hairline,
            apply_secondary: cfg.taskbar.apply_to_secondary,
            dynamic_mode: cfg.taskbar.dynamic_mode,
            dynamic_override: cfg.taskbar.dynamic_mode_override,
            hide_on_fullscreen: cfg.taskbar.hide_on_fullscreen,
            restore_on_exit: cfg.taskbar.restore_on_exit,
        }
    }
}

/// State shared between the host thread and the pump thread.
struct Shared {
    desired: RwLock<Desired>,
    bus: RwLock<Option<beautify_core::event::EventBus>>,
    pump_hwnd: AtomicIsize,
    pump_thread: AtomicU32,
    dark_theme: AtomicBool,
    /// Message-only window of the injected TAP, `0` while absent.
    tap_window: AtomicIsize,
    /// Rate limiting for `inject` attempts.
    last_inject_attempt: Mutex<Option<Instant>>,
    /// Set to true once the thread has finished its teardown.
    stopped: AtomicBool,
    /// When true, the host process drives window events via [`TaskbarModule::notify_window_event`]
    /// so this pump does not register duplicate global `SetWinEventHook` hooks.
    external_window_events: AtomicBool,
}

impl Shared {
    fn post(&self, message: u32) {
        let raw = self.pump_hwnd.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = HWND(raw as *mut core::ffi::c_void);
            unsafe {
                let _ = PostMessageW(Some(hwnd), message, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Resolve the TAP control channel for this evaluation: reuse the known
    /// window, adopt one left over from a previous run, or start an
    /// injection on a helper thread. `None` means "not available *yet*" —
    /// the legacy accent path stays in charge until the channel exists.
    fn resolve_tap(shared: &Arc<Shared>, primary: Option<HWND>) -> Option<HWND> {
        if !winver::taskbar_ignores_composition_requests() {
            // Pre-22H2 taskbars still honour composition requests.
            return None;
        }

        let mut window = shared.tap_window.load(Ordering::Acquire);
        if window != 0 && !inject::channel_alive(HWND(window as *mut core::ffi::c_void)) {
            shared.tap_window.store(0, Ordering::Release);
            window = 0;
        }
        if window == 0 {
            if let Some(found) = inject::find_channel() {
                shared.tap_window.store(found.0 as isize, Ordering::Release);
                window = found.0 as isize;
            } else if let Some(bar) = primary {
                Shared::try_inject(shared, bar);
            }
        }
        (window != 0).then_some(HWND(window as *mut core::ffi::c_void))
    }

    /// Kick off one TAP injection on a helper thread, rate limited so explorer
    /// restarts cannot turn the safety timer into an injection storm.
    fn try_inject(shared: &Arc<Shared>, taskbar: HWND) {
        {
            let mut last = shared.last_inject_attempt.lock();
            if last.is_some_and(|at| at.elapsed() < INJECT_RETRY_INTERVAL) {
                return;
            }
            *last = Some(Instant::now());
        }
        let thread_shared = Arc::clone(shared);
        let taskbar_raw = taskbar.0 as isize;
        let spawned = std::thread::Builder::new()
            .name("wb-tap-inject".into())
            .spawn(move || {
                let taskbar = HWND(taskbar_raw as *mut core::ffi::c_void);
                let hook = match inject::inject(taskbar) {
                    Ok(hook) => hook,
                    Err(err) => {
                        tracing::warn!("taskbar TAP injection failed: {err}");
                        return;
                    }
                };
                // The command window appears once the TAP has seen its first
                // visual tree; give it a moment.
                let mut found = None;
                for _ in 0..50 {
                    if let Some(window) = inject::find_channel() {
                        found = Some(window);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                match found {
                    Some(window) => {
                        thread_shared
                            .tap_window
                            .store(window.0 as isize, Ordering::Release);
                        // The TAP is live, so the framework holds the DLL and
                        // the hook has done its job. See `inject::Hook`.
                        hook.remove();
                        tracing::info!("taskbar TAP channel established");
                    }
                    None => {
                        // Leave the hook installed rather than risk unmapping a
                        // DLL whose threads may still be inside the framework.
                        tracing::warn!("TAP connected but its command window never appeared")
                    }
                }
            });
        if spawned.is_err() {
            // Allow a retry on the next evaluation.
            *shared.last_inject_attempt.lock() = None;
        }
    }

    /// Forget the channel (explorer restarted, or we are shutting down).
    fn drop_tap(shared: &Arc<Shared>) {
        shared.tap_window.store(0, Ordering::Release);
    }
}

/// What one taskbar should look like right now.
///
/// Kept per taskbar rather than per evaluation: the fullscreen guard and
/// dynamic mode are properties of the monitor a taskbar sits on, so on a
/// two-screen setup the primary's state has nothing to say about the other
/// taskbar.
#[derive(Debug, Clone, PartialEq)]
struct BarPlan {
    bar: HWND,
    mode: TaskbarMode,
    state: TaskbarVisualState,
    /// Auto-hidden and retracted: report the state, but leave the window alone.
    skip_apply: bool,
}

/// What the module decided for a given moment, kept so the safety timer can
/// skip work when nothing moved. `primary` is part of the key so an explorer
/// restart (same geometry, new windows) is never mistaken for "unchanged".
#[derive(Debug, Clone, PartialEq)]
struct Applied {
    plans: Vec<BarPlan>,
    geometry: Option<Rect>,
    tap: bool,
    primary: isize,
}

/// Taskbar transparency module.
pub struct TaskbarModule {
    shared: Arc<Shared>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Default for TaskbarModule {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskbarModule {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                desired: RwLock::new(Desired::default()),
                bus: RwLock::new(None),
                pump_hwnd: AtomicIsize::new(0),
                pump_thread: AtomicU32::new(0),
                dark_theme: AtomicBool::new(true),
                tap_window: AtomicIsize::new(0),
                last_inject_attempt: Mutex::new(None),
                stopped: AtomicBool::new(false),
                external_window_events: AtomicBool::new(false),
            }),
            thread: Mutex::new(None),
        }
    }

    /// Current taskbar rectangle, for the widget bar host to position against.
    pub fn taskbar_rect() -> Option<Rect> {
        shell::primary_taskbar().and_then(shell::window_rect)
    }

    /// Set by the UI when Windows switches between light and dark.
    pub fn set_dark_theme(&self, dark: bool) {
        self.shared.dark_theme.store(dark, Ordering::Relaxed);
        self.shared.post(WM_APP_REAPPLY);
    }

    /// True while the pump thread is up and the accent is being managed.
    pub fn is_running(&self) -> bool {
        self.shared.pump_hwnd.load(Ordering::Acquire) != 0
    }

    /// Delegate global `SetWinEventHook` listening to the host's shared hub.
    pub fn set_external_window_events(&self, external: bool) {
        self.shared
            .external_window_events
            .store(external, Ordering::Release);
    }

    /// Receive a foreground/minimize (`immediate = true`) or debounced move/resize event.
    pub fn notify_window_event(&self, immediate: bool) {
        let raw = self.shared.pump_hwnd.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = HWND(raw as *mut core::ffi::c_void);
            unsafe {
                let _ = PostMessageW(
                    Some(hwnd),
                    WM_APP_WIN_EVENT,
                    WPARAM(usize::from(immediate)),
                    LPARAM(0),
                );
            }
        }
    }
}

impl Module for TaskbarModule {
    fn name(&self) -> &'static str {
        "taskbar"
    }

    fn is_enabled(&self, config: &Config) -> bool {
        config.taskbar.enabled
    }

    fn start(&self, ctx: ModuleContext) -> ModuleResult {
        let mut guard = self.thread.lock();
        if guard.is_some() {
            return Ok(());
        }
        *self.shared.bus.write() = Some(ctx.bus.clone());
        *self.shared.desired.write() = Desired::from_config(&ctx.config.get());
        self.shared.stopped.store(false, Ordering::Release);

        let shared = Arc::clone(&self.shared);
        let handle = std::thread::Builder::new()
            .name("wb-taskbar".into())
            .spawn(move || {
                if let Err(e) = run_pump(shared) {
                    tracing::error!("taskbar pump thread exited: {e}");
                }
            })?;
        *guard = Some(handle);
        Ok(())
    }

    fn apply(&self, config: &Config) -> ModuleResult {
        // The registry only calls `apply` while the module is enabled, so the
        // pump is guaranteed to be up here.
        let next = Desired::from_config(config);
        let mut guard = self.shared.desired.write();
        let changed = *guard != next;
        *guard = next;
        drop(guard);
        if changed {
            self.shared.post(WM_APP_REAPPLY);
        }
        Ok(())
    }

    fn stop(&self) -> ModuleResult {
        // Take the handle out before joining: the pump thread never touches
        // `thread`, but holding this lock across a join would block a
        // concurrent start.
        let Some(handle) = self.thread.lock().take() else {
            return Ok(());
        };
        self.shared.post(WM_APP_SHUTDOWN);
        let _ = handle.join();
        Ok(())
    }
}

impl Drop for TaskbarModule {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

// Thread-local handle to the shared state, so `wndproc` can reach it without
// the `GWLP_USERDATA` dance. The window lives on this thread for its whole
// life, so there is exactly one value.
thread_local! {
    static PUMP: std::cell::RefCell<Option<Arc<Shared>>> =
        const { std::cell::RefCell::new(None) };
}

fn run_pump(shared: Arc<Shared>) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    unsafe {
        // The taskbar is a per-monitor-DPI window; without this the rect we read
        // back would be virtualised on mixed-DPI setups.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // WinEvent hooks need an initialized apartment on the pumping thread.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let instance = unsafe { GetModuleHandleW(None)? };
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: instance.into(),
        lpszClassName: WINDOW_CLASS,
        ..Default::default()
    };
    // A re-registration after a restart is harmless; ignore the error.
    unsafe { RegisterClassExW(&class) };

    PUMP.with(|slot| *slot.borrow_mut() = Some(Arc::clone(&shared)));

    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            WINDOW_CLASS,
            w!("WinBeautify"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            Option::<HMENU>::None,
            Some(instance.into()),
            None,
        )
    }?;

    shared
        .pump_hwnd
        .store(hwnd.0 as isize, Ordering::Release);
    shared
        .pump_thread
        .store(unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }, Ordering::Release);

    let mut hooks: Vec<HWINEVENTHOOK> = Vec::with_capacity(2);
    if !shared.external_window_events.load(Ordering::Acquire) {
        // Foreground changes drive the fullscreen and dynamic-mode checks.
        let foreground = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_MINIMIZEEND,
                None,
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if !foreground.is_invalid() {
            hooks.push(foreground);
        }
        // Window moves/resizes drive "did something get maximised?".
        let location = unsafe {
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
        if !location.is_invalid() {
            hooks.push(location);
        }
    }
    let _ = EVENT_SYSTEM_MINIMIZESTART;

    unsafe {
        SetTimer(Some(hwnd), TIMER_SAFETY, SAFETY_MS, None);
    }

    tracing::debug!("taskbar pump ready (hwnd={:?})", hwnd.0);
    // Evaluate once at startup so the accent is on screen immediately.
    evaluate_and_apply(&shared, hwnd);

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
    // Always hand the XAML taskbar back to the shell: the TAP outlives this
    // module in explorer, and its own worker-death watcher only covers a host
    // crash, not a clean module stop.
    let tap = shared.tap_window.load(Ordering::Acquire);
    if tap != 0 {
        let mut cmd = beautify_taskbar_tap::protocol::TapCommand::new(
            beautify_taskbar_tap::protocol::CommandKind::RestoreAll,
        );
        cmd.worker_pid = std::process::id();
        let _ = inject::send(HWND(tap as *mut core::ffi::c_void), &cmd);
        Shared::drop_tap(&shared);
    }
    // Hand the legacy accent back to Windows unless the user explicitly asked
    // to keep the effect applied after we exit.
    if shared.desired.read().restore_on_exit {
        APPLICATOR.with(|slot| slot.borrow_mut().reset_all());
    }
    unsafe {
        KillTimer(Some(hwnd), TIMER_DEBOUNCE).ok();
        KillTimer(Some(hwnd), TIMER_SAFETY).ok();
        let _ = DestroyWindow(hwnd);
    }
    // Drop the cached state: a restart must re-evaluate from scratch.
    LAST.with(|slot| *slot.borrow_mut() = None);
    shared.pump_hwnd.store(0, Ordering::Release);
    shared.stopped.store(true, Ordering::Release);
    PUMP.with(|slot| *slot.borrow_mut() = None);
    tracing::debug!("taskbar pump stopped");
    Ok(())
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let _ = unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 1isize)
            };
            LRESULT(1)
        }
        WM_TIMER => {
            let id = wparam.0;
            let shared = PUMP.with(|s| s.borrow().clone());
            if let Some(shared) = shared {
                match id {
                    TIMER_DEBOUNCE => {
                        unsafe { KillTimer(Some(hwnd), TIMER_DEBOUNCE).ok() };
                        evaluate_and_apply(&shared, hwnd);
                    }
                    TIMER_SAFETY => evaluate_and_apply(&shared, hwnd),
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_APP_REAPPLY => {
            // Force a full re-evaluation by dropping the cached state.
            if let Some(shared) = PUMP.with(|s| s.borrow().clone()) {
                LAST.with(|slot| *slot.borrow_mut() = None);
                evaluate_and_apply(&shared, hwnd);
            }
            LRESULT(0)
        }
        WM_APP_WIN_EVENT => {
            if let Some(shared) = PUMP.with(|s| s.borrow().clone()) {
                if wparam.0 != 0 {
                    unsafe { KillTimer(Some(hwnd), TIMER_DEBOUNCE).ok() };
                    evaluate_and_apply(&shared, hwnd);
                } else {
                    unsafe { SetTimer(Some(hwnd), TIMER_DEBOUNCE, DEBOUNCE_MS, None) };
                }
            }
            LRESULT(0)
        }
        WM_APP_SHUTDOWN | WM_CLOSE => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    // Window-level events only: this drops the torrent of cursor and child-object
    // notifications that would otherwise wake us on every mouse move.
    if id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 {
        return;
    }
    let Some(shared) = PUMP.with(|s| s.borrow().clone()) else {
        return;
    };

    // A foreground change is decisive enough to act on immediately; a mere move
    // only arms the debounce.
    let immediate = event == EVENT_SYSTEM_FOREGROUND
        || event == EVENT_SYSTEM_MINIMIZESTART
        || event == EVENT_SYSTEM_MINIMIZEEND;

    let pump = HWND(shared.pump_hwnd.load(Ordering::Acquire) as *mut core::ffi::c_void);
    if immediate {
        unsafe { KillTimer(Some(pump), TIMER_DEBOUNCE).ok() };
        evaluate_and_apply(&shared, pump);
    } else {
        unsafe { SetTimer(Some(pump), TIMER_DEBOUNCE, DEBOUNCE_MS, None) };
    }
    let _ = hwnd;
}

thread_local! {
    // Last applied state, used to skip redundant DWM round-trips.
    static LAST: std::cell::RefCell<Option<Applied>> = const { std::cell::RefCell::new(None) };
    // Whether the last apply actually reached the taskbar. A TAP that has not
    // claimed one reports failure, and that has to be retried even when nothing
    // else changed.
    static LAST_DELIVERED: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    // Cached applicator so the "touched windows" list survives evaluations.
    static APPLICATOR: std::cell::RefCell<AccentApplicator> =
        std::cell::RefCell::new(AccentApplicator::new());
    // Whether DWM accepts `DWMWA_SYSTEMBACKDROP_TYPE` here.
    static MICA_OK: std::cell::RefCell<Option<bool>> = const { std::cell::RefCell::new(None) };
}

/// Resolve what one taskbar should look like, judged against its own monitor.
///
/// The fullscreen guard and dynamic mode are per-monitor questions: a game on
/// the second screen must not restore the first screen's taskbar, and a window
/// maximised on the first must not push the second into the dynamic material.
fn plan_for(bar: HWND, desired: &Desired, autohide: bool) -> BarPlan {
    let geometry = shell::window_rect(bar);
    let monitor = shell::monitor_rect_of(bar).unwrap_or(Rect::new(0, 0, 0, 0));

    let (mode, state, skip_apply) = if !desired.enabled {
        (TaskbarMode::Normal, TaskbarVisualState::Disabled, false)
    } else if desired.hide_on_fullscreen
        && !monitor.is_empty()
        && shell::is_fullscreen_foreground(monitor)
    {
        (TaskbarMode::Normal, TaskbarVisualState::Fullscreen, false)
    } else if autohide
        && geometry
            .map(|r| r.top >= monitor.bottom)
            .unwrap_or(false)
    {
        // Retracted. Reapplying the accent now would be visible as a flash when
        // the taskbar slides back out, so leave the window alone — but still
        // report the geometry, because the widget bar needs to hide itself.
        (desired.mode, TaskbarVisualState::Hidden, true)
    } else if desired.dynamic_mode && !monitor.is_empty() && shell::any_maximized_on(monitor) {
        (desired.dynamic_override, TaskbarVisualState::Dynamic, false)
    } else {
        (desired.mode, TaskbarVisualState::Applied, false)
    };

    BarPlan {
        bar,
        mode,
        state,
        skip_apply,
    }
}

/// Recompute the desired visual state and push it to the taskbars.
fn evaluate_and_apply(shared: &Arc<Shared>, hwnd: HWND) {
    let desired = shared.desired.read().clone();
    let dark = shared.dark_theme.load(Ordering::Relaxed);

    let bars = shell::all_taskbars();
    let bars: Vec<HWND> = if desired.apply_secondary {
        bars
    } else {
        bars.into_iter().take(1).collect()
    };

    let primary = bars.first().copied();
    let geometry = primary.and_then(shell::window_rect);
    let autohide = shell::is_autohide_enabled();

    // Each taskbar is judged against its own monitor, and every one of them is
    // planned on every pass: a state that belongs to one monitor's taskbar must
    // not be written to the other's.
    let plans: Vec<BarPlan> = bars
        .iter()
        .map(|bar| plan_for(*bar, &desired, autohide))
        .collect();

    let tap_window = Shared::resolve_tap(shared, primary);
    let applied = Applied {
        plans: plans.clone(),
        geometry,
        tap: tap_window.is_some(),
        primary: primary.map(|h| h.0 as isize).unwrap_or(0),
    };

    // Apply when the desired state changed, or when the last TAP command was not
    // applied — the TAP answers false until it has claimed a taskbar, which is how
    // a taskbar that predates the injection looks. Skipping that retry would leave
    // the taskbar untouched until something else changed.
    //
    // Acrylic is re-applied on every pass regardless: the shell occasionally
    // drops a foreign brush (theme change, monitor wake), and the mod ecosystem
    // around the taskbar works around it the same way — by re-applying.
    let unchanged = LAST.with(|slot| slot.borrow().as_ref() == Some(&applied));
    let retry = LAST_DELIVERED.with(|cell| !cell.get());
    let acrylic = plans
        .iter()
        .any(|plan| plan.mode == TaskbarMode::Acrylic && !plan.skip_apply);
    if unchanged && !retry && !acrylic {
        return;
    }

    let delivered = match tap_window {
        Some(channel) => {
            // The XAML fill only covers the island. The taskbar *window* paints
            // its own surface underneath, and while that one is opaque the island
            // cannot show what is behind it — a fully transparent fill just
            // reveals the window's own black. So ask for a transparent window
            // accent as well: the same DWM accent the pre-22H2 path uses, with
            // nothing in it. The tint itself comes from the XAML fill.
            let clear_backdrop = Backdrop::new(TaskbarMode::Clear, desired.color, 0.0);
            APPLICATOR.with(|slot| {
                let mut applicator = slot.borrow_mut();
                applicator.prune();
                for plan in plans.iter().filter(|plan| !plan.skip_apply) {
                    applicator.apply(plan.bar, &clear_backdrop, dark, false);
                }
            });
            apply_via_tap(shared, channel, &plans, &desired)
        }
        None => {
            if !plans.iter().all(|plan| plan.skip_apply) {
                let mica_ok = MICA_OK.with(|cell| {
                    let mut slot = cell.borrow_mut();
                    *slot.get_or_insert_with(|| {
                        primary.map(AccentApplicator::probe_mica).unwrap_or(false)
                    })
                });

                APPLICATOR.with(|slot| {
                    let mut applicator = slot.borrow_mut();
                    applicator.prune();
                    for plan in plans.iter().filter(|plan| !plan.skip_apply) {
                        if plan.mode == TaskbarMode::Normal {
                            applicator.reset(plan.bar);
                        } else {
                            let backdrop =
                                Backdrop::new(plan.mode, desired.color, desired.opacity);
                            applicator.apply(plan.bar, &backdrop, dark, mica_ok);
                        }
                    }
                });
            }
            true
        }
    };

    let publish_needed = !unchanged || retry;
    LAST.with(|slot| *slot.borrow_mut() = Some(applied.clone()));
    LAST_DELIVERED.with(|cell| cell.set(delivered));

    if publish_needed {
        if let Some(bus) = shared.bus.read().clone() {
            // The reported state is the primary taskbar's: the settings page shows
            // one status line, and the primary is the one every setup has.
            let (state, effective_mode) = plans
                .first()
                .map(|plan| (plan.state, plan.mode))
                .unwrap_or((TaskbarVisualState::Disabled, TaskbarMode::Normal));
            bus.publish(&Event::TaskbarChanged(Arc::new(TaskbarState {
                state,
                mode: effective_mode.id().to_string(),
                secondary_bars: bars.len().saturating_sub(1) as u32,
                rect: geometry,
                autohide,
                shell_managed: tap_window.is_none()
                    && winver::taskbar_ignores_composition_requests(),
            })));
        }
        warn_if_ignored(
            plans.first().map(|plan| plan.mode).unwrap_or(TaskbarMode::Normal),
            tap_window.is_some(),
        );
    }
    let _ = hwnd;
    tracing::debug!(
        bars = bars.len(),
        tap = tap_window.is_some(),
        plans = ?plans
            .iter()
            .map(|plan| (plan.bar.0 as isize, plan.mode.id(), plan.state))
            .collect::<Vec<_>>(),
        dpi = primary.map(|h| unsafe { GetDpiForWindow(h) }).unwrap_or(0),
        "taskbar backdrop applied"
    );
}

/// Push the resolved visual state through the injected TAP.
///
/// One command per taskbar, each carrying that taskbar's own mode: the plans
/// are per monitor, so two taskbars can legitimately want different materials
/// at the same moment.
///
/// Clear keeps the configured tint with zero alpha (fully transparent over
/// the zeroed window surface), Opaque forces full alpha, Acrylic and Blur
/// carry the user's opacity. Mica has no XAML counterpart in the TAP — the
/// DWM material would be covered by the island anyway — so it falls back to
/// acrylic with a one-time warning.
fn apply_via_tap(
    shared: &Arc<Shared>,
    channel: HWND,
    plans: &[BarPlan],
    desired: &Desired,
) -> bool {
    let alpha = (desired.opacity.clamp(0.0, 1.0) * 255.0).round() as u32;
    let rgb = (u32::from(desired.color.r) << 16)
        | (u32::from(desired.color.g) << 8)
        | u32::from(desired.color.b);

    let mut delivered = true;
    for plan in plans.iter().filter(|plan| !plan.skip_apply) {
        let bar = plan.bar;
        let mut cmd = match plan.mode {
            TaskbarMode::Normal => TapCommand::new(CommandKind::Restore),
            TaskbarMode::Clear => {
                let mut cmd = TapCommand::new(CommandKind::Set);
                cmd.brush = BrushKind::Solid as u32;
                cmd.argb = rgb; // alpha 0: fully transparent
                cmd
            }
            TaskbarMode::Opaque => {
                let mut cmd = TapCommand::new(CommandKind::Set);
                cmd.brush = BrushKind::Solid as u32;
                cmd.argb = 0xFF00_0000 | rgb;
                cmd
            }
            TaskbarMode::Acrylic => {
                let mut cmd = TapCommand::new(CommandKind::Set);
                cmd.brush = BrushKind::Acrylic as u32;
                cmd.argb = (alpha << 24) | rgb;
                cmd
            }
            TaskbarMode::Blur => {
                let mut cmd = TapCommand::new(CommandKind::Set);
                cmd.brush = BrushKind::Blur as u32;
                cmd.argb = (alpha << 24) | rgb;
                cmd.blur_amount = 10.0;
                cmd
            }
            TaskbarMode::Mica => {
                warn_mica_fallback();
                let mut cmd = TapCommand::new(CommandKind::Set);
                cmd.brush = BrushKind::Acrylic as u32;
                cmd.argb = (alpha << 24) | rgb;
                cmd
            }
        };
        cmd.taskbar = bar.0 as usize;
        cmd.worker_pid = std::process::id();
        delivered &= inject::send(channel, &cmd);

        // The hairline is independent of the backdrop mode, so it is its own
        // command sent after the fill: in 跟随系统 the command above is a
        // `Restore`, which puts the shell's own line back, and hiding it has to
        // happen after that rather than instead of it.
        //
        // Best effort, and deliberately *not* folded into `delivered`: a TAP
        // injected by an older build does not know this command and answers
        // "not applied", which would otherwise look like a lost channel and make
        // the host drop it and re-inject on every evaluation.
        let mut hairline = TapCommand::new(CommandKind::SetHairline);
        hairline.taskbar = bar.0 as usize;
        hairline.worker_pid = std::process::id();
        hairline.argb = u32::from(desired.show_hairline);
        let _ = inject::send(channel, &hairline);
    }

    if !delivered {
        // A "not applied" answer from a living channel is transient — the TAP
        // is still claiming the island and retries on the next evaluation —
        // and re-injecting on top of it would stack a second TAP instance
        // whose registry never fills. The channel is dropped only when it is
        // really gone (explorer restarted mid-send), so the next evaluation
        // rediscovers or re-injects.
        if !inject::channel_alive(channel) {
            Shared::drop_tap(shared);
        }
    }
    delivered
}

/// One-time note that Mica is not reachable through the injected path.
fn warn_mica_fallback() {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            "Mica is covered by the taskbar's XAML surface on this build; using acrylic instead"
        );
    }
}

/// Say once, in the log, that the shell is ignoring the request.
///
/// From Windows 11 22H2 the taskbar is a XAML surface inside `explorer.exe`,
/// so its background is not a window surface and every composition call below
/// succeeds while changing nothing. Without this the log reads as perfectly
/// healthy and the app looks broken rather than limited. The message only
/// applies while the injected TAP is *not* in charge.
fn warn_if_ignored(mode: TaskbarMode, tap_active: bool) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    if mode == TaskbarMode::Normal || tap_active || !winver::taskbar_ignores_composition_requests()
    {
        return;
    }
    if WARNED.swap(true, Ordering::Relaxed) {
        return;
    }
    tracing::warn!(
        requested = mode.id(),
        build = winver::build_number().unwrap_or(0),
        "the shell draws the taskbar itself on this build, so the requested appearance is ignored (it needs the taskbar's XAML background overridden from inside explorer.exe)"
    );
}
