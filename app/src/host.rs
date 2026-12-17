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
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetWindowLongPtrW,
    PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassExW, SetWindowLongPtrW,
    TranslateMessage, CREATESTRUCTW, GWLP_USERDATA, HMENU, MSG, PM_REMOVE, WINDOW_EX_STYLE,
    WM_APP, WM_CLOSE, WM_CREATE, WM_DESTROY, WM_ENDSESSION, WM_QUERYENDSESSION, WNDCLASSEXW,
    WS_POPUP,
};

use crate::state::AppState;

const WINDOW_CLASS: PCWSTR = w!("WinBeautify.Host");
const WM_APP_DISPATCH: u32 = WM_APP + 201;
const WM_APP_QUIT: u32 = WM_APP + 202;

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
            PeekMessageW(&mut leftover, Some(hwnd), WM_APP_DISPATCH, WM_APP_DISPATCH, PM_REMOVE)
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

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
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
                    task(ctx);
                }
            }
            LRESULT(0)
        }
        WM_APP_QUIT | WM_CLOSE => {
            unsafe { PostQuitMessage(0) };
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
