//! What the widget bar is currently showing.
//!
//! A snapshot of everything the renderer and the hit-tester read. The pump
//! thread owns one and the event bus writes into it, so it is kept behind a
//! lock and cloned only for the fields that are cheap to clone.

use beautify_core::config::{Config, MediaSlotMode};
use beautify_core::model::{Lyrics, MediaSnapshot, SpectrumFrame};
use std::sync::Arc;

use crate::layout::{Content, Hit, Limits, Metrics};

/// Everything the widget draws from.
#[derive(Clone)]
pub struct WidgetState {
    pub config: Arc<Config>,
    pub media: Arc<MediaSnapshot>,
    pub lyrics: Arc<Lyrics>,
    pub lyric_index: Option<usize>,
    pub spectrum: Arc<SpectrumFrame>,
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
        let in_component_mode = !cfg.media.island_mode;
        Content {
            show_launcher: cfg.todo.enabled || cfg.clipboard.enabled,
            audio: in_component_mode && self.has_audio(),
            show_spectrum: cfg.media.enabled && cfg.media.show_spectrum,
            show_lyrics: cfg.media.enabled && cfg.media.slot_mode == MediaSlotMode::Lyrics,
            show_controls: cfg.media.enabled && cfg.media.slot_mode == MediaSlotMode::Controls,
            show_badge: cfg.todo.enabled && cfg.todo.show_badge && self.open_tasks > 0,
            launcher_trailing: cfg.widget.anchor.flyout_button_trailing(),
        }
    }

    pub fn has_audio(&self) -> bool {
        self.config.media.enabled
            && !self.config.media.island_mode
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

    /// Spectrum bands, padded or truncated to the fixed band count.
    pub fn spectrum_bars(&self) -> Vec<f32> {
        let mut bands = self.spectrum.bands.clone();
        bands.resize(crate::layout::SPECTRUM_BARS, 0.0);
        bands.truncate(crate::layout::SPECTRUM_BARS);
        bands
    }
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
}
