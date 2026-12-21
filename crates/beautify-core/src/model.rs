//! Cross-module data model.
//!
//! These types are the wire format between native modules and the web UI, so
//! they carry `serde` derives and keep field names stable.

use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Transport state reported by the Global System Media Transport Controls API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlaybackStatus {
    /// No app is currently publishing a media session.
    #[default]
    Closed,
    Stopped,
    Paused,
    Playing,
    /// The session exists but Windows has not reported a status yet.
    Unknown,
}

impl PlaybackStatus {
    pub const fn is_active(self) -> bool {
        matches!(self, PlaybackStatus::Playing | PlaybackStatus::Paused)
    }
}

/// A snapshot of "what is playing right now".
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaSnapshot {
    pub has_session: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Source app's `AppUserModelId`, e.g. `Spotify.exe`.
    pub source_app: String,
    pub status: PlaybackStatus,
    pub position_ms: i64,
    pub duration_ms: i64,
    pub can_play: bool,
    pub can_pause: bool,
    pub can_skip_next: bool,
    pub can_skip_previous: bool,
    pub can_seek: bool,
    /// Raw encoded album art bytes (PNG/JPEG/BMP), skipped in JSON serialization.
    #[serde(skip)]
    pub artwork: Option<Arc<[u8]>>,
}

impl MediaSnapshot {
    /// The string the widget shows when no lyric is available.
    pub fn display_line(&self) -> String {
        match (self.title.is_empty(), self.artist.is_empty()) {
            (false, false) => format!("{} - {}", self.title, self.artist),
            (false, true) => self.title.clone(),
            (true, false) => self.artist.clone(),
            (true, true) => String::new(),
        }
    }

    pub fn is_playing(&self) -> bool {
        self.status == PlaybackStatus::Playing
    }
}

/// One timestamped lyric line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LyricLine {
    /// Milliseconds from the start of the track.
    pub time_ms: i64,
    pub text: String,
}

/// A parsed lyric document plus the current playback cursor.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Lyrics {
    /// Sorted ascending by `time_ms`.
    pub lines: Vec<LyricLine>,
    /// Where the text came from: `"local"`, `"cache"`, `"online"` or `""`.
    pub source: String,
}

impl Lyrics {
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Index of the line that should be highlighted at `position_ms`.
    ///
    /// Returns `None` before the first timestamp so the widget can keep showing
    /// the track name during the intro.
    pub fn index_at(&self, position_ms: i64) -> Option<usize> {
        if self.lines.is_empty() {
            return None;
        }
        // `partition_point` gives the count of lines strictly before the
        // cursor, which is exactly the index we want.
        let idx = self.lines.partition_point(|l| l.time_ms <= position_ms);
        if idx == 0 {
            None
        } else {
            Some(idx - 1)
        }
    }

    pub fn current(&self, position_ms: i64) -> Option<&LyricLine> {
        self.index_at(position_ms).map(|i| &self.lines[i])
    }

    pub fn next(&self, position_ms: i64) -> Option<&LyricLine> {
        self.lines.iter().find(|l| l.time_ms > position_ms)
    }
}

/// How many bands the spectrum has, end to end.
///
/// Shared so the analyser and the renderer cannot disagree: producing 16
/// bands for a display that draws 8 would just waste FFT work.
pub const SPECTRUM_BANDS: usize = 6;

/// One frame of the spectrum analyser.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpectrumFrame {
    /// Normalised band magnitudes in `0.0..=1.0`, low frequency first.
    pub bands: Vec<f32>,
    /// Overall level, used to fade the bars out on silence.
    pub level: f32,
}

/// Why the taskbar is currently in a particular visual state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskbarVisualState {
    /// The configured mode is applied.
    Applied,
    /// Dynamic mode kicked in because a window is maximised.
    Dynamic,
    /// Auto-hide has retracted the taskbar.
    Hidden,
    /// A fullscreen app is foreground and the taskbar is untouched.
    Fullscreen,
    /// The feature is switched off or the shell is not running.
    Disabled,
}

/// Everything the settings UI needs to describe the taskbar module's state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskbarState {
    pub state: TaskbarVisualState,
    pub mode: String,
    pub secondary_bars: u32,
    /// Taskbar rectangle in physical pixels, when known.
    pub rect: Option<crate::geometry::Rect>,
    pub autohide: bool,
    /// True when this Windows build draws the taskbar itself and ignores the
    /// composition API, so `mode` has no visible effect. See
    /// `beautify_taskbar::winver`.
    pub shell_managed: bool,
}

impl Default for TaskbarState {
    fn default() -> Self {
        Self {
            state: TaskbarVisualState::Disabled,
            mode: "normal".to_string(),
            secondary_bars: 0,
            rect: None,
            autohide: false,
            shell_managed: false,
        }
    }
}

/// Which flyout tab is selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FlyoutTab {
    #[default]
    Todo,
    Clipboard,
    AirPods,
}

/// Minimal base64 (standard alphabet, with padding).
///
/// Hand-rolled because it is the only encoding WinBeautify needs and a
/// dependency for 30 lines of table lookup is not worth the build time.
pub mod base64 {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub fn encode(input: &[u8]) -> String {
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = *chunk.get(1).unwrap_or(&0) as u32;
            let b2 = *chunk.get(2).unwrap_or(&0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;

            out.push(ALPHABET[(n >> 18) as usize & 63] as char);
            out.push(ALPHABET[(n >> 12) as usize & 63] as char);
            out.push(if chunk.len() > 1 {
                ALPHABET[(n >> 6) as usize & 63] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                ALPHABET[n as usize & 63] as char
            } else {
                '='
            });
        }
        out
    }

    /// Decode standard base64, ignoring whitespace and tolerating missing
    /// padding. Returns `None` on any character outside the alphabet.
    pub fn decode(input: &str) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(input.len() / 4 * 3);
        let mut accumulator: u32 = 0;
        let mut bits = 0u32;
        let mut padding = 0usize;

        for byte in input.bytes() {
            if byte.is_ascii_whitespace() {
                continue;
            }
            if byte == b'=' {
                padding += 1;
                continue;
            }
            // Anything after padding is malformed.
            if padding > 0 {
                return None;
            }
            let value = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return None,
            } as u32;

            accumulator = (accumulator << 6) | value;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((accumulator >> bits) as u8);
            }
        }
        Some(out)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn rfc4648_vectors() {
            assert_eq!(encode(b""), "");
            assert_eq!(encode(b"f"), "Zg==");
            assert_eq!(encode(b"fo"), "Zm8=");
            assert_eq!(encode(b"foo"), "Zm9v");
            assert_eq!(encode(b"foob"), "Zm9vYg==");
            assert_eq!(encode(b"fooba"), "Zm9vYmE=");
            assert_eq!(encode(b"foobar"), "Zm9vYmFy");
        }

        #[test]
        fn decode_is_the_inverse_of_encode() {
            for case in [
                &b""[..],
                b"f",
                b"fo",
                b"foo",
                b"foob",
                b"fooba",
                b"foobar",
                &[0u8, 255, 128, 1, 2, 3][..],
            ] {
                let encoded = encode(case);
                assert_eq!(decode(&encoded).as_deref(), Some(case), "{encoded}");
            }
        }

        #[test]
        fn decode_tolerates_whitespace_and_missing_padding() {
            assert_eq!(decode("Zm9vYmFy").unwrap(), b"foobar");
            assert_eq!(
                decode(
                    "Zm9v
 YmFy"
                )
                .unwrap(),
                b"foobar"
            );
            assert_eq!(decode("Zg").unwrap(), b"f");
        }

        #[test]
        fn decode_rejects_junk() {
            assert!(decode("not base64!").is_none());
            assert!(decode("Zm9v=YmFy").is_none(), "data after padding");
        }
    }
}

/// Which AI agent tool originated an activity entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentSource {
    Antigravity,
    Dsh,
    ChatGpt,
    Codex,
    Claude,
    Cursor,
    Custom,
}

impl AgentSource {
    pub const fn id(self) -> &'static str {
        match self {
            AgentSource::Antigravity => "antigravity",
            AgentSource::Dsh => "dsh",
            AgentSource::ChatGpt => "chatgpt",
            AgentSource::Codex => "codex",
            AgentSource::Claude => "claude",
            AgentSource::Cursor => "cursor",
            AgentSource::Custom => "custom",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            AgentSource::Antigravity => "Antigravity",
            AgentSource::Dsh => "dsh",
            AgentSource::ChatGpt => "ChatGPT",
            AgentSource::Codex => "Codex",
            AgentSource::Claude => "Claude",
            AgentSource::Cursor => "Cursor",
            AgentSource::Custom => "Agent",
        }
    }

    pub fn from_id(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "antigravity" | "agy" | "gemini" => AgentSource::Antigravity,
            "dsh" | "deepseek" | "deepseek-harness" | "dsh-desktop" => AgentSource::Dsh,
            "chatgpt" | "openai" => AgentSource::ChatGpt,
            "codex" => AgentSource::Codex,
            "claude" | "claude-code" => AgentSource::Claude,
            "cursor" => AgentSource::Cursor,
            _ => AgentSource::Custom,
        }
    }
}

/// Live execution state of a monitored AI agent session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentWorkState {
    Working,
    WaitingApproval,
    Completed,
    Stopped,
    Error,
}

impl AgentWorkState {
    pub const fn rank(self) -> u8 {
        match self {
            AgentWorkState::WaitingApproval => 4,
            AgentWorkState::Error => 3,
            AgentWorkState::Stopped => 2,
            AgentWorkState::Completed => 1,
            AgentWorkState::Working => 0,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            AgentWorkState::Working => "运行中",
            AgentWorkState::WaitingApproval => "待确认",
            AgentWorkState::Completed => "已完成",
            AgentWorkState::Stopped => "已停止",
            AgentWorkState::Error => "失败",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "working" | "running" | "thinking" | "busy" => Some(AgentWorkState::Working),
            "waiting" | "waiting-approval" | "waiting_approval" | "approval" | "permission" => {
                Some(AgentWorkState::WaitingApproval)
            }
            "completed" | "done" | "finished" | "stop" => Some(AgentWorkState::Completed),
            "stopped" | "canceled" | "cancelled" | "interrupt" | "aborted" => {
                Some(AgentWorkState::Stopped)
            }
            "error" | "failed" | "failure" => Some(AgentWorkState::Error),
            _ => None,
        }
    }
}

/// A tracked agent session or notification surfaced by the Dynamic Island.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTask {
    pub id: String,
    pub source: AgentSource,
    /// User-friendly label (e.g. `"Antigravity"` or custom source name).
    pub label: String,
    pub title: String,
    pub detail: String,
    pub state: AgentWorkState,
    /// Unix epoch milliseconds when state last updated.
    pub updated_at_ms: u64,
    /// Optional window handle (`HWND as isize`) to focus when clicked.
    pub hwnd_raw: isize,
    /// Optional OS PID for window lookup fallback.
    pub pid: u32,
}

/// Snapshot of all active or recently completed AI agent tasks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSnapshot {
    pub tasks: Vec<AgentTask>,
}

impl AgentSnapshot {
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    pub fn working_count(&self) -> usize {
        self.tasks
            .iter()
            .filter(|t| t.state == AgentWorkState::Working)
            .count()
    }

    /// Highest-priority task requiring user attention (`WaitingApproval` > `Error` > `Completed` > `Working`).
    pub fn primary(&self) -> Option<&AgentTask> {
        self.tasks
            .iter()
            .max_by_key(|t| (t.state.rank(), t.updated_at_ms))
    }
}

/// Recognised Apple AirPods / Beats model decoded from BLE Continuity or Bluetooth metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AirPodsModel {
    #[default]
    Unknown,
    AirPods1,
    AirPods2,
    AirPods3,
    AirPods4,
    AirPods4Anc,
    AirPodsPro1,
    AirPodsPro2,
    AirPodsPro2UsbC,
    AirPodsPro3,
    AirPodsMax,
    AirPodsMaxUsbC,
    BeatsFitPro,
    PowerbeatsPro,
    GenericHeadset,
    GenericEarbuds,
}

impl AirPodsModel {
    pub const fn display_name(self) -> &'static str {
        match self {
            AirPodsModel::Unknown | AirPodsModel::GenericHeadset => "蓝牙耳机",
            AirPodsModel::GenericEarbuds => "无线耳机",
            AirPodsModel::AirPods1 => "AirPods",
            AirPodsModel::AirPods2 => "AirPods (第 2 代)",
            AirPodsModel::AirPods3 => "AirPods (第 3 代)",
            AirPodsModel::AirPods4 => "AirPods 4",
            AirPodsModel::AirPods4Anc => "AirPods 4 (主动降噪)",
            AirPodsModel::AirPodsPro1 => "AirPods Pro",
            AirPodsModel::AirPodsPro2 => "AirPods Pro (第 2 代)",
            AirPodsModel::AirPodsPro2UsbC => "AirPods Pro 2 (USB-C)",
            AirPodsModel::AirPodsPro3 => "AirPods Pro 3",
            AirPodsModel::AirPodsMax => "AirPods Max",
            AirPodsModel::AirPodsMaxUsbC => "AirPods Max (USB-C)",
            AirPodsModel::BeatsFitPro => "Beats Fit Pro",
            AirPodsModel::PowerbeatsPro => "Powerbeats Pro",
        }
    }

    pub const fn short_name(self) -> &'static str {
        match self {
            AirPodsModel::Unknown | AirPodsModel::GenericHeadset | AirPodsModel::GenericEarbuds => {
                "耳机"
            }
            AirPodsModel::AirPods1 | AirPodsModel::AirPods2 => "AirPods",
            AirPodsModel::AirPods3 => "AirPods 3",
            AirPodsModel::AirPods4 | AirPodsModel::AirPods4Anc => "AirPods 4",
            AirPodsModel::AirPodsPro1 => "AirPods Pro",
            AirPodsModel::AirPodsPro2 | AirPodsModel::AirPodsPro2UsbC => "AirPods Pro 2",
            AirPodsModel::AirPodsPro3 => "AirPods Pro 3",
            AirPodsModel::AirPodsMax | AirPodsModel::AirPodsMaxUsbC => "AirPods Max",
            AirPodsModel::BeatsFitPro => "Beats Fit Pro",
            AirPodsModel::PowerbeatsPro => "Powerbeats Pro",
        }
    }

    pub const fn is_over_ear(self) -> bool {
        matches!(
            self,
            AirPodsModel::AirPodsMax | AirPodsModel::AirPodsMaxUsbC | AirPodsModel::GenericHeadset
        )
    }

    pub const fn is_generic(self) -> bool {
        matches!(
            self,
            AirPodsModel::GenericHeadset | AirPodsModel::GenericEarbuds
        )
    }

    pub const fn is_apple_audio(self) -> bool {
        !self.is_generic() && !matches!(self, AirPodsModel::Unknown)
    }

    pub const fn has_case(self) -> bool {
        !self.is_over_ear()
    }

    pub const fn supports_anc(self) -> bool {
        matches!(
            self,
            AirPodsModel::AirPods4Anc
                | AirPodsModel::AirPodsPro1
                | AirPodsModel::AirPodsPro2
                | AirPodsModel::AirPodsPro2UsbC
                | AirPodsModel::AirPodsPro3
                | AirPodsModel::AirPodsMax
                | AirPodsModel::AirPodsMaxUsbC
                | AirPodsModel::BeatsFitPro
        )
    }
}

/// Battery and charging state for a single AirPods unit (left, right, or charging case).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AirPodsPodState {
    /// Battery percentage `0..=100` (`None` when unavailable or disconnected).
    pub battery: Option<u8>,
    pub charging: bool,
}

/// Battery slot categories displayed consistently across taskbar widget, flyout, and Dynamic Island.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatterySlotKind {
    Left,
    Right,
    Case,
    Overall,
}

/// Live snapshot of a Windows-paired Bluetooth headset.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AirPodsSnapshot {
    pub model: AirPodsModel,
    /// User-assigned Bluetooth name, or the model's display name if unknown.
    pub device_name: String,
    /// Actively connected to this PC via Classic Bluetooth audio.
    pub connected: bool,
    /// Currently attempting a programmatic Classic Bluetooth audio connection.
    pub connecting: bool,
    /// Bonded/paired in Windows Bluetooth settings.
    pub paired: bool,
    /// Recently observed in BLE Continuity `0x004C` proximity broadcasts.
    pub ble_visible: bool,
    /// Whether a lid-open / connect popup session is currently active.
    pub lid_open: bool,
    /// Monotonic counter incremented when a fresh lid-open/connect popup triggers.
    pub popup_seq: u64,
    /// Unix epoch milliseconds until which the lid-open/connect popup stays surfaced.
    pub popup_until_ms: u64,
    pub rssi: i16,
    pub left: AirPodsPodState,
    pub right: AirPodsPodState,
    pub case: AirPodsPodState,
    /// Single overall battery percentage reported by Windows PnP / HFP or single BLE GATT `0x180F`.
    #[serde(default)]
    pub overall_battery: AirPodsPodState,
    /// True when the user must manually confirm/connect (e.g., Apple lid-open prompt),
    /// expanding the full card; false shows only a compact right-side Dynamic Island pill.
    #[serde(default)]
    pub needs_manual_connect: bool,
    /// True when this headset is currently the default Windows playback device.
    pub is_default_audio: bool,
    /// Matching WASAPI render endpoint ID when present on the system.
    pub audio_endpoint_id: Option<String>,
    pub updated_at_ms: u64,
}

impl AirPodsSnapshot {
    /// True when a paired headset should be surfaced in widget bar or Dynamic Island.
    pub fn is_active(&self) -> bool {
        self.paired && (self.connected || self.ble_visible)
    }

    pub fn display_name(&self) -> &str {
        if self.device_name.trim().is_empty() {
            self.model.display_name()
        } else {
            self.device_name.trim()
        }
    }

    /// Zero-allocation slot layout shared by taskbar widget, flyout, and Dynamic Island:
    /// - Inactive -> `&[]`
    /// - Left or right present + case present -> `&[Left, Right, Case]` (3 slots)
    /// - Left or right present without case -> `&[Left, Right]` (2 slots)
    /// - Otherwise -> `&[Overall]` (1 slot)
    pub fn battery_slots(&self) -> &'static [BatterySlotKind] {
        if !self.is_active() {
            return &[];
        }
        let has_lr = self.left.battery.is_some() || self.right.battery.is_some();
        if has_lr && self.case.battery.is_some() {
            &[
                BatterySlotKind::Left,
                BatterySlotKind::Right,
                BatterySlotKind::Case,
            ]
        } else if has_lr {
            &[BatterySlotKind::Left, BatterySlotKind::Right]
        } else {
            &[BatterySlotKind::Overall]
        }
    }

    pub fn slot_state(&self, kind: BatterySlotKind) -> AirPodsPodState {
        match kind {
            BatterySlotKind::Left => self.left,
            BatterySlotKind::Right => self.right,
            BatterySlotKind::Case => self.case,
            BatterySlotKind::Overall => self.overall_battery,
        }
    }

    /// Primary percentage used by compact pills (lowest active earpiece or overall headset battery).
    pub fn primary_battery(&self) -> Option<u8> {
        if self.model.is_over_ear() {
            return self
                .overall_battery
                .battery
                .or(self.left.battery)
                .or(self.right.battery);
        }
        match (self.left.battery, self.right.battery) {
            (Some(l), Some(r)) => Some(l.min(r)),
            (Some(l), None) => Some(l),
            (None, Some(r)) => Some(r),
            (None, None) => self.overall_battery.battery,
        }
    }

    pub fn any_charging(&self) -> bool {
        self.left.charging
            || self.right.charging
            || self.case.charging
            || self.overall_battery.charging
    }

    /// Compact battery or connection status string for badges and Dynamic Island pills.
    pub fn compact_label(&self) -> String {
        if self.model.is_over_ear() {
            return match self.primary_battery() {
                Some(pct) => format!("{pct}%"),
                None if self.is_active() => "已连接".to_string(),
                None => "未连接".to_string(),
            };
        }
        match (self.left.battery, self.right.battery) {
            (Some(l), Some(r)) if l == r => format!("{l}%"),
            (Some(l), Some(r)) => format!("L{l} R{r}"),
            (Some(l), None) => format!("L {l}%"),
            (None, Some(r)) => format!("R {r}%"),
            (None, None) => match self.overall_battery.battery {
                Some(pct) => format!("{pct}%"),
                None if self.is_active() => "已连接".to_string(),
                None => "未连接".to_string(),
            },
        }
    }
}

#[cfg(test)]
mod airpods_model_tests {
    use super::*;

    fn pod(battery: u8) -> AirPodsPodState {
        AirPodsPodState {
            battery: Some(battery),
            charging: false,
        }
    }

    #[test]
    fn battery_slots_returns_3_2_1_or_empty_by_available_data() {
        let mut snap = AirPodsSnapshot::default();
        assert_eq!(snap.battery_slots(), &[]);
        assert_eq!(snap.compact_label(), "未连接");

        snap.connected = true;
        snap.paired = true;
        snap.model = AirPodsModel::GenericHeadset;
        snap.overall_battery = pod(75);
        assert_eq!(snap.battery_slots(), &[BatterySlotKind::Overall]);
        assert_eq!(snap.primary_battery(), Some(75));
        assert_eq!(snap.compact_label(), "75%");

        snap.model = AirPodsModel::AirPodsPro2;
        snap.overall_battery = AirPodsPodState::default();
        snap.left = pod(80);
        snap.right = pod(90);
        snap.case = AirPodsPodState::default();
        assert_eq!(
            snap.battery_slots(),
            &[BatterySlotKind::Left, BatterySlotKind::Right]
        );

        snap.case = pod(60);
        assert_eq!(
            snap.battery_slots(),
            &[
                BatterySlotKind::Left,
                BatterySlotKind::Right,
                BatterySlotKind::Case
            ]
        );
    }

    #[test]
    fn case_only_without_lr_never_masquerades_as_overall_headset_battery() {
        let unpaired = AirPodsSnapshot {
            connected: true,
            ble_visible: true,
            paired: false,
            model: AirPodsModel::AirPodsPro2,
            ..Default::default()
        };
        assert!(!unpaired.is_active());
        assert_eq!(unpaired.battery_slots(), &[]);

        let snap = AirPodsSnapshot {
            connected: true,
            paired: true,
            model: AirPodsModel::GenericEarbuds,
            case: pod(80),
            ..Default::default()
        };
        assert_eq!(snap.battery_slots(), &[BatterySlotKind::Overall]);
        assert_eq!(snap.primary_battery(), None);
        assert_eq!(snap.compact_label(), "已连接");
        assert_eq!(snap.slot_state(BatterySlotKind::Overall).battery, None);
    }

    #[test]
    fn generic_and_apple_model_classification_and_serde_defaults() {
        assert!(AirPodsModel::GenericHeadset.is_generic());
        assert!(AirPodsModel::GenericHeadset.is_over_ear());
        assert!(AirPodsModel::GenericEarbuds.is_generic());
        assert!(!AirPodsModel::GenericEarbuds.is_over_ear());
        assert!(AirPodsModel::AirPodsPro2.is_apple_audio());
        assert!(!AirPodsModel::Unknown.is_apple_audio());

        let old_toml = r#"
model = "air-pods-pro2"
device_name = "AP"
connected = true
connecting = false
paired = true
ble_visible = false
lid_open = false
popup_seq = 0
popup_until_ms = 0
rssi = 0
is_default_audio = false
updated_at_ms = 0

[left]
charging = false

[right]
charging = false

[case]
charging = false
"#;
        let parsed: AirPodsSnapshot = toml::from_str(old_toml).expect("backward compat");
        assert_eq!(parsed.overall_battery, AirPodsPodState::default());
        assert!(!parsed.needs_manual_connect);
    }
}
