//! Real-time spectrum analysis of whatever the machine is playing.
//!
//! Audio is captured from the default *render* endpoint in WASAPI loopback
//! mode — no virtual cable, no driver, no admin rights. The capture client is
//! driven by its own event handle, so the thread blocks in the kernel instead
//! of spinning, and the FFT only runs when there are samples to chew on.
//!
//! Two throttles keep the cost down on a machine that is meant to idle below 1%
//! CPU: frames are emitted at most 30 times a second, and once the signal has
//! been silent for a couple of seconds the rate drops to 5 a second.

use beautify_core::event::Event;
use beautify_core::model::SpectrumFrame;
use rustfft::{num_complex::Complex, FftPlanner};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use windows::core::{implement, IUnknown, Interface, GUID, HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_SUCCESS, E_FAIL, E_NOTIMPL, E_OUTOFMEMORY, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::Media::Audio::{
    eConsole, eRender, ActivateAudioInterfaceAsync, AudioSessionStateActive,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
    IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX,
};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0_0};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemAlloc, CoTaskMemFree, CoUninitialize, IAgileObject,
    IAgileObject_Impl, BLOB, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
use windows::Win32::System::Threading::{
    CreateEventW, OpenProcess, QueryFullProcessImageNameW, WaitForMultipleObjects,
    PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::Variant::VT_BLOB;

use crate::session::WakeEvent;

/// `KSDATAFORMAT_SUBTYPE_PCM` as it appears in a `WAVEFORMATEXTENSIBLE`
/// sub-format GUID. Declared here rather than pulled from
/// `Win32::Media::KernelStreaming` so the module does not need that whole
/// feature for two constants.
// Grouped the way a GUID is written rather than in uniform nibble groups.
#[allow(clippy::unusual_byte_groupings)]
const SUBTYPE_PCM: GUID = GUID::from_u128(0x0000_0001_0000_0010_8000_00aa00389b71);
/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`, same layout.
#[allow(clippy::unusual_byte_groupings)]
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x0000_0003_0000_0010_8000_00aa00389b71);

/// FFT window size. 2048 samples at 48 kHz is ~43 ms — short enough that the
/// bars feel instant, long enough to resolve bass.
const FFT_SIZE: usize = 2048;
/// Ring buffer keeping the most recent samples plus one window of slack.
const RING_CAPACITY: usize = FFT_SIZE * 2;
/// Lowest band centre, in Hz.
const BAND_MIN_HZ: f32 = 40.0;
/// Highest band centre, in Hz.
const BAND_MAX_HZ: f32 = 16_000.0;
/// Frame emission interval while audio is playing (60 Hz target).
const FRAME_INTERVAL_MS: u128 = 16;
/// Below this RMS the frame counts as silence.
const SILENCE_RMS: f32 = 0.0015;
/// `WAVE_FORMAT_EXTENSIBLE` from `mmreg.h`.
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// Sample layout of the capture stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleFormat {
    F32,
    I16,
}

#[derive(Debug, Clone, Copy)]
struct StreamFormat {
    channels: usize,
    sample_rate: f32,
    format: SampleFormat,
}

/// Configurable knobs, re-read whenever the settings change.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpectrumOptions {
    pub bars: usize,
    pub sensitivity: f32,
    pub smoothing: f32,
}

impl Default for SpectrumOptions {
    fn default() -> Self {
        Self {
            // The shared constant, not a literal: a stale default here would
            // silently produce a frame the renderer cannot draw completely.
            bars: beautify_core::model::SPECTRUM_BANDS,
            sensitivity: 1.0,
            smoothing: 0.6,
        }
    }
}

/// Music session target used to isolate WASAPI capture to one player tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTarget {
    pub source_app: String,
    pub is_playing: bool,
}

/// Shared signal controller coordinating GSMTC session switches and audio device hotplug.
pub struct SpectrumTargetController {
    target: parking_lot::RwLock<Option<AudioTarget>>,
    target_gen: AtomicU64,
    device_gen: AtomicU64,
    wake: parking_lot::RwLock<Option<WakeEvent>>,
}

impl Default for SpectrumTargetController {
    fn default() -> Self {
        Self::new()
    }
}

impl SpectrumTargetController {
    pub fn new() -> Self {
        Self {
            target: parking_lot::RwLock::new(None),
            target_gen: AtomicU64::new(0),
            device_gen: AtomicU64::new(0),
            wake: parking_lot::RwLock::new(None),
        }
    }

    pub fn set_target(&self, next: Option<AudioTarget>) {
        let changed = {
            let mut guard = self.target.write();
            if *guard == next {
                false
            } else {
                *guard = next;
                true
            }
        };
        if changed {
            self.target_gen.fetch_add(1, Ordering::Release);
            if let Some(wake) = self.wake.read().as_ref() {
                wake.signal();
            }
        }
    }

    pub fn notify_device_changed(&self) {
        self.device_gen.fetch_add(1, Ordering::Release);
        if let Some(wake) = self.wake.read().as_ref() {
            wake.signal();
        }
    }

    fn bind_wake(&self, wake: Option<WakeEvent>) {
        *self.wake.write() = wake;
    }

    fn snapshot(&self) -> (Option<AudioTarget>, u64, u64) {
        let tg = self.target_gen.load(Ordering::Acquire);
        let dg = self.device_gen.load(Ordering::Acquire);
        let target = self.target.read().clone();
        (target, tg, dg)
    }
}

/// Running spectrum analyser.
pub struct SpectrumAnalyzer {
    stop: Arc<AtomicBool>,
    /// Signalled on shutdown, target change, or device change.
    wake_event: WakeEvent,
    options: Arc<parking_lot::RwLock<SpectrumOptions>>,
    controller: Arc<SpectrumTargetController>,
    running: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SpectrumAnalyzer {
    /// Start capturing.
    ///
    /// Returns `None` when the capture thread cannot be spawned — the widget
    /// then hides the bars instead of drawing a permanently flat line.
    pub fn start(
        bus: beautify_core::event::EventBus,
        options: SpectrumOptions,
        controller: Arc<SpectrumTargetController>,
    ) -> Option<SpectrumAnalyzer> {
        let stop = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicBool::new(false));
        let options = Arc::new(parking_lot::RwLock::new(options));
        let wake_event = WakeEvent::new()?;
        controller.bind_wake(Some(wake_event.clone()));
        let thread = std::thread::Builder::new()
            .name("wb-spectrum".into())
            .spawn({
                let stop = Arc::clone(&stop);
                let running = Arc::clone(&running);
                let options = Arc::clone(&options);
                let worker_wake = wake_event.clone();
                let worker_ctrl = Arc::clone(&controller);
                move || {
                    capture_loop(bus, stop, running, options, worker_wake, worker_ctrl);
                }
            })
            .ok()?;

        Some(Self {
            stop,
            wake_event,
            options,
            controller,
            running,
            thread: Some(thread),
        })
    }

    pub fn set_options(&self, options: SpectrumOptions) {
        *self.options.write() = options;
    }

    pub fn set_target(&self, next: Option<AudioTarget>) {
        self.controller.set_target(next);
    }

    pub fn notify_device_changed(&self) {
        self.controller.notify_device_changed();
    }

    /// True once the capture client is actually running.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.controller.bind_wake(None);
        self.wake_event.signal();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for SpectrumAnalyzer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Detect the sample layout from the mix format.
///
/// `WAVEFORMATEX` is a packed struct, so every field is copied out by value
/// rather than referenced.
fn detect_format(
    format_ptr: *const windows::Win32::Media::Audio::WAVEFORMATEX,
) -> Option<StreamFormat> {
    let format = unsafe { format_ptr.read_unaligned() };
    let channels = format.nChannels as usize;
    let sample_rate = format.nSamplesPerSec as f32;
    let bits = format.wBitsPerSample;
    let tag = format.wFormatTag;
    if channels == 0 || sample_rate <= 0.0 {
        return None;
    }

    let sample_format = match tag {
        3 => SampleFormat::F32, // WAVE_FORMAT_IEEE_FLOAT
        1 => SampleFormat::I16, // WAVE_FORMAT_PCM
        WAVE_FORMAT_EXTENSIBLE => {
            // The sub-format GUID lives at offset 24 of WAVEFORMATEXTENSIBLE.
            let raw = format_ptr as *const u8;
            let guid = unsafe { std::ptr::read_unaligned(raw.add(24) as *const GUID) };
            if guid == SUBTYPE_IEEE_FLOAT {
                SampleFormat::F32
            } else if guid == SUBTYPE_PCM {
                SampleFormat::I16
            } else {
                tracing::warn!("unsupported loopback sub-format; spectrum disabled");
                return None;
            }
        }
        other => {
            tracing::warn!("unsupported loopback format tag {other}; spectrum disabled");
            return None;
        }
    };

    // Guard against 24-bit packed PCM, which the I16 path would misread.
    if sample_format == SampleFormat::I16 && bits != 16 {
        tracing::warn!("unsupported PCM sample width {bits}; spectrum disabled");
        return None;
    }

    Some(StreamFormat {
        channels,
        sample_rate,
        format: sample_format,
    })
}

fn emit_silence(
    bus: &beautify_core::event::EventBus,
    options: &parking_lot::RwLock<SpectrumOptions>,
) {
    let bars = options.read().bars.max(1);
    bus.publish(&Event::Spectrum(Arc::new(SpectrumFrame {
        bands: vec![0.0; bars],
        level: 0.0,
    })));
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ProcessActivationHandler {
    event: WakeEvent,
}

impl IAgileObject_Impl for ProcessActivationHandler_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for ProcessActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        _activateoperation: windows::core::Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        self.event.signal();
        Ok(())
    }
}

fn supports_process_loopback() -> bool {
    static SUPPORTS: OnceLock<bool> = OnceLock::new();
    *SUPPORTS.get_or_init(|| read_windows_build().is_some_and(|b| b >= 20_348))
}

fn read_windows_build() -> Option<u32> {
    let subkey: Vec<u16> = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let value: Vec<u16> = "CurrentBuildNumber"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut buffer = [0u16; 64];
    let mut size = std::mem::size_of_val(&buffer) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr() as *mut core::ffi::c_void),
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let units = size as usize / 2;
    String::from_utf16_lossy(&buffer[..units.min(buffer.len())])
        .trim_matches('\0')
        .trim()
        .parse()
        .ok()
}

pub(crate) fn source_app_matches_process(
    source_app: &str,
    exe_name: &str,
    aumid: Option<&str>,
) -> bool {
    let src = source_app.trim();
    if src.is_empty() {
        return false;
    }
    if let Some(id) = aumid {
        let id = id.trim();
        if !id.is_empty() && src.eq_ignore_ascii_case(id) {
            return true;
        }
    }
    let exe_base = exe_name
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(exe_name)
        .trim();
    if exe_base.is_empty() {
        return false;
    }
    let src_base = src.rsplit(['\\', '/']).next().unwrap_or(src).trim();
    if src_base.eq_ignore_ascii_case(exe_base) {
        return true;
    }
    let exe_stem = exe_base
        .strip_suffix(".exe")
        .or_else(|| exe_base.strip_suffix(".EXE"))
        .unwrap_or(exe_base);
    let src_stem = src_base
        .strip_suffix(".exe")
        .or_else(|| src_base.strip_suffix(".EXE"))
        .unwrap_or(src_base);
    !exe_stem.is_empty() && exe_stem.eq_ignore_ascii_case(src_stem)
}

fn inspect_process(pid: u32) -> Option<(String, Option<String>)> {
    if pid == 0 {
        return None;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut name_buf = [0u16; 512];
    let mut name_len = name_buf.len() as u32;
    let exe_name = if unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(name_buf.as_mut_ptr()),
            &mut name_len,
        )
    }
    .is_ok()
    {
        let full = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        full.rsplit(['\\', '/']).next().unwrap_or("").to_string()
    } else {
        String::new()
    };

    let mut aumid_buf = [0u16; 256];
    let mut aumid_len = aumid_buf.len() as u32;
    let aumid = if unsafe {
        GetApplicationUserModelId(handle, &mut aumid_len, Some(PWSTR(aumid_buf.as_mut_ptr())))
    } == ERROR_SUCCESS
        && aumid_len > 1
    {
        Some(String::from_utf16_lossy(
            &aumid_buf[..(aumid_len as usize - 1)],
        ))
    } else {
        None
    };

    unsafe {
        let _ = CloseHandle(handle);
    }
    if exe_name.is_empty() && aumid.is_none() {
        None
    } else {
        Some((exe_name, aumid))
    }
}

fn snapshot_parent_map() -> HashMap<u32, u32> {
    let mut map = HashMap::new();
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return map;
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if unsafe { Process32FirstW(snap, &mut entry) }.is_ok() {
        loop {
            if entry.th32ProcessID != 0 {
                map.insert(entry.th32ProcessID, entry.th32ParentProcessID);
            }
            if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
                break;
            }
        }
    }
    unsafe {
        let _ = CloseHandle(snap);
    }
    map
}

fn climb_matching_root(mut pid: u32, source_app: &str, parents: &HashMap<u32, u32>) -> u32 {
    for _ in 0..16 {
        let Some(&ppid) = parents.get(&pid) else {
            break;
        };
        if ppid == 0 || ppid == pid {
            break;
        }
        let Some((exe, aumid)) = inspect_process(ppid) else {
            break;
        };
        if source_app_matches_process(source_app, &exe, aumid.as_deref()) {
            pid = ppid;
        } else {
            break;
        }
    }
    pid
}

fn resolve_music_pid(source_app: &str) -> Option<u32> {
    if source_app.trim().is_empty() {
        return None;
    }
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.ok()?;
    let manager: IAudioSessionManager2 = unsafe { device.Activate(CLSCTX_ALL, None) }.ok()?;
    let sessions = unsafe { manager.GetSessionEnumerator() }.ok()?;
    let count = unsafe { sessions.GetCount() }.ok()?;

    let parents = snapshot_parent_map();
    let mut best: Option<(bool, u32)> = None;

    for i in 0..count {
        let Ok(ctrl) = (unsafe { sessions.GetSession(i) }) else {
            continue;
        };
        let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
            continue;
        };
        let Ok(pid) = (unsafe { ctrl2.GetProcessId() }) else {
            continue;
        };
        if pid == 0 {
            continue;
        }
        let Some((exe, aumid)) = inspect_process(pid) else {
            continue;
        };
        let mut matched = source_app_matches_process(source_app, &exe, aumid.as_deref());
        if !matched {
            // Check parent in case audio worker is a differently named helper subprocess.
            if let Some(&ppid) = parents.get(&pid) {
                if let Some((pexe, paumid)) = inspect_process(ppid) {
                    matched = source_app_matches_process(source_app, &pexe, paumid.as_deref());
                }
            }
        }
        if !matched {
            continue;
        }

        let is_active = unsafe { ctrl.GetState() }.ok() == Some(AudioSessionStateActive);
        let root_pid = climb_matching_root(pid, source_app, &parents);
        if best.is_none_or(|(prev_active, _)| is_active && !prev_active) {
            best = Some((is_active, root_pid));
        }
    }

    best.map(|(_, pid)| pid)
}

/// Builds an `ActivateAudioInterfaceAsync` activation `PROPVARIANT` whose
/// `VT_BLOB` payload is allocated on the COM task heap (`CoTaskMemAlloc`) so
/// `PROPVARIANT::drop` (`PropVariantClear` -> `CoTaskMemFree`) frees valid
/// heap memory rather than a stack address.
pub(crate) fn build_activation_propvariant(pid: u32) -> windows::core::Result<PROPVARIANT> {
    let size = std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>();
    let raw = unsafe { CoTaskMemAlloc(size) }.cast::<AUDIOCLIENT_ACTIVATION_PARAMS>();
    if raw.is_null() {
        return Err(windows::core::Error::from(E_OUTOFMEMORY));
    }
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    unsafe {
        std::ptr::write(raw, params);
    }
    let mut prop = PROPVARIANT::default();
    let mut inner = PROPVARIANT_0_0 {
        vt: VT_BLOB,
        ..Default::default()
    };
    inner.Anonymous.blob = BLOB {
        cbSize: size as u32,
        pBlobData: raw.cast::<u8>(),
    };
    prop.Anonymous.Anonymous = core::mem::ManuallyDrop::new(inner);
    Ok(prop)
}

fn activate_process_loopback(pid: u32) -> windows::core::Result<IAudioClient> {
    let prop = build_activation_propvariant(pid)?;
    let done_event = WakeEvent::new().ok_or_else(|| windows::core::Error::from(E_FAIL))?;
    let handler: IActivateAudioInterfaceCompletionHandler = ProcessActivationHandler {
        event: done_event.clone(),
    }
    .into();
    let op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&prop),
            &handler,
        )
    }?;

    if !done_event.wait(2_500) {
        return Err(windows::core::Error::from(E_FAIL));
    }

    let mut hr = HRESULT(0);
    let mut unk: Option<IUnknown> = None;
    unsafe { op.GetActivateResult(&mut hr, &mut unk)? };
    hr.ok()?;
    unk.ok_or_else(|| windows::core::Error::from(E_FAIL))?
        .cast()
}

fn open_process_loopback(pid: u32) -> Result<(IAudioClient, StreamFormat), windows::core::Error> {
    let client = activate_process_loopback(pid)?;
    let fmt = WAVEFORMATEX {
        wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
        nChannels: 2,
        nSamplesPerSec: 48_000,
        nAvgBytesPerSec: 48_000 * 8,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            200_000,
            0,
            &fmt,
            None,
        )?;
    }
    Ok((
        client,
        StreamFormat {
            channels: 2,
            sample_rate: 48_000.0,
            format: SampleFormat::F32,
        },
    ))
}

fn open_system_loopback(
) -> Result<(IAudioClient, StreamFormat), Box<dyn std::error::Error + Send + Sync>> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole)? };
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
    let format_ptr = unsafe { client.GetMixFormat()? };

    let stream = match detect_format(format_ptr) {
        Some(f) => f,
        None => {
            unsafe { CoTaskMemFree(Some(format_ptr as *const core::ffi::c_void)) };
            return Err("unsupported loopback mix format".into());
        }
    };
    let init = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            200_000,
            0,
            format_ptr,
            None,
        )
    };
    unsafe { CoTaskMemFree(Some(format_ptr as *const core::ffi::c_void)) };
    init.map_err(|e| format!("IAudioClient::Initialize: {e}"))?;
    Ok((client, stream))
}

enum CaptureMode {
    ProcessLoopback { source_app: String },
    LegacySystemFallback,
}

struct ComGuard(bool);

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn capture_loop(
    bus: beautify_core::event::EventBus,
    stop: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    options: Arc<parking_lot::RwLock<SpectrumOptions>>,
    wake_event: WakeEvent,
    controller: Arc<SpectrumTargetController>,
) {
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let _com_guard = ComGuard(com_ok);

    let mut cleared_while_idle = false;
    let mut paused_until_play = true;
    let mut legacy_forced = !supports_process_loopback();
    if legacy_forced {
        tracing::debug!("Windows build < 20348; using gated system loopback fallback");
    }

    while !stop.load(Ordering::Acquire) {
        wake_event.reset();
        let (target_opt, target_gen, device_gen) = controller.snapshot();

        let Some(target) = target_opt else {
            paused_until_play = true;
            running.store(false, Ordering::Release);
            if !cleared_while_idle {
                emit_silence(&bus, &options);
                cleared_while_idle = true;
            }
            wake_event.wait(2_000);
            continue;
        };

        // Do not hold a live WASAPI stream open while playback is paused at startup
        // or after the pause fade-out window has finished.
        if !target.is_playing && (legacy_forced || paused_until_play) {
            running.store(false, Ordering::Release);
            if !cleared_while_idle {
                emit_silence(&bus, &options);
                cleared_while_idle = true;
            }
            wake_event.wait(if legacy_forced { 500 } else { 2_000 });
            continue;
        }
        if target.is_playing {
            paused_until_play = false;
        }

        let (client, stream, mode) = if !legacy_forced {
            let Some(pid) = resolve_music_pid(&target.source_app) else {
                // Music app just started or hasn't opened audio render stream yet.
                running.store(false, Ordering::Release);
                if !cleared_while_idle {
                    emit_silence(&bus, &options);
                    cleared_while_idle = true;
                }
                wake_event.wait(200);
                continue;
            };
            match open_process_loopback(pid) {
                Ok((client, stream)) => {
                    tracing::info!(pid, app = %target.source_app, "process loopback capture opened");
                    (
                        client,
                        stream,
                        CaptureMode::ProcessLoopback {
                            source_app: target.source_app.clone(),
                        },
                    )
                }
                Err(e) if e.code() == E_NOTIMPL => {
                    tracing::debug!(
                        "Process Loopback E_NOTIMPL; falling back to gated system loopback"
                    );
                    legacy_forced = true;
                    continue;
                }
                Err(e) => {
                    tracing::debug!(pid, error = %e, "process loopback open failed; retrying");
                    wake_event.wait(300);
                    continue;
                }
            }
        } else {
            match open_system_loopback() {
                Ok((client, stream)) => {
                    tracing::info!(
                        rate = stream.sample_rate as u32,
                        channels = stream.channels,
                        "legacy loopback capture opened"
                    );
                    (client, stream, CaptureMode::LegacySystemFallback)
                }
                Err(e) => {
                    tracing::warn!("spectrum capture unavailable: {e}");
                    running.store(false, Ordering::Release);
                    wake_event.wait(1_000);
                    continue;
                }
            }
        };

        let Ok(audio_event) = (unsafe { CreateEventW(None, false, false, None) }) else {
            break;
        };
        if unsafe { client.SetEventHandle(audio_event) }.is_err() {
            unsafe {
                let _ = CloseHandle(audio_event);
            }
            wake_event.wait(300);
            continue;
        }
        let Ok(capture) = (unsafe { client.GetService::<IAudioCaptureClient>() }) else {
            unsafe {
                let _ = CloseHandle(audio_event);
            }
            wake_event.wait(300);
            continue;
        };
        if unsafe { client.Start() }.is_err() {
            unsafe {
                let _ = CloseHandle(audio_event);
            }
            wake_event.wait(300);
            continue;
        }

        running.store(true, Ordering::Release);
        cleared_while_idle = false;

        let pump_res = pump(
            &bus,
            &capture,
            audio_event,
            &stop,
            stream,
            &options,
            &wake_event,
            &controller,
            target_gen,
            device_gen,
            &mode,
        );

        running.store(false, Ordering::Release);
        unsafe {
            let _ = client.Stop();
            let _ = CloseHandle(audio_event);
        }

        match pump_res {
            Ok(paused_settled) => {
                if paused_settled {
                    paused_until_play = true;
                    cleared_while_idle = true;
                }
            }
            Err(e) => {
                tracing::debug!("spectrum pump restarted: {e}");
                wake_event.wait(150);
            }
        }
    }
    running.store(false, Ordering::Release);
}

#[allow(clippy::too_many_arguments)]
fn pump(
    bus: &beautify_core::event::EventBus,
    capture: &IAudioCaptureClient,
    audio_event: HANDLE,
    stop: &AtomicBool,
    stream: StreamFormat,
    options: &parking_lot::RwLock<SpectrumOptions>,
    wake_event: &WakeEvent,
    controller: &SpectrumTargetController,
    start_target_gen: u64,
    start_device_gen: u64,
    mode: &CaptureMode,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let handles = [audio_event, HANDLE(wake_event.raw_handle())];

    let mut ring = Ring::with_capacity(RING_CAPACITY);
    let mut window_samples = vec![0.0f32; FFT_SIZE];
    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(FFT_SIZE);
    let window: Vec<f32> = (0..FFT_SIZE)
        .map(|i| {
            let x = i as f32 / (FFT_SIZE - 1) as f32;
            0.5 - 0.5 * (2.0 * std::f32::consts::PI * x).cos()
        })
        .collect();
    let mut scratch = vec![Complex::new(0.0f32, 0.0); fft.get_inplace_scratch_len()];
    let mut fft_buffer = vec![Complex::new(0.0f32, 0.0); FFT_SIZE];
    let mut smoothed: Vec<f32> = Vec::new();
    let mut bands: Vec<f32> = Vec::new();
    let mut cached_bars: usize = 0;
    let mut cached_specs: Vec<BandSpec> = Vec::new();
    let mut dynamics = SpectrumDynamics::default();

    let mut last_emit = std::time::Instant::now();
    let mut paused_since: Option<std::time::Instant> = None;
    let mut published_silence = false;

    while !stop.load(Ordering::Acquire) {
        let waited = unsafe { WaitForMultipleObjects(&handles, false, 200) };
        if stop.load(Ordering::Acquire) {
            break;
        }
        if waited.0 == WAIT_OBJECT_0.0 + 1 {
            let (cur_target, cur_tg, cur_dg) = controller.snapshot();
            if cur_dg != start_device_gen {
                return Ok(false);
            }
            if cur_tg != start_target_gen {
                match (mode, cur_target.as_ref()) {
                    (_, None) => return Ok(false),
                    (CaptureMode::ProcessLoopback { source_app, .. }, Some(next))
                        if !next.source_app.eq_ignore_ascii_case(source_app) =>
                    {
                        return Ok(false);
                    }
                    (CaptureMode::LegacySystemFallback, Some(next)) if !next.is_playing => {
                        return Ok(false);
                    }
                    _ => {
                        // Only play/pause changed on the same target app; stay attached briefly.
                        wake_event.reset();
                    }
                }
            }
        }

        // Check paused timeout / target check without spinning on undrained audio_event.
        let (cur_target, _, _) = controller.snapshot();
        match cur_target {
            None => return Ok(false),
            Some(ref t) if !t.is_playing => {
                if matches!(mode, CaptureMode::LegacySystemFallback) {
                    return Ok(false);
                }
                let ps = *paused_since.get_or_insert_with(std::time::Instant::now);
                // After pause fade-out finishes, stop capture cleanly and sleep until resumed.
                if ps.elapsed().as_millis() > 1_500 {
                    if !published_silence {
                        emit_silence(bus, options);
                    }
                    return Ok(true);
                }
            }
            Some(_) => {
                paused_since = None;
            }
        }

        let mut got_samples = false;
        loop {
            let packet = unsafe { capture.GetNextPacketSize() }?;
            if packet == 0 {
                break;
            }
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut frames: u32 = 0;
            let mut flags: u32 = 0;
            unsafe { capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)? };

            if frames > 0 {
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                let count = frames as usize;
                if silent || data.is_null() {
                    // Explicit silence: keep the ring advancing so the display
                    // decays instead of freezing on the last loud frame.
                    ring.push_silence(count);
                } else {
                    match stream.format {
                        SampleFormat::F32 => {
                            let samples = unsafe {
                                std::slice::from_raw_parts(
                                    data as *const f32,
                                    count * stream.channels,
                                )
                            };
                            for frame in samples.chunks_exact(stream.channels) {
                                let sum: f32 = frame.iter().sum();
                                ring.push(sum / stream.channels as f32);
                            }
                        }
                        SampleFormat::I16 => {
                            let samples = unsafe {
                                std::slice::from_raw_parts(
                                    data as *const i16,
                                    count * stream.channels,
                                )
                            };
                            for frame in samples.chunks_exact(stream.channels) {
                                let sum: f32 = frame.iter().map(|s| *s as f32 / 32768.0).sum();
                                ring.push(sum / stream.channels as f32);
                            }
                        }
                    }
                }
                got_samples = true;
            }
            unsafe { capture.ReleaseBuffer(frames)? };
        }

        if !got_samples && ring.len() < FFT_SIZE {
            continue;
        }

        let opts = *options.read();
        let bars_count = opts.bars.max(1);
        if bars_count != cached_bars || cached_specs.is_empty() {
            cached_specs = band_specs_for(stream.sample_rate, FFT_SIZE, bars_count);
            cached_bars = bars_count;
        }

        let ready = ring.len() >= FFT_SIZE;
        if ready {
            ring.copy_newest_into(&mut window_samples);
        }
        let rms = if ready {
            (window_samples.iter().map(|s| s * s).sum::<f32>() / FFT_SIZE as f32).sqrt()
        } else {
            0.0
        };

        let now = std::time::Instant::now();
        let interval = FRAME_INTERVAL_MS;

        let quiet = rms < SILENCE_RMS;
        if quiet && published_silence {
            continue;
        }

        if ready && now.duration_since(last_emit).as_millis() >= interval {
            last_emit = now;
            if quiet {
                dynamics.decay_silence();
                smoothed.resize(bars_count, 0.0);
                smoothed.fill(0.0);
                published_silence = true;
                bus.publish(&Event::Spectrum(Arc::new(SpectrumFrame {
                    bands: smoothed.clone(),
                    level: 0.0,
                })));
                continue;
            }
            published_silence = false;
            compute_bars_with_specs(
                &window_samples,
                &window,
                &mut fft_buffer,
                &mut scratch,
                fft.as_ref(),
                &cached_specs,
                &opts,
                &mut dynamics,
                &mut bands,
                &mut smoothed,
            );
            bus.publish(&Event::Spectrum(Arc::new(SpectrumFrame {
                bands: smoothed.clone(),
                level: rms.min(1.0),
            })));
        }
    }

    Ok(false)
}

/// Fixed-capacity ring of mono samples.
///
/// The obvious `Vec` + `remove(0)` is a memmove of the whole buffer per sample,
/// which at 48 kHz is hundreds of megabytes a second of pointless copying — it
/// showed up as several percent of a core spent while nothing was even playing.
#[derive(Debug)]
pub struct Ring {
    data: Vec<f32>,
    write: usize,
    filled: usize,
}

impl Ring {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            data: vec![0.0; capacity],
            write: 0,
            filled: 0,
        }
    }

    pub fn push(&mut self, sample: f32) {
        let capacity = self.data.len();
        self.data[self.write] = sample;
        self.write = (self.write + 1) % capacity;
        self.filled = (self.filled + 1).min(capacity);
    }

    pub fn push_silence(&mut self, count: usize) {
        let capacity = self.data.len();
        if count >= capacity {
            self.data.fill(0.0);
            self.write = 0;
            self.filled = capacity;
            return;
        }
        let first = (capacity - self.write).min(count);
        self.data[self.write..self.write + first].fill(0.0);
        let rem = count - first;
        if rem > 0 {
            self.data[..rem].fill(0.0);
        }
        self.write = (self.write + count) % capacity;
        self.filled = (self.filled + count).min(capacity);
    }

    pub fn len(&self) -> usize {
        self.filled
    }

    pub fn is_empty(&self) -> bool {
        self.filled == 0
    }

    pub fn capacity(&self) -> usize {
        self.data.len()
    }

    /// The newest `out.len()` samples, oldest first.
    ///
    /// Copies into the caller's buffer, which is a single 8 KB memcpy per frame
    /// instead of a rotation of the whole ring.
    pub fn copy_newest_into(&self, out: &mut [f32]) {
        let count = out.len().min(self.filled);
        let capacity = self.data.len();
        // Index of the oldest sample we want.
        let start = (self.write + capacity - count) % capacity;
        for (index, slot) in out[..count].iter_mut().enumerate() {
            *slot = self.data[(start + index) % capacity];
        }
        for slot in out[count..].iter_mut() {
            *slot = 0.0;
        }
    }
}

pub(crate) fn compute_band_ranges(
    sample_rate: f32,
    fft_size: usize,
    bars: usize,
) -> Vec<(usize, usize)> {
    let bars = bars.max(1);
    let bins = fft_size / 2;
    let ratio = (BAND_MAX_HZ / BAND_MIN_HZ).powf(1.0 / bars as f32);
    let bin_width = sample_rate / fft_size as f32;
    let mut ranges = Vec::with_capacity(bars);
    for b in 0..bars {
        let low = BAND_MIN_HZ * ratio.powi(b as i32);
        let high = low * ratio;
        let lo_bin = ((low / bin_width).floor() as usize).clamp(1, bins - 1);
        let hi_bin = ((high / bin_width).ceil() as usize).clamp(lo_bin + 1, bins);
        ranges.push((lo_bin, hi_bin));
    }
    ranges
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct BandSpec {
    lo_bin: usize,
    hi_bin: usize,
    tilt_db: f32,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SpectrumDynamics {
    env_peak_db: f32,
}

const AGC_MIN_PEAK_DB: f32 = -52.0;
const AGC_WINDOW_DB: f32 = 26.0;
const SILENCE_GATE_DB: f32 = -66.0;
const CONTRAST_GAMMA: f32 = 1.6;

impl Default for SpectrumDynamics {
    fn default() -> Self {
        Self { env_peak_db: -44.0 }
    }
}

impl SpectrumDynamics {
    fn decay_silence(&mut self) {
        self.env_peak_db = (self.env_peak_db - 0.5).max(-44.0);
    }

    fn update_and_map(&mut self, frame_max_db: f32, band_db: f32, sensitivity: f32) -> f32 {
        if frame_max_db <= SILENCE_GATE_DB {
            return 0.0;
        }
        if band_db <= SILENCE_GATE_DB {
            return 0.0;
        }
        let window_top = self.env_peak_db.max(AGC_MIN_PEAK_DB);
        let window_floor = window_top - AGC_WINDOW_DB;
        let linear = ((band_db - window_floor) / AGC_WINDOW_DB).clamp(0.0, 1.0);
        let shaped = (linear * sensitivity).clamp(0.0, 1.0);
        shaped.powf(CONTRAST_GAMMA)
    }

    fn step_envelope(&mut self, frame_max_db: f32) {
        if frame_max_db <= SILENCE_GATE_DB {
            self.decay_silence();
            return;
        }
        let clamped_peak = frame_max_db.clamp(AGC_MIN_PEAK_DB, 0.0);
        if clamped_peak > self.env_peak_db {
            self.env_peak_db = clamped_peak;
        } else {
            self.env_peak_db = (self.env_peak_db - 0.14)
                .max(clamped_peak)
                .max(AGC_MIN_PEAK_DB);
        }
    }
}

/// Dynamic Island 6-bar perceptual frequency layout: avoids the dull low-left/flat-right
/// analyser slope by applying gentle high-frequency tilt compensation and placing primary
/// rhythmic drivers (Kick & Lead Vocal) in the middle pair [2, 3] flanked by secondary
/// warmth/low-mid [1, 4] and air/presence sparkles on the outer edges [0, 5].
pub(crate) fn dynamic_island_band_specs(sample_rate: f32, fft_size: usize) -> Vec<BandSpec> {
    const LAYOUT: [(f32, f32, f32); 6] = [
        (4200.0, 10500.0, 4.0), // Outer-left: Air / Hi-hat sparkle
        (280.0, 650.0, 1.5),    // Inner-left: Low-mid / Snare body
        (50.0, 130.0, -1.0),    // Center-left: Sub / Kick drum
        (650.0, 1750.0, 2.5),   // Center-right: Lead vocal
        (130.0, 280.0, 0.0),    // Inner-right: Bassline
        (1750.0, 4200.0, 3.2),  // Outer-right: Vocal presence / Synth
    ];
    let bins = fft_size / 2;
    let bin_width = (sample_rate / fft_size as f32).max(1.0);
    LAYOUT
        .iter()
        .map(|&(lo_hz, hi_hz, tilt_db)| {
            let lo_bin = ((lo_hz / bin_width).round() as usize).clamp(1, bins.saturating_sub(1));
            let hi_bin = ((hi_hz / bin_width).round() as usize).clamp(lo_bin + 1, bins);
            BandSpec {
                lo_bin,
                hi_bin,
                tilt_db,
            }
        })
        .collect()
}

fn band_specs_for(sample_rate: f32, fft_size: usize, bars: usize) -> Vec<BandSpec> {
    if bars == beautify_core::model::SPECTRUM_BANDS {
        dynamic_island_band_specs(sample_rate, fft_size)
    } else {
        compute_band_ranges(sample_rate, fft_size, bars)
            .into_iter()
            .map(|(lo_bin, hi_bin)| BandSpec {
                lo_bin,
                hi_bin,
                tilt_db: 0.0,
            })
            .collect()
    }
}

/// Fill `smoothed` with `opts.bars` magnitudes in `0.0..=1.0`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn compute_bars(
    ring: &[f32],
    window: &[f32],
    fft_buffer: &mut [Complex<f32>],
    scratch: &mut [Complex<f32>],
    fft: &dyn rustfft::Fft<f32>,
    sample_rate: f32,
    opts: &SpectrumOptions,
    bands: &mut Vec<f32>,
    smoothed: &mut Vec<f32>,
) {
    let specs = band_specs_for(sample_rate, FFT_SIZE, opts.bars);
    let mut dyn_state = SpectrumDynamics::default();
    compute_bars_with_specs(
        ring,
        window,
        fft_buffer,
        scratch,
        fft,
        &specs,
        opts,
        &mut dyn_state,
        bands,
        smoothed,
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_bars_with_specs(
    ring: &[f32],
    window: &[f32],
    fft_buffer: &mut [Complex<f32>],
    scratch: &mut [Complex<f32>],
    fft: &dyn rustfft::Fft<f32>,
    specs: &[BandSpec],
    opts: &SpectrumOptions,
    dynamics: &mut SpectrumDynamics,
    bands: &mut Vec<f32>,
    smoothed: &mut Vec<f32>,
) {
    if ring.len() < FFT_SIZE {
        return;
    }

    for (i, out) in fft_buffer.iter_mut().enumerate() {
        out.re = ring[i] * window[i];
        out.im = 0.0;
    }
    fft.process_with_scratch(fft_buffer, scratch);

    let mut dbs = [0.0f32; 32];
    let count = specs.len();
    let mut dynamic_dbs = if count > dbs.len() {
        Some(Vec::with_capacity(count))
    } else {
        None
    };

    let mut frame_max_db = f32::NEG_INFINITY;
    for (idx, spec) in specs.iter().enumerate() {
        let slice = &fft_buffer[spec.lo_bin..spec.hi_bin];
        let n = slice.len().max(1) as f32;
        let mut sum_sq = 0.0f32;
        let mut peak = 0.0f32;
        for c in slice {
            let mag = c.norm();
            sum_sq += mag * mag;
            if mag > peak {
                peak = mag;
            }
        }
        let rms_mag = (sum_sq / n).sqrt();
        let amplitude = (peak * 0.45 + rms_mag * 0.55) * 2.0 / FFT_SIZE as f32;
        let db = 20.0 * (amplitude + 1e-9).log10() + spec.tilt_db;
        if db > frame_max_db {
            frame_max_db = db;
        }
        if let Some(ref mut v) = dynamic_dbs {
            v.push(db);
        } else {
            dbs[idx] = db;
        }
    }

    dynamics.step_envelope(frame_max_db);
    bands.clear();
    bands.reserve(count);
    for idx in 0..count {
        let db = dynamic_dbs.as_ref().map_or(dbs[idx], |v| v[idx]);
        bands.push(dynamics.update_and_map(frame_max_db, db, opts.sensitivity));
    }

    if smoothed.len() != bands.len() {
        *smoothed = bands.clone();
        return;
    }
    let fall = opts.smoothing.clamp(0.0, 0.95);
    // Near-instant beat attack paired with fluid decay.
    let rise = (fall * 0.12).clamp(0.0, 0.35);
    for (value, target) in smoothed.iter_mut().zip(bands.iter()) {
        let coefficient = if *target > *value { rise } else { fall };
        *value = *value * coefficient + *target * (1.0 - coefficient);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hann() -> Vec<f32> {
        (0..FFT_SIZE)
            .map(|i| {
                let x = i as f32 / (FFT_SIZE - 1) as f32;
                0.5 - 0.5 * (2.0 * std::f32::consts::PI * x).cos()
            })
            .collect()
    }

    fn analyse(samples: &[f32], bars: usize) -> Vec<f32> {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let mut buffer = vec![Complex::new(0.0f32, 0.0); FFT_SIZE];
        let mut scratch = vec![Complex::new(0.0f32, 0.0); fft.get_inplace_scratch_len()];
        let mut bands = Vec::new();
        let mut smoothed = Vec::new();
        let opts = SpectrumOptions {
            bars,
            sensitivity: 1.0,
            smoothing: 0.0,
        };
        compute_bars(
            samples,
            &hann(),
            &mut buffer,
            &mut scratch,
            fft.as_ref(),
            48_000.0,
            &opts,
            &mut bands,
            &mut smoothed,
        );
        smoothed
    }

    /// Loudest band index for a pure tone at `freq`.
    fn peak_band(freq: f32, bars: usize) -> usize {
        let samples: Vec<f32> = (0..FFT_SIZE)
            .map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / 48_000.0).sin() * 0.8)
            .collect();
        let out = analyse(&samples, bars);
        assert_eq!(out.len(), bars);
        out.iter()
            .enumerate()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
            .unwrap()
            .0
    }

    #[test]
    fn silence_produces_near_zero_bands() {
        let out = analyse(&vec![0.0; FFT_SIZE], 16);
        assert_eq!(out.len(), 16);
        assert!(
            out.iter().all(|v| *v < 0.02),
            "silence should not light up: {out:?}"
        );
    }

    /// The renderer draws one bar per band, so the band count *is* the bar
    /// count. This pins the frame the app actually produces to the shared
    /// constant, so changing one side alone cannot leave bars unfed.
    #[test]
    fn the_frame_has_exactly_the_shared_band_count() {
        let bars = crate::SpectrumOptions::default().bars;
        assert_eq!(bars, beautify_core::model::SPECTRUM_BANDS);
        assert_eq!(analyse(&vec![0.0; FFT_SIZE], bars).len(), bars);
    }

    #[test]
    fn a_tone_lands_in_the_expected_band_and_is_log_scaled() {
        let bars = 24;
        // Bands are log-spaced from 40 Hz to 16 kHz. Compute where each test
        // frequency should land by the same formula the implementation uses.
        let expected = |freq: f32| {
            let ratio = (BAND_MAX_HZ / BAND_MIN_HZ).powf(1.0 / bars as f32);
            let idx = (freq / BAND_MIN_HZ).log(ratio).floor() as usize;
            idx.min(bars - 1)
        };

        for freq in [100.0f32, 440.0, 1000.0, 4000.0] {
            let got = peak_band(freq, bars);
            let want = expected(freq);
            assert!(
                got.abs_diff(want) <= 1,
                "{freq} Hz peaked at band {got}, expected {want}"
            );
        }
    }

    #[test]
    fn higher_frequencies_land_in_higher_bands() {
        let bars = 24;
        let low = peak_band(100.0, bars);
        let mid = peak_band(1000.0, bars);
        let high = peak_band(6000.0, bars);
        assert!(low < mid, "100 Hz ({low}) should be below 1 kHz ({mid})");
        assert!(mid < high, "1 kHz ({mid}) should be below 6 kHz ({high})");
    }

    #[test]
    fn sensitivity_scales_the_output() {
        let samples: Vec<f32> = (0..FFT_SIZE)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin() * 0.5)
            .collect();

        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let mut buffer = vec![Complex::new(0.0f32, 0.0); FFT_SIZE];
        let mut scratch = vec![Complex::new(0.0f32, 0.0); fft.get_inplace_scratch_len()];
        let mut run = |sensitivity: f32| {
            let mut bands = Vec::new();
            let mut smoothed = Vec::new();
            compute_bars(
                &samples,
                &hann(),
                &mut buffer,
                &mut scratch,
                fft.as_ref(),
                48_000.0,
                &SpectrumOptions {
                    bars: 8,
                    sensitivity,
                    smoothing: 0.0,
                },
                &mut bands,
                &mut smoothed,
            );
            smoothed
        };
        let quiet = run(0.5);
        let loud = run(1.0);
        assert!(loud.iter().sum::<f32>() > quiet.iter().sum::<f32>());
    }

    #[test]
    fn smoothing_is_asymmetric() {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let mut buffer = vec![Complex::new(0.0f32, 0.0); FFT_SIZE];
        let mut scratch = vec![Complex::new(0.0f32, 0.0); fft.get_inplace_scratch_len()];
        let loud: Vec<f32> = (0..FFT_SIZE)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin())
            .collect();
        let opts = SpectrumOptions {
            bars: 8,
            sensitivity: 1.0,
            smoothing: 0.8,
        };

        let mut bands = Vec::new();
        let mut smoothed = vec![0.0f32; 8];
        compute_bars(
            &loud,
            &hann(),
            &mut buffer,
            &mut scratch,
            fft.as_ref(),
            48_000.0,
            &opts,
            &mut bands,
            &mut smoothed,
        );
        let after_loud = smoothed.clone();

        // One silent frame: the bars must fall, but less than they rose.
        compute_bars(
            &vec![0.0; FFT_SIZE],
            &hann(),
            &mut buffer,
            &mut scratch,
            fft.as_ref(),
            48_000.0,
            &opts,
            &mut bands,
            &mut smoothed,
        );
        assert!(
            smoothed.iter().zip(after_loud.iter()).all(|(a, b)| a <= b),
            "silence must not raise a band"
        );
        assert!(
            smoothed.iter().any(|v| *v > 0.0),
            "a single silent frame should not wipe the display"
        );
    }

    #[test]
    fn ring_buffer_keeps_only_the_newest_samples() {
        let mut ring = Ring::with_capacity(RING_CAPACITY);
        for i in 0..(RING_CAPACITY + 500) {
            ring.push(i as f32);
        }
        assert_eq!(ring.len(), RING_CAPACITY);
        assert!(ring.len() <= ring.capacity());

        let mut newest = vec![0.0f32; 4];
        ring.copy_newest_into(&mut newest);
        let last = (RING_CAPACITY + 499) as f32;
        assert_eq!(newest, vec![last - 3.0, last - 2.0, last - 1.0, last]);
    }

    #[test]
    fn a_partly_filled_ring_zero_pads_the_tail() {
        // Only reachable when fewer samples than a window exist, which the
        // caller guards against; the contract is documented here anyway.
        let mut ring = Ring::with_capacity(RING_CAPACITY);
        ring.push(1.0);
        ring.push(2.0);
        let mut out = vec![9.0f32; 5];
        ring.copy_newest_into(&mut out);
        assert_eq!(out, vec![1.0, 2.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn pushing_silence_advances_the_ring() {
        let mut ring = Ring::with_capacity(RING_CAPACITY);
        ring.push(5.0);
        ring.push_silence(3);
        assert_eq!(ring.len(), 4);
        let mut out = vec![9.0f32; 4];
        ring.copy_newest_into(&mut out);
        assert_eq!(out, vec![5.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn short_input_does_not_panic() {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let mut buffer = vec![Complex::new(0.0f32, 0.0); FFT_SIZE];
        let mut scratch = vec![Complex::new(0.0f32, 0.0); fft.get_inplace_scratch_len()];
        let mut bands = Vec::new();
        let mut smoothed = Vec::new();
        compute_bars(
            &[1.0, 2.0, 3.0],
            &hann(),
            &mut buffer,
            &mut scratch,
            fft.as_ref(),
            48_000.0,
            &SpectrumOptions::default(),
            &mut bands,
            &mut smoothed,
        );
        assert!(smoothed.is_empty());
    }

    fn sine_wave(freq: f32, amp: f32) -> Vec<f32> {
        (0..FFT_SIZE)
            .map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / 48_000.0).sin() * amp)
            .collect()
    }

    #[test]
    fn frame_cadence_matches_60fps_target() {
        const _: () = assert!(
            FRAME_INTERVAL_MS <= 16,
            "spectrum emission interval is too coarse for fluid motion"
        );
    }

    #[test]
    fn dynamic_island_six_bands_center_rhythmic_drivers() {
        let specs = dynamic_island_band_specs(48_000.0, FFT_SIZE);
        assert_eq!(specs.len(), beautify_core::model::SPECTRUM_BANDS);
        assert_eq!(specs.len(), 6);

        let planner = FftPlanner::<f32>::new();
        let mut planner = planner;
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let mut buffer = vec![Complex::new(0.0f32, 0.0); FFT_SIZE];
        let mut scratch = vec![Complex::new(0.0f32, 0.0); fft.get_inplace_scratch_len()];
        let win = hann();

        let mut peak_slot = |freq: f32| {
            let mut bands = Vec::new();
            let mut smoothed = Vec::new();
            let mut dyn_state = SpectrumDynamics::default();
            compute_bars_with_specs(
                &sine_wave(freq, 0.4),
                &win,
                &mut buffer,
                &mut scratch,
                fft.as_ref(),
                &specs,
                &SpectrumOptions {
                    bars: 6,
                    sensitivity: 1.0,
                    smoothing: 0.0,
                },
                &mut dyn_state,
                &mut bands,
                &mut smoothed,
            );
            smoothed
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
                .unwrap()
                .0
        };

        // Kick (85 Hz) and lead vocal (1000 Hz) drive the inner pair [2, 3], while
        // crisp air/sparkle (6500 Hz) and presence (2800 Hz) occupy outer edges [0, 5].
        let kick_slot = peak_slot(85.0);
        let vocal_slot = peak_slot(1000.0);
        let air_slot = peak_slot(6500.0);
        assert!(
            matches!(kick_slot, 2 | 3) && matches!(vocal_slot, 2 | 3) && kick_slot != vocal_slot,
            "expected kick & vocal in distinct center slots [2, 3], got kick={kick_slot}, vocal={vocal_slot}"
        );
        assert!(
            matches!(air_slot, 0 | 5),
            "expected treble air on an outer slot [0, 5], got {air_slot}"
        );
    }

    #[test]
    fn compressed_loud_track_keeps_dynamic_contrast_between_beat_and_lull() {
        let specs = dynamic_island_band_specs(48_000.0, FFT_SIZE);
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let mut buffer = vec![Complex::new(0.0f32, 0.0); FFT_SIZE];
        let mut scratch = vec![Complex::new(0.0f32, 0.0); fft.get_inplace_scratch_len()];
        let win = hann();
        let opts = SpectrumOptions {
            bars: 6,
            sensitivity: 1.0,
            smoothing: 0.0,
        };
        let mut dyn_state = SpectrumDynamics::default();
        let mut bands = Vec::new();
        let mut smoothed = Vec::new();

        // Loud steady bed (-10 dB ≈ 0.32 amplitude).
        let loud_bed = sine_wave(95.0, 0.32);
        for _ in 0..25 {
            compute_bars_with_specs(
                &loud_bed,
                &win,
                &mut buffer,
                &mut scratch,
                fft.as_ref(),
                &specs,
                &opts,
                &mut dyn_state,
                &mut bands,
                &mut smoothed,
            );
        }
        // Quieter dip (-24 dB from full scale, 14 dB below bed).
        let lull = sine_wave(95.0, 0.06);
        compute_bars_with_specs(
            &lull,
            &win,
            &mut buffer,
            &mut scratch,
            fft.as_ref(),
            &specs,
            &opts,
            &mut dyn_state,
            &mut bands,
            &mut smoothed,
        );
        let lull_max = smoothed.iter().copied().fold(0.0f32, f32::max);

        // Beat transient (-2 dB ≈ 0.80 amplitude).
        let beat = sine_wave(95.0, 0.80);
        compute_bars_with_specs(
            &beat,
            &win,
            &mut buffer,
            &mut scratch,
            fft.as_ref(),
            &specs,
            &opts,
            &mut dyn_state,
            &mut bands,
            &mut smoothed,
        );
        let beat_max = smoothed.iter().copied().fold(0.0f32, f32::max);

        assert!(
            lull_max < 0.35 && beat_max > 0.78 && (beat_max - lull_max) > 0.45,
            "AGC must deliver wide contrast on loud tracks: lull={lull_max}, beat={beat_max}"
        );
    }

    #[test]
    fn quiet_track_remains_vivid_with_agc() {
        let specs = dynamic_island_band_specs(48_000.0, FFT_SIZE);
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let mut buffer = vec![Complex::new(0.0f32, 0.0); FFT_SIZE];
        let mut scratch = vec![Complex::new(0.0f32, 0.0); fft.get_inplace_scratch_len()];
        let win = hann();
        let opts = SpectrumOptions {
            bars: 6,
            sensitivity: 1.0,
            smoothing: 0.0,
        };
        let mut dyn_state = SpectrumDynamics::default();
        let mut bands = Vec::new();
        let mut smoothed = Vec::new();

        let quiet = sine_wave(95.0, 0.015);
        for _ in 0..120 {
            compute_bars_with_specs(
                &quiet,
                &win,
                &mut buffer,
                &mut scratch,
                fft.as_ref(),
                &specs,
                &opts,
                &mut dyn_state,
                &mut bands,
                &mut smoothed,
            );
        }
        let peak = smoothed.iter().copied().fold(0.0f32, f32::max);
        assert!(
            peak >= 0.70,
            "quiet acoustic track should stay responsive under AGC, got peak={peak}"
        );
    }

    #[test]
    fn attack_rises_near_instantly_while_release_decays_smoothly() {
        let specs = dynamic_island_band_specs(48_000.0, FFT_SIZE);
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let mut buffer = vec![Complex::new(0.0f32, 0.0); FFT_SIZE];
        let mut scratch = vec![Complex::new(0.0f32, 0.0); fft.get_inplace_scratch_len()];
        let win = hann();
        let opts = SpectrumOptions::default(); // smoothing = 0.6
        let mut dyn_state = SpectrumDynamics::default();
        let mut bands = Vec::new();
        let mut smoothed = vec![0.0f32; 6];

        let beat = sine_wave(95.0, 0.8);
        compute_bars_with_specs(
            &beat,
            &win,
            &mut buffer,
            &mut scratch,
            fft.as_ref(),
            &specs,
            &opts,
            &mut dyn_state,
            &mut bands,
            &mut smoothed,
        );
        let first_attack = smoothed.iter().copied().fold(0.0f32, f32::max);
        assert!(
            first_attack > 0.85,
            "first beat frame should punch upward cleanly, got {first_attack}"
        );

        compute_bars_with_specs(
            &vec![0.0; FFT_SIZE],
            &win,
            &mut buffer,
            &mut scratch,
            fft.as_ref(),
            &specs,
            &opts,
            &mut dyn_state,
            &mut bands,
            &mut smoothed,
        );
        let after_one_silent = smoothed.iter().copied().fold(0.0f32, f32::max);
        assert!(
            after_one_silent > first_attack * 0.50,
            "release should decay gracefully, got {after_one_silent} from {first_attack}"
        );
    }
}

#[cfg(test)]
mod process_match_tests {
    use super::*;

    #[test]
    fn matches_exe_name_case_insensitively() {
        assert!(source_app_matches_process(
            "Spotify.exe",
            "spotify.exe",
            None
        ));
        assert!(source_app_matches_process(
            "cloudmusic",
            "cloudmusic.exe",
            None
        ));
        assert!(source_app_matches_process(
            r"C:\Program Files\Netease\CloudMusic\cloudmusic.exe",
            "cloudmusic.exe",
            None
        ));
        assert!(!source_app_matches_process(
            "msedge.exe",
            "cloudmusic.exe",
            None
        ));
    }

    #[test]
    fn matches_uwp_aumid_verbatim() {
        let aumid = "AppleInc.AppleMusicWin_nzyj5cx40ttqa!App";
        assert!(source_app_matches_process(
            aumid,
            "AppleMusic.exe",
            Some(aumid)
        ));
        assert!(!source_app_matches_process(
            aumid,
            "QQMusic.exe",
            Some("Other.App_123!App")
        ));
    }

    #[test]
    fn empty_source_app_never_matches() {
        assert!(!source_app_matches_process("", "cloudmusic.exe", None));
    }

    #[test]
    fn precomputed_band_ranges_cover_requested_bar_count() {
        let ranges = compute_band_ranges(48_000.0, FFT_SIZE, 16);
        assert_eq!(ranges.len(), 16);
        assert!(ranges.iter().all(|&(lo, hi)| lo < hi && hi <= FFT_SIZE / 2));
        assert!(ranges.windows(2).all(|w| w[0].0 <= w[1].0));
    }

    #[test]
    fn process_loopback_propvariant_uses_com_heap_memory() {
        let _com_guard = ComGuard(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok());
        for _ in 0..10 {
            let prop = build_activation_propvariant(std::process::id()).expect("valid COM blob");
            let vt = unsafe { prop.Anonymous.Anonymous.vt };
            assert_eq!(vt, VT_BLOB);
            drop(prop);
        }
        assert!(
            unsafe {
                windows::Win32::System::Memory::HeapValidate(
                    windows::Win32::System::Memory::GetProcessHeap().unwrap(),
                    windows::Win32::System::Memory::HEAP_FLAGS(0),
                    None,
                )
            }
            .as_bool(),
            "process heap must remain valid after dropping activation PROPVARIANTs"
        );
    }
}
