//! Shared Win32 / COM RAII guards reused across native UI crates.

use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED,
};
use windows::Win32::UI::WindowsAndMessaging::{UnhookWindowsHookEx, HHOOK};

/// RAII guard for a thread's COM apartment initialization.
///
/// Only calls `CoUninitialize()` when `CoInitializeEx` succeeded (`S_OK` or
/// `S_FALSE`), matching Win32's exact pairing contract even across unwinds.
pub struct ComApartment(bool);

impl ComApartment {
    pub fn sta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self(hr.is_ok())
    }

    pub fn mta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }

    pub fn is_initialized(&self) -> bool {
        self.0
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// RAII wrapper for a Win32 `HHOOK` handle.
pub struct OwnedHook(Option<HHOOK>);

impl OwnedHook {
    pub fn new(hook: HHOOK) -> Self {
        Self((!hook.is_invalid()).then_some(hook))
    }

    pub fn release(&mut self) {
        if let Some(hook) = self.0.take() {
            unsafe {
                let _ = UnhookWindowsHookEx(hook);
            }
        }
    }
}

impl Drop for OwnedHook {
    fn drop(&mut self) {
        self.release();
    }
}
