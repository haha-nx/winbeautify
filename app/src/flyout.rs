//! The native panel's link to the application.
//!
//! [`beautify_flyout`] draws a list and asks a [`Host`] for its rows. This is
//! that host: the clipboard store and the task store, reached through the module
//! handles in [`AppState`], plus the two things the panel needs that live
//! elsewhere — the current theme, and whether an image is on screen as a pin.
//!
//! # Pinned images are matched by content
//!
//! The panel has to know which of its rows is already pinned to the desktop, and
//! the pin registry knows images by fingerprint, not by clipboard id. So the
//! first time a row is asked about, its stored `.bmp` is decoded and
//! fingerprinted, and the answer is remembered against the entry id. That keeps
//! the decode to once per entry per session instead of once per frame.

use std::collections::HashMap;
use std::sync::Arc;

use crate::host::AppContext;
use crate::state::AppState;
use beautify_flyout::{
    AirPodsToggle, AirPodsView, ClipFilter, ClipKind, ClipRow, Host, Panel, Tab, TodoRow,
};
use beautify_todo::{TaskFilter, TaskPatch};
use parking_lot::Mutex;

/// Whether a given flyout tab is allowed under the current configuration.
pub fn is_tab_enabled(
    config: &beautify_core::Config,
    tab: beautify_core::model::FlyoutTab,
) -> bool {
    config.widget.enabled
        && match tab {
            beautify_core::model::FlyoutTab::Todo => config.todo.enabled,
            beautify_core::model::FlyoutTab::Clipboard => config.clipboard.enabled,
            beautify_core::model::FlyoutTab::AirPods => config.airpods.enabled,
        }
}

/// Resolve the launcher square button's target onto the last enabled Todo/Clipboard tab,
/// never returning the headset tab so only the battery icon opens the headset page.
pub fn resolve_main_tab(
    config: &beautify_core::Config,
    preferred: beautify_core::model::FlyoutTab,
) -> Option<beautify_core::model::FlyoutTab> {
    use beautify_core::model::FlyoutTab;
    if matches!(preferred, FlyoutTab::Todo | FlyoutTab::Clipboard)
        && is_tab_enabled(config, preferred)
    {
        Some(preferred)
    } else if is_tab_enabled(config, FlyoutTab::Todo) {
        Some(FlyoutTab::Todo)
    } else if is_tab_enabled(config, FlyoutTab::Clipboard) {
        Some(FlyoutTab::Clipboard)
    } else {
        None
    }
}

/// Resolve the active flyout tab onto an enabled tab, or `None` if none are active.
pub fn resolve_tab(
    config: &beautify_core::Config,
    preferred: beautify_core::model::FlyoutTab,
) -> Option<beautify_core::model::FlyoutTab> {
    use beautify_core::model::FlyoutTab;
    if is_tab_enabled(config, preferred) {
        Some(preferred)
    } else if is_tab_enabled(config, FlyoutTab::Todo) {
        Some(FlyoutTab::Todo)
    } else if is_tab_enabled(config, FlyoutTab::Clipboard) {
        Some(FlyoutTab::Clipboard)
    } else if is_tab_enabled(config, FlyoutTab::AirPods) {
        Some(FlyoutTab::AirPods)
    } else {
        None
    }
}

pub fn connect_airpods(app: &AppContext) {
    let state = app.state();
    let dispatch_ctx = app.clone();
    match state.airpods.connect_airpods(move |result| {
        dispatch_ctx.dispatch(move |c| {
            match result {
                Ok(name) => c.state().notify("耳机已连接", &name),
                Err(err) => c.state().notify("耳机连接失败", &err),
            }
            refresh(c);
            crate::settings::refresh(c);
        });
    }) {
        Ok(beautify_airpods::ConnectOutcome::ConnectedAudio(name)) => {
            state.notify("耳机已连接", &name);
            refresh(app);
        }
        Ok(beautify_airpods::ConnectOutcome::Connecting(name)) => {
            state.notify("正在连接耳机", &name);
            refresh(app);
        }
        Ok(beautify_airpods::ConnectOutcome::OpenedPairingSettings) => {
            state.notify("请先配对耳机", "已打开系统蓝牙设置，请完成配对");
        }
        Err(err) => state.notify("耳机连接提示", &err),
    }
}

pub fn disconnect_airpods(app: &AppContext) {
    let state = app.state();
    let dispatch_ctx = app.clone();
    match state.airpods.disconnect_airpods(move |result| {
        dispatch_ctx.dispatch(move |c| {
            match result {
                Ok(()) => c.state().notify("耳机", "已断开蓝牙音频连接"),
                Err(err) => c.state().notify("耳机断开提示", &err),
            }
            refresh(c);
            crate::settings::refresh(c);
        });
    }) {
        Ok(true) => {
            state.notify("正在断开耳机", "正在断开蓝牙音频连接…");
            refresh(app);
        }
        Ok(false) => {
            state.notify("耳机", "正在断开中，请稍候…");
        }
        Err(err) => state.notify("耳机断开提示", &err),
    }
}

pub fn switch_airpods_audio(app: &AppContext) {
    let state = app.state();
    match state.airpods.switch_audio_to_airpods() {
        Ok(name) => {
            state.notify("已切换默认音频输出", &name);
            refresh(app);
        }
        Err(err) => state.notify("音频切换提示", &err),
    }
}

/// Build (once) and show the panel.
pub fn show(app: &AppContext, tab: beautify_core::model::FlyoutTab) {
    let state = app.state();
    let config = state.config.get();
    if !is_tab_enabled(&config, tab) {
        return;
    }
    *state.flyout_tab.write() = tab;
    if matches!(
        tab,
        beautify_core::model::FlyoutTab::Todo | beautify_core::model::FlyoutTab::Clipboard
    ) {
        *state.flyout_main_tab.write() = tab;
    }

    let mut panel = state.flyout_panel.lock();
    let panel = panel.get_or_insert_with(|| {
        Panel::new(Arc::new(FlyoutHost {
            app: app.clone(),
            fingerprints: Mutex::new(HashMap::new()),
        }))
    });

    let logical = (config.widget.flyout_width, config.widget.flyout_height);
    let bar = crate::win::bar_rect(state, &config);
    // Scale first, then place: the flip and the screen clamp compare the panel's
    // real height against the monitor edge, and the panel is created in physical
    // pixels while the config is in logical ones.
    let (width, height) = beautify_flyout::scaled_size(bar.left, bar.top, logical);
    let (x, y) = crate::win::flyout_position(&config, bar, (width, height));
    panel.show(x, y, width, height);
    state
        .flyout_visible
        .store(true, std::sync::atomic::Ordering::Release);
    // The launcher draws itself lit while the panel is up.
    state.widget.set_flyout_open(true);
}

/// Take the panel down.
pub fn hide(app: &AppContext) {
    let state = app.state();
    let guard = state.flyout_panel.lock();
    if let Some(panel) = guard.as_ref() {
        panel.hide();
    }
    state
        .flyout_visible
        .store(false, std::sync::atomic::Ordering::Release);
    state.widget.set_flyout_open(false);
}

/// Tell the panel its data changed, if it is up.
pub fn refresh(app: &AppContext) {
    let state = app.state();
    let guard = state.flyout_panel.lock();
    if let Some(panel) = guard.as_ref() {
        panel.refresh();
    }
}

/// Show a translucent rounded rectangle matching the panel's background colour
/// and scaled dimensions while dragging flyout size sliders in Settings.
pub fn show_size_preview(app: &AppContext, config: &beautify_core::Config) {
    let state = app.state();
    let logical = (config.widget.flyout_width, config.widget.flyout_height);
    let bar = crate::win::bar_rect(state, config);
    let (width, height) = beautify_flyout::scaled_size(bar.left, bar.top, logical);
    let (x, y) = crate::win::flyout_position(config, bar, (width, height));
    let light = crate::settings::system_is_light();
    let palette = beautify_flyout::Palette::resolve(light);
    let scale = width as f32 / config.widget.flyout_width.max(1) as f32;
    state.flyout_preview.show(beautify_flyout::PreviewSpec {
        x,
        y,
        width,
        height,
        fill: palette.panel.with_alpha(if light { 0.72 } else { 0.60 }),
        border: palette
            .control_border
            .with_alpha(if light { 0.28 } else { 0.22 }),
        radius: 8.0 * scale,
    });
}

/// Hide the translucent flyout size-preview overlay.
pub fn hide_size_preview(app: &AppContext) {
    app.state().flyout_preview.hide();
}

/// Sync open flyout visibility and active tab against the latest config.
pub fn sync_with_config(app: &AppContext, config: &beautify_core::Config) {
    let state = app.state();
    let current = *state.flyout_tab.read();
    match resolve_tab(config, current) {
        Some(next) => {
            if next != current {
                *state.flyout_tab.write() = next;
            }
            if state
                .flyout_visible
                .load(std::sync::atomic::Ordering::Acquire)
            {
                let logical = (config.widget.flyout_width, config.widget.flyout_height);
                let bar = crate::win::bar_rect(state, config);
                let (width, height) = beautify_flyout::scaled_size(bar.left, bar.top, logical);
                let (x, y) = crate::win::flyout_position(config, bar, (width, height));
                let guard = state.flyout_panel.lock();
                if let Some(panel) = guard.as_ref() {
                    panel.reposition(x, y, width, height);
                }
            }
        }
        None => hide(app),
    }
}

struct FlyoutHost {
    app: AppContext,
    /// Entry id to image fingerprint, filled in as rows are asked about.
    fingerprints: Mutex<HashMap<i64, u64>>,
}

impl FlyoutHost {
    fn state(&self) -> &Arc<AppState> {
        self.app.state()
    }

    /// The fingerprint of a stored image, decoding it only once.
    fn fingerprint(&self, id: i64, path: &str) -> Option<u64> {
        if let Some(known) = self.fingerprints.lock().get(&id) {
            return Some(*known);
        }
        let shot = shot_from_file(path)?;
        let fingerprint = shot.fingerprint();
        self.fingerprints.lock().insert(id, fingerprint);
        Some(fingerprint)
    }
}

/// Decode a stored `.png` or legacy `.bmp` clip into a shot.
fn shot_from_file(path: &str) -> Option<beautify_snip::Shot> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.starts_with(b"BM") && bytes.len() > 14 {
        return beautify_snip::Shot::from_dib(&bytes[14..]);
    }
    let (width, height, bgra) = beautify_clipboard::image::decode_image_bytes_to_bgra(&bytes)?;
    Some(beautify_snip::Shot {
        width,
        height,
        bgra,
    })
}

impl Host for FlyoutHost {
    fn clipboard_rows(&self, query: &str, filter: ClipFilter, limit: u32) -> Vec<ClipRow> {
        use beautify_clipboard::store::ClipFilter as Store;
        let state = self.state();
        let Some(store) = state.clipboard.store() else {
            return Vec::new();
        };
        // The panel's kinds are the store's kinds; the two are separate types
        // only because the panel must not depend on the store.
        let filter = match filter {
            ClipFilter::All => Store::All,
            ClipFilter::Text => Store::Text,
            ClipFilter::Image => Store::Image,
            ClipFilter::Files => Store::Files,
            ClipFilter::Link => Store::Link,
        };
        let entries = match store.list(query, filter, limit, 0) {
            Ok(entries) => entries,
            Err(e) => {
                tracing::warn!("could not read clipboard history: {e}");
                return Vec::new();
            }
        };
        let has_pins = !beautify_snip::pinned_images().is_empty();
        let now = beautify_clipboard::store::now_millis();
        entries
            .into_iter()
            .map(|entry| {
                use beautify_clipboard::store::ClipKind as Kind;
                let kind = match entry.kind {
                    Kind::Text => ClipKind::Text,
                    Kind::Link => ClipKind::Link,
                    Kind::Files => ClipKind::Files,
                    Kind::Image => ClipKind::Image,
                };
                let when = relative_time(now - entry.created_at);
                // What the row leads with. An image has no text of its own, so
                // its size is the closest thing to a name it has.
                let title = match entry.kind {
                    Kind::Image if entry.width > 0 => {
                        format!("{} × {}", entry.width, entry.height)
                    }
                    Kind::Image => "图片".to_string(),
                    _ => {
                        let first = entry.preview.lines().next().unwrap_or("").trim();
                        if first.is_empty() {
                            "(空)".to_string()
                        } else {
                            first.to_string()
                        }
                    }
                };
                // Recognised text is the only way a screenshot is findable by a
                // word that is inside it rather than in its label.
                let ocr = if entry.kind == Kind::Image {
                    entry.ocr_text.chars().take(400).collect()
                } else {
                    String::new()
                };
                // The detail after the time is whatever a reader would use to
                // tell two entries of this kind apart.
                let meta = match entry.kind {
                    Kind::Image => format!(
                        "{when} · {}",
                        beautify_core::human_bytes(entry.bytes.max(0) as u64)
                    ),
                    Kind::Files => format!(
                        "{when} · {} 个文件",
                        entry
                            .text
                            .lines()
                            .filter(|line| !line.trim().is_empty())
                            .count()
                    ),
                    Kind::Link => format!("{when} · {}", link_host(&entry.text)),
                    Kind::Text => format!("{when} · {} 字符", entry.text.chars().count()),
                };
                let pinned_to_screen = has_pins
                    && entry.kind == Kind::Image
                    && self
                        .fingerprint(entry.id, &entry.image_path)
                        .is_some_and(beautify_snip::is_pinned);
                ClipRow {
                    id: entry.id,
                    kind,
                    title,
                    ocr,
                    meta,
                    image_path: entry.image_path,
                    image_width: entry.width,
                    image_height: entry.height,
                    favourite: entry.pinned,
                    pinned_to_screen,
                }
            })
            .collect()
    }

    fn clipboard_stats(&self) -> (i64, i64) {
        let state = self.state();
        let Some(store) = state.clipboard.store() else {
            return (0, 0);
        };
        match store.stats() {
            Ok((total, favourites, _bytes)) => (total, favourites),
            Err(e) => {
                tracing::warn!("could not read clipboard statistics: {e}");
                (0, 0)
            }
        }
    }

    fn copy_clip(&self, id: i64) {
        let state = self.state();
        let Some(store) = state.clipboard.store() else {
            return;
        };
        let Ok(Some(entry)) = store.get(id) else {
            return;
        };
        if let Err(e) = state
            .clipboard
            .write(entry.kind, &entry.text, &entry.image_path)
        {
            tracing::warn!("could not put an entry back on the clipboard: {e}");
        }
    }

    fn delete_clip(&self, id: i64) {
        let state = self.state();
        let Some(store) = state.clipboard.store() else {
            return;
        };
        match store.delete(id) {
            Ok(()) => {
                self.fingerprints.lock().remove(&id);
                state.bus.publish(&beautify_core::Event::ClipboardChanged);
            }
            Err(e) => tracing::warn!("could not delete a clipboard entry: {e}"),
        }
    }

    fn set_favourite(&self, id: i64, favourite: bool) {
        let state = self.state();
        let Some(store) = state.clipboard.store() else {
            return;
        };
        match store.set_pinned(id, favourite) {
            Ok(()) => state.bus.publish(&beautify_core::Event::ClipboardChanged),
            Err(e) => tracing::warn!("could not change a clipboard favourite: {e}"),
        }
    }

    fn is_pinned_to_screen(&self, id: i64, image_path: &str) -> bool {
        self.fingerprint(id, image_path)
            .is_some_and(beautify_snip::is_pinned)
    }

    fn toggle_pinned_to_screen(&self, id: i64, image_path: &str) -> bool {
        let Some(shot) = shot_from_file(image_path) else {
            tracing::warn!(id, "the stored image could not be decoded for pinning");
            return false;
        };
        let fingerprint = shot.fingerprint();
        self.fingerprints.lock().insert(id, fingerprint);
        if beautify_snip::is_pinned(fingerprint) {
            beautify_snip::close_pinned_image(fingerprint);
            return false;
        }
        let pinned = beautify_snip::pin(shot, None);
        if pinned {
            let state = self.state();
            *state.last_action.write() = "已贴图".to_string();
        }
        pinned
    }

    fn clear_unpinned_clips(&self) -> u32 {
        let state = self.state();
        let Some(store) = state.clipboard.store() else {
            return 0;
        };
        match store.clear(false) {
            Ok(removed) => {
                self.fingerprints.lock().clear();
                state.bus.publish(&beautify_core::Event::ClipboardChanged);
                removed
            }
            Err(e) => {
                tracing::warn!("could not clear the clipboard history: {e}");
                0
            }
        }
    }

    fn todo_rows(&self) -> Vec<TodoRow> {
        let state = self.state();
        let Some(store) = state.todo.store() else {
            return Vec::new();
        };
        // `TodayAll`, not `Today`: see the variant's comment — a ticked task
        // stays visible so it can be un-ticked.
        match store.list(TaskFilter::TodayAll) {
            Ok(tasks) => tasks
                .into_iter()
                .map(|task| TodoRow {
                    id: task.id,
                    title: task.title,
                    done: task.done,
                })
                .collect(),
            Err(e) => {
                tracing::warn!("could not read the task list: {e}");
                Vec::new()
            }
        }
    }

    fn add_todo(&self, title: &str) {
        let state = self.state();
        let Some(store) = state.todo.store() else {
            return;
        };
        match store.create(title, "today") {
            Ok(_) => state.bus.publish(&beautify_core::Event::TodoChanged),
            Err(e) => tracing::warn!("could not add a task: {e}"),
        }
    }

    fn set_todo_done(&self, id: i64, done: bool) {
        self.patch(
            id,
            TaskPatch {
                done: Some(done),
                ..Default::default()
            },
        );
    }

    fn set_todo_title(&self, id: i64, title: &str) {
        self.patch(
            id,
            TaskPatch {
                title: Some(title.to_string()),
                ..Default::default()
            },
        );
    }

    fn delete_todo(&self, id: i64) {
        let state = self.state();
        let Some(store) = state.todo.store() else {
            return;
        };
        match store.delete(id) {
            Ok(()) => state.bus.publish(&beautify_core::Event::TodoChanged),
            Err(e) => tracing::warn!("could not delete a task: {e}"),
        }
    }

    fn clear_completed_todos(&self) -> u32 {
        let state = self.state();
        let Some(store) = state.todo.store() else {
            return 0;
        };
        match store.clear_completed() {
            Ok(removed) => {
                state.bus.publish(&beautify_core::Event::TodoChanged);
                removed
            }
            Err(e) => {
                tracing::warn!("could not clear completed tasks: {e}");
                0
            }
        }
    }

    fn remembered_tab(&self) -> Tab {
        match *self.state().flyout_tab.read() {
            beautify_core::model::FlyoutTab::Clipboard => Tab::Clipboard,
            beautify_core::model::FlyoutTab::Todo => Tab::Todo,
            beautify_core::model::FlyoutTab::AirPods => Tab::AirPods,
        }
    }

    fn enabled_tabs(&self) -> (bool, bool, bool) {
        self.state().config.read(|c| {
            (
                c.widget.enabled && c.todo.enabled,
                c.widget.enabled && c.clipboard.enabled,
                c.widget.enabled && c.airpods.enabled,
            )
        })
    }

    fn remember_tab(&self, tab: Tab) {
        let state = self.state();
        let mapped = match tab {
            Tab::Clipboard => beautify_core::model::FlyoutTab::Clipboard,
            Tab::Todo => beautify_core::model::FlyoutTab::Todo,
            Tab::AirPods => beautify_core::model::FlyoutTab::AirPods,
        };
        *state.flyout_tab.write() = mapped;
        if matches!(
            mapped,
            beautify_core::model::FlyoutTab::Todo | beautify_core::model::FlyoutTab::Clipboard
        ) {
            *state.flyout_main_tab.write() = mapped;
        }
    }

    fn airpods_view(&self) -> AirPodsView {
        let state = self.state();
        let cfg = state.config.get();
        let snapshot = (*state.airpods.snapshot()).clone();
        AirPodsView {
            snapshot,
            lid_open_popup: cfg.airpods.lid_open_popup,
            auto_switch_audio: cfg.airpods.auto_switch_audio,
        }
    }

    fn connect_airpods(&self) {
        connect_airpods(&self.app);
    }

    fn disconnect_airpods(&self) {
        disconnect_airpods(&self.app);
    }

    fn switch_airpods_audio(&self) {
        switch_airpods_audio(&self.app);
    }

    fn toggle_airpods_setting(&self, toggle: AirPodsToggle) {
        let state = self.state();
        let applied = match state.config.update(|c| match toggle {
            AirPodsToggle::LidOpenPopup => c.airpods.lid_open_popup = !c.airpods.lid_open_popup,
            AirPodsToggle::AutoSwitchAudio => {
                c.airpods.auto_switch_audio = !c.airpods.auto_switch_audio;
            }
        }) {
            Ok(applied) => applied,
            Err(e) => {
                tracing::error!("saving airpods setting: {e}");
                return;
            }
        };
        state.apply_config(&applied);
        crate::sync_side_effects(&self.app, &applied);
        refresh(&self.app);
        crate::settings::refresh(&self.app);
    }

    fn open_airpods_settings(&self) {
        crate::settings::open(&self.app);
    }

    /// The colours the panel draws with: resolved from the Windows system theme
    /// and a high-contrast opposite accent.
    fn palette(&self) -> beautify_flyout::Palette {
        beautify_flyout::Palette::resolve(crate::settings::system_is_light())
    }

    fn system_theme_changed(&self) {
        beautify_taskbar::theme::invalidate_cache();
    }

    /// The panel lost the foreground. That is the "clicked outside" that closes
    /// a popup, and it has to move both pieces of state the launcher reads.
    fn dismissed(&self) {
        self.state()
            .flyout_visible
            .store(false, std::sync::atomic::Ordering::Release);
        self.state().widget.set_flyout_open(false);
    }

    fn copy_text(&self, text: &str) {
        let _ = beautify_clipboard::writeback::put(
            windows::Win32::Foundation::HWND::default(),
            beautify_clipboard::store::ClipKind::Text,
            text,
            "",
        );
    }

    fn paste_text(&self) -> Option<String> {
        beautify_clipboard::capture::clipboard_text()
    }
}

impl FlyoutHost {
    fn patch(&self, id: i64, patch: TaskPatch) {
        let state = self.state();
        let Some(store) = state.todo.store() else {
            return;
        };
        match store.update(id, &patch) {
            Ok(_) => state.bus.publish(&beautify_core::Event::TodoChanged),
            Err(e) => tracing::warn!("could not update a task: {e}"),
        }
    }
}

/// Milliseconds as something a person reads: "刚刚", "12 分钟前", "3 天前".
fn relative_time(age_ms: i64) -> String {
    let seconds = age_ms.max(0) / 1000;
    match seconds {
        0..=59 => "刚刚".to_string(),
        60..=3599 => format!("{} 分钟前", seconds / 60),
        3600..=86_399 => format!("{} 小时前", seconds / 3600),
        86_400..=2_591_999 => format!("{} 天前", seconds / 86_400),
        _ => format!("{} 个月前", seconds / 2_592_000),
    }
}

/// The host of a link, which is what a reader actually scans for.
///
/// No URL parser: what is wanted is the part between the scheme and the first
/// path separator, and every hand-rolled parser is a source of disagreement
/// about what a URL is.
fn link_host(text: &str) -> String {
    let trimmed = text.trim();
    let rest = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if host.is_empty() {
        trimmed.to_string()
    } else {
        host.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_read_the_way_people_say_them() {
        assert_eq!(relative_time(0), "刚刚");
        assert_eq!(relative_time(30_000), "刚刚");
        assert_eq!(relative_time(60_000), "1 分钟前");
        assert_eq!(relative_time(3 * 3_600_000), "3 小时前");
        assert_eq!(relative_time(2 * 86_400_000), "2 天前");
        assert_eq!(relative_time(70 * 86_400_000), "2 个月前");
        // A clock that jumped backwards must not produce "-3 分钟前".
        assert_eq!(relative_time(-5000), "刚刚");
    }

    #[test]
    fn sizes_read_the_way_people_write_them() {
        assert_eq!(beautify_core::human_bytes(0), "0 B");
        assert_eq!(beautify_core::human_bytes(2048), "2.0 KB");
        assert_eq!(beautify_core::human_bytes(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn resolve_tab_skips_disabled_modules_and_respects_widget_master_switch() {
        use beautify_core::model::FlyoutTab;
        let mut cfg = beautify_core::Config::default();
        cfg.widget.enabled = true;
        cfg.todo.enabled = false;
        cfg.clipboard.enabled = true;
        cfg.airpods.enabled = true;
        assert_eq!(
            resolve_tab(&cfg, FlyoutTab::Todo),
            Some(FlyoutTab::Clipboard)
        );
        assert!(!is_tab_enabled(&cfg, FlyoutTab::Todo));
        assert!(is_tab_enabled(&cfg, FlyoutTab::Clipboard));
        assert!(is_tab_enabled(&cfg, FlyoutTab::AirPods));

        cfg.todo.enabled = true;
        cfg.clipboard.enabled = false;
        assert_eq!(
            resolve_tab(&cfg, FlyoutTab::Clipboard),
            Some(FlyoutTab::Todo)
        );

        cfg.todo.enabled = false;
        cfg.clipboard.enabled = false;
        assert_eq!(resolve_tab(&cfg, FlyoutTab::Todo), Some(FlyoutTab::AirPods));

        cfg.airpods.enabled = false;
        assert_eq!(resolve_tab(&cfg, FlyoutTab::Todo), None);

        cfg.widget.enabled = false;
        cfg.todo.enabled = true;
        cfg.clipboard.enabled = true;
        cfg.airpods.enabled = true;
        assert_eq!(resolve_tab(&cfg, FlyoutTab::Todo), None);
        assert_eq!(resolve_tab(&cfg, FlyoutTab::Clipboard), None);
        assert_eq!(resolve_tab(&cfg, FlyoutTab::AirPods), None);
    }

    #[test]
    fn resolve_main_tab_remembers_only_todo_or_clipboard() {
        use beautify_core::model::FlyoutTab;
        let mut cfg = beautify_core::Config::default();
        cfg.widget.enabled = true;
        cfg.todo.enabled = true;
        cfg.clipboard.enabled = true;
        cfg.airpods.enabled = true;

        assert_eq!(
            resolve_main_tab(&cfg, FlyoutTab::Clipboard),
            Some(FlyoutTab::Clipboard)
        );
        assert_eq!(
            resolve_main_tab(&cfg, FlyoutTab::Todo),
            Some(FlyoutTab::Todo)
        );
        assert_eq!(
            resolve_main_tab(&cfg, FlyoutTab::AirPods),
            Some(FlyoutTab::Todo)
        );

        cfg.todo.enabled = false;
        assert_eq!(
            resolve_main_tab(&cfg, FlyoutTab::AirPods),
            Some(FlyoutTab::Clipboard)
        );

        cfg.clipboard.enabled = false;
        assert_eq!(resolve_main_tab(&cfg, FlyoutTab::AirPods), None);
    }
}
