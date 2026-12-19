//! Windows Classic Bluetooth paired/connected AirPods enumeration,
//! registry Apple VID/PID lookup, programmatic A2DP/HFP connect/disconnect,
//! WinRT `BluetoothLEAdvertisementWatcher` scanner for Apple `0x004C`,
//! and WASAPI audio endpoint matching.

use std::ptr;
use std::sync::Arc;

use beautify_audio::{device, Flow};
use beautify_core::model::AirPodsModel;
use windows::core::{w, Interface, GUID, PCWSTR};
use windows::Devices::Bluetooth::Advertisement::{
    BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
    BluetoothLEScanningMode,
};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::DataReader;
use windows::Win32::Devices::Bluetooth::{
    BluetoothFindDeviceClose, BluetoothFindFirstDevice, BluetoothFindFirstRadio,
    BluetoothFindNextDevice, BluetoothFindRadioClose, BluetoothSetServiceState,
    BLUETOOTH_DEVICE_INFO, BLUETOOTH_DEVICE_SEARCH_PARAMS, BLUETOOTH_FIND_RADIO_PARAMS,
    BLUETOOTH_SERVICE_ENABLE,
};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::{
    eRender, IDeviceTopology, IMMDevice, IMMDeviceEnumerator, IPart, MMDeviceEnumerator,
    DEVICE_STATE, DEVICE_STATE_ACTIVE, DEVICE_STATE_UNPLUGGED,
};
use windows::Win32::Media::KernelStreaming::{
    IKsControl, KSIDENTIFIER, KSIDENTIFIER_0, KSIDENTIFIER_0_0, KSPROPERTY_TYPE_GET,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD,
    REG_VALUE_TYPE,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::ble::{
    decode_apple_manufacturer_data, infer_model_from_name, model_from_usb_pid, BleContinuityPacket,
    APPLE_COMPANY_ID,
};

const BT_AUDIO_SINK_GUID: GUID = GUID::from_u128(0x0000110b_0000_1000_8000_00805f9b34fb);
const BT_HANDSFREE_GUID: GUID = GUID::from_u128(0x0000111e_0000_1000_8000_00805f9b34fb);
const KSPROPSETID_BT_AUDIO: GUID = GUID::from_u128(0x7fa06c40_b8f6_4c7e_8556_e8c33a12e54d);
const KSPROPERTY_ONESHOT_RECONNECT: u32 = 0;
const KSPROPERTY_ONESHOT_DISCONNECT: u32 = 1;

/// A Classic Bluetooth AirPods / Beats entry discovered from Windows Bluetooth device registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassicAirPodsDevice {
    pub address: u64,
    pub name: String,
    pub model: AirPodsModel,
    pub connected: bool,
    pub paired: bool,
}

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn new() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            should_uninit: hr.is_ok(),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// Query Windows paired/connected Bluetooth devices without issuing a slow radio inquiry.
///
/// Matches by Bluetooth friendly name (`AirPods` / `Beats`) AND falls back to Windows
/// `BTHPORT` registry `VendorID == 0x004C` + `ProductID` so renamed AirPods still match.
pub fn query_classic_airpods() -> Vec<ClassicAirPodsDevice> {
    let params = BLUETOOTH_DEVICE_SEARCH_PARAMS {
        dwSize: std::mem::size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as u32,
        fReturnAuthenticated: true.into(),
        fReturnRemembered: true.into(),
        fReturnConnected: true.into(),
        fReturnUnknown: false.into(),
        fIssueInquiry: false.into(),
        cTimeoutMultiplier: 0,
        hRadio: Default::default(),
    };

    let mut info = BLUETOOTH_DEVICE_INFO {
        dwSize: std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
        ..Default::default()
    };

    let mut devices = Vec::new();
    let Ok(find) = (unsafe { BluetoothFindFirstDevice(&params, &mut info) }) else {
        return devices;
    };

    loop {
        let address = unsafe { info.Address.Anonymous.ullLong };
        let name = utf16_cstr(&info.szName);
        let major_audio = (info.ulClassofDevice & 0x1F00) == 0x0400;
        if !is_find_my_subdevice(&name, major_audio) {
            let model = infer_model_from_name(&name).or_else(|| {
                if major_audio {
                    registry_apple_product_model(address)
                } else {
                    None
                }
            });

            if let Some(model) = model {
                devices.push(ClassicAirPodsDevice {
                    address,
                    name,
                    model,
                    connected: info.fConnected.as_bool(),
                    paired: info.fAuthenticated.as_bool() || info.fRemembered.as_bool(),
                });
            }
        }

        info = BLUETOOTH_DEVICE_INFO {
            dwSize: std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
            ..Default::default()
        };
        if unsafe { BluetoothFindNextDevice(find, &mut info) }.is_err() {
            break;
        }
    }

    unsafe {
        let _ = BluetoothFindDeviceClose(find);
    }

    devices.sort_by_key(|d| (!d.connected, !d.paired));
    devices
}

fn is_find_my_subdevice(name: &str, major_audio: bool) -> bool {
    if major_audio {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    lower.contains("find my") || name.contains("查找")
}

fn registry_apple_product_model(address: u64) -> Option<AirPodsModel> {
    if address == 0 {
        return None;
    }
    let path = format!(
        "SYSTEM\\CurrentControlSet\\Services\\BTHPORT\\Parameters\\Devices\\{:012x}",
        address
    );
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut key = HKEY::default();
    if unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(wide.as_ptr()),
            Some(0),
            KEY_READ,
            &mut key,
        )
    }
    .is_err()
    {
        return None;
    }
    let vid = reg_read_dword(key, w!("VendorID"));
    let pid = reg_read_dword(key, w!("ProductID"));
    unsafe {
        let _ = RegCloseKey(key);
    }
    if vid != Some(APPLE_COMPANY_ID as u32) {
        return None;
    }
    pid.and_then(|p| model_from_usb_pid(p as u16))
        .or(Some(AirPodsModel::Unknown))
}

fn reg_read_dword(key: HKEY, value_name: PCWSTR) -> Option<u32> {
    let mut ty = REG_VALUE_TYPE::default();
    let mut data = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegQueryValueExW(
            key,
            value_name,
            None,
            Some(&mut ty),
            Some((&mut data as *mut u32).cast::<u8>()),
            Some(&mut size),
        )
    };
    if status.is_ok() && ty == REG_DWORD {
        Some(data)
    } else {
        None
    }
}

fn utf16_cstr(slice: &[u16]) -> String {
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..end]).trim().to_string()
}

/// Find the matching active WASAPI playback endpoint `(endpoint_id, is_default)` for `device_name`.
///
/// Prefers Stereo A2DP render endpoints over Hands-Free HFP telephony endpoints when both exist.
pub fn find_airpods_audio_endpoint(device_name: Option<&str>) -> (Option<String>, bool) {
    let Ok(endpoints) = device::list(Flow::Render) else {
        return (None, false);
    };
    pick_best_airpods_endpoint(&endpoints, device_name)
}

pub(crate) fn pick_best_airpods_endpoint(
    endpoints: &[device::AudioDevice],
    device_name: Option<&str>,
) -> (Option<String>, bool) {
    let target_lower = device_name
        .map(|n| n.trim().to_ascii_lowercase())
        .filter(|n| !n.is_empty());

    let matches_airpods = |ep: &device::AudioDevice| {
        let lower = ep.name.to_ascii_lowercase();
        if let Some(target) = &target_lower {
            if lower.contains(target) || target.contains(&lower) {
                return true;
            }
        }
        infer_model_from_name(&ep.name).is_some()
    };

    let mut best: Option<&device::AudioDevice> = None;
    for ep in endpoints.iter().filter(|e| matches_airpods(e)) {
        let is_hands_free = is_hands_free_name(&ep.name);
        match best {
            None => best = Some(ep),
            Some(prev) => {
                let prev_hf = is_hands_free_name(&prev.name);
                if (prev_hf && !is_hands_free)
                    || (prev_hf == is_hands_free && !prev.is_default && ep.is_default)
                {
                    best = Some(ep);
                }
            }
        }
    }

    match best {
        Some(ep) => (Some(ep.id.clone()), ep.is_default),
        None => (None, false),
    }
}

fn is_hands_free_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("hands-free") || lower.contains("ag audio") || lower.contains("免提")
}

/// Enumerate both active and unplugged WASAPI render endpoints matching AirPods / `device_name`
/// so paired disconnected headsets can be woken via `KSPROPERTY_ONESHOT_RECONNECT`.
fn find_all_airpods_endpoint_ids(device_name: Option<&str>) -> Vec<String> {
    let _com = ComGuard::new();
    let Ok(enumerator): windows::core::Result<IMMDeviceEnumerator> =
        (unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) })
    else {
        return Vec::new();
    };
    let Ok(collection) = (unsafe {
        enumerator.EnumAudioEndpoints(
            eRender,
            DEVICE_STATE(DEVICE_STATE_ACTIVE.0 | DEVICE_STATE_UNPLUGGED.0),
        )
    }) else {
        return Vec::new();
    };
    let count = unsafe { collection.GetCount() }.unwrap_or(0);
    let target_lower = device_name
        .map(|n| n.trim().to_ascii_lowercase())
        .filter(|n| !n.is_empty());

    let mut stereo = Vec::new();
    let mut hands_free = Vec::new();
    for i in 0..count {
        let Ok(dev) = (unsafe { collection.Item(i) }) else {
            continue;
        };
        let Some(name) = endpoint_friendly_name(&dev) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        let matched = target_lower
            .as_ref()
            .is_some_and(|t| lower.contains(t) || t.contains(&lower))
            || infer_model_from_name(&name).is_some();
        if !matched {
            continue;
        }
        let Ok(id_pwstr) = (unsafe { dev.GetId() }) else {
            continue;
        };
        let id = unsafe { id_pwstr.to_string() }.unwrap_or_default();
        unsafe { CoTaskMemFree(Some(id_pwstr.0.cast())) };
        if id.is_empty() {
            continue;
        }
        if is_hands_free_name(&name) {
            hands_free.push(id);
        } else {
            stereo.push(id);
        }
    }
    stereo.extend(hands_free);
    stereo
}

fn endpoint_friendly_name(device: &IMMDevice) -> Option<String> {
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    let mut value = unsafe { store.GetValue(&PKEY_Device_FriendlyName) }.ok()?;
    let name = if unsafe { value.Anonymous.Anonymous.vt } == VT_LPWSTR {
        let raw = unsafe { value.Anonymous.Anonymous.Anonymous.pwszVal };
        if raw.is_null() {
            None
        } else {
            unsafe { raw.to_string().ok() }
        }
    } else {
        None
    };
    unsafe {
        let _ = PropVariantClear(&mut value);
    }
    name
}

fn send_bt_audio_oneshot(endpoint_id: &str, reconnect: bool) -> Result<(), String> {
    let _com = ComGuard::new();
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("初始化音频枚举器失败：{e}"))?;
    let wide: Vec<u16> = endpoint_id
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let endpoint = unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) }
        .map_err(|e| format!("定位蓝牙音频设备失败：{e}"))?;
    let topology: IDeviceTopology = unsafe { endpoint.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("获取设备拓扑失败：{e}"))?;
    let connector =
        unsafe { topology.GetConnector(0) }.map_err(|e| format!("读取拓扑接口失败：{e}"))?;
    let remote =
        unsafe { connector.GetConnectedTo() }.map_err(|e| format!("读取对端连接器失败：{e}"))?;
    let part: IPart = remote
        .cast()
        .map_err(|e| format!("转换拓扑节点失败：{e}"))?;
    let adapter_topo =
        unsafe { part.GetTopologyObject() }.map_err(|e| format!("读取蓝牙音频适配器失败：{e}"))?;
    let adapter_id =
        unsafe { adapter_topo.GetDeviceId() }.map_err(|e| format!("读取适配器 ID 失败：{e}"))?;
    let adapter_dev_res = unsafe { enumerator.GetDevice(PCWSTR(adapter_id.0)) };
    unsafe { CoTaskMemFree(Some(adapter_id.0.cast())) };
    let adapter_dev = adapter_dev_res.map_err(|e| format!("获取适配器设备失败：{e}"))?;
    let ks_control: IKsControl = unsafe { adapter_dev.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("获取蓝牙音频控制接口失败：{e}"))?;

    let prop = KSIDENTIFIER {
        Anonymous: KSIDENTIFIER_0 {
            Anonymous: KSIDENTIFIER_0_0 {
                Set: KSPROPSETID_BT_AUDIO,
                Id: if reconnect {
                    KSPROPERTY_ONESHOT_RECONNECT
                } else {
                    KSPROPERTY_ONESHOT_DISCONNECT
                },
                Flags: KSPROPERTY_TYPE_GET,
            },
        },
    };
    let mut returned = 0u32;
    unsafe {
        ks_control.KsProperty(
            &prop,
            std::mem::size_of::<KSIDENTIFIER>() as u32,
            ptr::null_mut(),
            0,
            &mut returned,
        )
    }
    .map_err(|e| format!("下发蓝牙音频连接指令失败：{e}"))
}

fn set_bluetooth_services(address: u64, enable: bool) -> Result<(), String> {
    if address == 0 {
        return Err("缺少目标蓝牙设备地址".to_string());
    }
    let radio_params = BLUETOOTH_FIND_RADIO_PARAMS {
        dwSize: std::mem::size_of::<BLUETOOTH_FIND_RADIO_PARAMS>() as u32,
    };
    let mut h_radio = Default::default();
    let find = unsafe { BluetoothFindFirstRadio(&radio_params, &mut h_radio) }
        .map_err(|e| format!("未找到本机蓝牙适配器：{e}"))?;

    let mut info = BLUETOOTH_DEVICE_INFO {
        dwSize: std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
        ..Default::default()
    };
    info.Address.Anonymous.ullLong = address;
    let flags = if enable { BLUETOOTH_SERVICE_ENABLE } else { 0 };

    let res_sink =
        unsafe { BluetoothSetServiceState(Some(h_radio), &info, &BT_AUDIO_SINK_GUID, flags) };
    let res_hfp =
        unsafe { BluetoothSetServiceState(Some(h_radio), &info, &BT_HANDSFREE_GUID, flags) };

    unsafe {
        let _ = CloseHandle(h_radio);
        let _ = BluetoothFindRadioClose(find);
    }

    if res_sink == 0 || res_hfp == 0 {
        Ok(())
    } else {
        Err(format!("蓝牙服务状态设置返回错误码 {res_sink}/{res_hfp}"))
    }
}

/// Attempt to connect an already-paired Classic Bluetooth AirPods headset.
pub fn connect_classic_airpods(
    device_name: Option<&str>,
    address: Option<u64>,
) -> Result<(), String> {
    let mut any_ok = false;
    let mut errors = Vec::new();

    for ep_id in find_all_airpods_endpoint_ids(device_name) {
        match send_bt_audio_oneshot(&ep_id, true) {
            Ok(()) => any_ok = true,
            Err(e) => errors.push(e),
        }
    }

    let addr = address.or_else(|| query_classic_airpods().first().map(|d| d.address));
    if let Some(addr) = addr {
        match set_bluetooth_services(addr, true) {
            Ok(()) => any_ok = true,
            Err(e) => errors.push(e),
        }
    }

    if any_ok {
        Ok(())
    } else {
        Err(errors
            .into_iter()
            .next()
            .unwrap_or_else(|| "未找到可连接的已配对 AirPods 设备".to_string()))
    }
}

/// Disconnect an active Classic Bluetooth AirPods headset.
pub fn disconnect_classic_airpods(
    device_name: Option<&str>,
    address: Option<u64>,
) -> Result<(), String> {
    let mut any_ok = false;
    let mut errors = Vec::new();

    for ep_id in find_all_airpods_endpoint_ids(device_name) {
        match send_bt_audio_oneshot(&ep_id, false) {
            Ok(()) => any_ok = true,
            Err(e) => errors.push(e),
        }
    }

    let addr = address.or_else(|| query_classic_airpods().first().map(|d| d.address));
    if let Some(addr) = addr {
        match set_bluetooth_services(addr, false) {
            Ok(()) => any_ok = true,
            Err(e) => errors.push(e),
        }
    }

    if any_ok {
        Ok(())
    } else {
        Err(errors
            .into_iter()
            .next()
            .unwrap_or_else(|| "断开蓝牙设备失败".to_string()))
    }
}

/// Open the native Windows Bluetooth pairing page when an unpaired AirPods opens its lid.
pub fn open_bluetooth_settings() {
    let verb = w!("open");
    let target = w!("ms-settings:bluetooth");
    unsafe {
        let _ = ShellExecuteW(None, verb, target, None, None, SW_SHOWNORMAL);
    }
}

/// Active WinRT BLE Advertisement watcher filtering Apple Continuity `0x004C` Proximity Pairing frames.
pub struct BleWatcher {
    watcher: BluetoothLEAdvertisementWatcher,
    token: i64,
}

impl BleWatcher {
    pub fn start(
        on_packet: Arc<dyn Fn(u64, BleContinuityPacket) + Send + Sync>,
    ) -> Result<Self, String> {
        let watcher = BluetoothLEAdvertisementWatcher::new()
            .map_err(|e| format!("初始化 BLE 监听失败：{e}"))?;
        let _ = watcher.SetScanningMode(BluetoothLEScanningMode::Passive);

        let handler = TypedEventHandler::<
            BluetoothLEAdvertisementWatcher,
            BluetoothLEAdvertisementReceivedEventArgs,
        >::new(move |_, args| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let Some(args) = args.as_ref() else {
                    return;
                };
                let Ok(rssi) = args.RawSignalStrengthInDBm() else {
                    return;
                };
                let Ok(addr) = args.BluetoothAddress() else {
                    return;
                };
                let Ok(adv) = args.Advertisement() else {
                    return;
                };
                let Ok(mfg_list) = adv.ManufacturerData() else {
                    return;
                };
                for mfg in mfg_list {
                    let Ok(company_id) = mfg.CompanyId() else {
                        continue;
                    };
                    if company_id != APPLE_COMPANY_ID {
                        continue;
                    }
                    let Ok(buffer) = mfg.Data() else {
                        continue;
                    };
                    let Ok(len) = buffer.Length() else {
                        continue;
                    };
                    if !(27..=512).contains(&len) {
                        continue;
                    }
                    let Ok(reader) = DataReader::FromBuffer(&buffer) else {
                        continue;
                    };
                    let mut bytes = vec![0u8; len as usize];
                    if reader.ReadBytes(&mut bytes).is_err() {
                        continue;
                    }
                    if let Some(pkt) = decode_apple_manufacturer_data(&bytes, rssi) {
                        on_packet(addr, pkt);
                    }
                }
            }));
            Ok(())
        });

        let token = watcher
            .Received(&handler)
            .map_err(|e| format!("订阅 BLE 广播失败：{e}"))?;
        watcher
            .Start()
            .map_err(|e| format!("启动 BLE 监听失败：{e}"))?;
        Ok(Self { watcher, token })
    }
}

impl Drop for BleWatcher {
    fn drop(&mut self) {
        let _ = self.watcher.Stop();
        let _ = self.watcher.RemoveReceived(self.token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use beautify_audio::DeviceKind;

    #[test]
    fn prefers_stereo_airpods_endpoint_over_hands_free() {
        let endpoints = vec![
            device::AudioDevice {
                id: "hf-1".into(),
                name: "耳机 (Z's AirPods Pro Hands-Free AG Audio)".into(),
                kind: DeviceKind::Headphones,
                is_default: false,
            },
            device::AudioDevice {
                id: "stereo-1".into(),
                name: "耳机 (Z's AirPods Pro Stereo)".into(),
                kind: DeviceKind::Headphones,
                is_default: true,
            },
        ];
        let (id, is_default) = pick_best_airpods_endpoint(&endpoints, Some("Z's AirPods Pro"));
        assert_eq!(id.as_deref(), Some("stereo-1"));
        assert!(is_default);
    }

    #[test]
    fn skips_find_my_companion_entries_without_audio_class() {
        assert!(is_find_my_subdevice("AirPods Pro - Find My", false));
        assert!(is_find_my_subdevice("AirPods 查找", false));
        assert!(!is_find_my_subdevice("AirPods Pro", false));
        assert!(!is_find_my_subdevice("AirPods Pro - Find My", true));
    }
}
