//! Native Win32 main-thread message host and dispatcher.
//!
//! Replaces the Tauri runtime shell with a plain invisible top-level Win32
//! message window (`WinBeautify.Host`). The main thread services both this
//! window's dispatch queue (`PostMessageW`) and the hidden tray-icon / menu
//! windows created on the same thread.

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Arc;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetForegroundWindow, GetWindowLongPtrW, KillTimer, PeekMessageW, PostMessageW, PostQuitMessage,
    RegisterClassExW, SetTimer, SetWindowLongPtrW, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, CHILDID_SELF, CREATESTRUCTW, EVENT_OBJECT_LOCATIONCHANGE,
    EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, GWLP_USERDATA,
    HC_ACTION, HHOOK, HMENU, MSG, MSLLHOOKSTRUCT, OBJID_WINDOW, PM_REMOVE, WH_MOUSE_LL,
    WINDOW_EX_STYLE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_CLOSE, WM_CREATE,
    WM_DESTROY, WM_DISPLAYCHANGE, WM_ENDSESSION, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_NCLBUTTONDOWN,
    WM_NCRBUTTONDOWN, WM_QUERYENDSESSION, WM_RBUTTONDOWN, WM_TIMER, WNDCLASSEXW, WS_POPUP,
};

use crate::state::AppState;

const WINDOW_CLASS: PCWSTR = w!("WinBeautify.Host");
const WM_APP_DISPATCH: u32 = WM_APP + 201;
const WM_APP_QUIT: u32 = WM_APP + 202;
const WM_APP_WIN_EVENT_IMMEDIATE: u32 = WM_APP + 203;
const WM_APP_WIN_EVENT_LOCATION: u32 = WM_APP + 204;
const WM_APP_OUTSIDE_HOOK: u32 = WM_APP + 205;
const WM_POWERBROADCAST: u32 = 0x0218;
const PBT_APMRESUMESUSPEND: usize = 0x0007;
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
const TIMER_RESUMED: usize = 1;
const TIMER_DISPLAY_CHANGED: usize = 2;
const TIMER_WIN_EVENT_DEBOUNCE: usize = 3;
const TOPOLOGY_DEBOUNCE_MS: u32 = 500;
const WIN_EVENT_DEBOUNCE_MS: u32 = 40;

static HOST_HWND: AtomicIsize = AtomicIsize::new(0);
static ISLAND_OUTSIDE_TARGET: AtomicIsize = AtomicIsize::new(0);
static ISLAND_OUTSIDE_HOOK: AtomicIsize = AtomicIsize::new(0);

/// Install the island's `WH_MOUSE_LL` hook on the lightweight host message thread.
pub fn request_island_outside_hook_install(target_hwnd: isize) {
    ISLAND_OUTSIDE_TARGET.store(target_hwnd, Ordering::Release);
    let host = HOST_HWND.load(Ordering::Acquire);
    if host != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(host as *mut core::ffi::c_void)),
                WM_APP_OUTSIDE_HOOK,
                WPARAM(1),
                LPARAM(target_hwnd),
            );
        }
    }
}

/// Remove the island's `WH_MOUSE_LL` hook from the lightweight host message thread.
pub fn request_island_outside_hook_uninstall() {
    ISLAND_OUTSIDE_TARGET.store(0, Ordering::Release);
    let host = HOST_HWND.load(Ordering::Acquire);
    if host != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(host as *mut core::ffi::c_void)),
                WM_APP_OUTSIDE_HOOK,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

unsafe extern "system" fn host_outside_mouse_hook(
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
        let raw = ISLAND_OUTSIDE_TARGET.load(Ordering::Acquire);
        if raw != 0 && lparam.0 != 0 {
            let pt = unsafe { (*(lparam.0 as *const MSLLHOOKSTRUCT)).pt };
            let hwnd = HWND(raw as *mut core::ffi::c_void);
            unsafe {
                let _ = PostMessageW(
                    Some(hwnd),
                    beautify_widget::island::window::WM_APP_OUTSIDE_CLICK,
                    WPARAM(pt.x as isize as usize),
                    LPARAM(pt.y as isize),
                );
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn host_win_event_proc(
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
    let host_raw = HOST_HWND.load(Ordering::Acquire);
    if host_raw == 0 {
        return;
    }
    let host = HWND(host_raw as *mut core::ffi::c_void);
    if event == EVENT_OBJECT_LOCATIONCHANGE {
        if event_hwnd != unsafe { GetForegroundWindow() } {
            return;
        }
        unsafe {
            let _ = PostMessageW(Some(host), WM_APP_WIN_EVENT_LOCATION, WPARAM(0), LPARAM(0));
        }
    } else if matches!(
        event,
        EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_MINIMIZESTART | EVENT_SYSTEM_MINIMIZEEND
    ) {
        unsafe {
            let _ = PostMessageW(Some(host), WM_APP_WIN_EVENT_IMMEDIATE, WPARAM(0), LPARAM(0));
        }
    }
}

fn install_host_win_event_hooks() -> Vec<HWINEVENTHOOK> {
    let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
    let mut hooks = Vec::with_capacity(2);
    for (min, max) in [
        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND),
        (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
    ] {
        let h = unsafe { SetWinEventHook(min, max, None, Some(host_win_event_proc), 0, 0, flags) };
        if !h.is_invalid() {
            hooks.push(h);
        }
    }
    hooks
}

fn uninstall_host_outside_hook() {
    let raw = ISLAND_OUTSIDE_HOOK.swap(0, Ordering::AcqRel);
    if raw != 0 {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(raw as *mut core::ffi::c_void));
        }
    }
}

type DispatchFn = Box<dyn FnOnce(&AppContext) + Send + 'static>;

/// Cloneable handle to application state and main-thread dispatcher.
#[derive(Clone)]
pub struct AppContext {
    inner: Arc<HostInner>,
}

struct HostInner {
    state: Arc<AppState>,
    hwnd: AtomicIsize,
}

impl AppContext {
    pub fn new(state: Arc<AppState>) -> Self {
        Self {
            inner: Arc::new(HostInner {
                state,
                hwnd: AtomicIsize::new(0),
            }),
        }
    }

    pub fn state(&self) -> &Arc<AppState> {
        &self.inner.state
    }

    /// Run `task` asynchronously on the host's main Win32 message thread.
    ///
    /// If the host window is not active or `PostMessageW` fails, the boxed
    /// closure is reclaimed immediately instead of leaking.
    pub fn dispatch(&self, task: impl FnOnce(&AppContext) + Send + 'static) {
        let raw_hwnd = self.inner.hwnd.load(Ordering::Acquire);
        if raw_hwnd == 0 {
            return;
        }
        let boxed: DispatchFn = Box::new(task);
        let ptr = Box::into_raw(Box::new(boxed));
        let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
        if unsafe { PostMessageW(Some(hwnd), WM_APP_DISPATCH, WPARAM(0), LPARAM(ptr as isize)) }
            .is_err()
        {
            unsafe {
                drop(Box::from_raw(ptr));
            }
        }
    }

    /// Request the host message loop to exit cleanly.
    pub fn request_quit(&self) {
        let raw_hwnd = self.inner.hwnd.load(Ordering::Acquire);
        if raw_hwnd == 0 {
            return;
        }
        let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
        let _ = unsafe { PostMessageW(Some(hwnd), WM_APP_QUIT, WPARAM(0), LPARAM(0)) };
    }

    /// Create the hidden host window, invoke `on_ready`, and run the Win32
    /// message loop until shutdown.
    pub fn run_event_loop(&self, on_ready: impl FnOnce(&AppContext)) {
        let com_hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let com_init = com_hr.is_ok();

        let hmodule = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hmodule.into(),
            lpszClassName: WINDOW_CLASS,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        let user_ptr = Box::into_raw(Box::new(self.clone()));
        let hwnd = match unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                WINDOW_CLASS,
                w!("WinBeautify Host"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                Option::<HMENU>::None,
                Some(hmodule.into()),
                Some(user_ptr.cast()),
            )
        } {
            Ok(hwnd) => hwnd,
            Err(e) => {
                unsafe {
                    drop(Box::from_raw(user_ptr));
                }
                tracing::error!("CreateWindowExW for host failed: {e}");
                if com_init {
                    unsafe { CoUninitialize() };
                }
                return;
            }
        };

        self.inner.hwnd.store(hwnd.0 as isize, Ordering::Release);
        HOST_HWND.store(hwnd.0 as isize, Ordering::Release);
        let win_event_hooks = install_host_win_event_hooks();
        on_ready(self);

        let mut msg = MSG::default();
        loop {
            let ret = unsafe {
                windows::Win32::UI::WindowsAndMessaging::GetMessageW(&mut msg, None, 0, 0)
            };
            if ret.0 <= 0 {
                break;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        // Reclaim any undelivered dispatch closures queued right before quit.
        let mut leftover = MSG::default();
        while unsafe {
            PeekMessageW(
                &mut leftover,
                Some(hwnd),
                WM_APP_DISPATCH,
                WM_APP_DISPATCH,
                PM_REMOVE,
            )
        }
        .as_bool()
        {
            if leftover.lParam.0 != 0 {
                let ptr = leftover.lParam.0 as *mut DispatchFn;
                unsafe {
                    drop(Box::from_raw(ptr));
                }
            }
        }

        self.inner.hwnd.store(0, Ordering::Release);
        HOST_HWND.store(0, Ordering::Release);
        uninstall_host_outside_hook();
        for hook in win_event_hooks {
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
        unsafe {
            KillTimer(Some(hwnd), TIMER_RESUMED).ok();
            KillTimer(Some(hwnd), TIMER_DISPLAY_CHANGED).ok();
            KillTimer(Some(hwnd), TIMER_WIN_EVENT_DEBOUNCE).ok();
        }
        crate::tray::uninstall();
        // `DestroyWindow` synchronously dispatches `WM_DESTROY`, which reclaims
        // `GWLP_USERDATA`; never query a destroyed `HWND` afterward.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }

        if com_init {
            unsafe { CoUninitialize() };
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_CREATE {
        let cs = &*(lparam.0 as *const CREATESTRUCTW);
        let ctx_ptr = cs.lpCreateParams as *mut AppContext;
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr as isize);
        }
        return LRESULT(0);
    }

    let ctx_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut AppContext;
    match msg {
        WM_APP_DISPATCH => {
            if lparam.0 != 0 {
                let ptr = lparam.0 as *mut DispatchFn;
                let task = unsafe { Box::from_raw(ptr) };
                if !ctx_ptr.is_null() {
                    let ctx = unsafe { &*ctx_ptr };
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task(ctx))).is_err()
                    {
                        tracing::error!("UI dispatch callback panicked and was contained");
                    }
                }
            }
            LRESULT(0)
        }
        WM_APP_QUIT | WM_CLOSE => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            if matches!(wparam.0, PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND) {
                unsafe {
                    let _ = SetTimer(Some(hwnd), TIMER_RESUMED, TOPOLOGY_DEBOUNCE_MS, None);
                }
            }
            LRESULT(1)
        }
        WM_DISPLAYCHANGE => {
            unsafe {
                let _ = SetTimer(
                    Some(hwnd),
                    TIMER_DISPLAY_CHANGED,
                    TOPOLOGY_DEBOUNCE_MS,
                    None,
                );
            }
            LRESULT(0)
        }
        WM_APP_WIN_EVENT_IMMEDIATE => {
            unsafe { KillTimer(Some(hwnd), TIMER_WIN_EVENT_DEBOUNCE).ok() };
            if !ctx_ptr.is_null() {
                let ctx = unsafe { &*ctx_ptr };
                ctx.state().taskbar.notify_window_event(true);
                ctx.state().widget.notify_window_event(true);
            }
            LRESULT(0)
        }
        WM_APP_WIN_EVENT_LOCATION => {
            unsafe {
                let _ = SetTimer(
                    Some(hwnd),
                    TIMER_WIN_EVENT_DEBOUNCE,
                    WIN_EVENT_DEBOUNCE_MS,
                    None,
                );
            }
            LRESULT(0)
        }
        WM_APP_OUTSIDE_HOOK => {
            if wparam.0 != 0 && lparam.0 != 0 {
                if ISLAND_OUTSIDE_HOOK.load(Ordering::Acquire) == 0 {
                    if let Ok(hook) = unsafe {
                        SetWindowsHookExW(WH_MOUSE_LL, Some(host_outside_mouse_hook), None, 0)
                    } {
                        ISLAND_OUTSIDE_HOOK.store(hook.0 as isize, Ordering::Release);
                    }
                }
            } else {
                uninstall_host_outside_hook();
            }
            LRESULT(0)
        }
        WM_TIMER => {
            let id = wparam.0;
            if matches!(id, TIMER_RESUMED | TIMER_DISPLAY_CHANGED) {
                unsafe {
                    let _ = KillTimer(Some(hwnd), id);
                }
                if !ctx_ptr.is_null() {
                    let ctx = unsafe { &*ctx_ptr };
                    let ev = if id == TIMER_RESUMED {
                        beautify_core::Event::SystemResumed
                    } else {
                        beautify_core::Event::DisplayTopologyChanged
                    };
                    ctx.state().bus.publish(&ev);
                }
            } else if id == TIMER_WIN_EVENT_DEBOUNCE {
                unsafe {
                    let _ = KillTimer(Some(hwnd), id);
                }
                if !ctx_ptr.is_null() {
                    let ctx = unsafe { &*ctx_ptr };
                    ctx.state().taskbar.notify_window_event(false);
                    ctx.state().widget.notify_window_event(false);
                }
            }
            LRESULT(0)
        }
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            if wparam.0 != 0 && !ctx_ptr.is_null() {
                let ctx = unsafe { &*ctx_ptr };
                crate::shutdown(ctx);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            if !ctx_ptr.is_null() {
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(ctx_ptr));
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use beautify_core::config::ConfigManager;
    use std::sync::atomic::AtomicUsize;

    struct DropCounter(Arc<AtomicUsize>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn test_ctx() -> AppContext {
        let dir = std::env::temp_dir().join(format!(
            "wb-host-test-{}-{}",
            std::process::id(),
            beautify_core::now_millis()
        ));
        let manager = Arc::new(ConfigManager::new(dir.join("config.toml")));
        let state = AppState::new(manager);
        AppContext::new(state)
    }

    #[test]
    fn dispatcher_drops_tasks_when_no_hwnd_and_executes_inside_event_loop() {
        let ctx = test_ctx();
        let dropped = Arc::new(AtomicUsize::new(0));
        {
            let guard = DropCounter(Arc::clone(&dropped));
            ctx.dispatch(move |_| {
                let _keep = &guard;
            });
        }
        assert_eq!(dropped.load(Ordering::SeqCst), 1);

        let ran = Arc::new(AtomicUsize::new(0));
        let ran_clone = Arc::clone(&ran);
        ctx.run_event_loop(move |ready_ctx| {
            let ready = ready_ctx.clone();
            let ran_inner = Arc::clone(&ran_clone);
            std::thread::spawn(move || {
                ready.dispatch(move |c| {
                    ran_inner.fetch_add(1, Ordering::SeqCst);
                    c.request_quit();
                });
            });
        });
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }
}
