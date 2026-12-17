//! Resolved colours for native WinBeautify surfaces.

use beautify_core::config::{Config, Theme as AppTheme, WidgetColorMode};
use beautify_core::geometry::Color;

/// Straight (non-premultiplied) RGBA in 0..1, which is what Direct2D takes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Rgba {
    pub const TRANSPARENT: Rgba = Rgba {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    };

    pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    /// From a config colour, with the alpha given separately so a single
    /// opacity slider can drive the tint.
    pub fn from_color(color: Color, alpha: f32) -> Self {
        Self {
            r: color.r as f32 / 255.0,
            g: color.g as f32 / 255.0,
            b: color.b as f32 / 255.0,
            a: alpha.clamp(0.0, 1.0),
        }
    }

    pub fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self::new(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0)
    }

    pub fn with_alpha(self, alpha: f32) -> Self {
        Self {
            a: alpha.clamp(0.0, 1.0),
            ..self
        }
    }

    /// Blend `self` over `other` as if `other` were the backdrop.
    pub fn over(self, other: Rgba) -> Rgba {
        let a = self.a + other.a * (1.0 - self.a);
        if a <= f32::EPSILON {
            return Rgba::TRANSPARENT;
        }
        let mix = |f: f32, b: f32| (f * self.a + b * other.a * (1.0 - self.a)) / a;
        Rgba::new(mix(self.r, other.r), mix(self.g, other.g), mix(self.b, other.b), a)
    }

    /// Perceived luminance, 0..1.
    pub fn luminance(self) -> f32 {
        0.2126 * self.r + 0.7152 * self.g + 0.0722 * self.b
    }

    pub fn to_d2d(self) -> windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F {
        windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F {
            r: self.r,
            g: self.g,
            b: self.b,
            a: self.a,
        }
    }
}

const PILL_BORDER_ALPHA: f32 = 0.10;
const FOREGROUND_DIM_ALPHA: f32 = 0.6;
const THEME_LIGHT_FOREGROUND: Rgba = Rgba::new(0.0, 0.0, 0.0, 1.0);
const THEME_DARK_FOREGROUND: Rgba = Rgba::new(1.0, 1.0, 1.0, 1.0);

/// Resolve whether `cfg` selects light mode given the current OS app-theme preference.
pub fn follows_light_theme_with(cfg: &Config, system_is_light: bool) -> bool {
    match cfg.ui.theme {
        AppTheme::Light => true,
        AppTheme::Dark => false,
        AppTheme::Auto => system_is_light,
    }
}

/// Resolved palette for widget surfaces.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Theme {
    pub pill: Rgba,
    pub pill_border: Rgba,
    pub foreground: Rgba,
    pub foreground_dim: Rgba,
    pub accent: Rgba,
    pub on_accent: Rgba,
    pub hover: Rgba,
    pub active: Rgba,
    pub spectrum: Rgba,
    pub light: bool,
}

impl Theme {
    pub fn resolve_with(cfg: &Config, system_is_light: bool) -> Self {
        let widget = &cfg.widget;
        let pill = Rgba::from_color(widget.background, widget.opacity);
        let accent = Rgba::from_color(cfg.ui.accent, 1.0);

        let backdrop = Rgba::from_rgb(0x80, 0x80, 0x80);
        let composited = pill.over(backdrop);
        let light = composited.luminance() > 0.5;

        let foreground = match widget.color_mode {
            WidgetColorMode::Custom => Rgba::from_color(widget.foreground, 1.0),
            WidgetColorMode::Theme => {
                if follows_light_theme_with(cfg, system_is_light) {
                    THEME_LIGHT_FOREGROUND
                } else {
                    THEME_DARK_FOREGROUND
                }
            }
        };
        let foreground_dim = foreground.with_alpha(FOREGROUND_DIM_ALPHA);

        let hairline_tone = if light {
            Rgba::from_rgb(0x00, 0x00, 0x00)
        } else {
            Rgba::from_rgb(0xff, 0xff, 0xff)
        };
        let wash_tone = if foreground.luminance() > 0.5 {
            Rgba::from_rgb(0xff, 0xff, 0xff)
        } else {
            Rgba::from_rgb(0x00, 0x00, 0x00)
        };

        Self {
            pill,
            pill_border: hairline_tone.with_alpha(PILL_BORDER_ALPHA * pill.a),
            foreground,
            foreground_dim,
            accent,
            on_accent: Rgba::from_rgb(0xff, 0xff, 0xff),
            hover: wash_tone.with_alpha(0.12),
            active: accent,
            spectrum: foreground,
            light,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use beautify_core::config::Config;

    #[test]
    fn over_composites_like_alpha_blending() {
        let white = Rgba::from_rgb(255, 255, 255);
        let black_half = Rgba::from_rgb(0, 0, 0).with_alpha(0.5);
        let result = black_half.over(white);
        assert!((result.r - 0.5).abs() < 0.01);
        assert!((result.a - 1.0).abs() < 0.01);
    }

    #[test]
    fn a_transparent_layer_changes_nothing() {
        let backdrop = Rgba::from_rgb(10, 20, 30);
        assert_eq!(Rgba::TRANSPARENT.over(backdrop), backdrop);
    }

    #[test]
    fn the_default_bar_is_glyphs_on_the_dark_theme() {
        let theme = Theme::resolve_with(&Config::default(), false);
        assert!(theme.foreground.luminance() > 0.6);
        assert_eq!(theme.pill.a, 0.0);
        assert_eq!(theme.pill_border.a, 0.0);
        assert!(theme.hover.luminance() > 0.9);
        assert!(theme.hover.a > 0.05);
    }

    #[test]
    fn the_hairline_contrasts_with_the_fill_not_the_glyphs() {
        let mut cfg = Config::default();
        cfg.widget.background = beautify_core::geometry::Color::rgb(0xF2, 0xF3, 0xF6);
        cfg.widget.opacity = 0.95;
        cfg.widget.color_mode = beautify_core::config::WidgetColorMode::Custom;
        cfg.widget.foreground = beautify_core::geometry::Color::rgb(0xFF, 0xFF, 0xFF);
        let theme = Theme::resolve_with(&cfg, false);
        assert!(theme.light);
        assert!(theme.pill_border.luminance() < 0.1);
        assert!(theme.hover.luminance() > 0.9);
    }

    #[test]
    fn the_foreground_does_not_depend_on_the_pill() {
        let mut cfg = Config::default();
        let clear = Theme::resolve_with(&cfg, false).foreground;
        cfg.widget.background = beautify_core::geometry::Color::rgb(0xF2, 0xF3, 0xF6);
        cfg.widget.opacity = 1.0;
        assert_eq!(Theme::resolve_with(&cfg, false).foreground, clear);
    }

    #[test]
    fn the_theme_mode_follows_the_app_theme() {
        let mut cfg = Config::default();
        cfg.ui.theme = beautify_core::config::Theme::Dark;
        assert_eq!(Theme::resolve_with(&cfg, true).foreground, Rgba::from_rgb(0xFF, 0xFF, 0xFF));

        cfg.ui.theme = beautify_core::config::Theme::Light;
        assert_eq!(Theme::resolve_with(&cfg, false).foreground, Rgba::from_rgb(0x00, 0x00, 0x00));
    }

    #[test]
    fn a_custom_foreground_wins_over_the_theme() {
        let mut cfg = Config::default();
        cfg.ui.theme = beautify_core::config::Theme::Light;
        cfg.widget.color_mode = beautify_core::config::WidgetColorMode::Custom;
        cfg.widget.foreground = beautify_core::geometry::Color::rgb(0xFF, 0x00, 0x00);
        let theme = Theme::resolve_with(&cfg, true);
        assert_eq!(theme.foreground, Rgba::from_rgb(0xFF, 0x00, 0x00));
        assert_eq!(theme.spectrum, theme.foreground);
    }

    #[test]
    fn the_dimmed_foreground_is_the_same_hue_so_quieter() {
        let theme = Theme::resolve_with(&Config::default(), false);
        assert_eq!(theme.foreground_dim.r, theme.foreground.r);
        assert!(theme.foreground_dim.a < theme.foreground.a);
    }

    #[test]
    fn a_dark_pill_stays_dark_over_a_bright_taskbar() {
        let mut cfg = Config::default();
        cfg.widget.opacity = 0.85;
        let theme = Theme::resolve_with(&cfg, false);
        let on_white = theme.pill.over(Rgba::from_rgb(255, 255, 255));
        assert!(on_white.luminance() < 0.5);
    }

    #[test]
    fn a_light_pill_reports_itself_as_light() {
        let mut cfg = Config::default();
        cfg.widget.background = beautify_core::geometry::Color::rgb(0xF2, 0xF3, 0xF6);
        cfg.widget.opacity = 0.95;
        assert!(Theme::resolve_with(&cfg, false).light);
    }

    #[test]
    fn the_border_fades_out_with_the_pill() {
        let mut cfg = Config::default();
        cfg.widget.opacity = 0.5;
        let half = Theme::resolve_with(&cfg, false).pill_border.a;
        cfg.widget.opacity = 1.0;
        let full = Theme::resolve_with(&cfg, false).pill_border.a;

        assert!(half > 0.0 && half < full);
        assert!((full - PILL_BORDER_ALPHA).abs() < 1e-6);
    }
}
