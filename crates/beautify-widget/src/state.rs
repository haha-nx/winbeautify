//! What the widget bar is currently showing.
//!
//! A snapshot of everything the renderer and the hit-tester read. The pump
//! thread owns one and the event bus writes into it, so it is kept behind a
//! lock and cloned only for the fields that are cheap to clone.

use beautify_core::config::{Config, MediaSlotMode};
use beautify_core::model::{
    AgentSnapshot, AgentSource, AgentTask, AgentWorkState, Lyrics, MediaSnapshot, SpectrumFrame,
};
use std::sync::Arc;

use crate::layout::{Content, Hit, Limits, Metrics};

/// High-level presentation mode for the Dynamic Island.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IslandPresentation {
    Hidden,
    MediaOnly,
    MediaWithAgentSplit,
    AgentBanner,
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
            open_tasks: 0,
            hover: None,
            flyout_open: false,
            lyric_width_preview: false,
        }
    }

    pub fn limits(&self, metrics: &Metrics) -> Limits {
        Limits::scaled(&self.config, metrics)
    }

    /// Which parts of the bar are laid out at all.
    pub fn content(&self) -> Content {
        let cfg = &self.config;
        let in_component_mode = !cfg.media_uses_island();
        Content {
            show_launcher: cfg.widget.enabled && (cfg.todo.enabled || cfg.clipboard.enabled),
            audio: cfg.widget.enabled && in_component_mode && self.has_audio(),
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

    /// Presentation mode for the Dynamic Island coordinating music and AI agent alerts.
    pub fn island_presentation(&self) -> IslandPresentation {
        if !self.config.island.enabled {
            return IslandPresentation::Hidden;
        }
        let media = self.island_has_media();
        let agent = self.island_has_agents();
        match (media, agent) {
            (false, false) => IslandPresentation::Hidden,
            (true, false) => IslandPresentation::MediaOnly,
            (false, true) => IslandPresentation::AgentBanner,
            // Always keep active media visible alongside agent status pills so state
            // changes (`Working` -> `Completed` / `WaitingApproval` / `Stopped` / `Error`)
            // never hide or replace the playing media Dynamic Island.
            (true, true) => IslandPresentation::MediaWithAgentSplit,
        }
    }

    /// Concise status line for collapsed Agent banner capsules.
    pub fn island_agent_banner_text(&self) -> Option<String> {
        let primary = self.agents.primary()?;
        Some(agent_state_tag(primary.state).to_string())
    }

    /// Text currently displayed inside the primary Dynamic Island capsule slot.
    pub fn island_collapsed_text(&self) -> Option<String> {
        match self.island_presentation() {
            IslandPresentation::AgentBanner => self.island_agent_banner_text(),
            IslandPresentation::MediaOnly | IslandPresentation::MediaWithAgentSplit => {
                self.island_pill_line()
            }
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
            assert_eq!(state.content().show_controls, mode == MediaSlotMode::Controls);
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
}
