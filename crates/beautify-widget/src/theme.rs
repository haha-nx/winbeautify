//! Widget bar theme wrapper over [`beautify_ui::theme`].

use beautify_core::Config;
pub use beautify_ui::theme::{follows_light_theme_with, Rgba, Theme};

pub fn follows_light_theme(cfg: &Config) -> bool {
    follows_light_theme_with(cfg, beautify_taskbar::theme::apps_use_light_theme())
}

pub fn resolve(cfg: &Config) -> Theme {
    Theme::resolve_with(cfg, beautify_taskbar::theme::apps_use_light_theme())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_reads_app_theme_from_taskbar_and_delegates_to_beautify_ui() {
        let mut cfg = Config::default();
        cfg.ui.theme = beautify_core::config::Theme::Dark;
        assert_eq!(resolve(&cfg).foreground, Rgba::from_rgb(0xFF, 0xFF, 0xFF));
    }
}
