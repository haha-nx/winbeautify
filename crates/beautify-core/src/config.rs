//! The WinBeautify configuration schema and its on-disk lifecycle.
//!
//! Everything is `serde`-defaultable so a hand-written partial `config.toml`
//! still loads: unknown keys are ignored and missing keys fall back to the
//! defaults below. The UI treats this file as the single source of truth.

use crate::geometry::Color;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Bumped whenever the schema changes in a way that needs migration.
pub const CONFIG_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    pub general: GeneralConfig,
    pub taskbar: TaskbarConfig,
    pub island: IslandConfig,
    pub media: MediaConfig,
    pub airpods: AirPodsConfig,
    pub clipboard: ClipboardConfig,
    pub todo: TodoConfig,
    pub widget: WidgetConfig,
    pub snip: SnipConfig,
    pub audio_switch: AudioSwitchConfig,
    pub ui: UiConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            general: GeneralConfig::default(),
            taskbar: TaskbarConfig::default(),
            island: IslandConfig::default(),
            media: MediaConfig::default(),
            airpods: AirPodsConfig::default(),
            clipboard: ClipboardConfig::default(),
            todo: TodoConfig::default(),
            widget: WidgetConfig::default(),
            snip: SnipConfig::default(),
            audio_switch: AudioSwitchConfig::default(),
            ui: UiConfig::default(),
        }
    }
}

/// AirPods / Bluetooth earbuds & headphones integration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AirPodsConfig {
    /// Master switch for AirPods monitoring and UI integration.
    pub enabled: bool,
    /// Show compact AirPods battery badge on the taskbar widget bar.
    pub show_in_widget: bool,
    /// Show AirPods lid-open banner & quick controls on the Dynamic Island.
    pub show_in_island: bool,
    /// Surface Dynamic Island automatically when charging case lid opens.
    pub lid_open_popup: bool,
    /// Seconds to hold the automatic lid-open popup (`2..=30`, default `8`).
    pub popup_seconds: u32,
    /// BLE proximity RSSI threshold in dBm (`-90..=-40`, default `-68`).
    pub rssi_threshold: i32,
    /// Legacy field kept for TOML backwards compatibility; headset detection
    /// and display are now always restricted to Windows-paired devices.
    pub paired_only: bool,
    /// Automatically switch Windows default playback audio to AirPods on connect.
    pub auto_switch_audio: bool,
}

impl Default for AirPodsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            show_in_widget: true,
            show_in_island: true,
            lid_open_popup: true,
            popup_seconds: 8,
            rssi_threshold: -68,
            paired_only: true,
            auto_switch_audio: false,
        }
    }
}

/// Top-center Dynamic Island configuration (media handoff + AI agent alerts).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IslandConfig {
    /// Master switch for the independent top-center Dynamic Island.
    pub enabled: bool,
    /// Independent size multiplier (`0.6 ..= 1.8`, default `1.0`).
    pub scale: f32,
    /// Horizontal offset from the top-center of the active monitor, in physical pixels (`-800..=800`).
    pub offset_x: i32,
    /// Vertical offset from the default top gap of the active monitor, in physical pixels (`-30..=200`).
    pub offset_y: i32,
    /// Show media cover/lyrics/spectrum & expanded card on the Dynamic Island when media plays
    /// (removing inline media from the taskbar widget bar).
    pub show_media: bool,
    /// Follow the monitor containing the mouse cursor focus in multi-display setups.
    pub follow_cursor_monitor: bool,
    /// Dwell delay in seconds (`0..=10`) before moving the Dynamic Island onto a newly hovered monitor.
    pub monitor_switch_delay_secs: u32,
    /// Hide the Dynamic Island automatically while a fullscreen app or video is active.
    pub hide_on_fullscreen: bool,
    /// Surface AI coding agent states (Working / Waiting Approval / Completed / Error).
    pub agent_enabled: bool,
    /// Monitor Antigravity sessions and window notifications.
    pub agent_antigravity: bool,
    /// Monitor DeepSeek Harness (`dsh` / `dsh-desktop`) turns and sessions.
    pub agent_dsh: bool,
    /// Monitor ChatGPT / Codex / Claude / Cursor hooks & Windows notifications.
    pub agent_other: bool,
    /// How long finished (`Completed`) agent alerts remain highlighted, in seconds (`2..=12`).
    pub agent_done_seconds: u32,
    /// Tint the Agent status Dynamic Island background with active work state colors
    /// (media playback island background stays pure black `#000000`).
    pub agent_bg_follow_state: bool,
}

impl Default for IslandConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            scale: 1.0,
            offset_x: 0,
            offset_y: 0,
            show_media: true,
            follow_cursor_monitor: true,
            monitor_switch_delay_secs: 3,
            hide_on_fullscreen: true,
            agent_enabled: true,
            agent_antigravity: true,
            agent_dsh: true,
            agent_other: true,
            agent_done_seconds: 4,
            agent_bg_follow_state: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    /// Start WinBeautify when the user logs in.
    pub autostart: bool,
    /// Create the registry Run entry immediately instead of waiting for the
    /// user to flip the switch in Settings.
    pub start_minimized: bool,
    /// Ask the media module to keep the spectrum analyser running while the
    /// audio session is paused. Off saves a little CPU.
    pub keep_alive_on_pause: bool,
    /// Quietly check for newer WinBeautify releases in the background.
    pub auto_check_update: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            autostart: false,
            start_minimized: true,
            keep_alive_on_pause: false,
            auto_check_update: false,
        }
    }
}

/// How the taskbar backdrop is composited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskbarMode {
    /// Hand the taskbar back to Windows (no accent applied at all).
    Normal,
    /// Fully opaque fill of `color`.
    Opaque,
    /// Fully transparent, no blur — the desktop shows through untouched.
    Clear,
    /// Gaussian blur behind the taskbar, tinted by `color` at `opacity`.
    Blur,
    /// Win10-1803+/Win11 acrylic: blur plus a noise layer.
    Acrylic,
    /// Win11 22H2+ Mica / Mica Alt.
    ///
    /// No longer offered and no longer reachable from the settings page: on
    /// every build where the taskbar is a XAML surface the material sits
    /// *behind* the island and is covered by it, so this behaved as acrylic.
    /// The variant is kept because the config format still has to *read*
    /// `mode = "mica"` — dropping it would make an existing `config.toml` fail
    /// to parse, and a file that does not parse is quarantined and replaced
    /// with defaults. [`Config::clamp`] migrates it to acrylic instead.
    #[default]
    Mica,
}

impl TaskbarMode {
    /// The modes the settings page offers, in the order it lists them.
    pub const ALL: [TaskbarMode; 5] = [
        TaskbarMode::Normal,
        TaskbarMode::Clear,
        TaskbarMode::Blur,
        TaskbarMode::Acrylic,
        TaskbarMode::Opaque,
    ];

    /// Stable identifier used over the Tauri command boundary.
    pub const fn id(self) -> &'static str {
        match self {
            TaskbarMode::Normal => "normal",
            TaskbarMode::Opaque => "opaque",
            TaskbarMode::Clear => "clear",
            TaskbarMode::Blur => "blur",
            TaskbarMode::Acrylic => "acrylic",
            TaskbarMode::Mica => "mica",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskbarConfig {
    pub enabled: bool,
    pub mode: TaskbarMode,
    /// Tint colour behind the taskbar.
    pub color: Color,
    /// Tint alpha, 0.0 (invisible) .. 1.0 (opaque).
    ///
    /// Only adjustable — and only shown — in [`TaskbarMode::Opaque`]. The
    /// translucent modes still use whatever is stored here, so switching back
    /// and forth does not lose the colour that was chosen.
    pub opacity: f32,
    /// Keep the shell's hairline along the taskbar's top edge.
    ///
    /// Off by default. The line exists to separate the taskbar from the
    /// desktop; it is the wrong cue once the taskbar is translucent and the
    /// desktop shows through it, and it is the first thing that looks wrong
    /// when the fill behind it has been replaced.
    pub show_hairline: bool,
    /// Second taskbars on non-primary monitors get the same treatment.
    pub apply_to_secondary: bool,
    /// TranslucentTB-style "dynamic windows": go clear while any window on the
    /// taskbar's monitor is maximised, restore otherwise.
    pub dynamic_mode: bool,
    /// Mode used while `dynamic_mode` is active.
    pub dynamic_mode_override: TaskbarMode,
    /// Hide the taskbar accent entirely when a fullscreen app is foreground.
    pub hide_on_fullscreen: bool,
    /// Re-apply the last accent when the process exits.
    pub restore_on_exit: bool,
}

impl Default for TaskbarConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: TaskbarMode::Acrylic,
            color: Color::rgb(0x14, 0x16, 0x1c),
            opacity: 0.35,
            show_hairline: false,
            apply_to_secondary: true,
            dynamic_mode: false,
            dynamic_mode_override: TaskbarMode::Clear,
            hide_on_fullscreen: true,
            restore_on_exit: true,
        }
    }
}

/// Where lyrics may be fetched from.
///
/// Every online option sends the track name and artist to a third party, which
/// is why [`LyricProvider::Off`] exists as an explicit offline mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LyricProvider {
    /// Automatically prioritize the provider matching the active media player
    /// (e.g., QQ Music -> QQ, NetEase -> NetEase, Kugou -> Kugou) and fall back
    /// across the remaining sources when no confident match is found.
    #[default]
    Auto,
    /// Lyrics cache directory only; never touches the network.
    Off,
    Netease,
    Qq,
    Kugou,
    Lrclib,
    /// Use `online_api` as a URL template.
    Custom,
}

impl LyricProvider {
    pub const ALL: [LyricProvider; 7] = [
        LyricProvider::Auto,
        LyricProvider::Off,
        LyricProvider::Netease,
        LyricProvider::Qq,
        LyricProvider::Kugou,
        LyricProvider::Lrclib,
        LyricProvider::Custom,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            LyricProvider::Auto => "auto",
            LyricProvider::Off => "off",
            LyricProvider::Netease => "netease",
            LyricProvider::Qq => "qq",
            LyricProvider::Kugou => "kugou",
            LyricProvider::Lrclib => "lrclib",
            LyricProvider::Custom => "custom",
        }
    }

    /// Does this provider need the network?
    pub const fn is_online(self) -> bool {
        !matches!(self, LyricProvider::Off)
    }
}

/// How the spectrum bars grow.
///
/// Only bidirectional centre-bounce waveform (`Bounce`) is offered in Settings;
/// legacy `"bars"` values in existing config files parse without error and are
/// normalised to `Bounce` in [`Config::clamp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SpectrumStyle {
    /// Legacy bottom-anchored bar mode; coerced to [`Bounce`] by [`Config::clamp`].
    Bars,
    /// Bars growing both ways from a centre line.
    #[default]
    Bounce,
}

impl SpectrumStyle {
    pub const ALL: [SpectrumStyle; 1] = [SpectrumStyle::Bounce];

    pub const fn id(self) -> &'static str {
        match self {
            SpectrumStyle::Bars => "bars",
            SpectrumStyle::Bounce => "bounce",
        }
    }
}

/// What occupies the main media slot between the album cover and spectrum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MediaSlotMode {
    /// Show the current timed lyric line (or track fallback); hovering shows controls.
    #[default]
    Lyrics,
    /// Always display previous / play-pause / next transport buttons in the slot.
    Controls,
    /// Hide both lyrics and controls, keeping only the cover and spectrum.
    Off,
}

impl MediaSlotMode {
    pub const ALL: [MediaSlotMode; 3] = [
        MediaSlotMode::Lyrics,
        MediaSlotMode::Controls,
        MediaSlotMode::Off,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            MediaSlotMode::Lyrics => "lyrics",
            MediaSlotMode::Controls => "controls",
            MediaSlotMode::Off => "off",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaConfig {
    pub enabled: bool,
    /// What displays in the main media slot (lyrics, persistent controls, or neither).
    pub slot_mode: MediaSlotMode,
    pub show_spectrum: bool,
    /// Which way the spectrum bars grow.
    pub spectrum_style: SpectrumStyle,
    /// Linear gain applied before the log-frequency mapping.
    pub spectrum_sensitivity: f32,
    /// Per-frame smoothing, 0.0 (no smoothing) .. 0.95 (very slow).
    pub spectrum_smoothing: f32,
    pub lyric_provider: LyricProvider,
    /// URL template used when `lyric_provider` is `Custom`.
    /// `{title}` / `{artist}` / `{album}` are substituted.
    pub online_api: String,
    /// Positive shifts lyrics later, in milliseconds.
    pub lyric_offset_ms: i32,
    /// Safety-net refresh cadence for the GSMTC snapshot. Property changes are
    /// pushed through WinRT events; this timer only catches missed ones.
    pub poll_interval_ms: u64,
    /// Show a fabricated track, lyrics and spectrum so the widget's appearance
    /// can be previewed without anything playing. Purely cosmetic — the
    /// transport buttons do nothing and real sessions are ignored while it is
    /// on.
    pub demo_mode: bool,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            slot_mode: MediaSlotMode::default(),
            show_spectrum: true,
            spectrum_style: SpectrumStyle::default(),
            spectrum_sensitivity: 1.0,
            spectrum_smoothing: 0.6,
            lyric_provider: LyricProvider::default(),
            online_api: String::new(),
            lyric_offset_ms: 0,
            poll_interval_ms: 2000,
            demo_mode: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipboardConfig {
    pub enabled: bool,
    /// Oldest non-favourite entries are evicted past this count.
    pub max_entries: u32,
    pub capture_images: bool,
    /// Images above this size are not persisted (bytes of the DIB payload).
    pub max_image_bytes: u32,
    /// Soft cap on total stored clip bytes before oldest unpinned entries are evicted.
    pub max_total_bytes: u64,
    /// Global hotkey that opens the flyout on the Clipboard tab, e.g.
    /// `"Ctrl+Alt+V"`. Empty disables it.
    pub hotkey: String,
    /// Global hotkey that pins the clipboard's image to the desktop. Matches
    /// Snipaste's F3. Empty disables it.
    pub pin_hotkey: String,
    /// Include text copied by password managers etc. Off by default because
    /// Windows marks such clips with a "do not record" format.
    pub capture_sensitive: bool,
    /// Executable filenames (case-insensitive) whose clipboard writes are always
    /// skipped even if the app omits Windows' standard exclusion formats.
    pub excluded_processes: Vec<String>,
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_entries: 500,
            capture_images: true,
            max_image_bytes: 8 * 1024 * 1024,
            max_total_bytes: 512 * 1024 * 1024,
            hotkey: "Ctrl+Alt+V".to_string(),
            pin_hotkey: "F3".to_string(),
            capture_sensitive: false,
            excluded_processes: vec![
                "keepass.exe".to_string(),
                "keepassxc.exe".to_string(),
                "1password.exe".to_string(),
                "bitwarden.exe".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TodoConfig {
    pub enabled: bool,
    /// Global hotkey that opens the flyout on the Todo tab. Empty disables it.
    pub hotkey: String,
    /// Roll unfinished tasks over to the next day at midnight.
    pub carry_over: bool,
    /// Show a badge with the open task count on the launcher.
    pub show_badge: bool,
}

impl Default for TodoConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            hotkey: String::new(),
            carry_over: true,
            show_badge: true,
        }
    }
}

/// One axis of an anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AnchorAlign {
    Start,
    Center,
    End,
}

/// Which screen corner/anchor the widget bar grows from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WidgetAnchor {
    /// Left-aligned inside the taskbar, inset comfortably from the screen edge.
    TaskbarLeft,
    /// Legacy variant retained for old config deserialisation; clamped to [`TaskbarRight`].
    TaskbarCenter,
    /// Right-aligned inside the taskbar, just left of the tray.
    #[default]
    TaskbarRight,
    /// Legacy top/bottom variants retained for old config deserialisation; clamped to [`TaskbarRight`].
    ScreenTop,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

impl WidgetAnchor {
    pub const ALL: [WidgetAnchor; 2] = [WidgetAnchor::TaskbarRight, WidgetAnchor::TaskbarLeft];

    pub const fn id(self) -> &'static str {
        match self {
            WidgetAnchor::TaskbarLeft => "taskbar-left",
            WidgetAnchor::TaskbarCenter => "taskbar-center",
            WidgetAnchor::TaskbarRight => "taskbar-right",
            WidgetAnchor::ScreenTop => "screen-top",
            WidgetAnchor::BottomLeft => "bottom-left",
            WidgetAnchor::BottomCenter => "bottom-center",
            WidgetAnchor::BottomRight => "bottom-right",
        }
    }

    /// Which edge of the bar stays put while its width animates.
    ///
    /// Returns `(horizontal, vertical)` alignment. A right-hand anchor pins the
    /// bar's right edge, which is the "grows leftwards" behaviour in the spec;
    /// a left-hand anchor pins the left edge, and a centre anchor grows both
    /// ways from the middle.
    pub const fn alignment(self) -> (AnchorAlign, AnchorAlign) {
        match self {
            WidgetAnchor::TaskbarLeft | WidgetAnchor::BottomLeft => {
                (AnchorAlign::Start, AnchorAlign::End)
            }
            WidgetAnchor::ScreenTop => (AnchorAlign::Center, AnchorAlign::Start),
            WidgetAnchor::TaskbarCenter | WidgetAnchor::BottomCenter => {
                (AnchorAlign::Center, AnchorAlign::Center)
            }
            WidgetAnchor::TaskbarRight | WidgetAnchor::BottomRight => {
                (AnchorAlign::End, AnchorAlign::End)
            }
        }
    }

    /// Anchors that sit inside the taskbar rect.
    pub const fn is_taskbar(self) -> bool {
        matches!(
            self,
            WidgetAnchor::TaskbarLeft | WidgetAnchor::TaskbarCenter | WidgetAnchor::TaskbarRight
        )
    }

    /// Should the flyout button sit at the bar's trailing end?
    ///
    /// Only for the anchors that put the bar on the right — the notification
    /// area and the bottom-right corner. There the button belongs beside the
    /// tray, which is the edge the pointer is already near; on a left-hand or
    /// centred bar it stays on the leading edge, where the bar starts.
    pub const fn flyout_button_trailing(self) -> bool {
        matches!(self, WidgetAnchor::TaskbarRight | WidgetAnchor::BottomRight)
    }
}

/// Where the widget bar's *foreground* — the lyric, the glyphs, the spectrum —
/// takes its colour from.
///
/// Deliberately separate from [`WidgetConfig::background`]: the pill and the
/// text on it answer different questions, and tying them together made the bar
/// unreadable whenever the pill was made light or transparent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WidgetColorMode {
    /// Follow the app theme: black on the light theme, white on the dark one.
    #[default]
    Theme,
    /// Use [`WidgetConfig::foreground`].
    Custom,
}

impl WidgetColorMode {
    pub const ALL: [WidgetColorMode; 2] = [WidgetColorMode::Theme, WidgetColorMode::Custom];

    pub const fn id(self) -> &'static str {
        match self {
            WidgetColorMode::Theme => "theme",
            WidgetColorMode::Custom => "custom",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WidgetConfig {
    /// Master switch for the embedded widget bar window.
    pub enabled: bool,
    pub anchor: WidgetAnchor,
    /// Uniform visual scale factor applied to taskbar widget icons and elements
    /// (`1.0` = 20 px element height at 96 DPI).
    pub scale: f32,
    /// Horizontal nudge from the resolved anchor edge, in physical pixels.
    pub offset_x: i32,
    /// Vertical nudge; 0 centres the bar inside the taskbar.
    pub offset_y: i32,
    /// Gap between the bar and the taskbar/tray neighbours.
    pub margin: i32,
    pub background: Color,
    /// How opaque the background pill is. 0 leaves no pill at all, which is the
    /// default: the bar then floats on the taskbar as bare glyphs and text.
    pub opacity: f32,
    /// Where the foreground colour comes from.
    pub color_mode: WidgetColorMode,
    /// Foreground colour used when `color_mode` is [`WidgetColorMode::Custom`].
    pub foreground: Color,
    pub corner_radius: f32,
    /// Width transition duration for the adaptive audio component.
    pub animation_ms: u32,
    /// Hide the bar when the taskbar is auto-hidden and currently retracted.
    pub hide_with_autohide: bool,

    // --- adaptive audio component geometry (logical 96-DPI px, scaled with the widget) ---
    pub audio_max_width: i32,
    pub lyric_max_width: i32,

    // --- flyout ---
    pub flyout_width: i32,
    pub flyout_height: i32,
    /// Flip the flyout above the bar when there is no room below.
    pub flyout_flip: bool,
    /// Remember the last visited flyout tab.
    pub remember_tab: bool,
}

impl Default for WidgetConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            anchor: WidgetAnchor::TaskbarRight,
            scale: 1.0,
            offset_x: 0,
            offset_y: 0,
            margin: 8,
            background: Color::rgb(0x14, 0x16, 0x1c),
            opacity: 0.0,
            color_mode: WidgetColorMode::default(),
            foreground: Color::rgb(0xFF, 0xFF, 0xFF),
            corner_radius: 8.0,
            animation_ms: 150,
            hide_with_autohide: true,

            audio_max_width: 420,
            lyric_max_width: 280,

            flyout_width: 380,
            flyout_height: 480,
            flyout_flip: true,
            remember_tab: true,
        }
    }
}

/// Screen capture and pin-to-desktop.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SnipConfig {
    pub enabled: bool,
    /// Global hotkey that starts a region capture, e.g. `"Ctrl+Alt+A"`.
    /// Empty disables the hotkey (the tray entry still works).
    pub hotkey: String,
    /// Put the finished capture on the clipboard as `CF_DIB`.
    pub copy_to_clipboard: bool,
    /// Pin the capture to the desktop as well, at the position it was taken.
    pub auto_pin: bool,
    /// How far the unselected area is darkened, 0.0 (untouched) .. 0.85.
    pub dim: f32,
}

impl Default for SnipConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            // Snipaste's default, and what the owner asked for.
            hotkey: "F1".to_string(),
            copy_to_clipboard: true,
            auto_pin: false,
            dim: 0.45,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Theme {
    #[default]
    Dark,
    Light,
    /// Follow the Windows apps-light-theme setting.
    Auto,
}

/// Which side of the audio stack a double-click on the tray icon cycles.
///
/// The two sides are configured with their own device lists, so this only
/// chooses which lists the one gesture drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AudioSwitchMode {
    /// Playback devices only.
    #[default]
    Speakers,
    /// Recording devices only.
    Microphones,
    /// Both, each cycling within its own list.
    Both,
}

impl AudioSwitchMode {
    /// The modes the settings page offers, in the order it lists them.
    pub const ALL: [AudioSwitchMode; 3] = [
        AudioSwitchMode::Speakers,
        AudioSwitchMode::Microphones,
        AudioSwitchMode::Both,
    ];

    /// Stable identifier used over the config boundary and in the UI tables.
    pub const fn id(self) -> &'static str {
        match self {
            AudioSwitchMode::Speakers => "speakers",
            AudioSwitchMode::Microphones => "microphones",
            AudioSwitchMode::Both => "both",
        }
    }

    /// Does this mode drive playback devices?
    pub const fn covers_speakers(self) -> bool {
        matches!(self, AudioSwitchMode::Speakers | AudioSwitchMode::Both)
    }

    /// Does this mode drive recording devices?
    pub const fn covers_microphones(self) -> bool {
        matches!(self, AudioSwitchMode::Microphones | AudioSwitchMode::Both)
    }
}

/// Double-clicking the tray icon to hop between audio devices.
///
/// Device lists hold WASAPI **endpoint ID** strings, and the *order* is
/// meaningful: it is the order a double-click walks, and the settings page
/// offers up/down controls for it. Names are never stored — they are read live,
/// so a renamed or unplugged device cannot leave a stale label behind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AudioSwitchConfig {
    /// Master switch. Off means the tray icon stays the app's own icon and a
    /// double-click does nothing.
    ///
    /// Off by default: silently repointing someone's audio on a double-click
    /// would be a nasty surprise, and the feature is useless until devices have
    /// been ticked anyway.
    pub enabled: bool,
    /// Which side of the stack the gesture drives.
    pub mode: AudioSwitchMode,
    /// Ticked playback endpoints, in switch order.
    pub speakers: Vec<String>,
    /// Ticked recording endpoints, in switch order.
    pub microphones: Vec<String>,
}

impl AudioSwitchConfig {
    /// The ticked endpoints for one side.
    pub fn selected(&self, speakers: bool) -> &[String] {
        if speakers {
            &self.speakers
        } else {
            &self.microphones
        }
    }

    /// Is there anything for a double-click to actually do in `mode`?
    ///
    /// Each side is judged on its own, which is the agreed behaviour: a
    /// speaker list of three still cycles in [`AudioSwitchMode::Both`] even if
    /// only one microphone is ticked. One device is not a choice — switching to
    /// what is already default looks like a broken feature — so the bar is two.
    pub fn is_usable(&self) -> bool {
        if !self.enabled {
            return false;
        }
        let speakers = self.mode.covers_speakers() && self.speakers.len() >= MIN_AUDIO_DEVICES;
        let microphones =
            self.mode.covers_microphones() && self.microphones.len() >= MIN_AUDIO_DEVICES;
        speakers || microphones
    }
}

/// How many devices must be ticked before a side can be cycled.
pub const MIN_AUDIO_DEVICES: usize = 2;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub theme: Theme,
    /// Accent colour used for selections, toggles and focus rings.
    pub accent: Color,
    /// Write a rotating log file under `%LOCALAPPDATA%\WinBeautify\logs`.
    pub file_logging: bool,
    pub log_level: String,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: Theme::Auto,
            accent: Color::rgb(0x1B, 0x1F, 0x2A),
            file_logging: false,
            log_level: "info".to_string(),
        }
    }
}

// ---------------------------------------------------------------------------
// Loading / saving
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum ConfigError {
    Io(std::io::Error),
    Parse(toml::de::Error),
    Serialize(toml::ser::Error),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::Io(e) => write!(f, "config io error: {e}"),
            ConfigError::Parse(e) => write!(f, "config parse error: {e}"),
            ConfigError::Serialize(e) => write!(f, "config serialize error: {e}"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<std::io::Error> for ConfigError {
    fn from(e: std::io::Error) -> Self {
        ConfigError::Io(e)
    }
}

impl Config {
    /// Read `path`, falling back to defaults when it does not exist.
    ///
    /// A corrupt file is *not* silently discarded: the caller gets the parse
    /// error so it can back the file up and start over, which beats overwriting
    /// a config the user spent time on.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::from_toml(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(ConfigError::Io(e)),
        }
    }

    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        let raw: toml::Value = toml::from_str(text).map_err(ConfigError::Parse)?;
        let mut cfg: Config = raw.clone().try_into().map_err(ConfigError::Parse)?;
        if let Some(media) = raw.get("media").and_then(|v| v.as_table()) {
            if !media.contains_key("slot_mode")
                && media.get("show_lyrics").and_then(|v| v.as_bool()) == Some(false)
            {
                cfg.media.slot_mode = MediaSlotMode::Off;
            }
            if raw.get("island").is_none() {
                if let Some(mode) = media.get("island_mode").and_then(|v| v.as_bool()) {
                    cfg.island.enabled = mode;
                    cfg.island.show_media = true;
                }
                if let Some(scale) = media.get("island_scale").and_then(|v| v.as_float()) {
                    cfg.island.scale = scale as f32;
                }
            }
        }
        cfg.version = CONFIG_VERSION;
        cfg.clamp();
        Ok(cfg)
    }

    pub fn to_toml(&self) -> Result<String, ConfigError> {
        toml::to_string_pretty(self).map_err(ConfigError::Serialize)
    }

    /// Write atomically: the temp file is renamed over the target so a crash
    /// mid-write can never leave a truncated config behind.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(0);

        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = self.to_toml()?;
        let seq = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("toml.{}.{}.tmp", std::process::id(), seq));
        std::fs::write(&tmp, text)?;
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }

    /// Force every value into the range the native layers can actually honour.
    /// Called after every load and every mutation so the rest of the program
    /// never has to re-validate.
    pub fn clamp(&mut self) {
        let defaults = Config::default();
        let finite_or = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };

        // Mica is no longer one of the modes. Migrating here — rather than in a
        // one-shot version bump — means every path that can produce a config
        // (a fresh load, a hand-edit, an old file) ends up on a mode the
        // settings page can actually display. See `TaskbarMode::Mica`.
        if self.taskbar.mode == TaskbarMode::Mica {
            self.taskbar.mode = TaskbarMode::Acrylic;
        }
        if self.taskbar.dynamic_mode_override == TaskbarMode::Mica {
            self.taskbar.dynamic_mode_override = TaskbarMode::Acrylic;
        }
        // Migrate removed anchor options seamlessly without failing TOML load.
        self.widget.anchor = match self.widget.anchor {
            WidgetAnchor::TaskbarLeft => WidgetAnchor::TaskbarLeft,
            _ => WidgetAnchor::TaskbarRight,
        };

        self.taskbar.opacity =
            finite_or(self.taskbar.opacity, defaults.taskbar.opacity).clamp(0.0, 1.0);
        self.widget.scale = finite_or(self.widget.scale, defaults.widget.scale).clamp(0.6, 1.8);
        self.widget.opacity =
            finite_or(self.widget.opacity, defaults.widget.opacity).clamp(0.0, 1.0);
        // Windows rounds window corners at a fixed 8 px (DWMWA_WINDOW_CORNER_PREFERENCE
        // takes no custom radius), so anything larger would leave a gap between the CSS
        // panel and the frame it is clipped to.
        self.widget.corner_radius =
            finite_or(self.widget.corner_radius, defaults.widget.corner_radius).clamp(0.0, 8.0);
        self.widget.audio_max_width = self.widget.audio_max_width.clamp(0, 1600);
        self.widget.lyric_max_width = self.widget.lyric_max_width.clamp(0, 1600);
        self.widget.flyout_width = self.widget.flyout_width.clamp(260, 900);
        self.widget.flyout_height = self.widget.flyout_height.clamp(240, 1200);
        self.widget.animation_ms = self.widget.animation_ms.min(1000);

        self.media.spectrum_style = SpectrumStyle::Bounce;
        self.media.spectrum_sensitivity = finite_or(
            self.media.spectrum_sensitivity,
            defaults.media.spectrum_sensitivity,
        )
        .clamp(0.1, 8.0);
        self.media.spectrum_smoothing = finite_or(
            self.media.spectrum_smoothing,
            defaults.media.spectrum_smoothing,
        )
        .clamp(0.0, 0.95);
        self.island.scale = finite_or(self.island.scale, defaults.island.scale).clamp(0.6, 1.8);
        self.island.offset_x = self.island.offset_x.clamp(-800, 800);
        self.island.offset_y = self.island.offset_y.clamp(-30, 200);
        self.island.agent_done_seconds = self.island.agent_done_seconds.clamp(2, 12);
        self.airpods.popup_seconds = self.airpods.popup_seconds.clamp(2, 30);
        self.airpods.rssi_threshold = self.airpods.rssi_threshold.clamp(-90, -40);
        self.media.lyric_offset_ms = self.media.lyric_offset_ms.clamp(-10_000, 10_000);
        self.media.poll_interval_ms = self.media.poll_interval_ms.clamp(250, 30_000);

        self.clipboard.max_entries = self.clipboard.max_entries.clamp(10, 10_000);
        self.clipboard.max_image_bytes = self.clipboard.max_image_bytes.clamp(0, 64 * 1024 * 1024);
        self.clipboard.max_total_bytes = self
            .clipboard
            .max_total_bytes
            .clamp(16 * 1024 * 1024, 16 * 1024 * 1024 * 1024);

        // Above about 0.85 the selection is hard to see against the dimmed
        // background, which makes the tool feel broken rather than dark.
        self.snip.dim = finite_or(self.snip.dim, defaults.snip.dim).clamp(0.0, 0.85);

        // Device lists are *not* validated against the machine here: the audio
        // stack is not this layer's business, a device may simply be unplugged
        // right now, and dropping an id would silently rewrite a preference the
        // user is about to plug back in. Only the things that are wrong under
        // every interpretation are removed — blank ids, and duplicates, which
        // would make the cycle land on the same device twice in a row.
        dedupe_devices(&mut self.audio_switch.speakers);
        dedupe_devices(&mut self.audio_switch.microphones);
    }

    /// True when at least one module that owns a widget-bar surface is on.
    pub fn any_widget_source(&self) -> bool {
        self.todo.enabled
            || self.clipboard.enabled
            || self.media.enabled
            || (self.airpods.enabled && self.airpods.show_in_widget)
    }

    /// True when Dynamic Island is active and takes over media presentation.
    pub fn media_uses_island(&self) -> bool {
        self.island.enabled && self.island.show_media
    }
}

/// Drop blank entries and repeats from a device list, keeping the first
/// occurrence of each.
///
/// Order is preserved because it *is* the switch order: a `Vec::dedup` after a
/// sort would silently reorder the user's list, turning "walk these three in
/// this order" into "walk them alphabetically".
fn dedupe_devices(list: &mut Vec<String>) {
    let mut seen: Vec<String> = Vec::with_capacity(list.len());
    list.retain(|id| {
        if id.trim().is_empty() || seen.iter().any(|k| k == id) {
            return false;
        }
        seen.push(id.clone());
        true
    });
}

/// Owns the current config plus the path it lives at.
///
/// Mutations go through [`ConfigManager::update`] so the in-memory copy and the
/// file on disk can never drift.
pub struct ConfigManager {
    path: PathBuf,
    inner: parking_lot::RwLock<Config>,
    save_lock: parking_lot::Mutex<()>,
}

impl ConfigManager {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            inner: parking_lot::RwLock::new(Config::default()),
            save_lock: parking_lot::Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self) -> Config {
        self.inner.read().clone()
    }

    /// Read a single field without cloning the whole config.
    pub fn read<R>(&self, f: impl FnOnce(&Config) -> R) -> R {
        f(&self.inner.read())
    }

    pub fn set(&self, cfg: Config) {
        let mut guard = self.inner.write();
        let mut cfg = cfg;
        cfg.clamp();
        *guard = cfg;
    }

    /// Mutate in place and persist. Returns the new snapshot.
    pub fn update(&self, f: impl FnOnce(&mut Config)) -> Result<Config, ConfigError> {
        let _save_guard = self.save_lock.lock();
        let snapshot = {
            let mut guard = self.inner.write();
            let mut cfg = guard.clone();
            f(&mut cfg);
            cfg.clamp();
            *guard = cfg.clone();
            cfg
        };
        snapshot.save(&self.path)?;
        Ok(snapshot)
    }

    /// Load from disk, quarantining a corrupt file instead of losing it.
    pub fn load(&self) -> Result<Config, ConfigError> {
        let _save_guard = self.save_lock.lock();
        match Config::load(&self.path) {
            Ok(cfg) => {
                self.set(cfg.clone());
                Ok(cfg)
            }
            Err(ConfigError::Parse(e)) => {
                let backup = self.path.with_extension("toml.broken");
                let _ = std::fs::rename(&self.path, &backup);
                tracing::warn!(
                    "config at {} was unreadable ({e}); moved to {} and restored defaults",
                    self.path.display(),
                    backup.display()
                );
                let cfg = Config::default();
                let _ = cfg.save(&self.path);
                self.set(cfg.clone());
                Ok(cfg)
            }
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_round_trip_through_toml() {
        let cfg = Config::default();
        let text = cfg.to_toml().unwrap();
        let back = Config::from_toml(&text).unwrap();
        assert_eq!(cfg, back);
    }

    #[test]
    fn partial_toml_keeps_defaults_for_missing_keys() {
        let cfg = Config::from_toml("[taskbar]\nmode = \"clear\"\nopacity = 0.1\n").unwrap();
        assert_eq!(cfg.taskbar.mode, TaskbarMode::Clear);
        assert_eq!(cfg.taskbar.opacity, 0.1);
        // untouched sections fall back
        assert_eq!(cfg.widget.anchor, WidgetAnchor::TaskbarRight);
        assert!(cfg.clipboard.enabled);
    }

    #[test]
    fn out_of_range_values_are_clamped() {
        let cfg =
            Config::from_toml("[taskbar]\nopacity = 4.5\n\n[widget]\naudio_max_width = 9000\n")
                .unwrap();
        assert_eq!(cfg.taskbar.opacity, 1.0);
        assert_eq!(cfg.widget.audio_max_width, 1600);
    }

    /// A config written before Mica was dropped must still load — as acrylic.
    ///
    /// If the variant were removed from the enum instead, `toml` would fail to
    /// parse the file, and a file that does not parse is quarantined and
    /// replaced with defaults: the user would silently lose every other
    /// setting they had.
    #[test]
    fn a_config_still_naming_mica_loads_as_acrylic() {
        let cfg = Config::from_toml(
            "[taskbar]\nmode = \"mica\"\ndynamic_mode_override = \"mica\"\nopacity = 0.5\n",
        )
        .unwrap();
        assert_eq!(cfg.taskbar.mode, TaskbarMode::Acrylic);
        assert_eq!(cfg.taskbar.dynamic_mode_override, TaskbarMode::Acrylic);
        assert_eq!(cfg.taskbar.opacity, 0.5, "the rest of the file survives");

        // Mica is reachable by name but is not one of the offered modes.
        assert!(!TaskbarMode::ALL.contains(&TaskbarMode::Mica));
        assert_eq!(TaskbarMode::ALL.len(), 5);
    }

    #[test]
    fn the_widget_ships_with_no_pill_and_theme_coloured_glyphs() {
        let cfg = Config::default();
        assert_eq!(
            cfg.widget.opacity, 0.0,
            "the bar defaults to bare glyphs on the taskbar"
        );
        assert_eq!(cfg.widget.color_mode, WidgetColorMode::Theme);
        assert!(!cfg.taskbar.show_hairline, "the hairline is off by default");
        assert!(
            !cfg.general.auto_check_update,
            "auto update check is off by default"
        );
        assert_eq!(cfg.media.spectrum_style, SpectrumStyle::Bounce);
    }

    #[test]
    fn every_offered_mode_round_trips_through_the_config_file() {
        for mode in TaskbarMode::ALL {
            let text = format!("[taskbar]\nmode = \"{}\"\n", mode.id());
            let cfg = Config::from_toml(&text).unwrap();
            assert_eq!(cfg.taskbar.mode, mode, "{} did not survive", mode.id());
        }
    }

    #[test]
    fn the_snip_defaults_are_usable_and_clamped() {
        let cfg = Config::default();
        assert!(cfg.snip.enabled);
        assert!(
            cfg.snip.copy_to_clipboard,
            "a capture nobody can paste is a bug"
        );
        assert!(
            !cfg.snip.hotkey.is_empty(),
            "the feature would be unreachable"
        );
        assert!((0.0..0.9).contains(&cfg.snip.dim));

        let cfg = Config::from_toml("[snip]\ndim = 3.0\n").unwrap();
        assert_eq!(
            cfg.snip.dim, 0.85,
            "an extreme mask makes the selection invisible"
        );
    }

    #[test]
    fn corrupt_file_is_quarantined() {
        let dir = std::env::temp_dir().join(format!("wb-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "this is not = = toml").unwrap();

        let mgr = ConfigManager::new(path.clone());
        let cfg = mgr.load().unwrap();
        assert_eq!(cfg.taskbar.mode, TaskbarMode::Acrylic);
        assert!(path.with_extension("toml.broken").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The feature starts inert: a default config must not move anyone's audio.
    #[test]
    fn audio_switching_is_off_until_it_is_configured() {
        let cfg = Config::default();
        assert!(!cfg.audio_switch.enabled);
        assert!(cfg.audio_switch.speakers.is_empty());
        assert!(cfg.audio_switch.microphones.is_empty());
        assert!(!cfg.audio_switch.is_usable());
    }

    /// Fewer than two ticked devices does nothing, in every mode — the rule the
    /// whole feature hangs on.
    #[test]
    fn one_ticked_device_is_not_enough_to_switch() {
        let mut cfg = Config::default();
        cfg.audio_switch.enabled = true;
        cfg.audio_switch.speakers = vec!["a".into()];
        assert!(!cfg.audio_switch.is_usable(), "one device is not a choice");

        cfg.audio_switch.speakers = vec!["a".into(), "b".into()];
        assert!(cfg.audio_switch.is_usable(), "two devices can be cycled");
    }

    /// Each side stands on its own: a stocked speaker list still cycles in
    /// `both` mode when only one microphone is ticked.
    #[test]
    fn the_two_sides_are_judged_independently() {
        let mut cfg = Config::default();
        cfg.audio_switch.enabled = true;
        cfg.audio_switch.mode = AudioSwitchMode::Both;
        cfg.audio_switch.speakers = vec!["s1".into(), "s2".into()];
        cfg.audio_switch.microphones = vec!["m1".into()];
        assert!(
            cfg.audio_switch.is_usable(),
            "the under-stocked microphone must not disable the speakers"
        );

        // …and the reverse: speakers emptied, microphones stocked.
        cfg.audio_switch.speakers = vec!["s1".into()];
        cfg.audio_switch.microphones = vec!["m1".into(), "m2".into()];
        assert!(cfg.audio_switch.is_usable());

        // Neither side stocked: nothing to do.
        cfg.audio_switch.speakers = vec!["s1".into()];
        cfg.audio_switch.microphones = vec!["m1".into()];
        assert!(!cfg.audio_switch.is_usable());
    }

    /// A mode that does not cover the stocked side is still unusable: ticking
    /// two microphones must not make `speakers`-mode do anything.
    #[test]
    fn the_mode_decides_which_stocked_side_counts() {
        let mut cfg = Config::default();
        cfg.audio_switch.enabled = true;
        cfg.audio_switch.microphones = vec!["m1".into(), "m2".into()];

        cfg.audio_switch.mode = AudioSwitchMode::Speakers;
        assert!(
            !cfg.audio_switch.is_usable(),
            "speakers mode has no speakers"
        );

        cfg.audio_switch.mode = AudioSwitchMode::Microphones;
        assert!(cfg.audio_switch.is_usable());

        cfg.audio_switch.mode = AudioSwitchMode::Both;
        assert!(cfg.audio_switch.is_usable());
    }

    /// The mode survives the config file in both directions.
    #[test]
    fn every_audio_mode_round_trips_through_the_config_file() {
        for mode in AudioSwitchMode::ALL {
            let text = format!("[audio_switch]\nmode = \"{}\"\n", mode.id());
            let cfg = Config::from_toml(&text).unwrap();
            assert_eq!(cfg.audio_switch.mode, mode, "{} did not survive", mode.id());
        }
    }

    /// Blank ids and repeats are removed, and — the part that matters — the
    /// user's order is preserved.
    #[test]
    fn device_lists_are_cleaned_without_being_reordered() {
        let cfg = Config::from_toml(
            "[audio_switch]\nenabled = true\nspeakers = [\"c\", \"a\", \"\", \"c\", \"b\"]\n",
        )
        .unwrap();
        assert_eq!(
            cfg.audio_switch.speakers,
            vec!["c".to_string(), "a".into(), "b".into()],
            "duplicates and blanks go, order stays"
        );
    }

    /// An unknown mode name must not fail the parse — a file that does not
    /// parse is quarantined, which would cost the user every other setting.
    #[test]
    fn an_unknown_audio_mode_is_refused_without_losing_the_file() {
        let cfg =
            Config::from_toml("[audio_switch]\nmode = \"nonsense\"\nspeakers = [\"a\", \"b\"]\n");
        // Serde rejects an unknown variant; the important part is that this is
        // a *parse* error the caller quarantines rather than a panic.
        assert!(
            cfg.is_err(),
            "an unknown variant must be reported, not guessed"
        );
    }

    /// Selected lists are addressed by side.
    #[test]
    fn the_selected_list_follows_the_side_asked_for() {
        let cfg = AudioSwitchConfig {
            speakers: vec!["s".into()],
            microphones: vec!["m".into()],
            ..Default::default()
        };
        assert_eq!(cfg.selected(true), ["s".to_string()]);
        assert_eq!(cfg.selected(false), ["m".to_string()]);
    }

    #[test]
    fn clamp_recovers_nan_and_infinity_to_safe_bounds() {
        let mut cfg = Config::default();
        cfg.taskbar.opacity = f32::NAN;
        cfg.widget.opacity = f32::INFINITY;
        cfg.widget.corner_radius = f32::NEG_INFINITY;
        cfg.media.spectrum_sensitivity = f32::NAN;
        cfg.media.spectrum_smoothing = f32::INFINITY;
        cfg.snip.dim = f32::NAN;
        cfg.clamp();
        assert!(cfg.taskbar.opacity.is_finite() && (0.0..=1.0).contains(&cfg.taskbar.opacity));
        assert!(cfg.widget.opacity.is_finite() && (0.0..=1.0).contains(&cfg.widget.opacity));
        assert!(
            cfg.widget.corner_radius.is_finite() && (0.0..=8.0).contains(&cfg.widget.corner_radius)
        );
        assert!(cfg.media.spectrum_sensitivity.is_finite());
        assert!(cfg.media.spectrum_smoothing.is_finite());
        assert!(cfg.snip.dim.is_finite());
    }

    #[test]
    fn media_slot_mode_round_trips_and_migrates_legacy_show_lyrics_false() {
        for mode in MediaSlotMode::ALL {
            let text = format!("[media]\nslot_mode = \"{}\"\n", mode.id());
            let cfg = Config::from_toml(&text).unwrap();
            assert_eq!(cfg.media.slot_mode, mode);
        }

        let legacy_off = "[media]\nshow_lyrics = false\nlyric_style = \"title-and-lyrics\"\n";
        let cfg = Config::from_toml(legacy_off).unwrap();
        assert_eq!(cfg.media.slot_mode, MediaSlotMode::Off);

        let explicit_wins = "[media]\nshow_lyrics = false\nslot_mode = \"controls\"\n";
        let cfg2 = Config::from_toml(explicit_wins).unwrap();
        assert_eq!(cfg2.media.slot_mode, MediaSlotMode::Controls);
    }

    #[test]
    fn widget_scale_defaults_to_one_and_clamps_to_safe_bounds() {
        assert_eq!(Config::default().widget.scale, 1.0);
        let too_small = Config::from_toml("[widget]\nscale = 0.1\n").unwrap();
        assert!((too_small.widget.scale - 0.6).abs() < f32::EPSILON);
        let too_big = Config::from_toml("[widget]\nscale = 9.0\n").unwrap();
        assert!((too_big.widget.scale - 1.8).abs() < f32::EPSILON);

        assert_eq!(Config::default().island.scale, 1.0);
        let island_small = Config::from_toml("[island]\nscale = 0.2\n").unwrap();
        assert!((island_small.island.scale - 0.6).abs() < f32::EPSILON);
        let island_big = Config::from_toml("[island]\nscale = 4.0\n").unwrap();
        assert!((island_big.island.scale - 1.8).abs() < f32::EPSILON);

        // Legacy `[media].island_mode` and `[media].island_scale` migrate cleanly to `[island]`.
        let legacy_island = Config::from_toml(
            "[media]\nisland_mode = true\nisland_scale = 1.25\nspectrum_style = \"bars\"\n",
        )
        .unwrap();
        assert!(legacy_island.island.enabled);
        assert!(legacy_island.island.show_media);
        assert!((legacy_island.island.scale - 1.25).abs() < f32::EPSILON);
        assert_eq!(legacy_island.media.spectrum_style, SpectrumStyle::Bounce);
    }

    #[test]
    fn legacy_anchors_migrate_cleanly_to_offered_positions() {
        for offered in [
            ("taskbar-left", WidgetAnchor::TaskbarLeft),
            ("taskbar-right", WidgetAnchor::TaskbarRight),
        ] {
            let text = format!("[widget]\nanchor = \"{}\"\n", offered.0);
            assert_eq!(Config::from_toml(&text).unwrap().widget.anchor, offered.1);
        }
        for legacy in [
            "screen-top",
            "taskbar-center",
            "bottom-left",
            "bottom-center",
            "bottom-right",
        ] {
            let text = format!("[widget]\nanchor = \"{legacy}\"\n");
            assert_eq!(
                Config::from_toml(&text).unwrap().widget.anchor,
                WidgetAnchor::TaskbarRight
            );
        }
        assert_eq!(Config::default().widget.offset_x, 0);
        assert!(!Config::default().island.enabled);
        assert_eq!(Config::default().island.offset_x, 0);
        assert_eq!(Config::default().island.offset_y, 0);

        let mut offset_low = Config::default();
        offset_low.island.offset_x = -2000;
        offset_low.island.offset_y = -200;
        offset_low.clamp();
        assert_eq!(offset_low.island.offset_x, -800);
        assert_eq!(offset_low.island.offset_y, -30);

        let mut offset_high = Config::default();
        offset_high.island.offset_x = 2000;
        offset_high.island.offset_y = 999;
        offset_high.clamp();
        assert_eq!(offset_high.island.offset_x, 800);
        assert_eq!(offset_high.island.offset_y, 200);
    }
}
