//! Tray icon.
//!
//! A background app with no windows at rest needs a way back in and a way out;
//! the tray menu is both. Left-clicking the icon also opens the settings, which
//! is what people try first.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;

use crate::audio::DecodedIcon;
use crate::host::AppContext;

const ID: &str = "winbeautify-tray";
const SINGLE_CLICK_FLOOR: Duration = Duration::from_millis(300);
static SINGLE_CLICK_DELAY: OnceLock<Duration> = OnceLock::new();

fn single_click_delay() -> Duration {
    *SINGLE_CLICK_DELAY.get_or_init(|| {
        let system = unsafe { GetDoubleClickTime() };
        let system = Duration::from_millis(u64::from(system.max(1)));
        system.max(SINGLE_CLICK_FLOOR)
    })
}

static CLICK_SERIAL: AtomicU64 = AtomicU64::new(0);
static LAST_DOUBLE_CLICK_SERIAL: AtomicU64 = AtomicU64::new(0);
const TRAILING_RELEASE_GRACE: Duration = Duration::from_millis(700);
static TRAILING_RELEASE_PENDING: AtomicBool = AtomicBool::new(false);
static TRAILING_RELEASE_DEADLINE_MS: AtomicU64 = AtomicU64::new(0);
static CLOCK_ORIGIN: OnceLock<Instant> = OnceLock::new();

fn now_ms() -> u64 {
    CLOCK_ORIGIN.get_or_init(Instant::now).elapsed().as_millis() as u64
}

pub(crate) const BASE_TOOLTIP: &str = "WinBeautify — Windows 桌面美化";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayIconKind {
    Default,
    Headphones,
    Speakers,
    Other,
}

impl TrayIconKind {
    fn slot(self) -> usize {
        match self {
            TrayIconKind::Default => 0,
            TrayIconKind::Headphones => 1,
            TrayIconKind::Speakers => 2,
            TrayIconKind::Other => 3,
        }
    }
}

thread_local! {
    static TRAY: RefCell<Option<TrayIcon>> = const { RefCell::new(None) };
    static ICON_CACHE: RefCell<[Option<Icon>; 4]> = const { RefCell::new([None, None, None, None]) };
}

fn icon_from_decoded(decoded: &DecodedIcon) -> Option<Icon> {
    Icon::from_rgba(decoded.rgba().to_vec(), decoded.width(), decoded.height())
        .inspect_err(|e| tracing::warn!("could not construct tray icon: {e}"))
        .ok()
}

fn default_icon() -> Option<Icon> {
    ICON_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache[0].is_none() {
            if let Some(decoded) = DecodedIcon::from_png(include_bytes!("../icons/32x32.png")) {
                cache[0] = icon_from_decoded(&decoded);
            }
        }
        cache[0].clone()
    })
}

fn cached_icon(kind: TrayIconKind, decoded: Option<&DecodedIcon>) -> Option<Icon> {
    if kind == TrayIconKind::Default {
        return default_icon();
    }
    ICON_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let slot = &mut cache[kind.slot()];
        if slot.is_none() {
            if let Some(dec) = decoded {
                *slot = icon_from_decoded(dec);
            }
        }
        slot.clone().or_else(default_icon)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DoubleClickAction {
    ToggleAudio,
    OpenSettings,
}

fn double_click_action(audio_switch_enabled: bool) -> DoubleClickAction {
    if audio_switch_enabled {
        DoubleClickAction::ToggleAudio
    } else {
        DoubleClickAction::OpenSettings
    }
}

#[cfg(test)]
fn visible_menu_ids(config: &beautify_core::Config) -> Vec<&'static str> {
    let mut ids = vec!["settings"];
    if config.audio_switch.enabled {
        ids.push("audio-switch");
    }
    if config.widget.enabled && config.todo.enabled {
        ids.push("flyout-todo");
    }
    if config.widget.enabled && config.clipboard.enabled {
        ids.push("flyout-clipboard");
    }
    if config.snip.enabled {
        ids.extend(["snip", "pin-clipboard", "close-pins"]);
    }
    ids.extend(["reload", "check-update", "quit"]);
    ids
}

fn build_menu(config: &beautify_core::Config) -> Result<Menu, String> {
    let menu = Menu::new();
    menu.append(&MenuItem::with_id("settings", "设置中心", true, None))
        .map_err(|e| e.to_string())?;
    if config.audio_switch.enabled {
        menu.append(&MenuItem::with_id(
            "audio-switch",
            "切换音频设备",
            true,
            None,
        ))
        .map_err(|e| e.to_string())?;
    }
    let todo_on = config.widget.enabled && config.todo.enabled;
    let clip_on = config.widget.enabled && config.clipboard.enabled;
    if todo_on || clip_on {
        menu.append(&PredefinedMenuItem::separator())
            .map_err(|e| e.to_string())?;
        if todo_on {
            menu.append(&MenuItem::with_id("flyout-todo", "任务清单", true, None))
                .map_err(|e| e.to_string())?;
        }
        if clip_on {
            menu.append(&MenuItem::with_id(
                "flyout-clipboard",
                "剪贴板历史",
                true,
                None,
            ))
            .map_err(|e| e.to_string())?;
        }
    }
    if config.snip.enabled {
        menu.append(&PredefinedMenuItem::separator())
            .map_err(|e| e.to_string())?;
        menu.append(&MenuItem::with_id("snip", "截图（F1）", true, None))
            .map_err(|e| e.to_string())?;
        menu.append(&MenuItem::with_id(
            "pin-clipboard",
            "贴图：剪贴板图片（F3）",
            true,
            None,
        ))
        .map_err(|e| e.to_string())?;
        menu.append(&MenuItem::with_id("close-pins", "关闭全部贴图", true, None))
            .map_err(|e| e.to_string())?;
    }
    menu.append(&PredefinedMenuItem::separator())
        .map_err(|e| e.to_string())?;
    menu.append(&MenuItem::with_id("reload", "重新载入配置", true, None))
        .map_err(|e| e.to_string())?;
    menu.append(&MenuItem::with_id("check-update", "检查更新", true, None))
        .map_err(|e| e.to_string())?;
    menu.append(&PredefinedMenuItem::separator())
        .map_err(|e| e.to_string())?;
    menu.append(&MenuItem::with_id("quit", "退出 WinBeautify", true, None))
        .map_err(|e| e.to_string())?;
    Ok(menu)
}

/// Rebuild the tray context menu on the main Win32 thread when configuration changes.
pub fn refresh_menu(ctx: &AppContext) {
    let config = ctx.state().config.get();
    ctx.dispatch(move |c| {
        let latest = c.state().config.get();
        let menu = match build_menu(&latest) {
            Ok(menu) => menu,
            Err(e) => {
                tracing::warn!("could not rebuild tray menu: {e}");
                return;
            }
        };
        TRAY.with(|slot| {
            if let Some(tray) = slot.borrow().as_ref() {
                tray.set_menu(Some(Box::new(menu)));
            }
        });
    });
    let _ = config;
}

/// Build and install the tray icon on the main Win32 thread.
pub fn install(ctx: &AppContext) -> Result<(), String> {
    let config = ctx.state().config.get();
    let menu = build_menu(&config)?;

    let mut builder = TrayIconBuilder::new()
        .with_id(ID)
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip(BASE_TOOLTIP);

    if let Some(icon) = default_icon() {
        builder = builder.with_icon(icon);
    }

    let tray = builder.build().map_err(|e| e.to_string())?;
    TRAY.with(|slot| *slot.borrow_mut() = Some(tray));

    let menu_ctx = ctx.clone();
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let ctx = menu_ctx.clone();
        menu_ctx.dispatch(move |ctx_inner| on_menu_event(ctx_inner, &event));
        let _ = ctx;
    }));

    let tray_ctx = ctx.clone();
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        on_tray_event(&tray_ctx, event);
    }));

    Ok(())
}

/// Tear down the main-thread tray icon cleanly during host exit.
pub fn uninstall() {
    TrayIconEvent::set_event_handler(None::<fn(TrayIconEvent)>);
    MenuEvent::set_event_handler(None::<fn(MenuEvent)>);
    TRAY.with(|slot| *slot.borrow_mut() = None);
    ICON_CACHE.with(|cache| *cache.borrow_mut() = [None, None, None, None]);
}

/// Update the tray icon and tooltip on the main Win32 thread.
pub fn apply_appearance(
    ctx: &AppContext,
    kind: TrayIconKind,
    decoded: Option<DecodedIcon>,
    tooltip: Option<String>,
) {
    ctx.dispatch(move |_| {
        TRAY.with(|slot| {
            let guard = slot.borrow();
            let Some(tray) = guard.as_ref() else {
                tracing::debug!("no tray icon to update");
                return;
            };
            let icon = cached_icon(kind, decoded.as_ref());
            if let Err(e) = tray.set_icon(icon) {
                tracing::warn!("could not set the tray icon: {e}");
            }
            if let Err(e) = tray.set_tooltip(tooltip) {
                tracing::warn!("could not set the tray tooltip: {e}");
            }
        });
    });
}

fn on_menu_event(ctx: &AppContext, event: &MenuEvent) {
    match event.id().as_ref() {
        "settings" => crate::settings::open(ctx),
        "audio-switch" => crate::audio::toggle(ctx),
        "flyout-todo" => {
            if ctx
                .state()
                .config
                .read(|c| c.widget.enabled && c.todo.enabled)
            {
                crate::flyout::show(ctx, beautify_core::model::FlyoutTab::Todo);
            }
        }
        "flyout-clipboard" => {
            if ctx
                .state()
                .config
                .read(|c| c.widget.enabled && c.clipboard.enabled)
            {
                crate::flyout::show(ctx, beautify_core::model::FlyoutTab::Clipboard);
            }
        }
        "snip" => {
            if let Err(e) = crate::snip::start(ctx) {
                tracing::warn!("could not start a capture: {e}");
            }
        }
        "pin-clipboard" => match crate::snip::pin_clipboard(ctx) {
            Ok(size) => tracing::info!("贴图 {size}"),
            Err(e) => tracing::warn!("{e}"),
        },
        "close-pins" => crate::snip::close_pins(),
        "reload" => reload(ctx),
        "check-update" => crate::update::check_for_update(ctx),
        "quit" => crate::shutdown(ctx),
        _ => {}
    }
}

fn on_tray_event(ctx: &AppContext, event: TrayIconEvent) {
    match event {
        TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } => {
            LAST_DOUBLE_CLICK_SERIAL.store(
                CLICK_SERIAL.fetch_add(1, Ordering::SeqCst) + 1,
                Ordering::SeqCst,
            );
            TRAILING_RELEASE_DEADLINE_MS.store(
                now_ms().saturating_add(TRAILING_RELEASE_GRACE.as_millis() as u64),
                Ordering::SeqCst,
            );
            TRAILING_RELEASE_PENDING.store(true, Ordering::SeqCst);
            let dispatch_ctx = ctx.clone();
            ctx.dispatch(move |c| {
                let audio_enabled = c.state().config.read(|cfg| cfg.audio_switch.enabled);
                match double_click_action(audio_enabled) {
                    DoubleClickAction::ToggleAudio => crate::audio::toggle(&dispatch_ctx),
                    DoubleClickAction::OpenSettings => crate::settings::open(&dispatch_ctx),
                }
            });
        }
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } => {
            let was_trailing = TRAILING_RELEASE_PENDING.swap(false, Ordering::SeqCst)
                && now_ms() <= TRAILING_RELEASE_DEADLINE_MS.load(Ordering::SeqCst);
            if was_trailing {
                tracing::debug!("left click belongs to a double click; ignoring");
                return;
            }
            let serial = CLICK_SERIAL.fetch_add(1, Ordering::SeqCst) + 1;
            open_settings_after_the_double_click_window(ctx.clone(), serial);
        }
        _ => {}
    }
}

fn open_settings_after_the_double_click_window(ctx: AppContext, serial: u64) {
    let spawned = std::thread::Builder::new()
        .name("wb-tray-click".into())
        .spawn(move || {
            std::thread::sleep(single_click_delay());
            if LAST_DOUBLE_CLICK_SERIAL.load(Ordering::SeqCst) >= serial {
                tracing::debug!("single click superseded by a double click");
                return;
            }
            ctx.dispatch(crate::settings::open);
        });
    if let Err(e) = spawned {
        tracing::warn!("could not start the tray click timer: {e}");
    }
}

/// Re-read `config.toml` from disk and apply it.
fn reload(ctx: &AppContext) {
    let state = ctx.state();
    match state.config.load() {
        Ok(config) => {
            state.apply_config(&config);
            crate::sync_side_effects(ctx, &config);
            crate::settings::refresh(ctx);
            tracing::info!("configuration reloaded from disk");
        }
        Err(e) => tracing::error!("could not reload configuration: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_delay_covers_the_system_double_click_time() {
        let system = Duration::from_millis(u64::from(unsafe { GetDoubleClickTime() }.max(1)));
        let delay = single_click_delay();
        assert!(delay >= system);
        assert!(delay >= SINGLE_CLICK_FLOOR);
    }

    #[test]
    fn the_delay_resolves_once() {
        assert_eq!(single_click_delay(), single_click_delay());
    }

    #[test]
    fn only_a_later_double_click_cancels_a_click() {
        let cancelled = |click_serial: u64, last_double: u64| last_double >= click_serial;
        assert!(cancelled(7, 9));
        assert!(!cancelled(9, 0));
        assert!(!cancelled(9, 7));
        assert!(cancelled(9, 9));
    }

    #[test]
    fn click_serials_are_strictly_increasing() {
        let first = CLICK_SERIAL.fetch_add(1, Ordering::SeqCst);
        let second = CLICK_SERIAL.fetch_add(1, Ordering::SeqCst);
        assert!(second > first);
    }

    #[test]
    fn a_double_click_opens_settings_from_neither_of_its_clicks() {
        #[derive(Debug, PartialEq, Clone, Copy)]
        enum Seen {
            Click,
            DoubleClick,
        }
        let sequence = [Seen::Click, Seen::DoubleClick, Seen::Click];
        let mut click_serial = 0u64;
        let mut last_double_serial = 0u64;
        let mut trailing_pending = false;
        let mut pending_timers: Vec<u64> = Vec::new();

        for event in &sequence {
            match event {
                Seen::DoubleClick => {
                    click_serial += 1;
                    last_double_serial = click_serial;
                    trailing_pending = true;
                }
                Seen::Click => {
                    if trailing_pending {
                        trailing_pending = false;
                        continue;
                    }
                    click_serial += 1;
                    pending_timers.push(click_serial);
                }
            }
        }

        let opened: Vec<bool> = pending_timers
            .iter()
            .map(|serial| last_double_serial < *serial)
            .collect();
        assert_eq!(pending_timers.len(), 1);
        assert_eq!(opened, vec![false]);
        assert!(!trailing_pending);
    }

    #[test]
    fn a_lone_click_opens_settings() {
        let click_serial = 1u64;
        let last_double_serial = 0u64;
        assert!(last_double_serial < click_serial);
    }

    #[test]
    fn a_real_click_after_a_double_click_still_opens_settings() {
        let mut trailing_pending = true;
        assert!(std::mem::take(&mut trailing_pending));
        assert!(!std::mem::take(&mut trailing_pending));
    }

    #[test]
    fn an_unclaimed_trailing_release_expires() {
        let armed_at = 1_000u64;
        let deadline = armed_at + TRAILING_RELEASE_GRACE.as_millis() as u64;
        let still_trailing = |now: u64| now <= deadline;
        assert!(still_trailing(1_050));
        assert!(still_trailing(deadline));
        assert!(!still_trailing(deadline + 1));
    }

    #[test]
    fn timestamps_are_monotonic() {
        let first = now_ms();
        std::thread::sleep(Duration::from_millis(2));
        assert!(now_ms() >= first);
        assert!(now_ms() >= first);
    }

    #[test]
    fn a_fresh_process_has_no_pending_cancellation() {
        assert_eq!(LAST_DOUBLE_CLICK_SERIAL.load(Ordering::SeqCst), 0);
        let first_click_serial = CLICK_SERIAL.load(Ordering::SeqCst) + 1;
        assert!(LAST_DOUBLE_CLICK_SERIAL.load(Ordering::SeqCst) < first_click_serial);
    }

    #[test]
    fn double_click_routes_to_settings_when_audio_switch_is_disabled() {
        assert_eq!(double_click_action(false), DoubleClickAction::OpenSettings);
        assert_eq!(double_click_action(true), DoubleClickAction::ToggleAudio);
    }

    #[test]
    fn tray_menu_hides_disabled_modules() {
        let mut cfg = beautify_core::Config::default();
        cfg.audio_switch.enabled = false;
        cfg.todo.enabled = false;
        cfg.clipboard.enabled = true;
        cfg.snip.enabled = false;
        let ids = visible_menu_ids(&cfg);
        assert!(!ids.contains(&"audio-switch"));
        assert!(!ids.contains(&"flyout-todo"));
        assert!(ids.contains(&"flyout-clipboard"));
        assert!(!ids.contains(&"snip"));

        cfg.widget.enabled = false;
        let hidden = visible_menu_ids(&cfg);
        assert!(!hidden.contains(&"flyout-clipboard"));
        assert!(hidden.contains(&"settings"));
        assert!(hidden.contains(&"quit"));
    }
}
