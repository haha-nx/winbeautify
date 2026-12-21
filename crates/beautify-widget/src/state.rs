//! What the widget bar is currently showing.
//!
//! A snapshot of everything the renderer and the hit-tester read. The pump
//! thread owns one and the event bus writes into it, so it is kept behind a
//! lock and cloned only for the fields that are cheap to clone.

use beautify_core::config::{Config, MediaSlotMode};
use beautify_core::model::{
    AgentSnapshot, AgentSource, AgentTask, AgentWorkState, AirPodsSnapshot, Lyrics, MediaSnapshot,
    SpectrumFrame,
};
use std::sync::Arc;

use crate::layout::{Content, Hit, Limits, Metrics};

/// Independent capsule slots rendered left-to-right on the Dynamic Island.
/// New slots always append strictly to the far right of already-visible slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IslandSlotKind {
    Media,
    Agents,
    Headset,
    Notice,
}

/// Reconcile the ordered Dynamic Island slot queue:
/// 1. Drop inactive kinds while strictly preserving the relative order of surviving slots.
/// 2. Append newly active kinds strictly to the back (far right), never inserting left/middle.
pub fn reconcile_island_order(
    current: &[IslandSlotKind],
    active: &[IslandSlotKind],
) -> Vec<IslandSlotKind> {
    let mut next: Vec<IslandSlotKind> = current
        .iter()
        .copied()
        .filter(|kind| active.contains(kind))
        .collect();
    for &kind in active {
        if !next.contains(&kind) {
            next.push(kind);
        }
    }
    next
}

/// Short, readable Bluetooth headset label for Dynamic Island pills (strips `" - Find My"`).
pub(crate) fn headset_short_name(airpods: &AirPodsSnapshot) -> &str {
    if airpods.model.is_apple_audio() {
        return airpods.model.short_name();
    }
    let name = airpods.display_name();
    name.strip_suffix(" - Find My")
        .or_else(|| name.strip_suffix(" - 查找"))
        .unwrap_or(name)
        .trim()
}

/// High-level presentation mode for the Dynamic Island.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IslandPresentation {
    Hidden,
    MediaOnly,
    MediaWithAgentSplit,
    AgentBanner,
    AirPodsBanner,
    MediaWithAirPodsSplit,
    NoticeBanner,
}

/// Visual icon category shown inside Dynamic Island notification capsules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeIconKind {
    Audio,
    AirPods,
    Update,
    Error,
    Info,
}

impl NoticeIconKind {
    pub fn classify(title: &str) -> Self {
        let lower = title.to_ascii_lowercase();
        if title.contains("失败")
            || title.contains("不可用")
            || title.contains("错误")
            || title.contains("出错")
            || title.contains("异常")
        {
            return Self::Error;
        }
        if lower.contains("airpods") || title.contains("耳机") || title.contains("蓝牙") {
            return Self::AirPods;
        }
        if title.contains("音频")
            || title.contains("切换")
            || title.contains("扬声器")
            || title.contains("麦克风")
        {
            return Self::Audio;
        }
        if title.contains("更新") || title.contains("版本") {
            return Self::Update;
        }
        Self::Info
    }
}

/// Default hold duration for transient Dynamic Island notices, matching `beautify-toast`.
pub const NOTICE_DURATION_MS: u64 = 2_500;

/// Transient notification routed into the Dynamic Island instead of the top-left toast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IslandNotice {
    pub seq: u64,
    pub title: String,
    pub detail: String,
    pub icon: NoticeIconKind,
    pub expires_at_ms: u64,
    /// Remaining lifetime captured while hovered or expanded so the notice never disappears
    /// out from under the user's cursor.
    pub paused_remaining_ms: Option<u64>,
}

impl IslandNotice {
    pub fn is_active_at(&self, now_ms: u64) -> bool {
        self.paused_remaining_ms.is_some() || now_ms < self.expires_at_ms
    }

    pub fn is_paused(&self) -> bool {
        self.paused_remaining_ms.is_some()
    }

    pub fn detail_lines(&self) -> Vec<&str> {
        self.detail
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect()
    }
}

/// Collapsed Dynamic Island chip representing one `(AI tool, work state)` group.
#[derive(Debug, Clone)]
pub struct AgentChip<'a> {
    pub task: &'a AgentTask,
    pub label: String,
    pub count: usize,
}

/// Everything the widget draws from.
#[derive(Clone)]
pub struct WidgetState {
    pub config: Arc<Config>,
    pub media: Arc<MediaSnapshot>,
    pub lyrics: Arc<Lyrics>,
    pub lyric_index: Option<usize>,
    pub spectrum: Arc<SpectrumFrame>,
    /// Tracked AI coding agent sessions displayed in Dynamic Island.
    pub agents: Arc<AgentSnapshot>,
    /// Paired or nearby AirPods telemetry & control state.
    pub airpods: Arc<AirPodsSnapshot>,
    /// Monotonic counter bumped when user clicks AirPods taskbar pill to open Island card.
    pub airpods_expand_seq: u64,
    /// Monotonic counter bumped when AirPods quick card is dismissed.
    pub airpods_dismiss_seq: u64,
    /// Transient notification routed to Dynamic Island when `island.enabled` is true.
    pub notice: Option<IslandNotice>,
    /// Monotonic counter bumped for every newly posted notice.
    pub notice_seq: u64,
    /// Open task count, for the launcher badge.
    pub open_tasks: i64,
    pub hover: Option<Hit>,
    pub flyout_open: bool,
    /// Show a translucent foreground-coloured rounded box across the full
    /// `lyric_max_width` slot while dragging that slider in Settings.
    pub lyric_width_preview: bool,
}

impl WidgetState {
    pub fn new(config: Config) -> Self {
        Self {
            config: Arc::new(config),
            media: Arc::new(MediaSnapshot::default()),
            lyrics: Arc::new(Lyrics::default()),
            lyric_index: None,
            spectrum: Arc::new(SpectrumFrame::default()),
            agents: Arc::new(AgentSnapshot::default()),
            airpods: Arc::new(AirPodsSnapshot::default()),
            airpods_expand_seq: 0,
            airpods_dismiss_seq: 0,
            notice: None,
            notice_seq: 0,
            open_tasks: 0,
            hover: None,
            flyout_open: false,
            lyric_width_preview: false,
        }
    }

    pub fn limits(&self, metrics: &Metrics) -> Limits {
        Limits::scaled(&self.config, metrics)
    }

    /// True when the AirPods compact status badge should appear on the taskbar widget bar.
    pub fn has_airpods_widget(&self) -> bool {
        self.config.widget.enabled
            && self.config.airpods.enabled
            && self.config.airpods.show_in_widget
            && self.airpods.paired
            && (self.airpods.is_active() || self.airpods.connecting)
    }

    /// Individual battery units shown in the taskbar headset strip (if detected),
    /// derived directly from the shared `AirPodsSnapshot::battery_slots()`.
    pub fn airpods_slots(&self) -> [Option<crate::layout::AirPodsSlotKind>; 3] {
        use crate::layout::AirPodsSlotKind;
        use beautify_core::model::BatterySlotKind;
        if !self.has_airpods_widget() {
            return [None; 3];
        }
        let mut out = [None; 3];
        for (idx, kind) in self.airpods.battery_slots().iter().take(3).enumerate() {
            out[idx] = Some(match kind {
                BatterySlotKind::Left => AirPodsSlotKind::Left,
                BatterySlotKind::Right => AirPodsSlotKind::Right,
                BatterySlotKind::Case => AirPodsSlotKind::Case,
                BatterySlotKind::Overall => AirPodsSlotKind::Headset,
            });
        }
        out
    }

    /// True when AirPods/headset has an active popup or connection in progress eligible for Dynamic Island.
    pub fn has_airpods_island(&self, now_ms: u64) -> bool {
        self.config.island.enabled
            && self.config.airpods.enabled
            && self.config.airpods.show_in_island
            && self.airpods.paired
            && (self.airpods.connecting
                || (self.config.airpods.lid_open_popup
                    && self.airpods.is_active()
                    && if self.airpods.popup_until_ms != 0 {
                        now_ms < self.airpods.popup_until_ms
                    } else {
                        self.airpods.lid_open
                    }))
    }

    /// Which parts of the bar are laid out at all.
    pub fn content(&self) -> Content {
        let cfg = &self.config;
        let in_component_mode = !cfg.media_uses_island();
        let show_airpods = self.has_airpods_widget();
        let airpods_slots = self.airpods_slots();
        Content {
            show_launcher: cfg.widget.enabled && (cfg.todo.enabled || cfg.clipboard.enabled),
            audio: cfg.widget.enabled && in_component_mode && self.has_audio(),
            show_airpods,
            airpods_slots,
            show_spectrum: cfg.media.enabled && cfg.media.show_spectrum,
            show_lyrics: cfg.media.enabled && cfg.media.slot_mode == MediaSlotMode::Lyrics,
            show_controls: cfg.media.enabled && cfg.media.slot_mode == MediaSlotMode::Controls,
            show_badge: cfg.todo.enabled && cfg.todo.show_badge && self.open_tasks > 0,
            launcher_trailing: cfg.widget.anchor.flyout_button_trailing(),
        }
    }

    pub fn has_audio(&self) -> bool {
        self.config.media.enabled
            && !self.config.media_uses_island()
            && (self.media.has_session
                || (self.lyric_width_preview
                    && self.config.media.slot_mode == MediaSlotMode::Lyrics))
    }

    /// The lyric line to show, or `None` when there is nothing timed yet.
    pub fn current_lyric(&self) -> Option<&str> {
        if !self.content().show_lyrics {
            return None;
        }
        let index = self.lyric_index?;
        let line = self.lyrics.lines.get(index)?;
        (!line.text.trim().is_empty()).then_some(line.text.as_str())
    }

    /// `歌曲名 - 歌手`, shown while a track has no timed lyric yet.
    pub fn track_line(&self) -> Option<String> {
        if !self.media.has_session {
            return None;
        }
        let title = self.media.title.trim();
        let artist = self.media.artist.trim();
        let line = match (title.is_empty(), artist.is_empty()) {
            (false, false) => format!("{title} - {artist}"),
            (false, true) => title.to_string(),
            (true, false) => artist.to_string(),
            (true, true) => return None,
        };
        Some(line)
    }

    /// Single-line text displayed in the collapsed Dynamic Island pill: timed
    /// lyric if active, otherwise `歌曲名 - 歌手` fallback.
    pub fn island_pill_line(&self) -> Option<String> {
        if !self.media.has_session {
            return None;
        }
        if let Some(index) = self.lyric_index {
            if let Some(line) = self.lyrics.lines.get(index) {
                let trimmed = line.text.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
        self.track_line()
    }

    /// The single line the bar draws, paired with whether it is the dimmed
    /// track fallback rather than a timed lyric.
    pub fn display_lines(&self) -> Vec<(String, bool)> {
        if !self.content().show_lyrics {
            return Vec::new();
        }
        if let Some(lyric) = self.current_lyric() {
            return vec![(lyric.to_string(), false)];
        }
        self.track_line()
            .map(|t| vec![(t, true)])
            .unwrap_or_default()
    }

    pub fn is_playing(&self) -> bool {
        self.media.status == beautify_core::model::PlaybackStatus::Playing
    }

    /// Whether the Dynamic Island currently has an active media session or lyric-width preview.
    pub fn island_has_media(&self) -> bool {
        self.config.media_uses_island()
            && self.config.media.enabled
            && (self.media.has_session || self.lyric_width_preview)
    }

    /// Whether the Dynamic Island currently has at least one visible agent task.
    pub fn island_has_agents(&self) -> bool {
        self.config.island.enabled
            && self.config.island.agent_enabled
            && !self.agents.tasks.is_empty()
    }

    /// True when Dynamic Island is surfacing an AirPods lid-open connection popup.
    pub fn has_airpods_card_at(&self, now_ms: u64) -> bool {
        self.has_airpods_island(now_ms)
    }

    pub fn has_airpods_card(&self) -> bool {
        self.has_airpods_card_at(beautify_core::now_millis().max(0) as u64)
    }

    /// Active transient notification eligible for Dynamic Island display at `now_ms`.
    pub fn active_notice_at(&self, now_ms: u64) -> Option<&IslandNotice> {
        if !self.config.island.enabled {
            return None;
        }
        self.notice.as_ref().filter(|n| n.is_active_at(now_ms))
    }

    pub fn active_notice(&self) -> Option<&IslandNotice> {
        self.active_notice_at(beautify_core::now_millis().max(0) as u64)
    }

    pub fn has_notice_at(&self, now_ms: u64) -> bool {
        self.active_notice_at(now_ms).is_some()
    }

    pub fn has_notice(&self) -> bool {
        self.active_notice().is_some()
    }

    /// True when a notice should take over the right-side detached split capsule alongside
    /// an active media / agent / AirPods main island.
    pub fn has_notice_split_at(&self, now_ms: u64) -> bool {
        self.has_notice_at(now_ms)
            && !matches!(
                self.island_presentation_at(now_ms),
                IslandPresentation::Hidden | IslandPresentation::NoticeBanner
            )
    }

    pub fn has_notice_split(&self) -> bool {
        self.has_notice_split_at(beautify_core::now_millis().max(0) as u64)
    }

    /// Presentation mode for the Dynamic Island coordinating music, AI agent alerts, AirPods,
    /// and transient notices.
    pub fn island_presentation(&self) -> IslandPresentation {
        self.island_presentation_at(beautify_core::now_millis().max(0) as u64)
    }

    pub fn island_presentation_at(&self, now_ms: u64) -> IslandPresentation {
        if !self.config.island.enabled {
            return IslandPresentation::Hidden;
        }
        let media = self.island_has_media();
        let agent = self.island_has_agents();
        let airpods = self.has_airpods_island(now_ms);
        let notice = self.has_notice_at(now_ms);
        match (media, agent, airpods, notice) {
            (false, false, false, false) => IslandPresentation::Hidden,
            (false, false, false, true) => IslandPresentation::NoticeBanner,
            (true, true, _, _) => IslandPresentation::MediaWithAgentSplit,
            (true, false, true, _) => IslandPresentation::MediaWithAirPodsSplit,
            (true, false, false, _) => IslandPresentation::MediaOnly,
            (false, true, false, _) => IslandPresentation::AgentBanner,
            (false, _, true, _) => IslandPresentation::AirPodsBanner,
        }
    }

    /// Active island kinds in deterministic cold-start tie-break order (`Media, Agents, Headset, Notice`).
    pub fn active_island_kinds_at(&self, now_ms: u64) -> Vec<IslandSlotKind> {
        if !self.config.island.enabled {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(4);
        if self.island_has_media() {
            out.push(IslandSlotKind::Media);
        }
        if self.island_has_agents() {
            out.push(IslandSlotKind::Agents);
        }
        if self.has_airpods_island(now_ms) {
            out.push(IslandSlotKind::Headset);
        }
        if self.has_notice_at(now_ms) {
            out.push(IslandSlotKind::Notice);
        }
        out
    }

    /// Concise `名称 · 状态` text for compact Bluetooth headset islands (no battery percentage).
    pub fn island_headset_pill_text(&self) -> Option<String> {
        if !self.airpods.is_active() {
            return None;
        }
        let status = if self.airpods.connecting {
            "连接中"
        } else if self.airpods.connected {
            "已连接"
        } else if self.airpods.paired {
            "待连接"
        } else {
            "附近"
        };
        Some(format!("{} · {status}", headset_short_name(&self.airpods)))
    }

    /// Concise status line for collapsed Agent banner capsules.
    pub fn island_agent_banner_text(&self) -> Option<String> {
        let primary = self.agents.primary()?;
        Some(agent_state_tag(primary.state).to_string())
    }

    /// Concise battery & model text for standalone collapsed headset banner.
    pub fn island_airpods_banner_text(&self) -> Option<String> {
        self.island_headset_pill_text()
    }

    /// Text currently displayed inside the primary Dynamic Island capsule slot.
    pub fn island_collapsed_text(&self) -> Option<String> {
        match self.island_presentation() {
            IslandPresentation::AgentBanner => self.island_agent_banner_text(),
            IslandPresentation::AirPodsBanner => self.island_airpods_banner_text(),
            IslandPresentation::NoticeBanner => self.active_notice().map(|n| n.title.clone()),
            IslandPresentation::MediaOnly
            | IslandPresentation::MediaWithAgentSplit
            | IslandPresentation::MediaWithAirPodsSplit => self.island_pill_line(),
            IslandPresentation::Hidden => None,
        }
    }

    /// Up to 3 visible grouped agent status chips (`[RealIcon] + 状态文字 [+ 数量]`)
    /// for collapsed display. Tasks sharing the same AI tool and work state merge
    /// into one chip with a task count badge; differing states remain separate chips.
    pub fn island_agent_chips(&self) -> Vec<AgentChip<'_>> {
        if !self.island_has_agents() {
            return Vec::new();
        }
        self.island_agent_chips_for(&self.agents)
    }

    /// Group an explicit [`AgentSnapshot`] into collapsed chips (used for live state
    /// and transitional liquid-merge snapshots).
    pub fn island_agent_chips_for<'a>(&self, agents: &'a AgentSnapshot) -> Vec<AgentChip<'a>> {
        let mut groups: Vec<AgentChip<'_>> = Vec::new();
        for task in &agents.tasks {
            let custom_key = (task.source == AgentSource::Custom)
                .then(|| task.label.trim().to_ascii_lowercase());
            if let Some(existing) = groups.iter_mut().find(|g| {
                g.task.source == task.source
                    && g.task.state == task.state
                    && (task.source != AgentSource::Custom
                        || Some(g.task.label.trim().to_ascii_lowercase()) == custom_key)
            }) {
                existing.count += 1;
            } else if groups.len() < 3 {
                groups.push(AgentChip {
                    task,
                    label: agent_state_tag(task.state).to_string(),
                    count: 1,
                });
            }
        }
        groups
    }

    /// Spectrum bands, padded or truncated to the fixed band count.
    pub fn spectrum_bars(&self) -> Vec<f32> {
        let mut bands = self.spectrum.bands.clone();
        bands.resize(crate::layout::SPECTRUM_BARS, 0.0);
        bands.truncate(crate::layout::SPECTRUM_BARS);
        bands
    }
}

/// Compact localized tag for an [`AgentWorkState`].
pub fn agent_state_tag(state: AgentWorkState) -> &'static str {
    state.label()
}

/// Compact status labels used inside Dynamic Island capsules (`[Real Icon] + 状态文字`):
/// always shows concise state text (`运行中`, `已完成`, `失败`, `待确认`, `已停止`)
/// regardless of whether 1 or multiple agents are shown.
pub fn agent_chip_label(task: &AgentTask, _chip_count: usize) -> String {
    agent_state_tag(task.state).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use beautify_core::model::{LyricLine, PlaybackStatus};

    fn with_media() -> WidgetState {
        let mut state = WidgetState::new(Config::default());
        state.media = Arc::new(MediaSnapshot {
            has_session: true,
            title: "夜航西飞".into(),
            artist: "WinBeautify".into(),
            status: PlaybackStatus::Playing,
            ..Default::default()
        });
        state
    }

    #[test]
    fn a_track_without_lyrics_falls_back_to_title_and_artist() {
        let state = with_media();
        assert_eq!(
            state.display_lines(),
            vec![("夜航西飞 - WinBeautify".to_string(), true)],
            "the caller needs to know to dim it"
        );
    }

    #[test]
    fn lyrics_mode_draws_only_single_line_lyric_when_timed() {
        let mut state = with_lyrics();
        state.lyric_index = Some(1);
        assert_eq!(state.display_lines(), vec![("第二句".to_string(), false)]);
    }

    #[test]
    fn controls_and_off_slot_modes_hide_lyrics_even_with_a_timed_line() {
        for mode in [MediaSlotMode::Controls, MediaSlotMode::Off] {
            let mut state = with_lyrics();
            let mut cfg = (*state.config).clone();
            cfg.media.slot_mode = mode;
            state.config = Arc::new(cfg);
            state.lyric_index = Some(0);
            assert!(state.current_lyric().is_none());
            assert!(state.display_lines().is_empty());
            assert_eq!(
                state.content().show_controls,
                mode == MediaSlotMode::Controls
            );
            assert!(!state.content().show_lyrics);
        }
    }

    #[test]
    fn launcher_is_hidden_when_todo_and_clipboard_are_both_disabled() {
        let mut cfg = Config::default();
        cfg.todo.enabled = false;
        cfg.clipboard.enabled = false;
        let state = WidgetState::new(cfg.clone());
        assert!(!state.content().show_launcher);

        cfg.todo.enabled = true;
        assert!(WidgetState::new(cfg.clone()).content().show_launcher);

        cfg.todo.enabled = false;
        cfg.clipboard.enabled = true;
        assert!(WidgetState::new(cfg).content().show_launcher);
    }

    fn with_lyrics() -> WidgetState {
        let mut state = with_media();
        state.lyrics = Arc::new(Lyrics {
            lines: vec![
                LyricLine {
                    time_ms: 0,
                    text: "第一句".into(),
                },
                LyricLine {
                    time_ms: 4000,
                    text: "第二句".into(),
                },
            ],
            source: "local".into(),
        });
        state
    }

    #[test]
    fn an_index_before_the_first_line_falls_back() {
        let mut state = with_lyrics();
        state.lyrics = Arc::new(Lyrics {
            lines: vec![LyricLine {
                time_ms: 5000,
                text: "intro".into(),
            }],
            source: String::new(),
        });
        state.lyric_index = None;
        assert_eq!(
            state.display_lines(),
            vec![("夜航西飞 - WinBeautify".to_string(), true)]
        );
    }

    #[test]
    fn slot_mode_off_shows_nothing_even_with_a_timed_line() {
        let mut state = with_lyrics();
        let mut cfg = (*state.config).clone();
        cfg.media.slot_mode = MediaSlotMode::Off;
        state.config = Arc::new(cfg);
        state.lyric_index = Some(0);
        assert!(state.current_lyric().is_none());
        assert!(
            state.display_lines().is_empty(),
            "slot off means no lyric lines at all"
        );
    }

    #[test]
    fn no_session_means_no_audio_component_at_all() {
        let state = WidgetState::new(Config::default());
        assert!(!state.has_audio());
        assert!(!state.content().audio);
        assert!(state.display_lines().is_empty());
    }

    #[test]
    fn the_badge_only_shows_when_there_is_something_to_count() {
        let mut state = WidgetState::new(Config::default());
        assert!(!state.content().show_badge);
        state.open_tasks = 3;
        assert!(state.content().show_badge);
    }

    #[test]
    fn spectrum_is_padded_and_truncated_to_the_requested_bar_count() {
        let mut state = WidgetState::new(Config::default());
        state.spectrum = Arc::new(SpectrumFrame {
            bands: vec![0.1, 0.2, 0.3],
            level: 0.3,
        });
        let bars = state.spectrum_bars();
        assert_eq!(bars.len(), crate::layout::SPECTRUM_BARS);
        assert_eq!(bars[0], 0.1);
        assert_eq!(bars[3], 0.0, "missing bands pad with silence");
    }

    /// The default bar has no pill, so the theme's pill colour must not leak
    /// into it. This is the regression that made a faded-out background
    /// unreadable: the glyph colour used to be derived from the pill.
    #[test]
    fn the_default_bar_has_no_background_to_derive_a_colour_from() {
        let state = WidgetState::new(Config::default());
        assert_eq!(state.config.widget.opacity, 0.0);
        let theme = crate::theme::resolve(&state.config);
        assert_eq!(theme.pill.a, 0.0);
        assert!(
            theme.foreground.a > 0.9,
            "the glyphs are still there: they are the whole bar"
        );
    }

    #[test]
    fn single_and_multi_agent_chips_both_use_only_state_label() {
        use beautify_core::model::{AgentSnapshot, AgentSource};

        let mut cfg = Config::default();
        cfg.island.enabled = true;
        cfg.island.agent_enabled = true;
        let mut state = WidgetState::new(cfg);
        state.agents = Arc::new(AgentSnapshot {
            tasks: vec![AgentTask {
                id: "agy:1".into(),
                source: AgentSource::Antigravity,
                label: "Antigravity".into(),
                title: "winbeautify".into(),
                detail: String::new(),
                state: AgentWorkState::Working,
                updated_at_ms: 1000,
                hwnd_raw: 0,
                pid: 0,
            }],
        });
        assert_eq!(state.island_agent_banner_text().as_deref(), Some("运行中"));
        let chips = state.island_agent_chips();
        assert_eq!(chips.len(), 1);
        assert_eq!(chips[0].label, "运行中");
        assert_eq!(chips[0].count, 1);
    }

    #[test]
    fn same_tool_merges_only_when_work_state_matches() {
        let mut cfg = Config::default();
        cfg.island.enabled = true;
        cfg.island.agent_enabled = true;
        let mut state = WidgetState::new(cfg);
        state.agents = Arc::new(AgentSnapshot {
            tasks: vec![
                AgentTask {
                    id: "agy:1".into(),
                    source: AgentSource::Antigravity,
                    label: "Antigravity".into(),
                    title: "Repo A".into(),
                    detail: String::new(),
                    state: AgentWorkState::Working,
                    updated_at_ms: 2000,
                    hwnd_raw: 0,
                    pid: 0,
                },
                AgentTask {
                    id: "agy:2".into(),
                    source: AgentSource::Antigravity,
                    label: "Antigravity".into(),
                    title: "Repo B".into(),
                    detail: String::new(),
                    state: AgentWorkState::Working,
                    updated_at_ms: 1900,
                    hwnd_raw: 0,
                    pid: 0,
                },
                AgentTask {
                    id: "agy:3".into(),
                    source: AgentSource::Antigravity,
                    label: "Antigravity".into(),
                    title: "Repo C".into(),
                    detail: String::new(),
                    state: AgentWorkState::Completed,
                    updated_at_ms: 1800,
                    hwnd_raw: 0,
                    pid: 0,
                },
            ],
        });

        let chips = state.island_agent_chips();
        assert_eq!(chips.len(), 2);
        assert_eq!(chips[0].task.source, AgentSource::Antigravity);
        assert_eq!(chips[0].label, "运行中");
        assert_eq!(chips[0].count, 2);
        assert_eq!(chips[1].task.source, AgentSource::Antigravity);
        assert_eq!(chips[1].label, "已完成");
        assert_eq!(chips[1].count, 1);
    }

    #[test]
    fn media_island_never_disappears_when_agent_changes_to_non_working_states() {
        use beautify_core::model::{AgentSnapshot, AgentSource};

        let mut cfg = Config::default();
        cfg.media.enabled = true;
        cfg.island.enabled = true;
        cfg.island.show_media = true;
        cfg.island.agent_enabled = true;

        let mut state = with_media();
        state.config = Arc::new(cfg);
        assert_eq!(state.island_presentation(), IslandPresentation::MediaOnly);

        for agent_state in [
            AgentWorkState::Working,
            AgentWorkState::Completed,
            AgentWorkState::Stopped,
            AgentWorkState::WaitingApproval,
            AgentWorkState::Error,
        ] {
            state.agents = Arc::new(AgentSnapshot {
                tasks: vec![AgentTask {
                    id: "agy:1".into(),
                    source: AgentSource::Antigravity,
                    label: "Antigravity".into(),
                    title: "winbeautify".into(),
                    detail: String::new(),
                    state: agent_state,
                    updated_at_ms: 1000,
                    hwnd_raw: 0,
                    pid: 0,
                }],
            });
            assert_eq!(
                state.island_presentation(),
                IslandPresentation::MediaWithAgentSplit,
                "active media must remain visible in split mode across agent state {agent_state:?}"
            );
            assert_eq!(
                state.island_collapsed_text(),
                Some("夜航西飞 - WinBeautify".to_string()),
                "media collapsed text must not be replaced by agent status for {agent_state:?}"
            );
        }

        // Without media, agent alerts still present as standalone AgentBanner.
        state.media = Arc::new(MediaSnapshot::default());
        assert_eq!(state.island_presentation(), IslandPresentation::AgentBanner);
    }

    #[test]
    fn airpods_island_expires_at_popup_deadline_even_while_lid_open_flag_remains_true() {
        use beautify_core::model::{AirPodsModel, AirPodsSnapshot};

        let mut cfg = Config::default();
        cfg.island.enabled = true;
        cfg.island.show_media = true;
        cfg.media.enabled = true;
        cfg.airpods.enabled = true;
        cfg.airpods.show_in_island = true;
        cfg.airpods.lid_open_popup = true;

        let mut state = with_media();
        state.config = Arc::new(cfg);
        state.airpods = Arc::new(AirPodsSnapshot {
            model: AirPodsModel::AirPodsPro3,
            paired: true,
            ble_visible: true,
            lid_open: true,
            popup_seq: 1,
            popup_until_ms: 10_000,
            ..Default::default()
        });

        assert!(state.has_airpods_island(9_999));
        assert!(!state.has_airpods_island(10_000));
        assert_eq!(
            state.island_presentation_at(10_000),
            IslandPresentation::MediaOnly
        );
    }

    #[test]
    fn notice_icon_classification_prioritizes_errors_and_routes_categories() {
        assert_eq!(NoticeIconKind::classify("已切换到"), NoticeIconKind::Audio);
        assert_eq!(
            NoticeIconKind::classify("已切换默认音频输出"),
            NoticeIconKind::Audio
        );
        assert_eq!(
            NoticeIconKind::classify("AirPods 已连接"),
            NoticeIconKind::AirPods
        );
        assert_eq!(
            NoticeIconKind::classify("AirPods 连接失败"),
            NoticeIconKind::Error
        );
        assert_eq!(
            NoticeIconKind::classify("发现新版本"),
            NoticeIconKind::Update
        );
        assert_eq!(
            NoticeIconKind::classify("检查更新失败"),
            NoticeIconKind::Error
        );
        assert_eq!(
            NoticeIconKind::classify("音频切换不可用"),
            NoticeIconKind::Error
        );
        assert_eq!(NoticeIconKind::classify("操作完成"), NoticeIconKind::Info);
    }

    #[test]
    fn notice_shows_solo_or_splits_right_and_honors_island_switch_and_pause() {
        let mut cfg = Config::default();
        cfg.island.enabled = true;
        cfg.island.show_media = true;
        cfg.media.enabled = true;

        let mut state = WidgetState::new(cfg);
        assert_eq!(
            state.island_presentation_at(1_000),
            IslandPresentation::Hidden
        );

        state.notice = Some(IslandNotice {
            seq: 1,
            title: "已切换到".into(),
            detail: "扬声器 (Realtek)".into(),
            icon: NoticeIconKind::Audio,
            expires_at_ms: 3_500,
            paused_remaining_ms: None,
        });
        assert_eq!(
            state.island_presentation_at(1_000),
            IslandPresentation::NoticeBanner
        );
        assert!(!state.has_notice_split_at(1_000));
        assert!(!state.has_notice_at(3_500));
        assert_eq!(
            state.island_presentation_at(3_500),
            IslandPresentation::Hidden
        );

        // Paused notice stays active even past original expires_at_ms.
        state.notice.as_mut().unwrap().paused_remaining_ms = Some(1_200);
        assert!(state.has_notice_at(9_999));

        // When media is active, main island stays MediaOnly and notice takes right split slot.
        state.media = with_media().media;
        assert_eq!(
            state.island_presentation_at(1_000),
            IslandPresentation::MediaOnly
        );
        assert!(state.has_notice_split_at(1_000));

        // Disabling Dynamic Island suppresses island notice (host falls back to toast).
        let mut disabled = (*state.config).clone();
        disabled.island.enabled = false;
        state.config = Arc::new(disabled);
        assert_eq!(
            state.island_presentation_at(1_000),
            IslandPresentation::Hidden
        );
        assert!(!state.has_notice_split_at(1_000));
    }

    #[test]
    fn island_order_always_appends_new_islands_to_far_right() {
        use IslandSlotKind::*;
        assert_eq!(reconcile_island_order(&[], &[Agents]), vec![Agents]);
        assert_eq!(
            reconcile_island_order(&[Agents], &[Agents, Headset]),
            vec![Agents, Headset]
        );
        assert_eq!(
            reconcile_island_order(&[Media, Agents], &[Media, Agents, Headset]),
            vec![Media, Agents, Headset]
        );
        assert_eq!(
            reconcile_island_order(&[Media, Agents], &[Media, Agents, Notice]),
            vec![Media, Agents, Notice]
        );
        assert_eq!(
            reconcile_island_order(&[Agents, Headset], &[Media, Agents, Headset]),
            vec![Agents, Headset, Media]
        );
        assert_eq!(
            reconcile_island_order(&[Media, Agents, Headset], &[Media, Headset]),
            vec![Media, Headset]
        );
    }

    #[test]
    fn taskbar_airpods_slots_match_shared_battery_slots() {
        use crate::layout::AirPodsSlotKind;
        use beautify_core::model::{AirPodsModel, AirPodsPodState, AirPodsSnapshot};
        let pod = |b| AirPodsPodState {
            battery: Some(b),
            charging: false,
        };
        let mut state = WidgetState::new(Config::default());
        assert_eq!(state.airpods_slots(), [None, None, None]);

        state.airpods = Arc::new(AirPodsSnapshot {
            model: AirPodsModel::GenericHeadset,
            connected: true,
            paired: true,
            overall_battery: pod(80),
            ..Default::default()
        });
        assert_eq!(
            state.airpods_slots(),
            [Some(AirPodsSlotKind::Headset), None, None]
        );

        state.airpods = Arc::new(AirPodsSnapshot {
            model: AirPodsModel::AirPodsPro2,
            connected: true,
            paired: true,
            left: pod(90),
            right: pod(85),
            ..Default::default()
        });
        assert_eq!(
            state.airpods_slots(),
            [
                Some(AirPodsSlotKind::Left),
                Some(AirPodsSlotKind::Right),
                None
            ]
        );

        state.airpods = Arc::new(AirPodsSnapshot {
            model: AirPodsModel::AirPodsPro2,
            connected: true,
            paired: true,
            left: pod(90),
            right: pod(85),
            case: pod(60),
            ..Default::default()
        });
        assert_eq!(
            state.airpods_slots(),
            [
                Some(AirPodsSlotKind::Left),
                Some(AirPodsSlotKind::Right),
                Some(AirPodsSlotKind::Case),
            ]
        );
    }

    #[test]
    fn island_headset_pill_text_is_short_and_excludes_battery_percentage() {
        use beautify_core::model::{AirPodsModel, AirPodsPodState, AirPodsSnapshot};
        let mut state = WidgetState::new(Config::default());
        state.airpods = Arc::new(AirPodsSnapshot {
            model: AirPodsModel::AirPodsPro3,
            device_name: "AirPods Pro - Find My".into(),
            connected: true,
            paired: true,
            left: AirPodsPodState {
                battery: Some(60),
                charging: false,
            },
            right: AirPodsPodState {
                battery: Some(70),
                charging: false,
            },
            ..Default::default()
        });
        assert_eq!(
            state.island_headset_pill_text().as_deref(),
            Some("AirPods Pro 3 · 已连接")
        );

        state.airpods = Arc::new(AirPodsSnapshot {
            model: AirPodsModel::GenericHeadset,
            device_name: "Sony WH-1000XM5 - Find My".into(),
            connected: false,
            paired: true,
            ble_visible: true,
            overall_battery: AirPodsPodState {
                battery: Some(85),
                charging: false,
            },
            ..Default::default()
        });
        assert_eq!(
            state.island_headset_pill_text().as_deref(),
            Some("Sony WH-1000XM5 · 待连接")
        );
    }
}
