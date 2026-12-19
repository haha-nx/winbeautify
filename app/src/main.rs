//! WinBeautify — entry point.
//!
//! Startup order matters:
//!
//! 0. Handle `--update-finish` when spawned as a detached self-update helper.
//! 1. Take the session's single-instance mutex. A launch that finds one already
//!    held asks the running copy to show itself and exits — see [`instance`].
//! 2. Load (or repair) the configuration, then install logging at the level it
//!    asks for.
//! 3. Build the module graph, start the native Win32 host message loop, start
//!    enabled modules, install the tray icon, subscribe events and hotkeys.
//!
//! Shutdown is the reverse: drop the tray, unregister hotkeys, stop the
//! modules — which restores the taskbar — and only then let the process exit.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod autostart;
mod flyout;
mod host;
mod hotkeys;
mod instance;
mod settings;
mod snip;
mod state;
mod tray;
mod update;
mod win;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use beautify_core::config::ConfigManager;
use beautify_core::event::Event;
use beautify_core::{paths, APP_NAME};
use beautify_media::session::Command as MediaCommand;
use beautify_widget::{TransportAction, WidgetAction};
use host::AppContext;
use state::AppState;

fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let log_dir = paths::logs_dir();
        let _ = std::fs::create_dir_all(&log_dir);
        let log_path = log_dir.join("panic.log");
        let thread = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_string();
        let bt = std::backtrace::Backtrace::force_capture();
        let msg = format!(
            "[ts_ms={}] thread={thread} {info}\n{bt}\n\n",
            beautify_core::now_millis()
        );
        const PANIC_LOG_MAX_BYTES: u64 = 1024 * 1024;
        if std::fs::metadata(&log_path)
            .map(|m| m.len() >= PANIC_LOG_MAX_BYTES)
            .unwrap_or(false)
        {
            let archive = log_dir.join("panic.1.log");
            let _ = std::fs::remove_file(&archive);
            let _ = std::fs::rename(&log_path, &archive);
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            use std::io::Write;
            let _ = file.write_all(msg.as_bytes());
        }
        default_hook(info);
    }));
}

fn main() {
    install_panic_hook();
    if let Some(code) = update::helper_main(std::env::args().skip(1)) {
        std::process::exit(code);
    }
    if let Some(code) = beautify_agent::pipe::cli_main(std::env::args().skip(1)) {
        std::process::exit(code);
    }

    if !instance::claim() {
        instance::activate_running();
        return;
    }

    let config_path = paths::config_path();
    if let Err(e) = paths::ensure_dirs() {
        eprintln!(
            "{APP_NAME}: cannot create {}: {e}",
            paths::data_dir().display()
        );
    }

    let manager = Arc::new(ConfigManager::new(config_path));
    let config = match manager.load() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("{APP_NAME}: falling back to defaults ({e})");
            manager.set(Default::default());
            manager.get()
        }
    };
    beautify_core::logging::init(&config.ui.log_level, config.ui.file_logging);
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "starting {APP_NAME}");

    update::cleanup_leftovers();

    let state = AppState::new(Arc::clone(&manager));
    let ctx = AppContext::new(Arc::clone(&state));

    ctx.run_event_loop(|ready_ctx| {
        wire_widget_actions(ready_ctx);
        bridge_events(ready_ctx);
        ready_ctx.state().taskbar.set_external_window_events(true);
        ready_ctx.state().widget.set_external_window_events(true);
        beautify_widget::island::window::set_outside_hook_host(
            host::request_island_outside_hook_install,
            host::request_island_outside_hook_uninstall,
        );
        ready_ctx.state().start_modules();
        push_widget_state(ready_ctx);

        beautify_snip::on_pins_changed({
            let ctx = ready_ctx.clone();
            move || ctx.dispatch(flyout::refresh)
        });

        if let Err(e) = tray::install(ready_ctx) {
            tracing::error!("tray icon unavailable: {e}");
        }
        match beautify_audio::watch_default_device({
            let bus = ready_ctx.state().bus.clone();
            move || bus.publish(&Event::AudioDeviceChanged)
        }) {
            Ok(watcher) => *ready_ctx.state().device_watcher.lock() = Some(watcher),
            Err(e) => tracing::warn!("audio device watcher unavailable: {e}"),
        }

        instance::watch(ready_ctx);
        crate::sync_side_effects(ready_ctx, &manager.get());

        let autostart_actual = autostart::current().is_some();
        if autostart_actual != manager.read(|c| c.general.autostart) {
            let _ = manager.update(|c| c.general.autostart = autostart_actual);
        }

        let launch_args: Vec<String> = std::env::args().collect();
        if should_open_settings_on_start(manager.read(|c| c.general.start_minimized), &launch_args)
        {
            settings::open(ready_ctx);
        }
    });

    state.stop_modules();
    tracing::info!("{APP_NAME} stopped");
}

fn wire_widget_actions(ctx: &AppContext) {
    let media_for_pos = Arc::clone(&ctx.state().media);
    ctx.state()
        .widget
        .set_position_provider(move || media_for_pos.position_ms());

    let handle = ctx.clone();
    ctx.state().widget.set_action_handler(move |action| {
        handle.dispatch(move |ctx| match action {
            WidgetAction::ToggleFlyout => {
                let state = ctx.state();
                let visible = state.flyout_visible.load(Ordering::Acquire);
                let current_is_airpods =
                    *state.flyout_tab.read() == beautify_core::model::FlyoutTab::AirPods;
                if visible && !current_is_airpods {
                    flyout::hide(ctx);
                } else {
                    let config = state.config.get();
                    let preferred = *state.flyout_main_tab.read();
                    if let Some(tab) = flyout::resolve_main_tab(&config, preferred) {
                        flyout::show(ctx, tab);
                    }
                }
            }
            WidgetAction::HideFlyout => flyout::hide(ctx),
            WidgetAction::Transport(action) => {
                let command = match action {
                    TransportAction::Previous => MediaCommand::Previous,
                    TransportAction::Toggle => MediaCommand::Toggle,
                    TransportAction::Next => MediaCommand::Next,
                };
                ctx.state().media.control(command);
            }
            WidgetAction::Seek(pos_ms) => {
                ctx.state().media.control(MediaCommand::Seek(pos_ms));
            }
            WidgetAction::ActivateAgent(task_id) => {
                let _ = ctx.state().agent.activate_task(&task_id);
            }
            WidgetAction::ToggleAirPodsFlyout => {
                let state = ctx.state();
                let visible = state.flyout_visible.load(Ordering::Acquire);
                let current_is_airpods =
                    *state.flyout_tab.read() == beautify_core::model::FlyoutTab::AirPods;
                if visible && current_is_airpods {
                    flyout::hide(ctx);
                } else {
                    flyout::show(ctx, beautify_core::model::FlyoutTab::AirPods);
                }
            }
            WidgetAction::ConnectAirPods => flyout::connect_airpods(ctx),
            WidgetAction::SwitchAudioToAirPods => flyout::switch_airpods_audio(ctx),
            WidgetAction::DismissAirPodsPopup => {
                ctx.state().airpods.dismiss_popup();
            }
        });
    });
}

fn sync_flyout_state(ctx: &AppContext) {
    let state = ctx.state();
    let visible = state.flyout_visible.load(Ordering::Acquire);
    state.widget.set_flyout_open(visible);
}

pub fn push_widget_state(ctx: &AppContext) {
    let state = ctx.state();
    let config = state.config.get();
    if config.media.enabled && (config.widget.enabled || config.media_uses_island()) {
        state.widget.set_media(Arc::new(state.media.snapshot()));
        let index = state.media.lyric_index();
        state.widget.set_lyrics(state.media.lyrics(), index);
    } else {
        state.widget.set_media(Arc::default());
        state.widget.set_lyrics(Default::default(), None);
    }
    if config.island.enabled && config.island.agent_enabled {
        state.widget.set_agents(Arc::new(state.agent.snapshot()));
    } else {
        state.widget.set_agents(Arc::default());
    }
    if config.airpods.enabled {
        state.widget.set_airpods(state.airpods.snapshot());
    } else {
        state.widget.set_airpods(Arc::default());
    }
    sync_flyout_state(ctx);
    if !config.widget.enabled {
        state.widget.set_open_tasks(0);
        return;
    }
    if config.todo.enabled {
        if let Some(store) = state.todo.store() {
            if let Ok(count) = store.open_count() {
                state.widget.set_open_tasks(count);
            }
        }
    } else {
        state.widget.set_open_tasks(0);
    }
}

fn bridge_events(ctx: &AppContext) {
    let handle = ctx.clone();
    let state = ctx.state();
    let subscription = state.bus.subscribe(move |event| {
        let state = handle.state();
        if state.is_shutting_down() {
            return;
        }
        match event {
            Event::TaskbarChanged(taskbar) => {
                *state.taskbar_state.write() = taskbar.as_ref().clone();
                crate::settings::refresh(&handle);
                let width = win::current_widget_width(state);
                win::reposition_widget(state, width);
            }
            Event::ClipboardChanged => {
                flyout::refresh(&handle);
            }
            Event::TodoChanged => {
                if state.config.read(|c| c.widget.enabled && c.todo.enabled) {
                    if let Some(store) = state.todo.store() {
                        if let Ok(count) = store.open_count() {
                            state.widget.set_open_tasks(count);
                        }
                    }
                } else {
                    state.widget.set_open_tasks(0);
                }
                flyout::refresh(&handle);
            }
            Event::ThemeChanged | Event::ConfigChanged => {
                flyout::refresh(&handle);
                settings::refresh(&handle);
            }
            Event::AudioDeviceChanged => {
                state.media.notify_audio_device_changed();
                crate::audio::refresh_tray_icon(&handle);
                crate::settings::refresh(&handle);
            }
            Event::SystemResumed => {
                state.media.notify_audio_device_changed();
                state.taskbar.notify_window_event(true);
                state.widget.notify_window_event(true);
                let width = win::current_widget_width(state);
                win::reposition_widget(state, width);
                crate::audio::refresh_tray_icon(&handle);
                crate::settings::refresh(&handle);
            }
            Event::DisplayTopologyChanged => {
                state.taskbar.notify_window_event(true);
                state.widget.notify_window_event(true);
                let width = win::current_widget_width(state);
                win::reposition_widget(state, width);
                flyout::refresh(&handle);
                settings::refresh(&handle);
            }
            Event::ModuleFaulted { module, message } => {
                tracing::error!(module, "showing fault toast: {message}");
                state
                    .toast
                    .show(&format!("模块 {module} 异常已暂停"), message);
            }
            Event::AirPodsChanged(_) => {
                flyout::refresh(&handle);
                settings::refresh(&handle);
            }
            Event::MediaChanged(_)
            | Event::LyricsChanged(_)
            | Event::LyricLineChanged { .. }
            | Event::Spectrum(_)
            | Event::AgentChanged(_) => {}
        }
    });
    state.subscriptions.lock().push(subscription);
}

pub fn sync_side_effects(ctx: &AppContext, config: &beautify_core::Config) {
    autostart::sync(config.general.autostart);
    hotkeys::refresh(ctx, config);
    flyout::sync_with_config(ctx, config);
    sync_flyout_state(ctx);
    push_widget_state(ctx);
    crate::audio::refresh_tray_icon(ctx);
    crate::tray::refresh_menu(ctx);
    crate::update::auto_check_if_enabled(ctx, config.general.auto_check_update);
}

pub fn should_open_settings_on_start(start_minimized: bool, args: &[String]) -> bool {
    if start_minimized {
        return false;
    }
    !args
        .iter()
        .skip(1)
        .any(|a| a == autostart::AUTOSTART_ARG || a == update::UPDATED_ARG)
}

/// Tear everything down and exit the host loop. Safe to call more than once.
pub fn shutdown(ctx: &AppContext) {
    let state = ctx.state();
    if state.shutting_down.swap(true, Ordering::AcqRel) {
        return;
    }
    tracing::info!("shutting down");
    crate::flyout::hide(ctx);
    state.stop_modules();
    ctx.request_quit();
}

#[cfg(test)]
mod tests {
    use super::should_open_settings_on_start;

    #[test]
    fn silent_flags_always_suppress_startup_settings_window() {
        assert!(!should_open_settings_on_start(
            false,
            &["winbeautify.exe".into(), "--autostart".into()]
        ));
        assert!(!should_open_settings_on_start(
            false,
            &["winbeautify.exe".into(), "--updated".into()]
        ));
        assert!(should_open_settings_on_start(
            false,
            &["winbeautify.exe".into()]
        ));
        assert!(!should_open_settings_on_start(
            true,
            &["winbeautify.exe".into()]
        ));
    }
}
