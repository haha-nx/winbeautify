//! WinBeautify shared foundation.
//!
//! This crate deliberately depends on nothing platform-specific: it defines the
//! configuration schema, the event bus, the module contract and the data model
//! that the native modules and the web UI agree on.

pub mod config;
pub mod event;
pub mod geometry;
pub mod hotkey;
#[cfg(feature = "winhttp")]
pub mod http;
pub mod logging;
pub mod model;
pub mod module;
pub mod paths;

pub use config::{Config, ConfigManager, TaskbarMode, WidgetAnchor};
pub use event::{Event, EventBus, Subscription};
pub use geometry::{Color, Rect};
pub use model::{
    AirPodsModel, AirPodsPodState, AirPodsSnapshot, FlyoutTab, LyricLine, Lyrics, MediaSnapshot,
    PlaybackStatus, SpectrumFrame, TaskbarState, TaskbarVisualState,
};
pub use module::{Module, ModuleContext, ModuleResult, Registry};

/// Product name, used for window titles, the registry Run key and logs.
pub const APP_NAME: &str = "WinBeautify";

/// Current wall-clock timestamp in Unix milliseconds.
pub fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Format a byte count into a concise human-readable string.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[0])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_human_bytes_consistently() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.0 KB");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.0 MB");
    }
}
