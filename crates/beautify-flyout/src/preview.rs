//! Translucent rounded-rectangle preview overlay shown while dragging the
//! flyout width or height sliders in Settings.

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Factory, ID2D1RenderTarget, ID2D1SolidColorBrush,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_SOFTWARE,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{
    GUID_WICPixelFormat32bppPBGRA, IWICBitmap, IWICBitmapLock, IWICImagingFactory,
    WICBitmapCacheOnLoad, WICBitmapLockRead,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, PostMessageW,
    PostQuitMessage, RegisterClassExW, ShowWindow, TranslateMessage, MA_NOACTIVATE, MSG, SW_HIDE,
    SW_SHOWNA, WM_APP, WM_CLOSE, WM_DESTROY, WM_MOUSEACTIVATE, WNDCLASSEXW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use beautify_ui::canvas;
use beautify_ui::surface::LayeredSurface;
use beautify_ui::theme::Rgba;
use beautify_ui::Rect;

const WM_APP_SHOW: u32 = WM_APP + 101;
const WM_APP_HIDE: u32 = WM_APP + 102;
const WM_APP_CLOSE: u32 = WM_APP + 103;

const WINDOW_CLASS: PCWSTR = w!("WinBeautify.FlyoutPreview");
const WINDOW_TITLE: PCWSTR = w!("WinBeautify 面板大小示意");

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreviewSpec {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub fill: Rgba,
    pub border: Rgba,
    pub radius: f32,
}

/// Thread-safe handle to a non-activating translucent size-preview overlay.
pub struct PreviewOverlay {
    hwnd: Arc<AtomicIsize>,
    starting: Arc<AtomicBool>,
    pending: Arc<Mutex<Option<PreviewSpec>>>,
}

impl Default for PreviewOverlay {
    fn default() -> Self {
        Self::new()
    }
}

impl PreviewOverlay {
    pub fn new() -> Self {
        Self {
            hwnd: Arc::new(AtomicIsize::new(0)),
            starting: Arc::new(AtomicBool::new(false)),
            pending: Arc::new(Mutex::new(None)),
        }
    }

    /// Show or update the translucent rounded-rectangle preview without
    /// blocking or activating any window.
    pub fn show(&self, spec: PreviewSpec) {
        if spec.width <= 0 || spec.height <= 0 {
            self.hide();
            return;
        }
        *self.pending.lock().expect("preview pending lock") = Some(spec);

        let raw = self.hwnd.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = HWND(raw as *mut core::ffi::c_void);
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_APP_SHOW, WPARAM(0), LPARAM(0));
            }
            return;
        }

        if self
            .starting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let hwnd_slot = Arc::clone(&self.hwnd);
        let starting = Arc::clone(&self.starting);
        let pending = Arc::clone(&self.pending);
        if let Err(e) = std::thread::Builder::new()
            .name("wb-flyout-preview".into())
            .spawn(move || {
                if let Err(e) = run_thread(hwnd_slot, Arc::clone(&starting), pending) {
                    tracing::warn!("flyout preview exited: {e}");
                }
                starting.store(false, Ordering::Release);
            })
        {
            self.starting.store(false, Ordering::Release);
            tracing::warn!("could not start flyout preview thread: {e}");
        }
    }

    /// Hide the overlay immediately.
    pub fn hide(&self) {
        *self.pending.lock().expect("preview pending lock") = None;
        let raw = self.hwnd.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = HWND(raw as *mut core::ffi::c_void);
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_APP_HIDE, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Tear down the preview thread on app shutdown.
    pub fn close(&self) {
        *self.pending.lock().expect("preview pending lock") = None;
        let raw = self.hwnd.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = HWND(raw as *mut core::ffi::c_void);
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_APP_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

struct ComGuard(bool);

impl ComGuard {
    fn init_sta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

struct CachedTarget {
    width: u32,
    height: u32,
    bitmap: IWICBitmap,
    target: ID2D1RenderTarget,
    brush: ID2D1SolidColorBrush,
}

struct State {
    hwnd: HWND,
    pending: Arc<Mutex<Option<PreviewSpec>>>,
    d2d: ID2D1Factory,
    wic: IWICImagingFactory,
    surface: Option<LayeredSurface>,
    cached: Option<CachedTarget>,
}

thread_local! {
    static STATE: std::cell::RefCell<Option<State>> = const { std::cell::RefCell::new(None) };
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|slot| slot.borrow_mut().as_mut().map(f))
}

impl State {
    fn show_latest(&mut self) {
        let Some(spec) = *self.pending.lock().expect("preview pending lock") else {
            self.hide_now();
            return;
        };
        let w = spec.width.max(1);
        let h = spec.height.max(1);
        let recreate = self
            .surface
            .as_ref()
            .map(|s| s.width() != w || s.height() != h)
            .unwrap_or(true);
        if recreate {
            match unsafe { LayeredSurface::new(self.hwnd, w, h) } {
                Ok(surface) => self.surface = Some(surface),
                Err(e) => {
                    tracing::warn!("flyout preview surface failed: {e}");
                    self.surface = None;
                    return;
                }
            }
        }
        let Some(surface) = self.surface.as_mut() else {
            return;
        };
        if let Err(e) = render_and_present(&self.d2d, &self.wic, &mut self.cached, surface, spec) {
            tracing::warn!("flyout preview render failed: {e}");
            self.cached = None;
            return;
        }
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNA);
        }
    }

    fn hide_now(&mut self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.surface = None;
        self.cached = None;
    }
}

fn ensure_cached_target<'a>(
    d2d: &ID2D1Factory,
    wic: &IWICImagingFactory,
    slot: &'a mut Option<CachedTarget>,
    w: u32,
    h: u32,
) -> windows::core::Result<&'a CachedTarget> {
    let matches = slot
        .as_ref()
        .map(|c| c.width == w && c.height == h)
        .unwrap_or(false);
    if !matches {
        let bitmap = unsafe {
            wic.CreateBitmap(w, h, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?
        };
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        let target = unsafe { d2d.CreateWicBitmapRenderTarget(&bitmap, &props)? };
        let brush = unsafe { target.CreateSolidColorBrush(&Rgba::TRANSPARENT.to_d2d(), None)? };
        *slot = Some(CachedTarget {
            width: w,
            height: h,
            bitmap,
            target,
            brush,
        });
    }
    Ok(slot.as_ref().expect("cached target populated"))
}

fn render_and_present(
    d2d: &ID2D1Factory,
    wic: &IWICImagingFactory,
    cached_slot: &mut Option<CachedTarget>,
    surface: &mut LayeredSurface,
    spec: PreviewSpec,
) -> windows::core::Result<()> {
    let w = spec.width.max(1) as u32;
    let h = spec.height.max(1) as u32;
    let cached = ensure_cached_target(d2d, wic, cached_slot, w, h)?;

    let bounds = Rect::new(0.5, 0.5, w as f32 - 0.5, h as f32 - 0.5);
    let max_radius = (bounds.width().min(bounds.height()) * 0.5).max(0.0);
    let radius = spec.radius.clamp(0.0, max_radius);
    let shape = canvas::rounded(bounds, radius);

    unsafe {
        cached.target.BeginDraw();
        cached.target.Clear(None);
        canvas::set_brush(&cached.brush, spec.fill);
        cached.target.FillRoundedRectangle(&shape, &cached.brush);
        if spec.border.a > 0.0 {
            canvas::set_brush(&cached.brush, spec.border);
            cached
                .target
                .DrawRoundedRectangle(&shape, &cached.brush, 1.0, None);
        }
        cached.target.EndDraw(None, None)?;
    }

    let lock: IWICBitmapLock = unsafe {
        cached
            .bitmap
            .Lock(std::ptr::null(), WICBitmapLockRead.0 as u32)?
    };
    let stride = unsafe { lock.GetStride()? } as usize;
    let mut ptr = std::ptr::null_mut();
    let mut len = 0u32;
    unsafe { lock.GetDataPointer(&mut len, &mut ptr)? };
    let pixels = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
    let _ = surface.present(pixels, stride, spec.x, spec.y);
    Ok(())
}

fn run_thread(
    hwnd_slot: Arc<AtomicIsize>,
    starting: Arc<AtomicBool>,
    pending: Arc<Mutex<Option<PreviewSpec>>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let _com = ComGuard::init_sta();

    let instance = unsafe { GetModuleHandleW(None)? };
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: instance.into(),
        lpszClassName: WINDOW_CLASS,
        ..Default::default()
    };
    unsafe {
        RegisterClassExW(&class);
    }

    let ex_style =
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE;
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            WINDOW_CLASS,
            WINDOW_TITLE,
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(instance.into()),
            None,
        )?
    };

    let d2d: ID2D1Factory = unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)? };
    let wic = beautify_ui::images::create_wic_factory()?;
    STATE.with(|slot| {
        *slot.borrow_mut() = Some(State {
            hwnd,
            pending,
            d2d,
            wic,
            surface: None,
            cached: None,
        });
    });

    hwnd_slot.store(hwnd.0 as isize, Ordering::Release);
    starting.store(false, Ordering::Release);
    with_state(State::show_latest);

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }

    hwnd_slot.store(0, Ordering::Release);
    STATE.with(|slot| *slot.borrow_mut() = None);
    Ok(())
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_APP_SHOW => {
            with_state(State::show_latest);
            LRESULT(0)
        }
        WM_APP_HIDE => {
            with_state(State::hide_now);
            LRESULT(0)
        }
        WM_APP_CLOSE | WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        other => unsafe { DefWindowProcW(hwnd, other, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flyout_preview_overlay_renders_translucent_rounded_pixels() {
        let _com = ComGuard::init_sta();
        let d2d: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }.expect("d2d");
        let wic = beautify_ui::images::create_wic_factory().expect("wic");

        let spec = PreviewSpec {
            x: 0,
            y: 0,
            width: 120,
            height: 80,
            fill: Rgba::new(0.08, 0.09, 0.11, 0.60),
            border: Rgba::new(1.0, 1.0, 1.0, 0.22),
            radius: 8.0,
        };
        let mut cached = None;
        let entry = ensure_cached_target(&d2d, &wic, &mut cached, 120, 80).expect("target");
        let shape = canvas::rounded(Rect::new(0.5, 0.5, 119.5, 79.5), spec.radius);
        unsafe {
            entry.target.BeginDraw();
            entry.target.Clear(None);
            canvas::set_brush(&entry.brush, spec.fill);
            entry.target.FillRoundedRectangle(&shape, &entry.brush);
            entry.target.EndDraw(None, None).expect("end draw");
        }
        let lock: IWICBitmapLock = unsafe {
            entry
                .bitmap
                .Lock(std::ptr::null(), WICBitmapLockRead.0 as u32)
        }
        .expect("lock");
        let stride = unsafe { lock.GetStride() }.expect("stride") as usize;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        unsafe { lock.GetDataPointer(&mut len, &mut ptr) }.expect("data");
        let pixels = unsafe { std::slice::from_raw_parts(ptr, len as usize) };

        // Rounded corner pixel (0, 0) stays transparent while center pixel is ~60% alpha.
        assert_eq!(pixels[3], 0);
        let center_a = pixels[40 * stride + 60 * 4 + 3];
        assert!(
            (140..=165).contains(&center_a),
            "expected ~60% translucent center alpha, got {center_a}"
        );
    }
}
