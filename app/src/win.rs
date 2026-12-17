//! Window geometry placement for the native widget bar and flyout panel.

use beautify_core::config::{Config, WidgetAnchor};
use beautify_core::geometry::Rect;
use beautify_taskbar::shell;

use crate::state::AppState;

/// Vertical inset of the widget bar inside the taskbar rect, in physical px.
const WIDGET_VERTICAL_INSET: i32 = 3;
/// Gap between the widget bar and the flyout.
const FLYOUT_GAP: i32 = 6;
/// Height used when the bar is anchored to the work area rather than the taskbar.
const FREESTANDING_HEIGHT: i32 = 40;
/// Smallest sensible bar height, so a tiny taskbar cannot produce a 0-px window.
const MIN_WIDGET_HEIGHT: i32 = 26;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Where the widget bar should sit for the current configuration.
pub fn widget_geometry(config: &Config, width: i32) -> Geometry {
    let width = width.max(80);
    let offset_x = config.widget.offset_x;
    let offset_y = config.widget.offset_y;
    let margin = config.widget.margin.max(0);

    if config.widget.anchor.is_taskbar() {
        if let Some(bar) = shell::primary_taskbar().and_then(shell::window_rect) {
            let height = (bar.height() - 2 * WIDGET_VERTICAL_INSET).max(MIN_WIDGET_HEIGHT);
            let y = bar.top + WIDGET_VERTICAL_INSET + offset_y;

            let usable_left = bar.left;
            let usable_right = shell::tray_rect()
                .map(|t| t.left)
                .filter(|left| *left > bar.left && *left <= bar.right)
                .unwrap_or(bar.right);

            let x = match config.widget.anchor {
                WidgetAnchor::TaskbarLeft => usable_left + margin,
                WidgetAnchor::TaskbarCenter => {
                    usable_left + ((usable_right - usable_left) - width) / 2
                }
                _ => usable_right - margin - width,
            };
            return Geometry {
                x: x + offset_x,
                y,
                width,
                height,
            };
        }
    }

    let host = shell::primary_taskbar();
    let work = host
        .and_then(shell::work_area_of)
        .or_else(|| host.and_then(shell::monitor_rect_of))
        .unwrap_or(Rect::new(0, 0, 1920, 1080));
    let height = FREESTANDING_HEIGHT;
    let y = work.bottom - margin - height + offset_y;
    let x = match config.widget.anchor {
        WidgetAnchor::BottomLeft => work.left + margin,
        WidgetAnchor::BottomCenter => work.left + (work.width() - width) / 2,
        _ => work.right - margin - width,
    };
    Geometry {
        x: x + offset_x,
        y,
        width,
        height,
    }
}

/// Place the flyout next to the widget bar, flipping above it when there is not
/// enough room below.
pub fn flyout_position(config: &Config, bar: Rect, flyout: (i32, i32)) -> (i32, i32) {
    let monitor = shell::primary_taskbar()
        .and_then(shell::monitor_rect_of)
        .unwrap_or(Rect::new(0, 0, 1920, 1080));
    let taskbar_rect = config
        .widget
        .anchor
        .is_taskbar()
        .then(|| shell::primary_taskbar().and_then(shell::window_rect))
        .flatten();
    flyout_position_with_bounds(config, bar, flyout, monitor, taskbar_rect)
}

fn flyout_position_with_bounds(
    config: &Config,
    bar: Rect,
    flyout: (i32, i32),
    monitor: Rect,
    taskbar_rect: Option<Rect>,
) -> (i32, i32) {
    let (width, height) = flyout;
    let widget = Geometry {
        x: bar.left,
        y: bar.top,
        width: bar.width(),
        height: bar.height(),
    };
    let screen_center = widget.x + widget.width / 2;
    let right_aligned = screen_center > monitor.left + monitor.width() / 2;

    let mut x = if right_aligned {
        widget.x + widget.width - width
    } else {
        widget.x
    };
    x = x.clamp(monitor.left + 4, (monitor.right - width - 4).max(monitor.left + 4));

    // Anchor vertical clearance outside the outer taskbar edge (not the inner
    // floating pill rect inside it) so the flyout never overlaps the taskbar.
    let (anchor_top, anchor_bottom) = match taskbar_rect {
        Some(tb) => (tb.top.min(widget.y), tb.bottom.max(widget.y + widget.height)),
        None => (widget.y, widget.y + widget.height),
    };
    let below = anchor_bottom + FLYOUT_GAP;
    let above = anchor_top - FLYOUT_GAP - height;
    let y = if config.widget.flyout_flip && below + height > monitor.bottom {
        above.max(monitor.top + 4)
    } else {
        below
    };

    (x, y)
}

/// Where the visible bar is. The native bar reports its own geometry.
pub fn bar_rect(state: &AppState, config: &Config) -> Rect {
    if let Some(rect) = state.widget.rect() {
        return rect;
    }
    let geometry = widget_geometry(config, current_widget_width(state));
    Rect::new(
        geometry.x,
        geometry.y,
        geometry.x + geometry.width,
        geometry.y + geometry.height,
    )
}

pub fn current_widget_width(state: &AppState) -> i32 {
    state
        .widget_width
        .load(std::sync::atomic::Ordering::Acquire)
}

pub fn reposition_widget(state: &AppState, width: i32) {
    state.widget_width.store(
        widget_geometry(&state.config.get(), width).width,
        std::sync::atomic::Ordering::Release,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flyout_position_never_overlaps_bottom_or_top_taskbar() {
        let cfg = Config::default();
        let monitor = Rect::new(0, 0, 1920, 1080);
        // Taskbar sits at bottom 1032..1080 while the inner pill spans 1042..1070.
        let taskbar = Rect::new(0, 1032, 1920, 1080);
        let pill = Rect::new(1200, 1042, 1500, 1070);
        let (_, y) = flyout_position_with_bounds(&cfg, pill, (380, 480), monitor, Some(taskbar));
        assert_eq!(y + 480, taskbar.top - FLYOUT_GAP);
        assert!(y + 480 <= taskbar.top);

        // Top-docked taskbar 0..48 with inner pill 10..38 clears below taskbar bottom.
        let top_taskbar = Rect::new(0, 0, 1920, 48);
        let top_pill = Rect::new(1200, 10, 1500, 38);
        let (_, y_top) =
            flyout_position_with_bounds(&cfg, top_pill, (380, 480), monitor, Some(top_taskbar));
        assert_eq!(y_top, top_taskbar.bottom + FLYOUT_GAP);
        assert!(y_top >= top_taskbar.bottom);
    }
}
