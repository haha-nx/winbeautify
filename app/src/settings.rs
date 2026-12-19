//! The native settings window's link to the application.
//!
//! [`beautify_settings`] deliberately knows nothing about WinBeautify: it draws
//! a page and asks a [`Host`] for values and actions. This module is that host,
//! and it is the whole of the coupling — everything the window can do to the
//! application is a method below.
//!
//! The window runs on its own thread, so every method here may be called from
//! there. The config manager and the module handles are all `Send + Sync`, and
//! the Tauri calls that are not (`emit`) are documented as thread-safe.

use std::sync::Arc;

use beautify_core::config::Config;
use beautify_core::{paths, Module};
use beautify_settings::paint::StatusText;
use beautify_settings::schema::{ActionId, InfoKey};
use beautify_settings::{Host, SettingsWindow};

use crate::host::AppContext;
use crate::snip;
use crate::state::AppState;

/// Build (once) and show the settings window.
pub fn open(app: &AppContext) {
    let state = app.state();
    let mut window = state.settings_window.lock();
    let window = window
        .get_or_insert_with(|| SettingsWindow::new(Arc::new(SettingsHost { app: app.clone() })));
    window.open();
}

/// Tell the settings window to re-read the config, if it is up.
///
/// For changes made while it is open from somewhere else — the tray's
/// "重新载入配置", or a hand-edited `config.toml`. Changes made *in* the window
/// already refresh it, so this would only cause a second repaint there.
pub fn refresh(app: &AppContext) {
    let state = app.state();
    let guard = state.settings_window.lock();
    if let Some(window) = guard.as_ref() {
        window.refresh();
    }
}

struct SettingsHost {
    app: AppContext,
}

impl SettingsHost {
    fn state(&self) -> &Arc<AppState> {
        self.app.state()
    }

    /// Record what an action did, for the 关于 page.
    fn note(&self, text: impl Into<String>) {
        *self.state().last_action.write() = text.into();
    }
}

impl Host for SettingsHost {
    fn config(&self) -> Config {
        self.state().config.get()
    }

    /// The Windows apps-light-theme setting.
    fn system_is_light(&self) -> bool {
        system_is_light()
    }

    fn system_theme_changed(&self) {
        beautify_taskbar::theme::invalidate_cache();
    }

    fn update(&self, config: Config) -> Config {
        let state = self.state();
        state.widget.set_lyric_width_preview(false);
        crate::flyout::hide_size_preview(&self.app);
        let applied = match state.config.update(|current| *current = config) {
            Ok(applied) => applied,
            Err(e) => {
                // The save failed, so the running config is what the modules
                // still have. Hand that back rather than the rejected value, or
                // the page would show a setting that is not in force.
                tracing::error!("saving configuration: {e}");
                state.config.get()
            }
        };
        state.apply_config(&applied);
        crate::sync_side_effects(&self.app, &applied);
        applied
    }

    /// A slider drag's intermediate values. Apply live visual changes to the
    /// active modules right away without hitting disk or touching registry /
    /// global hotkeys on every pointer move; `update` persists once drag ends.
    fn update_preview(&self, config: Config) -> Config {
        let state = self.state();
        state.config.set(config);
        let applied = state.config.get();
        if state.started.load(std::sync::atomic::Ordering::Acquire) {
            if state.widget.is_enabled(&applied) && state.widget.is_running() {
                let _ = state.widget.apply(&applied);
            }
            if state.taskbar.is_enabled(&applied) && state.taskbar.is_running() {
                let _ = state.taskbar.apply(&applied);
            }
            if state.media.is_enabled(&applied) {
                let _ = state.media.apply(&applied);
            }
            if state.airpods.is_enabled(&applied) {
                let _ = state.airpods.apply(&applied);
            }
        }
        crate::flyout::sync_with_config(&self.app, &applied);
        applied
    }

    fn update_preview_for(&self, config: Config, path: &str) -> Config {
        let state = self.state();
        let preview_lyric_width = path == "widget.lyric_max_width";
        let preview_flyout_size = path == "widget.flyout_width" || path == "widget.flyout_height";
        state.widget.set_lyric_width_preview(preview_lyric_width);
        let applied = self.update_preview(config);
        if preview_flyout_size {
            crate::flyout::show_size_preview(&self.app, &applied);
        } else {
            crate::flyout::hide_size_preview(&self.app);
        }
        applied
    }

    fn status(&self) -> StatusText {
        let state = self.state();
        let config = state.config.get();
        let mut status = StatusText::default();

        if config.clipboard.enabled {
            if !config.widget.enabled {
                status.clipboard = "小组件栏未开启".into();
                status.clipboard_tone = beautify_settings::Tone::Off;
            } else if let Some(store) = state.clipboard.store() {
                match store.stats() {
                    Ok((total, pinned, bytes)) => {
                        status.clipboard = format!(
                            "{total} 条（收藏 {pinned}）· {}",
                            beautify_core::human_bytes(bytes.max(0) as u64)
                        );
                        status.clipboard_tone = beautify_settings::Tone::On;
                    }
                    Err(e) => {
                        status.clipboard = format!("读取失败：{e}");
                        status.clipboard_tone = beautify_settings::Tone::Warn;
                    }
                }
            } else {
                status.clipboard = "数据库不可用".into();
                status.clipboard_tone = beautify_settings::Tone::Warn;
            }
        }

        let (version_summary, update_available) = state
            .update_status
            .read()
            .version_summary(env!("CARGO_PKG_VERSION"));
        status.update_available = update_available;
        status.set_info(InfoKey::Version, version_summary);
        status.set_info(
            InfoKey::ConfigPath,
            state.config.path().display().to_string(),
        );
        status.set_info(
            InfoKey::DataDir,
            beautify_core::paths::data_dir().display().to_string(),
        );
        status.set_info(
            InfoKey::LogsDir,
            beautify_core::paths::logs_dir().display().to_string(),
        );

        let ap = state.airpods.snapshot();
        let ap_summary = if ap.is_active() {
            let conn = if ap.connected {
                "已连接"
            } else {
                "BLE 附近"
            };
            format!("{} · {conn} · {}", ap.display_name(), ap.compact_label())
        } else {
            "未检测到活跃耳机（BLE 监听中）".to_string()
        };
        status.set_info(InfoKey::AirPodsStatus, ap_summary);

        let last = state.last_action.read().clone();
        status.set_info(
            InfoKey::LastAction,
            if last.is_empty() {
                "还没有执行过操作".to_string()
            } else {
                last
            },
        );
        status
    }

    fn action(&self, action: ActionId) {
        let state = self.state();
        match action {
            ActionId::TestLyricProvider => match test_lyric_provider_impl(state) {
                Ok(message) | Err(message) => self.note(message),
            },
            ActionId::OpenLyricsDir => self.note(reveal(&beautify_core::paths::lyrics_dir())),
            ActionId::OpenDataDir => self.note(reveal(&beautify_core::paths::data_dir())),
            ActionId::OpenLogsDir => self.note(reveal(&beautify_core::paths::logs_dir())),
            ActionId::ClearClipboardUnpinned | ActionId::ClearClipboardAll => {
                let include_pinned = action == ActionId::ClearClipboardAll;
                match state.clipboard.store() {
                    Some(store) => match store.clear(include_pinned) {
                        Ok(removed) => {
                            state.bus.publish(&beautify_core::Event::ClipboardChanged);
                            self.note(format!("已删除 {removed} 条剪贴板记录"));
                        }
                        Err(e) => self.note(format!("清理失败：{e}")),
                    },
                    None => self.note("剪贴板数据库不可用"),
                }
            }
            ActionId::ExportTodosMarkdown | ActionId::ExportTodosJson => {
                let markdown = action == ActionId::ExportTodosMarkdown;
                let exported = state.todo.store().map(|store| {
                    if markdown {
                        store.export_markdown()
                    } else {
                        store.export_json()
                    }
                });
                match exported {
                    Some(Ok(text)) => {
                        let copied = state
                            .clipboard
                            .write(beautify_clipboard::store::ClipKind::Text, &text, "")
                            .is_ok();
                        self.note(if copied {
                            format!("已复制 {} 字符到剪贴板", text.chars().count())
                        } else {
                            "剪贴板被其它程序占用，导出失败".to_string()
                        });
                    }
                    Some(Err(e)) => self.note(format!("导出失败：{e}")),
                    None => self.note("任务清单数据库不可用"),
                }
            }
            ActionId::StartSnip => {
                let config = state.config.get();
                match snip::start(&self.app) {
                    Ok(()) => self.note(format!(
                        "已开始截图（遮罩 {:.0}%）",
                        config.snip.dim * 100.0
                    )),
                    Err(message) => self.note(message),
                }
            }
            ActionId::CloseAllPins => {
                beautify_snip::close_all_pins();
                self.note("已关闭全部贴图");
            }
            ActionId::InstallAgentHooks => match beautify_agent::hooks::install_for_current_exe() {
                Ok(report) => self.note(report.summary(true)),
                Err(err) => self.note(format!("配置钩子失败：{err}")),
            },
            ActionId::RemoveAgentHooks => match beautify_agent::hooks::remove_for_current_user() {
                Ok(report) => self.note(report.summary(false)),
                Err(err) => self.note(format!("清理钩子失败：{err}")),
            },
            ActionId::ResetIslandPosition => {
                let applied = match state.config.update(|current| {
                    current.island.offset_x = 0;
                    current.island.offset_y = 0;
                }) {
                    Ok(applied) => applied,
                    Err(e) => {
                        tracing::error!("resetting island position: {e}");
                        self.note(format!("重置位置失败：{e}"));
                        return;
                    }
                };
                state.apply_config(&applied);
                self.note("已重置灵动岛位置");
            }
            ActionId::AirPodsSwitchAudio => match state.airpods.switch_audio_to_airpods() {
                Ok(name) => self.note(format!("已切换输出至：{name}")),
                Err(err) => self.note(err),
            },
            ActionId::CheckUpdate => {
                crate::update::check_manual(&self.app);
                self.note("正在检查版本更新");
            }
            ActionId::InstallUpdate => {
                crate::update::check_for_update(&self.app);
                self.note("已发起版本更新");
            }
            // The window closes itself for this one; going through `shutdown`
            // keeps the tray and the module teardown in one place.
            ActionId::Quit => crate::shutdown(&self.app),
        }
    }

    fn copy_text(&self, text: &str) {
        let copied = beautify_clipboard::writeback::put(
            windows::Win32::Foundation::HWND::default(),
            beautify_clipboard::store::ClipKind::Text,
            text,
            "",
        )
        .is_ok();
        if !copied {
            tracing::warn!("could not copy a settings field to the clipboard");
        }
    }

    fn paste_text(&self) -> Option<String> {
        beautify_clipboard::capture::clipboard_text()
    }

    fn audio_devices(&self) -> beautify_settings::Devices {
        let flow = |flow: beautify_audio::Flow| {
            beautify_audio::device::list(flow)
                .unwrap_or_default()
                .into_iter()
                .map(|d| beautify_settings::DeviceInfo {
                    id: d.id,
                    name: d.name,
                    kind: d.kind.label().to_string(),
                    is_default: d.is_default,
                })
                .collect()
        };
        beautify_settings::Devices {
            speakers: flow(beautify_audio::Flow::Render),
            microphones: flow(beautify_audio::Flow::Capture),
        }
    }
}

/// The Windows apps-light-theme setting.
///
/// Shared with the flyout panel, which has to resolve `主题 = 跟随系统` the same
/// way this window does. The read lives in `beautify-taskbar` so the whole
/// process shares one memoised answer — the widget bar asks for it while it
/// draws.
pub fn system_is_light() -> bool {
    beautify_taskbar::theme::apps_use_light_theme()
}

/// Fetch the configured lyric provider with the current track and describe the
/// outcome so the settings page can say *why* lyrics are empty.
pub fn test_lyric_provider_impl(state: &Arc<AppState>) -> Result<String, String> {
    let config = state.config.get();
    let provider = config.media.lyric_provider;
    if !provider.is_online() {
        return Err("当前歌词来源是「关闭」，不会联网查询".into());
    }
    if provider == beautify_core::config::LyricProvider::Custom
        && config.media.online_api.trim().is_empty()
    {
        return Err("自定义接口地址为空".into());
    }

    let snapshot = state.media.snapshot();
    if snapshot.title.trim().is_empty() {
        return Err("当前没有正在播放的曲目，无法测试".into());
    }

    let resolver = beautify_media::lyrics::LyricsResolver::new(
        paths::lyrics_dir(),
        provider,
        config.media.online_api.clone(),
    );

    let lyrics = resolver.lookup_now(
        &snapshot.artist,
        &snapshot.title,
        &snapshot.album,
        &snapshot.source_app,
        snapshot.duration_ms,
    );
    if lyrics.is_empty() {
        Err(format!(
            "「{} - {}」在各来源都没有找到歌词",
            snapshot.title, snapshot.artist
        ))
    } else {
        Ok(format!(
            "成功：{} 提供，共 {} 行",
            lyrics.source,
            lyrics.lines.len()
        ))
    }
}

/// Ask Explorer to open a directory or file path.
fn reveal_path(path: &str) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let verb: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if result.0 as usize <= 32 {
        return Err(format!("could not open {path}"));
    }
    Ok(())
}

/// Open a directory in Explorer and describe it for the 关于 page.
fn reveal(path: &std::path::Path) -> String {
    let shown = path.display().to_string();
    match reveal_path(&shown) {
        Ok(()) => format!("已打开 {shown}"),
        Err(e) => format!("无法打开 {shown}：{e}"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sizes_read_the_way_a_person_writes_them() {
        assert_eq!(beautify_core::human_bytes(0), "0 B");
        assert_eq!(beautify_core::human_bytes(512), "512 B");
        assert_eq!(beautify_core::human_bytes(2048), "2.0 KB");
        assert_eq!(beautify_core::human_bytes(5 * 1024 * 1024), "5.0 MB");
    }
}
