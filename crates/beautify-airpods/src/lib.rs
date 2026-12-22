//! AirPods & Beats support module for WinBeautify.
//!
//! Combines two driver-free user-mode layers cleanly:
//! 1. **BLE Continuity `0x004C` (`BluetoothLEAdvertisementWatcher`)**: Left/Right/Case
//!    battery, charging indicators, model identification, and lid-open Dynamic Island popup.
//! 2. **Windows Classic Bluetooth & WASAPI**: active connection status, paired device naming,
//!    auto audio routing, and one-click Stereo endpoint switching.

pub mod ble;
pub mod bluetooth;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use beautify_audio::{set_default_device, Flow};
use beautify_core::config::Config;
use beautify_core::event::{Event, EventBus};
use beautify_core::model::{AirPodsPodState, AirPodsSnapshot};
use beautify_core::module::{Module, ModuleContext, ModuleResult};
use parking_lot::{Condvar, Mutex, RwLock};
use windows::Win32::System::Com::{
    CoDecrementMTAUsage, CoIncrementMTAUsage, CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED,
};

use crate::ble::BleContinuityPacket;
use crate::bluetooth::{
    connect_classic_airpods, disconnect_classic_airpods, find_airpods_audio_endpoint,
    open_bluetooth_settings, probe_gatt_batteries_once, query_classic_airpods,
    query_pnp_battery_level, BleWatcher, ClassicAirPodsDevice, GattBatteryReading,
};

const BLE_STALE_MS: u64 = 12_000;
const DISCONNECT_BLE_SUPPRESS_MS: u64 = 15_000;
const DISMISS_RETRIGGER_COOLDOWN_MS: u64 = 2_000;
const LID_CLOSE_QUIET_MS: u64 = 1_500;
const LONG_BLE_ABSENCE_MS: u64 = 30_000;
const BLE_RSSI_HYSTERESIS_DB: i32 = 12;

/// Immediate synchronous response when requesting a headset connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectOutcome {
    /// Already connected over Classic Bluetooth; audio output was set/confirmed.
    ConnectedAudio(String),
    /// Dispatched Windows A2DP/HFP reconnection asynchronously for a paired device.
    Connecting(String),
    /// No paired AirPods found in Windows yet; opened `ms-settings:bluetooth`.
    OpenedPairingSettings,
}

/// Actions returned when reconciling state transitions that may trigger host side effects.
#[derive(Debug, Default, PartialEq, Eq)]
struct TrackerEffects {
    snapshot_changed: bool,
    auto_switch_endpoint: Option<String>,
}

/// Pure-Rust state machine merging Classic Bluetooth and BLE Continuity telemetry.
#[derive(Default)]
struct AirPodsTracker {
    snapshot: AirPodsSnapshot,
    classic_address: Option<u64>,
    last_ble_ms: u64,
    last_lid_counter: Option<u8>,
    last_closed_ms: u64,
    dismissed_lid_counter: Option<u8>,
    dismissed_at_ms: u64,
    lid_session_dismissed: bool,
    saw_lid_closed: bool,
    suppress_ble_while_disconnected: bool,
    suppress_ble_until_ms: u64,
    popup_seq: u64,
}

impl AirPodsTracker {
    fn clear_telemetry(&mut self) {
        self.snapshot.ble_visible = false;
        self.snapshot.lid_open = false;
        self.snapshot.popup_until_ms = 0;
        self.snapshot.needs_manual_connect = false;
        self.snapshot.rssi = 0;
        self.snapshot.left = AirPodsPodState::default();
        self.snapshot.right = AirPodsPodState::default();
        self.snapshot.case = AirPodsPodState::default();
        self.snapshot.overall_battery = AirPodsPodState::default();
    }

    fn mark_lid_dismissed(&mut self, now_ms: u64) -> bool {
        let was = self.snapshot.lid_open
            || self.snapshot.popup_until_ms != 0
            || self.snapshot.needs_manual_connect;
        self.snapshot.lid_open = false;
        self.snapshot.popup_until_ms = 0;
        self.snapshot.needs_manual_connect = false;
        self.lid_session_dismissed = true;
        self.dismissed_lid_counter = self.last_lid_counter;
        self.dismissed_at_ms = now_ms;
        self.saw_lid_closed = false;
        was
    }

    fn mark_disconnected(&mut self, now_ms: u64) {
        self.snapshot.connected = false;
        self.snapshot.connecting = false;
        self.snapshot.is_default_audio = false;
        self.snapshot.audio_endpoint_id = None;
        self.clear_telemetry();
        self.mark_lid_dismissed(now_ms);
        self.suppress_ble_while_disconnected = true;
        self.suppress_ble_until_ms = now_ms.saturating_add(DISCONNECT_BLE_SUPPRESS_MS);
        self.snapshot.updated_at_ms = now_ms;
    }

    fn trigger_popup(&mut self, cfg: &Config, now_ms: u64) {
        if !cfg.airpods.lid_open_popup {
            return;
        }
        self.popup_seq = self.popup_seq.saturating_add(1);
        self.snapshot.popup_seq = self.popup_seq;
        let hold_ms = (cfg.airpods.popup_seconds.clamp(2, 30) as u64) * 1000;
        self.snapshot.popup_until_ms = now_ms.saturating_add(hold_ms);
    }

    fn apply_ble(
        &mut self,
        pkt: BleContinuityPacket,
        rssi_threshold: i32,
        classic: &[ClassicAirPodsDevice],
        cfg: &Config,
        now_ms: u64,
    ) -> bool {
        // Never allow nearby Apple 0x004C broadcasts to overwrite an actively connected generic headset.
        if self.snapshot.connected && self.snapshot.model.is_generic() {
            return false;
        }
        // Always restrict recognition and display to Windows-paired devices whose
        // model matches the incoming BLE broadcast.
        let Some(matched_paired) = classic
            .iter()
            .find(|d| d.paired && d.connected && d.model == pkt.model)
            .or_else(|| classic.iter().find(|d| d.paired && d.model == pkt.model))
        else {
            return false;
        };
        let min_rssi = if self.snapshot.ble_visible && self.snapshot.model == pkt.model {
            rssi_threshold - BLE_RSSI_HYSTERESIS_DB
        } else {
            rssi_threshold
        };
        if (pkt.rssi as i32) < min_rssi {
            return false;
        }

        let lid_closed = pkt.is_lid_closed();
        let lid_counter = pkt.lid_counter();
        let prev_lid_counter = self.last_lid_counter;
        let lid_counter_changed = prev_lid_counter.is_some_and(|prev_c| prev_c != lid_counter);
        let elapsed_since_last = if self.last_ble_ms == 0 {
            u64::MAX
        } else {
            now_ms.saturating_sub(self.last_ble_ms)
        };
        let gap_since_last = elapsed_since_last > 8_000;
        let fresh_lid_flip =
            !lid_closed && lid_counter_changed && Some(lid_counter) != self.dismissed_lid_counter;

        if !self.snapshot.connected && self.suppress_ble_while_disconnected {
            let timed_out = now_ms >= self.suppress_ble_until_ms && gap_since_last;
            if !fresh_lid_flip && !timed_out {
                // Keep last_ble_ms fresh so continuous stale beacons from a just-disconnected
                // headset never reopen ble_visible or repopulate battery values.
                self.last_ble_ms = now_ms;
                self.last_lid_counter = Some(lid_counter);
                if lid_closed {
                    self.last_closed_ms = now_ms;
                    self.saw_lid_closed = true;
                }
                return false;
            }
            self.suppress_ble_while_disconnected = false;
            self.suppress_ble_until_ms = 0;
        }

        let prev_model = self.snapshot.model;
        let prev_name = self.snapshot.device_name.clone();
        let prev_paired = self.snapshot.paired;
        let prev_visible = self.snapshot.ble_visible;
        let prev_lid = self.snapshot.lid_open;
        let prev_popup_until = self.snapshot.popup_until_ms;
        let prev_seq = self.snapshot.popup_seq;
        let prev_left = self.snapshot.left;
        let prev_right = self.snapshot.right;
        let prev_case = self.snapshot.case;

        let was_visible = self.snapshot.ble_visible;

        self.last_ble_ms = now_ms;
        self.last_lid_counter = Some(lid_counter);

        self.snapshot.model = pkt.model;
        self.snapshot.ble_visible = true;
        self.snapshot.rssi = pkt.rssi;

        if self.snapshot.device_name.is_empty()
            || self.classic_address != Some(matched_paired.address)
            || !self.snapshot.paired
        {
            self.snapshot.device_name = matched_paired.name.clone();
            self.snapshot.paired = true;
            self.classic_address = Some(matched_paired.address);
        }

        let merge_pod = |old: AirPodsPodState, fresh: AirPodsPodState| AirPodsPodState {
            battery: fresh.battery.or(if self.snapshot.connected {
                old.battery
            } else {
                None
            }),
            charging: fresh.charging,
        };
        self.snapshot.left = merge_pod(self.snapshot.left, pkt.left);
        self.snapshot.right = merge_pod(self.snapshot.right, pkt.right);
        self.snapshot.case = merge_pod(self.snapshot.case, pkt.case);

        let has_case_activity = pkt.case.battery.is_some()
            && (pkt.left.charging || pkt.right.charging || !self.snapshot.connected);
        let lid_actively_open = !lid_closed && has_case_activity;

        // Track explicit lid-close packets (`bit 3 = 1`):
        // - End any active open-lid popup immediately AND lock this lid counter as
        //   dismissed with `saw_lid_closed = true`, so interleaved `bit 3 = 0` packets
        //   with the same counter during the 3-5s post-close tail never bounce the
        //   island back open.
        // - Only re-arm once the close burst settles AND a genuinely new lid counter
        //   arrives (or after a long >=30s complete silence after closing).
        let mut reopened_after_dismiss = false;
        if lid_closed {
            self.last_closed_ms = now_ms;
            if !self.snapshot.connecting
                && (self.snapshot.lid_open
                    || self.snapshot.popup_until_ms != 0
                    || self.snapshot.needs_manual_connect)
            {
                self.mark_lid_dismissed(now_ms);
                self.saw_lid_closed = true;
            } else if self.lid_session_dismissed {
                self.saw_lid_closed = true;
            }
        } else if has_case_activity && self.lid_session_dismissed {
            let cooldown_elapsed =
                now_ms.saturating_sub(self.dismissed_at_ms) >= DISMISS_RETRIGGER_COOLDOWN_MS;
            let close_burst_settled = self.last_closed_ms == 0
                || now_ms.saturating_sub(self.last_closed_ms) >= LID_CLOSE_QUIET_MS;
            let counter_differs = Some(lid_counter) != self.dismissed_lid_counter;
            let stepped_counter = self.dismissed_lid_counter.is_some_and(|dismissed_c| {
                prev_lid_counter == Some(dismissed_c) && lid_counter == ((dismissed_c + 1) & 0x07)
            });
            let reopened_after_close = self.saw_lid_closed
                && (counter_differs || elapsed_since_last >= LONG_BLE_ABSENCE_MS);
            let long_absence_new_counter =
                elapsed_since_last >= LONG_BLE_ABSENCE_MS && counter_differs;
            if cooldown_elapsed
                && close_burst_settled
                && (reopened_after_close || stepped_counter || long_absence_new_counter)
            {
                self.lid_session_dismissed = false;
                self.saw_lid_closed = false;
                self.dismissed_lid_counter = None;
                reopened_after_dismiss = true;
            }
        }

        let just_flipped_lid = !self.lid_session_dismissed
            && lid_actively_open
            && (reopened_after_dismiss || (!was_visible && gap_since_last) || lid_counter_changed);
        if just_flipped_lid {
            self.snapshot.lid_open = true;
            self.snapshot.needs_manual_connect = !self.snapshot.connected;
            self.trigger_popup(cfg, now_ms);
        }

        let changed = self.snapshot.model != prev_model
            || self.snapshot.device_name != prev_name
            || self.snapshot.paired != prev_paired
            || self.snapshot.ble_visible != prev_visible
            || self.snapshot.lid_open != prev_lid
            || self.snapshot.popup_until_ms != prev_popup_until
            || self.snapshot.popup_seq != prev_seq
            || self.snapshot.left != prev_left
            || self.snapshot.right != prev_right
            || self.snapshot.case != prev_case;
        if changed || lid_counter_changed || lid_closed {
            tracing::debug!(
                model = ?pkt.model,
                rssi = pkt.rssi,
                b5 = format_args!("{:#04x}", pkt.lid_raw_status),
                b8 = format_args!("{:#04x}", pkt.lid_open_count),
                lid_closed,
                lid_counter,
                case_batt = ?pkt.case.battery,
                dismissed = self.lid_session_dismissed,
                dismissed_counter = ?self.dismissed_lid_counter,
                saw_closed = self.saw_lid_closed,
                lid_open = self.snapshot.lid_open,
                popup_seq = self.snapshot.popup_seq,
                "airpods BLE state transition"
            );
        }
        if changed {
            self.snapshot.updated_at_ms = now_ms;
        }
        changed
    }

    fn apply_classic_and_audio(
        &mut self,
        devices: &[ClassicAirPodsDevice],
        endpoint: (Option<String>, bool),
        pnp_battery: Option<u8>,
        gatt: Option<GattBatteryReading>,
        cfg: &Config,
        now_ms: u64,
    ) -> TrackerEffects {
        let prev = self.snapshot.clone();
        let was_connected = prev.connected;
        let prev_addr = self.classic_address;
        let active_dev = devices
            .iter()
            .find(|d| d.paired && d.connected)
            .or_else(|| devices.iter().find(|d| d.paired));

        let (endpoint_id, is_default) = if active_dev.is_some() {
            endpoint
        } else {
            (None, false)
        };
        let connected = active_dev.is_some_and(|d| d.connected);
        let paired = active_dev.is_some();

        if let Some(dev) = active_dev {
            let switched_device = prev_addr != Some(dev.address);
            self.snapshot.device_name = dev.name.clone();
            self.classic_address = Some(dev.address);
            if switched_device
                || self.snapshot.model == Default::default()
                || dev.model.is_generic()
                || !self.snapshot.ble_visible
            {
                self.snapshot.model = dev.model;
            }
            if switched_device && dev.model.is_generic() {
                self.clear_telemetry();
            }
        } else {
            // No paired headset remains (or user unpaired it): wipe all cached identity & telemetry.
            self.classic_address = None;
            self.snapshot.device_name.clear();
            self.snapshot.model = Default::default();
            self.snapshot.connecting = false;
            self.snapshot.connected = false;
            self.snapshot.paired = false;
            self.snapshot.audio_endpoint_id = None;
            self.snapshot.is_default_audio = false;
            self.clear_telemetry();
            self.last_closed_ms = 0;
            self.lid_session_dismissed = false;
            self.dismissed_lid_counter = None;
            self.dismissed_at_ms = 0;
            self.saw_lid_closed = false;
            self.suppress_ble_while_disconnected = false;
            self.suppress_ble_until_ms = 0;
            if prev.paired || prev.connected || prev.ble_visible {
                self.snapshot.updated_at_ms = now_ms;
            }
        }
        self.snapshot.connected = connected;
        if connected {
            self.snapshot.connecting = false;
            self.suppress_ble_while_disconnected = false;
            self.suppress_ble_until_ms = 0;
            if let Some(pct) = pnp_battery.filter(|&p| p <= 100) {
                self.snapshot.overall_battery = AirPodsPodState {
                    battery: Some(pct),
                    charging: self.snapshot.overall_battery.charging,
                };
            }
            if let Some(g) = gatt {
                if let Some(pct) = g.left {
                    self.snapshot.left.battery = Some(pct);
                }
                if let Some(pct) = g.right {
                    self.snapshot.right.battery = Some(pct);
                }
                if let Some(pct) = g.case {
                    self.snapshot.case.battery = Some(pct);
                }
                if g.overall.is_some() && self.snapshot.overall_battery.battery.is_none() {
                    self.snapshot.overall_battery.battery = g.overall;
                }
            }
        }
        self.snapshot.paired = paired;
        self.snapshot.audio_endpoint_id = endpoint_id.clone();
        self.snapshot.is_default_audio = is_default;

        let mut effects = TrackerEffects::default();
        if !was_connected && connected {
            self.snapshot.updated_at_ms = now_ms;
            // Already connected headsets only surface a compact right-side Dynamic Island pill.
            self.snapshot.needs_manual_connect = false;
            if cfg.airpods.show_in_island && cfg.airpods.lid_open_popup {
                self.snapshot.lid_open = true;
                self.trigger_popup(cfg, now_ms);
            }
            if cfg.airpods.auto_switch_audio && !is_default {
                effects.auto_switch_endpoint = endpoint_id;
            }
        } else if was_connected && !connected {
            self.mark_disconnected(now_ms);
        }

        // Expire stale BLE advertisements if not seen recently.
        if self.snapshot.ble_visible && now_ms.saturating_sub(self.last_ble_ms) > BLE_STALE_MS {
            if !self.snapshot.connected {
                self.clear_telemetry();
            } else {
                self.snapshot.ble_visible = false;
                self.snapshot.lid_open = false;
            }
        }
        if !self.snapshot.connected && !self.snapshot.ble_visible {
            self.clear_telemetry();
        }
        if self.snapshot.popup_until_ms != 0 && now_ms >= self.snapshot.popup_until_ms {
            // Once the popup's hold window expires naturally, keep the current
            // open-lid session suppressed until the lid actually closes and reopens.
            self.mark_lid_dismissed(now_ms);
        }

        effects.snapshot_changed = self.snapshot != prev;
        effects
    }
}

struct Shared {
    bus: RwLock<Option<EventBus>>,
    config: RwLock<Config>,
    tracker: Mutex<AirPodsTracker>,
    snapshot: RwLock<Arc<AirPodsSnapshot>>,
    /// Cached Windows Classic Bluetooth AirPods list so high-rate BLE callbacks
    /// never invoke synchronous radio/registry enumeration on every advertisement.
    classic_cache: RwLock<Vec<ClassicAirPodsDevice>>,
    wake_lock: Mutex<()>,
    wake_cv: Condvar,
    wake_gen: std::sync::atomic::AtomicU64,
    disconnecting: AtomicBool,
    stop: AtomicBool,
}

struct ComMtaGuard {
    com_ok: bool,
    mta_cookie: Option<windows::Win32::System::Com::CO_MTA_USAGE_COOKIE>,
}

impl ComMtaGuard {
    fn new() -> Self {
        Self {
            com_ok: unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok(),
            mta_cookie: unsafe { CoIncrementMTAUsage() }.ok(),
        }
    }
}

impl Drop for ComMtaGuard {
    fn drop(&mut self) {
        if let Some(cookie) = self.mta_cookie.take() {
            unsafe {
                let _ = CoDecrementMTAUsage(cookie);
            }
        }
        if self.com_ok {
            unsafe { CoUninitialize() };
        }
    }
}

impl Shared {
    fn wake(&self) {
        let _guard = self.wake_lock.lock();
        self.wake_gen.fetch_add(1, Ordering::Release);
        self.wake_cv.notify_all();
    }

    fn publish_if_changed(&self, changed: bool) {
        if !changed {
            return;
        }
        let next = {
            let tr = self.tracker.lock();
            Arc::new(tr.snapshot.clone())
        };
        *self.snapshot.write() = Arc::clone(&next);
        if let Some(bus) = self.bus.read().as_ref() {
            bus.publish(&Event::AirPodsChanged(next));
        }
    }

    fn refresh_classic(&self) {
        let cfg = self.config.read().clone();
        if !cfg.airpods.enabled {
            return;
        }
        let devices = query_classic_airpods();
        *self.classic_cache.write() = devices.clone();
        let active_dev = devices
            .iter()
            .find(|d| d.paired && d.connected)
            .or_else(|| devices.iter().find(|d| d.paired));
        let active_name = active_dev.map(|d| d.name.as_str());
        let endpoint = find_airpods_audio_endpoint(active_name);
        let pnp_battery = active_dev
            .filter(|d| d.connected)
            .and_then(|d| query_pnp_battery_level(d.address));
        let should_probe_gatt = active_dev.is_some_and(|d| {
            d.connected && d.model.is_generic() && pnp_battery.is_none() && {
                let tr = self.tracker.lock();
                !tr.snapshot.connected || tr.classic_address != Some(d.address)
            }
        });
        let gatt = if should_probe_gatt {
            active_dev.map(|d| probe_gatt_batteries_once(d.address))
        } else {
            None
        };
        let now_ms = beautify_core::now_millis().max(0) as u64;

        let effects = {
            let mut tr = self.tracker.lock();
            tr.apply_classic_and_audio(&devices, endpoint, pnp_battery, gatt, &cfg, now_ms)
        };
        if let Some(id) = effects.auto_switch_endpoint {
            if let Err(err) = set_default_device(Flow::Render, &id) {
                tracing::debug!(%err, "auto switch audio to AirPods skipped/failed");
            } else if let Some(bus) = self.bus.read().as_ref() {
                bus.publish(&Event::AudioDeviceChanged);
            }
        }
        self.publish_if_changed(effects.snapshot_changed);
    }
}

/// Manages Windows Classic Bluetooth audio state and Apple BLE Continuity `0x004C` telemetry.
pub struct AirPodsModule {
    shared: Arc<Shared>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Default for AirPodsModule {
    fn default() -> Self {
        Self::new()
    }
}

impl AirPodsModule {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                bus: RwLock::new(None),
                config: RwLock::new(Config::default()),
                tracker: Mutex::new(AirPodsTracker::default()),
                snapshot: RwLock::new(Arc::new(AirPodsSnapshot::default())),
                classic_cache: RwLock::new(Vec::new()),
                wake_lock: Mutex::new(()),
                wake_cv: Condvar::new(),
                wake_gen: std::sync::atomic::AtomicU64::new(0),
                disconnecting: AtomicBool::new(false),
                stop: AtomicBool::new(false),
            }),
            worker: Mutex::new(None),
        }
    }

    pub fn snapshot(&self) -> Arc<AirPodsSnapshot> {
        Arc::clone(&self.shared.snapshot.read())
    }

    /// Route Windows default audio playback endpoint to the detected AirPods headset.
    pub fn switch_audio_to_airpods(&self) -> Result<String, String> {
        let snap = self.snapshot();
        let endpoint_id = snap
            .audio_endpoint_id
            .clone()
            .or_else(|| find_airpods_audio_endpoint(Some(snap.display_name())).0)
            .ok_or_else(|| "未找到已连接的蓝牙耳机音频播放设备".to_string())?;
        let outcome = set_default_device(Flow::Render, &endpoint_id)?;
        {
            let mut tr = self.shared.tracker.lock();
            tr.snapshot.audio_endpoint_id = Some(endpoint_id);
            tr.snapshot.is_default_audio = true;
            tr.snapshot.updated_at_ms = beautify_core::now_millis().max(0) as u64;
        }
        self.shared.publish_if_changed(true);
        if let Some(bus) = self.shared.bus.read().as_ref() {
            bus.publish(&Event::AudioDeviceChanged);
        }
        self.shared.wake();
        Ok(outcome.name)
    }

    /// Connect to a paired AirPods headset over Classic Bluetooth (or open system BT
    /// settings if never paired) and route Windows playback audio once online.
    pub fn connect_airpods(
        &self,
        on_done: impl FnOnce(Result<String, String>) + Send + 'static,
    ) -> Result<ConnectOutcome, String> {
        if self.shared.disconnecting.load(Ordering::Acquire) {
            return Err("正在断开蓝牙连接，请稍候".to_string());
        }
        let snap = self.snapshot();
        if snap.connected {
            let switched = self.switch_audio_to_airpods()?;
            self.dismiss_popup();
            return Ok(ConnectOutcome::ConnectedAudio(switched));
        }

        let classic = query_classic_airpods();
        let paired_dev = classic.iter().find(|d| d.paired).cloned();

        let (name, addr) = match paired_dev {
            Some(dev) => (dev.name, Some(dev.address)),
            None => {
                open_bluetooth_settings();
                self.dismiss_popup();
                return Ok(ConnectOutcome::OpenedPairingSettings);
            }
        };

        {
            let now_ms = beautify_core::now_millis().max(0) as u64;
            let mut tr = self.shared.tracker.lock();
            tr.snapshot.connecting = true;
            tr.snapshot.lid_open = true;
            tr.snapshot.popup_until_ms = now_ms.saturating_add(15_000);
            tr.lid_session_dismissed = true;
            tr.dismissed_lid_counter = tr.last_lid_counter;
            tr.dismissed_at_ms = now_ms;
            tr.saw_lid_closed = false;
        }
        self.shared.publish_if_changed(true);

        let shared = Arc::clone(&self.shared);
        std::thread::Builder::new()
            .name("wb-airpods-connect".into())
            .spawn(move || {
                let res = connect_classic_airpods(Some(&name), addr);
                let mut connected_name = None;
                if res.is_ok() {
                    let deadline = std::time::Instant::now() + Duration::from_secs(8);
                    let mut last_gen = shared.wake_gen.load(Ordering::Acquire);
                    while std::time::Instant::now() < deadline
                        && !shared.stop.load(Ordering::Acquire)
                    {
                        let list = query_classic_airpods();
                        let active = list.iter().find(|d| d.connected);
                        let (ep_id, _) = find_airpods_audio_endpoint(
                            active.map(|d| d.name.as_str()).or(Some(&name)),
                        );
                        if active.is_some() || ep_id.is_some() {
                            if let Some(ep) = ep_id {
                                let _ = set_default_device(Flow::Render, &ep);
                            }
                            if let Some(bus) = shared.bus.read().as_ref() {
                                bus.publish(&Event::AudioDeviceChanged);
                            }
                            shared.refresh_classic();
                            connected_name = Some(
                                active
                                    .map(|d| d.name.clone())
                                    .unwrap_or_else(|| name.clone()),
                            );
                            break;
                        }
                        let mut guard = shared.wake_lock.lock();
                        if shared.wake_gen.load(Ordering::Acquire) == last_gen
                            && !shared.stop.load(Ordering::Acquire)
                        {
                            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                            if !remaining.is_zero() {
                                shared
                                    .wake_cv
                                    .wait_for(&mut guard, remaining.min(Duration::from_millis(1500)));
                            }
                        }
                        last_gen = shared.wake_gen.load(Ordering::Acquire);
                    }
                }
                {
                    let cfg = shared.config.read().clone();
                    let hold_ms = (cfg.airpods.popup_seconds.clamp(2, 30) as u64) * 1000;
                    let now_ms = beautify_core::now_millis().max(0) as u64;
                    let mut tr = shared.tracker.lock();
                    tr.snapshot.connecting = false;
                    // Keep the headset section surfaced long enough to show the outcome inline.
                    if tr.snapshot.lid_open || tr.snapshot.popup_until_ms != 0 {
                        tr.snapshot.lid_open = true;
                        tr.snapshot.popup_until_ms = now_ms.saturating_add(hold_ms);
                    }
                }
                shared.refresh_classic();
                shared.publish_if_changed(true);

                match (res, connected_name) {
                    (Ok(()), Some(n)) => on_done(Ok(n)),
                    (Ok(()), None) => on_done(Err(format!(
                        "已发起蓝牙重连「{name}」，若未自动连上请将耳机戴入耳中或检查系统蓝牙配对状态"
                    ))),
                    (Err(e), _) => on_done(Err(e)),
                }
            })
            .map_err(|e| format!("启动连接线程失败：{e}"))?;

        Ok(ConnectOutcome::Connecting(snap.display_name().to_string()))
    }

    /// Disconnect active Classic Bluetooth audio connection asynchronously without blocking UI.
    ///
    /// Returns `Ok(true)` when a disconnect worker was started, or `Ok(false)` if one is already running.
    pub fn disconnect_airpods(
        &self,
        on_done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> Result<bool, String> {
        if self
            .shared
            .disconnecting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(false);
        }

        let (name, addr) = {
            let tr = self.shared.tracker.lock();
            (tr.snapshot.display_name().to_string(), tr.classic_address)
        };
        let shared = Arc::clone(&self.shared);
        let spawn_res = std::thread::Builder::new()
            .name("wb-airpods-disconnect".into())
            .spawn(move || {
                struct ResetGuard(Arc<Shared>);
                impl Drop for ResetGuard {
                    fn drop(&mut self) {
                        self.0.disconnecting.store(false, Ordering::Release);
                    }
                }
                let _reset = ResetGuard(Arc::clone(&shared));
                let _com = ComMtaGuard::new();

                let res = disconnect_classic_airpods(Some(&name), addr);
                if res.is_ok() {
                    let now_ms = beautify_core::now_millis().max(0) as u64;
                    {
                        let mut tr = shared.tracker.lock();
                        tr.mark_disconnected(now_ms);
                    }
                    if let Some(target_addr) = addr {
                        let mut cache = shared.classic_cache.write();
                        for dev in cache.iter_mut() {
                            if dev.address == target_addr {
                                dev.connected = false;
                            }
                        }
                    }
                    shared.publish_if_changed(true);
                } else {
                    shared.refresh_classic();
                }
                on_done(res);
            });
        if let Err(err) = spawn_res {
            self.shared.disconnecting.store(false, Ordering::Release);
            return Err(format!("启动断开线程失败：{err}"));
        }
        Ok(true)
    }

    /// Ignore / dismiss transient lid-open banner until the case closes and re-opens.
    pub fn dismiss_popup(&self) {
        let now_ms = beautify_core::now_millis().max(0) as u64;
        let changed = {
            let mut tr = self.shared.tracker.lock();
            tr.mark_lid_dismissed(now_ms)
        };
        self.shared.publish_if_changed(changed);
    }
}

impl AirPodsModule {
    pub fn is_running(&self) -> bool {
        self.worker.lock().is_some()
    }
}

impl Module for AirPodsModule {
    fn name(&self) -> &'static str {
        "airpods"
    }

    fn is_enabled(&self, config: &Config) -> bool {
        config.airpods.enabled
    }

    fn apply(&self, config: &Config) -> ModuleResult {
        *self.shared.config.write() = config.clone();
        self.shared.refresh_classic();
        Ok(())
    }

    fn start(&self, ctx: ModuleContext) -> ModuleResult {
        if self.worker.lock().is_some() {
            return Ok(());
        }
        *self.shared.config.write() = ctx.config.get();
        *self.shared.bus.write() = Some(ctx.bus.clone());
        self.shared.stop.store(false, Ordering::Release);

        let shared = Arc::clone(&self.shared);
        let stop_check = Arc::clone(&self.shared);
        let audio_bus = ctx.bus.clone();
        let fault_bus = ctx.bus.clone();
        let handle = beautify_core::module::spawn_supervised(
            "wb-airpods",
            move || stop_check.stop.load(Ordering::Acquire),
            Some(fault_bus),
            Default::default(),
            move || {
                let _com = ComMtaGuard::new();

                let ble_shared = Arc::clone(&shared);
                let ble_cb: Arc<dyn Fn(u64, BleContinuityPacket) + Send + Sync> =
                    Arc::new(move |_addr: u64, pkt: BleContinuityPacket| {
                        let cfg = ble_shared.config.read().clone();
                        if !cfg.airpods.enabled
                            || (pkt.rssi as i32)
                                < cfg.airpods.rssi_threshold - BLE_RSSI_HYSTERESIS_DB
                        {
                            return;
                        }
                        let classic = ble_shared.classic_cache.read().clone();
                        if !classic.iter().any(|d| d.paired && d.model == pkt.model) {
                            return;
                        }
                        let now_ms = beautify_core::now_millis().max(0) as u64;
                        let changed = {
                            let mut tr = ble_shared.tracker.lock();
                            tr.apply_ble(pkt, cfg.airpods.rssi_threshold, &classic, &cfg, now_ms)
                        };
                        ble_shared.publish_if_changed(changed);
                    });

                let mut watcher = match BleWatcher::start(Arc::clone(&ble_cb)) {
                    Ok(w) => {
                        tracing::info!("AirPods BLE 0x004C watcher active");
                        Some(w)
                    }
                    Err(err) => {
                        tracing::warn!(%err, "BLE advertisement watcher unavailable; will retry automatically");
                        None
                    }
                };

                let refresh_shared = Arc::clone(&shared);
                let _sub = audio_bus.subscribe(move |event| {
                    if matches!(event, Event::AudioDeviceChanged | Event::SystemResumed) {
                        // Never do blocking Bluetooth/COM enumeration inline on the EventBus thread.
                        refresh_shared.wake();
                    }
                });

                shared.refresh_classic();
                let mut tick = 0u32;
                while !shared.stop.load(Ordering::Acquire) {
                    if watcher.is_none() && tick % 2 == 0 {
                        if let Ok(w) = BleWatcher::start(Arc::clone(&ble_cb)) {
                            tracing::info!("AirPods BLE 0x004C watcher recovered and active");
                            watcher = Some(w);
                        }
                    }
                    tick = tick.wrapping_add(1);
                    let wait_secs = {
                        let snap = shared.snapshot.read();
                        if snap.connected || snap.ble_visible || snap.connecting {
                            4
                        } else {
                            15
                        }
                    };
                    let mut guard = shared.wake_lock.lock();
                    if !shared.stop.load(Ordering::Acquire) {
                        shared
                            .wake_cv
                            .wait_for(&mut guard, Duration::from_secs(wait_secs));
                    }
                    drop(guard);
                    if shared.stop.load(Ordering::Acquire) {
                        break;
                    }
                    shared.refresh_classic();
                }
                drop(watcher);
            },
        )
        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;

        *self.worker.lock() = Some(handle);
        Ok(())
    }

    fn stop(&self) -> ModuleResult {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.wake();
        if let Some(handle) = self.worker.lock().take() {
            let _ = handle.join();
        }
        {
            let mut tr = self.shared.tracker.lock();
            *tr = AirPodsTracker::default();
        }
        *self.shared.snapshot.write() = Arc::new(AirPodsSnapshot::default());
        if let Some(bus) = self.shared.bus.read().as_ref() {
            bus.publish(&Event::AirPodsChanged(Arc::new(AirPodsSnapshot::default())));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use beautify_core::model::AirPodsModel;

    fn sample_ble(left: u8, right: u8, case: u8, lid_count: u8) -> BleContinuityPacket {
        BleContinuityPacket {
            model: AirPodsModel::AirPodsPro2,
            left: AirPodsPodState {
                battery: Some(left),
                charging: true,
            },
            right: AirPodsPodState {
                battery: Some(right),
                charging: true,
            },
            case: AirPodsPodState {
                battery: Some(case),
                charging: false,
            },
            lid_open_count: lid_count,
            lid_raw_status: 0x25,
            color_code: 0x00,
            rssi: -55,
        }
    }

    fn paired_pro2() -> Vec<ClassicAirPodsDevice> {
        vec![ClassicAirPodsDevice {
            address: 0x112233,
            name: "My AirPods".into(),
            model: AirPodsModel::AirPodsPro2,
            connected: false,
            paired: true,
        }]
    }

    #[test]
    fn tracker_triggers_popup_on_first_lid_sighting_and_lid_increment() {
        let cfg = Config::default();
        let paired = paired_pro2();
        let mut tr = AirPodsTracker::default();
        assert!(tr.apply_ble(sample_ble(80, 90, 70, 1), -68, &paired, &cfg, 10_000));
        assert!(tr.snapshot.ble_visible);
        assert!(tr.snapshot.lid_open);
        assert!(tr.snapshot.paired);
        assert_eq!(tr.snapshot.popup_seq, 1);

        // Repeat with same lid count updates nothing -> no duplicate popup.
        assert!(!tr.apply_ble(sample_ble(80, 90, 70, 1), -68, &paired, &cfg, 11_000));
        assert_eq!(tr.snapshot.popup_seq, 1);

        // Incrementing lid counter re-triggers popup.
        assert!(tr.apply_ble(sample_ble(80, 90, 70, 2), -68, &paired, &cfg, 12_000));
        assert_eq!(tr.snapshot.popup_seq, 2);
    }

    #[test]
    fn tracker_suppresses_ignored_lid_until_close_or_next_flip() {
        let cfg = Config::default();
        let paired = paired_pro2();
        let mut tr = AirPodsTracker::default();
        assert!(tr.apply_ble(sample_ble(80, 90, 70, 5), -68, &paired, &cfg, 1_000));
        assert!(tr.snapshot.lid_open);
        assert_eq!(tr.snapshot.popup_seq, 1);

        assert!(tr.mark_lid_dismissed(1_500));

        // Same open session does not re-pop.
        assert!(!tr.apply_ble(sample_ble(80, 90, 70, 5), -68, &paired, &cfg, 2_000));
        assert!(!tr.snapshot.lid_open);

        // Upper-nibble firmware/status bit changes (0x05 -> 0x15 -> 0x25) while
        // the low 3-bit lid counter stays 5 must NOT re-trigger popup.
        assert!(!tr.apply_ble(sample_ble(80, 90, 70, 0x15), -68, &paired, &cfg, 3_000));
        assert!(!tr.apply_ble(sample_ble(80, 90, 70, 0x25), -68, &paired, &cfg, 4_000));
        assert!(!tr.snapshot.lid_open);
        assert_eq!(tr.snapshot.popup_seq, 1);

        // Interleaved earbud packet with `case = None` while the lid stays open must
        // not falsely mark the lid closed or re-trigger the popup on the next case packet.
        let mut no_case = sample_ble(80, 90, 70, 0x15);
        no_case.case = AirPodsPodState::default();
        assert!(tr.apply_ble(no_case, -68, &paired, &cfg, 4_500));
        assert!(tr.apply_ble(sample_ble(80, 90, 70, 0x05), -68, &paired, &cfg, 5_000));
        assert!(!tr.snapshot.lid_open);
        assert_eq!(tr.snapshot.popup_seq, 1);

        // Even after BLE reception drops past BLE_STALE_MS (12s) and ble_visible clears,
        // resuming with the exact same open-lid counter must NOT re-expand the island.
        tr.apply_classic_and_audio(&paired, (None, false), None, None, &cfg, 18_000);
        assert!(!tr.snapshot.ble_visible);
        assert!(tr.apply_ble(sample_ble(80, 90, 70, 0x15), -68, &paired, &cfg, 20_000));
        assert!(tr.snapshot.ble_visible);
        assert!(
            !tr.snapshot.lid_open,
            "same open lid after BLE gap must stay dismissed"
        );
        assert_eq!(tr.snapshot.popup_seq, 1);

        // Closing the lid (bit 3 = 0x08 set -> 0x0D) must NOT re-open the popup,
        // and must arm the next real lid open.
        assert!(!tr.apply_ble(sample_ble(80, 90, 70, 0x0D), -68, &paired, &cfg, 22_000));
        assert!(!tr.snapshot.lid_open);
        assert_eq!(tr.snapshot.popup_seq, 1);

        // Re-opening the lid (bit 3 clear, counter incremented 5 -> 6) pops cleanly!
        assert!(tr.apply_ble(sample_ble(80, 90, 70, 0x06), -68, &paired, &cfg, 24_000));
        assert!(tr.snapshot.lid_open);
        assert_eq!(tr.snapshot.popup_seq, 2);
    }

    #[test]
    fn tracker_keeps_expired_open_lid_dismissed_across_ble_gaps() {
        let cfg = Config::default();
        let paired = paired_pro2();
        let mut tr = AirPodsTracker::default();
        assert!(tr.apply_ble(sample_ble(80, 90, 70, 2), -68, &paired, &cfg, 1_000));
        assert!(tr.snapshot.lid_open);
        assert_eq!(tr.snapshot.popup_seq, 1);

        // Popup hold window (default 8s) expires naturally while lid stays open.
        tr.apply_classic_and_audio(&paired, (None, false), None, None, &cfg, 10_000);
        assert!(!tr.snapshot.lid_open);
        assert_eq!(tr.snapshot.popup_until_ms, 0);

        // Later BLE timeout + resume with same open lid counter must not re-expand.
        tr.apply_classic_and_audio(&paired, (None, false), None, None, &cfg, 25_000);
        assert!(!tr.snapshot.ble_visible);
        assert!(tr.apply_ble(sample_ble(80, 90, 70, 2), -68, &paired, &cfg, 28_000));
        assert!(!tr.snapshot.lid_open);
        assert_eq!(tr.snapshot.popup_seq, 1);

        // Incrementing lid counter (2 -> 3) after cooldown triggers a fresh popup.
        assert!(tr.apply_ble(sample_ble(80, 90, 70, 3), -68, &paired, &cfg, 30_000));
        assert!(tr.snapshot.lid_open);
        assert_eq!(tr.snapshot.popup_seq, 2);
    }

    #[test]
    fn closing_lid_ends_active_popup_immediately_without_bouncing_on_interleaved_packets() {
        let cfg = Config::default();
        let paired = paired_pro2();
        let mut tr = AirPodsTracker::default();
        assert!(tr.apply_ble(sample_ble(80, 90, 70, 0x05), -68, &paired, &cfg, 1_000));
        assert!(tr.snapshot.lid_open);
        assert!(tr.snapshot.popup_until_ms > 1_000);
        assert!(tr.snapshot.needs_manual_connect);

        // Closing the lid (`bit 3 = 0x08` -> `0x0D`) ends the active popup immediately.
        assert!(tr.apply_ble(sample_ble(80, 90, 70, 0x0D), -68, &paired, &cfg, 2_000));
        assert!(!tr.snapshot.lid_open);
        assert_eq!(tr.snapshot.popup_until_ms, 0);
        assert!(!tr.snapshot.needs_manual_connect);
        assert_eq!(tr.snapshot.popup_seq, 1);

        // Interleaved `bit 3 = 0` packets with the same counter during the post-close
        // broadcast tail MUST NOT bounce the island open again.
        for (t, b8) in [
            (2_200, 0x05),
            (2_500, 0x0D),
            (2_800, 0x05),
            (3_300, 0x0D),
            (5_000, 0x05),
        ] {
            assert!(
                !tr.apply_ble(sample_ble(80, 90, 70, b8), -68, &paired, &cfg, t),
                "post-close interleaved packet b8={b8:#04x} at t={t} must not re-pop"
            );
            assert!(!tr.snapshot.lid_open);
            assert_eq!(tr.snapshot.popup_seq, 1);
        }

        // Re-opening the lid after close settles (counter advances 5 -> 6) triggers once cleanly.
        assert!(tr.apply_ble(sample_ble(80, 90, 70, 0x06), -68, &paired, &cfg, 6_000));
        assert!(tr.snapshot.lid_open);
        assert_eq!(tr.snapshot.popup_seq, 2);
    }

    #[test]
    fn tracker_filters_weak_rssi_and_always_requires_paired_device() {
        let mut cfg = Config::default();
        // Even a legacy config with paired_only = false must reject unpaired devices.
        cfg.airpods.paired_only = false;
        let mut tr = AirPodsTracker::default();
        let paired_dev = paired_pro2();
        let unpaired_classic = vec![ClassicAirPodsDevice {
            address: 0x998877,
            name: "Stranger Headset".into(),
            model: AirPodsModel::AirPodsPro2,
            connected: true,
            paired: false,
        }];

        // Too far (-85 < -68 threshold).
        let mut weak = sample_ble(50, 50, 50, 1);
        weak.rssi = -85;
        assert!(!tr.apply_ble(weak, -68, &paired_dev, &cfg, 1_000));

        // Unpaired broadcasts and unpaired Classic entries are always ignored.
        assert!(!tr.apply_ble(sample_ble(50, 50, 50, 1), -68, &[], &cfg, 2_000));
        assert!(!tr.apply_ble(
            sample_ble(50, 50, 50, 1),
            -68,
            &unpaired_classic,
            &cfg,
            2_500
        ));
        tr.apply_classic_and_audio(
            &unpaired_classic,
            (Some("ep-x".into()), false),
            Some(90),
            None,
            &cfg,
            2_600,
        );
        assert!(!tr.snapshot.is_active());
        assert!(tr.snapshot.device_name.is_empty());

        // Paired device is accepted and displays cleanly.
        assert!(tr.apply_ble(sample_ble(50, 50, 50, 1), -68, &paired_dev, &cfg, 3_000));
        assert_eq!(tr.snapshot.device_name, "My AirPods");
        assert!(tr.snapshot.is_active());

        // Unpairing clears all identity and battery telemetry immediately.
        let fx = tr.apply_classic_and_audio(&[], (None, false), None, None, &cfg, 4_000);
        assert!(fx.snapshot_changed);
        assert!(!tr.snapshot.is_active());
        assert!(!tr.snapshot.paired);
        assert!(tr.snapshot.device_name.is_empty());
        assert_eq!(tr.snapshot.model, AirPodsModel::Unknown);
        assert_eq!(tr.snapshot.left.battery, None);
    }

    #[test]
    fn tracker_triggers_auto_switch_audio_on_connect() {
        let mut cfg = Config::default();
        cfg.airpods.auto_switch_audio = true;
        let mut tr = AirPodsTracker::default();

        let classic = vec![ClassicAirPodsDevice {
            address: 0x112233,
            name: "Z's AirPods Pro".into(),
            model: AirPodsModel::AirPodsPro2,
            connected: true,
            paired: true,
        }];
        let fx = tr.apply_classic_and_audio(
            &classic,
            (Some("ep-1".into()), false),
            None,
            None,
            &cfg,
            5_000,
        );
        assert_eq!(fx.auto_switch_endpoint.as_deref(), Some("ep-1"));
    }

    #[test]
    fn tracker_clears_battery_and_suppresses_stale_ble_on_disconnect() {
        let cfg = Config::default();
        let mut tr = AirPodsTracker::default();
        let connected = vec![ClassicAirPodsDevice {
            address: 0x112233,
            name: "My AirPods Pro".into(),
            model: AirPodsModel::AirPodsPro2,
            connected: true,
            paired: true,
        }];
        let disconnected = vec![ClassicAirPodsDevice {
            address: 0x112233,
            name: "My AirPods Pro".into(),
            model: AirPodsModel::AirPodsPro2,
            connected: false,
            paired: true,
        }];

        tr.apply_classic_and_audio(
            &connected,
            (Some("ep-1".into()), true),
            None,
            None,
            &cfg,
            1_000,
        );
        assert!(tr.apply_ble(sample_ble(80, 90, 70, 3), -68, &connected, &cfg, 1_500));
        assert_eq!(tr.snapshot.left.battery, Some(80));
        assert_eq!(tr.snapshot.right.battery, Some(90));
        assert_eq!(tr.snapshot.case.battery, Some(70));

        // Transition to disconnected clears all live telemetry immediately.
        let fx = tr.apply_classic_and_audio(&disconnected, (None, false), None, None, &cfg, 2_000);
        assert!(fx.snapshot_changed);
        assert!(!tr.snapshot.connected);
        assert!(!tr.snapshot.ble_visible);
        assert_eq!(tr.snapshot.left.battery, None);
        assert_eq!(tr.snapshot.right.battery, None);
        assert_eq!(tr.snapshot.case.battery, None);
        assert_eq!(tr.snapshot.rssi, 0);

        // Continuous stale BLE beacons with the same lid count stay suppressed even past 15s.
        for t in [3_000, 7_000, 11_000, 15_000, 18_000] {
            assert!(
                !tr.apply_ble(sample_ble(80, 90, 70, 3), -68, &disconnected, &cfg, t),
                "continuous stale beacon at t={t} must remain suppressed"
            );
        }
        assert!(!tr.snapshot.ble_visible);
        assert_eq!(tr.snapshot.left.battery, None);

        // A real lid-open counter increment re-enables the popup and fresh battery telemetry.
        assert!(tr.apply_ble(sample_ble(80, 90, 60, 4), -68, &disconnected, &cfg, 19_000));
        assert!(tr.snapshot.ble_visible);
        assert_eq!(tr.snapshot.case.battery, Some(60));
    }

    #[test]
    fn tracker_clears_leftover_batteries_when_disconnected_without_ble() {
        let cfg = Config::default();
        let mut tr = AirPodsTracker::default();
        tr.snapshot.paired = true;
        tr.snapshot.left = AirPodsPodState {
            battery: Some(50),
            charging: false,
        };
        tr.snapshot.right = AirPodsPodState {
            battery: Some(60),
            charging: false,
        };
        tr.snapshot.case = AirPodsPodState {
            battery: Some(70),
            charging: true,
        };

        let disconnected = vec![ClassicAirPodsDevice {
            address: 0x112233,
            name: "My AirPods".into(),
            model: AirPodsModel::AirPodsPro2,
            connected: false,
            paired: true,
        }];
        let fx = tr.apply_classic_and_audio(&disconnected, (None, false), None, None, &cfg, 10_000);
        assert!(fx.snapshot_changed);
        assert_eq!(tr.snapshot.left.battery, None);
        assert_eq!(tr.snapshot.right.battery, None);
        assert_eq!(tr.snapshot.case.battery, None);
    }

    #[test]
    fn tracker_sets_small_popup_mode_on_generic_connect_and_ignores_stranger_apple_ble() {
        let cfg = Config::default();
        let mut tr = AirPodsTracker::default();
        let sony = vec![ClassicAirPodsDevice {
            address: 0xAABBCC,
            name: "WH-1000XM5".into(),
            model: AirPodsModel::GenericHeadset,
            connected: true,
            paired: true,
        }];
        let fx = tr.apply_classic_and_audio(
            &sony,
            (Some("sony-ep".into()), true),
            Some(75),
            None,
            &cfg,
            5_000,
        );
        assert!(fx.snapshot_changed);
        assert_eq!(tr.snapshot.popup_seq, 1);
        assert!(tr.snapshot.lid_open);
        assert!(!tr.snapshot.needs_manual_connect);
        assert_eq!(tr.snapshot.overall_battery.battery, Some(75));

        assert!(!tr.apply_ble(sample_ble(80, 90, 70, 2), -55, &sony, &cfg, 6_000));
        assert_eq!(tr.snapshot.model, AirPodsModel::GenericHeadset);
        assert_eq!(tr.snapshot.left.battery, None);
        assert_eq!(tr.snapshot.right.battery, None);
        assert_eq!(tr.snapshot.case.battery, None);
    }

    #[test]
    fn tracker_sets_manual_connect_mode_on_apple_lid_open_and_switches_false_on_connect() {
        let cfg = Config::default();
        let mut tr = AirPodsTracker::default();
        let ap_paired = vec![ClassicAirPodsDevice {
            address: 0x112233,
            name: "My AirPods Pro".into(),
            model: AirPodsModel::AirPodsPro2,
            connected: false,
            paired: true,
        }];
        let ap_connected = vec![ClassicAirPodsDevice {
            address: 0x112233,
            name: "My AirPods Pro".into(),
            model: AirPodsModel::AirPodsPro2,
            connected: true,
            paired: true,
        }];
        assert!(tr.apply_ble(sample_ble(80, 90, 70, 1), -55, &ap_paired, &cfg, 1_000));
        assert!(tr.snapshot.needs_manual_connect);
        assert_eq!(tr.snapshot.popup_seq, 1);

        tr.apply_classic_and_audio(
            &ap_connected,
            (Some("ep-ap".into()), true),
            None,
            None,
            &cfg,
            2_000,
        );
        assert!(tr.snapshot.connected);
        assert!(!tr.snapshot.needs_manual_connect);
    }

    #[test]
    fn tracker_ignores_neighbor_airpods2_when_airpods_pro3_is_paired_and_uses_rssi_hysteresis() {
        let cfg = Config::default();
        let mut tr = AirPodsTracker::default();
        let paired_pro3 = vec![ClassicAirPodsDevice {
            address: 0x300E43791D62,
            name: "AirPods Pro - Find My".into(),
            model: AirPodsModel::AirPodsPro3,
            connected: false,
            paired: true,
        }];
        let stranger_ap2 = BleContinuityPacket {
            model: AirPodsModel::AirPods2,
            left: AirPodsPodState {
                battery: Some(50),
                charging: false,
            },
            right: AirPodsPodState::default(),
            case: AirPodsPodState::default(),
            lid_open_count: 1,
            lid_raw_status: 0x22,
            color_code: 0x00,
            rssi: -65,
        };
        let mut my_pro3 = BleContinuityPacket {
            model: AirPodsModel::AirPodsPro3,
            left: AirPodsPodState {
                battery: Some(60),
                charging: false,
            },
            right: AirPodsPodState {
                battery: Some(70),
                charging: false,
            },
            case: AirPodsPodState::default(),
            lid_open_count: 17,
            lid_raw_status: 0x2B,
            color_code: 0x00,
            rssi: -67,
        };

        assert!(!tr.apply_ble(stranger_ap2.clone(), -68, &paired_pro3, &cfg, 1_000));
        assert!(!tr.snapshot.ble_visible);

        assert!(tr.apply_ble(my_pro3.clone(), -68, &paired_pro3, &cfg, 1_200));
        assert_eq!(tr.snapshot.model, AirPodsModel::AirPodsPro3);
        assert_eq!(tr.snapshot.left.battery, Some(60));
        assert_eq!(tr.snapshot.right.battery, Some(70));
        assert_eq!(tr.snapshot.case.battery, None);

        // Stranger's AirPods 2 interleaving at stronger RSSI must never overwrite.
        assert!(!tr.apply_ble(stranger_ap2, -68, &paired_pro3, &cfg, 1_900));
        assert_eq!(tr.snapshot.model, AirPodsModel::AirPodsPro3);
        assert_eq!(tr.snapshot.left.battery, Some(60));
        assert_eq!(tr.snapshot.right.battery, Some(70));

        // Dipping to -75 dBm (within -68 - 12 = -80 dBm hysteresis) refreshes last_ble_ms.
        my_pro3.rssi = -75;
        assert!(!tr.apply_ble(my_pro3, -68, &paired_pro3, &cfg, 10_000));
        assert_eq!(tr.last_ble_ms, 10_000);
    }
}
