//! Native taskbar widget bar.
//!
//! Replaces the WebView2 widget window with a Direct2D one. The reason is
//! memory: any WebView2 window brings a whole Chromium process tree with it
//! (~340 MB measured), while this draws the same pill — launcher, album art,
//! lyric and spectrum — inside the host process for a few megabytes.
//!
//! # Composition
//!
//! * [`state`] is a snapshot of what to show, written by the event bus.
//! * [`layout`] turns that into rectangles. Pure arithmetic, fully tested.
//! * [`theme`] resolves configuration colours into what the painter needs.
//! * [`paint`] draws a frame with Direct2D into a premultiplied-alpha bitmap.
//! * [`surface`] pushes that bitmap to a layered window.
//! * [`window`] owns the window, the message pump, hover and clicks.
//!
//! The module is an ordinary [`beautify_core::Module`], so the host starts and
//! stops it exactly like the taskbar or clipboard modules.

pub use beautify_ui::{canvas, images, scrollbar, surface};

pub mod island;
pub mod layout;
pub mod paint;
pub mod state;
pub mod theme;
pub mod window;

use beautify_core::config::Config;
use beautify_core::event::Event;
use beautify_core::geometry::Rect;
use beautify_core::model::{AgentSnapshot, Lyrics, MediaSnapshot};
use beautify_core::module::{Module, ModuleContext, ModuleResult};
use parking_lot::{Mutex, RwLock};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Arc;

use crate::layout::Transport;
use crate::state::WidgetState;

/// Transport buttons map onto these; the host turns them into media commands,
/// which keeps this crate free of a dependency on `beautify-media`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportAction {
    Previous,
    Toggle,
    Next,
}

/// Something the user did to the bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WidgetAction {
    /// The launcher was clicked.
    ToggleFlyout,
    /// Somewhere else on the bar was clicked while the flyout was open.
    HideFlyout,
    Transport(TransportAction),
    /// Seek active track playback position in milliseconds.
    Seek(i64),
    /// Focus / handle an AI coding agent task row from the Dynamic Island.
    ActivateAgent(String),
    /// Toggle the native taskbar flyout directly onto the AirPods control tab.
    ToggleAirPodsFlyout,
    /// Connect paired AirPods Bluetooth audio (or open system BT pairing settings if unpaired).
    ConnectAirPods,
    /// Route default Windows audio playback to the detected AirPods headset.
    SwitchAudioToAirPods,
    /// Dismiss transient AirPods lid-open banner until the next lid flip.
    DismissAirPodsPopup,
}

impl From<Transport> for TransportAction {
    fn from(value: Transport) -> Self {
        match value {
            Transport::Previous => TransportAction::Previous,
            Transport::Toggle => TransportAction::Toggle,
            Transport::Next => TransportAction::Next,
        }
    }
}

type ActionHandler = Box<dyn Fn(WidgetAction) + Send + Sync>;
type PositionProvider = Arc<dyn Fn() -> i64 + Send + Sync>;

/// State shared between the host thread and the widget's pump thread.
pub struct Shared {
    pub state: RwLock<WidgetState>,
    /// Window handle of the taskbar widget pump, so the host can poke it. Zero when stopped.
    pub hwnd: AtomicIsize,
    /// Window handle of the top-center Dynamic Island pump. Zero when stopped.
    pub island_hwnd: AtomicIsize,
    /// Where the bar currently is, for the flyout to anchor against.
    pub rect: RwLock<Option<Rect>>,
    /// True while hidden due to a foreground fullscreen app/video or empty standby.
    pub hidden: AtomicBool,
    /// When true, the host owns the shared `SetWinEventHook` pair and pushes events
    /// via [`WidgetModule::notify_window_event`] so widget and island skip duplicate hooks.
    pub(crate) external_window_events: AtomicBool,
    action: RwLock<Option<ActionHandler>>,
    position_provider: RwLock<Option<PositionProvider>>,
    /// Bus subscriptions; kept alive here because dropping one unsubscribes.
    subscriptions: Mutex<Vec<beautify_core::Subscription>>,
}

impl Shared {
    pub(crate) fn dispatch(&self, action: WidgetAction) {
        if let Some(handler) = self.action.read().as_ref() {
            handler(action);
        }
    }

    pub(crate) fn current_position_ms(&self) -> i64 {
        if let Some(provider) = self.position_provider.read().as_ref() {
            return provider();
        }
        self.state.read().media.position_ms
    }

    /// Tell both widget and Dynamic Island pump threads that the displayed state changed.
    pub(crate) fn invalidate(&self) {
        for raw in [
            self.hwnd.load(Ordering::Acquire),
            self.island_hwnd.load(Ordering::Acquire),
        ] {
            if raw == 0 {
                continue;
            }
            let hwnd = windows::Win32::Foundation::HWND(raw as *mut core::ffi::c_void);
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                    Some(hwnd),
                    window::WM_APP_DIRTY,
                    windows::Win32::Foundation::WPARAM(0),
                    windows::Win32::Foundation::LPARAM(0),
                );
            }
        }
    }

    /// The snapshot the bar is currently showing.
    pub fn snapshot(&self) -> WidgetState {
        self.state.read().clone()
    }

    /// Record where the bar ended up, so the flyout can anchor to it.
    pub fn set_rect(&self, rect: Option<Rect>) {
        *self.rect.write() = rect;
    }
}

/// The native widget bar + optional decoupled Dynamic Island host.
pub struct WidgetModule {
    shared: Arc<Shared>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    island_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Default for WidgetModule {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetModule {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                state: RwLock::new(WidgetState::new(Config::default())),
                hwnd: AtomicIsize::new(0),
                island_hwnd: AtomicIsize::new(0),
                rect: RwLock::new(None),
                hidden: AtomicBool::new(false),
                external_window_events: AtomicBool::new(false),
                action: RwLock::new(None),
                position_provider: RwLock::new(None),
                subscriptions: Mutex::new(Vec::new()),
            }),
            thread: Mutex::new(None),
            island_thread: Mutex::new(None),
        }
    }

    /// Install the callback that receives launcher, transport, and seek actions.
    ///
    /// Set before [`Module::start`]. Without it the bar still draws, it just
    /// does nothing when clicked.
    pub fn set_action_handler(&self, handler: impl Fn(WidgetAction) + Send + Sync + 'static) {
        *self.shared.action.write() = Some(Box::new(handler));
    }

    /// Provide live interpolated playback position in milliseconds for the expanded
    /// Dynamic Island progress bar and timestamps.
    pub fn set_position_provider(&self, provider: impl Fn() -> i64 + Send + Sync + 'static) {
        *self.shared.position_provider.write() = Some(Arc::new(provider));
    }

    /// Delegate global `SetWinEventHook` listening to the host's shared hub.
    pub fn set_external_window_events(&self, external: bool) {
        self.shared
            .external_window_events
            .store(external, Ordering::Release);
    }

    /// Forward a shared window event to both the taskbar widget and Dynamic Island pumps.
    pub fn notify_window_event(&self, immediate: bool) {
        let targets = [
            (
                self.shared.hwnd.load(Ordering::Acquire),
                if immediate {
                    window::WM_APP_FOREGROUND
                } else {
                    window::WM_APP_LOCATION_CHANGE
                },
            ),
            (
                self.shared.island_hwnd.load(Ordering::Acquire),
                if immediate {
                    island::window::WM_APP_FOREGROUND
                } else {
                    island::window::WM_APP_LOCATION_CHANGE
                },
            ),
        ];
        for (raw, msg) in targets {
            if raw != 0 {
                let hwnd = windows::Win32::Foundation::HWND(raw as *mut core::ffi::c_void);
                unsafe {
                    let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                        Some(hwnd),
                        msg,
                        windows::Win32::Foundation::WPARAM(0),
                        windows::Win32::Foundation::LPARAM(0),
                    );
                }
            }
        }
    }

    /// Where the bar is right now, in physical screen pixels.
    ///
    /// `None` while the bar is not on screen.
    pub fn rect(&self) -> Option<Rect> {
        *self.shared.rect.read()
    }

    /// Replace the active media snapshot (used on widget restart to sync live playback).
    pub fn set_media(&self, media: Arc<MediaSnapshot>) {
        update(&self.shared, |state| {
            state.media = media;
        });
    }

    /// Replace the active AI agent snapshot (used on island/widget startup to sync live state).
    pub fn set_agents(&self, agents: Arc<AgentSnapshot>) {
        if *self.shared.state.read().agents == *agents {
            return;
        }
        update(&self.shared, |state| {
            state.agents = agents;
        });
    }

    /// Replace the active AirPods snapshot (used on startup to sync initial headset state).
    pub fn set_airpods(&self, airpods: Arc<beautify_core::model::AirPodsSnapshot>) {
        if *self.shared.state.read().airpods == *airpods {
            return;
        }
        update(&self.shared, |state| {
            state.airpods = airpods;
        });
    }

    /// Lyrics for the current track. Pushed by the host, which already tracks
    /// them for the webview front end.
    pub fn set_lyrics(&self, lyrics: Lyrics, index: Option<usize>) {
        update(&self.shared, |state| {
            state.lyrics = Arc::new(lyrics);
            state.lyric_index = index;
        });
    }

    /// Open task count, for the launcher badge.
    pub fn set_open_tasks(&self, count: i64) {
        if self.shared.state.read().open_tasks == count {
            return;
        }
        update(&self.shared, |state| state.open_tasks = count);
    }

    /// Tell the bar whether the flyout is up, so the launcher can stay lit.
    pub fn set_flyout_open(&self, open: bool) {
        if self.shared.state.read().flyout_open == open {
            return;
        }
        update(&self.shared, |state| state.flyout_open = open);
    }

    /// Toggle the translucent max-width preview box across the lyric slot.
    pub fn set_lyric_width_preview(&self, preview: bool) {
        if self.shared.state.read().lyric_width_preview == preview {
            return;
        }
        update(&self.shared, |state| state.lyric_width_preview = preview);
    }

    /// Post a transient notification into the Dynamic Island.
    ///
    /// Replaces any prior notice and restarts the auto-dismiss timer. Safe and
    /// non-blocking from any thread (including Win32 message pumps / hotkey hooks).
    pub fn show_notice(&self, title: &str, detail: &str) {
        let now_ms = beautify_core::now_millis().max(0) as u64;
        let trimmed_title = title.trim();
        let trimmed_detail = detail.trim();
        if trimmed_title.is_empty() && trimmed_detail.is_empty() {
            return;
        }
        let display_title = if trimmed_title.is_empty() {
            trimmed_detail
        } else {
            trimmed_title
        };
        let icon = crate::state::NoticeIconKind::classify(display_title);
        update(&self.shared, |state| {
            state.notice_seq = state.notice_seq.saturating_add(1);
            let seq = state.notice_seq;
            state.notice = Some(crate::state::IslandNotice {
                seq,
                title: display_title.to_string(),
                detail: trimmed_detail.to_string(),
                icon,
                expires_at_ms: now_ms.saturating_add(crate::state::NOTICE_DURATION_MS),
                paused_remaining_ms: None,
            });
        });
    }

    /// Clear any active Dynamic Island notice immediately.
    pub fn clear_notice(&self) {
        let changed = {
            let mut state = self.shared.state.write();
            state.notice.take().is_some()
        };
        if changed {
            self.shared.invalidate();
        }
    }

    /// True while the Dynamic Island window pump thread is alive and accepting messages.
    pub fn is_island_running(&self) -> bool {
        self.shared.island_hwnd.load(Ordering::Acquire) != 0
    }

    /// True if the widget window is currently hidden (e.g., foreground fullscreen).
    pub fn is_hidden(&self) -> bool {
        self.shared.hidden.load(Ordering::Acquire)
    }

    /// Ask the bar and Dynamic Island to redraw.
    ///
    /// Needed after something on another thread has covered it: a layered window
    /// is composited from the surface the process last pushed, so a full-screen
    /// overlay that was taken down over it leaves the shell to put the pixels
    /// back — and a window that is *not* repainted keeps whatever the compositor
    /// last had, which after a topmost overlay has been and gone is nothing.
    pub fn refresh(&self) {
        self.shared.invalidate();
    }

    pub fn is_running(&self) -> bool {
        self.shared.hwnd.load(Ordering::Acquire) != 0
    }

    fn subscribe(&self, bus: &beautify_core::EventBus) {
        let mut subscriptions = self.shared.subscriptions.lock();
        subscriptions.clear();

        // A weak handle so the subscription cannot keep the module alive.
        let weak = Arc::downgrade(&self.shared);
        subscriptions.push(bus.subscribe(move |event| {
            let Some(shared) = weak.upgrade() else {
                return;
            };
            match event {
                Event::MediaChanged(snapshot) => {
                    update(&shared, |state| state.media = Arc::clone(snapshot));
                }
                Event::AgentChanged(snapshot) => {
                    update(&shared, |state| state.agents = Arc::clone(snapshot));
                }
                Event::AirPodsChanged(snapshot) => {
                    let changed = {
                        let mut state = shared.state.write();
                        if *state.airpods == **snapshot {
                            false
                        } else {
                            state.airpods = Arc::clone(snapshot);
                            true
                        }
                    };
                    if changed {
                        shared.invalidate();
                    }
                }
                Event::LyricsChanged(lyrics) => {
                    let changed = {
                        let mut state = shared.state.write();
                        if Arc::ptr_eq(&state.lyrics, lyrics) || *state.lyrics == **lyrics {
                            false
                        } else {
                            state.lyrics = Arc::clone(lyrics);
                            true
                        }
                    };
                    if changed {
                        shared.invalidate();
                    }
                }
                // The lyric *document* arrives via Event::LyricsChanged; this
                // event moves only the highlighted cursor line as playback advances.
                Event::LyricLineChanged { index } => {
                    advance_lyric(&shared, *index);
                }
                Event::Spectrum(frame) => {
                    // A silent session keeps publishing near-zero frames. Redrawing
                    // for those would keep the bar busy while nothing is playing.
                    if !is_visually_different(&shared.state.read().spectrum, frame) {
                        return;
                    }
                    update(&shared, |state| state.spectrum = Arc::clone(frame));
                }
                _ => {}
            }
        }));
    }
}

/// Would this frame change what the spectrum bars look like?
///
/// The threshold is well below one pixel of bar height, so a frame that passes
/// is one a viewer could actually notice.
fn is_visually_different(
    previous: &beautify_core::model::SpectrumFrame,
    next: &beautify_core::model::SpectrumFrame,
) -> bool {
    const EPSILON: f32 = 0.004;
    if previous.bands.len() != next.bands.len() {
        return true;
    }
    previous
        .bands
        .iter()
        .zip(next.bands.iter())
        .any(|(a, b)| (a - b).abs() > EPSILON)
}

/// Move the highlighted lyric line, redrawing only when it actually moves.
///
/// Returns whether the state changed. The bus delivers this event several times
/// a second and an unchanged index means the same pixels, so the pump is left
/// alone — the bar draws a frame for every invalidation it receives.
fn advance_lyric(shared: &Arc<Shared>, index: Option<usize>) -> bool {
    {
        let mut state = shared.state.write();
        if state.lyric_index == index {
            return false;
        }
        state.lyric_index = index;
    }
    shared.invalidate();
    true
}

/// Apply `f` to the state and wake the pump.
fn update(shared: &Arc<Shared>, f: impl FnOnce(&mut WidgetState)) {
    f(&mut shared.state.write());
    shared.invalidate();
}

impl WidgetModule {
    fn want_widget(config: &Config) -> bool {
        config.widget.enabled && config.any_widget_source()
    }

    fn want_island(config: &Config) -> bool {
        config.island.enabled
    }

    fn stop_window(
        slot: &Mutex<Option<std::thread::JoinHandle<()>>>,
        hwnd_slot: &AtomicIsize,
    ) {
        let handle = slot.lock().take();
        let raw = hwnd_slot.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = windows::Win32::Foundation::HWND(raw as *mut core::ffi::c_void);
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                    Some(hwnd),
                    window::WM_APP_SHUTDOWN,
                    windows::Win32::Foundation::WPARAM(0),
                    windows::Win32::Foundation::LPARAM(0),
                );
            }
        }
        if let Some(h) = handle {
            let _ = h.join();
        }
    }

    fn sync_threads(&self, config: &Config) -> ModuleResult {
        if Self::want_widget(config) {
            let mut guard = self.thread.lock();
            if guard.is_none() {
                let shared = Arc::clone(&self.shared);
                *guard = Some(
                    std::thread::Builder::new()
                        .name("wb-widget".into())
                        .spawn(move || {
                            if let Err(e) = window::run(shared) {
                                tracing::error!("widget window exited: {e}");
                            }
                        })?,
                );
            }
        } else {
            Self::stop_window(&self.thread, &self.shared.hwnd);
            *self.shared.rect.write() = None;
        }

        if Self::want_island(config) {
            let mut guard = self.island_thread.lock();
            if guard.is_none() {
                let shared_island = Arc::clone(&self.shared);
                *guard = Some(
                    std::thread::Builder::new()
                        .name("wb-island".into())
                        .spawn(move || {
                            if let Err(e) = island::run(shared_island) {
                                tracing::error!("dynamic island window exited: {e}");
                            }
                        })?,
                );
            }
        } else {
            Self::stop_window(&self.island_thread, &self.shared.island_hwnd);
        }
        Ok(())
    }
}

impl Module for WidgetModule {
    fn name(&self) -> &'static str {
        "widget"
    }

    fn is_enabled(&self, config: &Config) -> bool {
        Self::want_widget(config) || Self::want_island(config)
    }

    fn start(&self, ctx: ModuleContext) -> ModuleResult {
        let cfg = ctx.config.get();
        *self.shared.state.write() = WidgetState::new(cfg.clone());
        self.subscribe(&ctx.bus);
        self.sync_threads(&cfg)
    }

    fn apply(&self, config: &Config) -> ModuleResult {
        update(&self.shared, |state| {
            state.config = Arc::new(config.clone());
        });
        self.sync_threads(config)
    }

    fn stop(&self) -> ModuleResult {
        Self::stop_window(&self.thread, &self.shared.hwnd);
        Self::stop_window(&self.island_thread, &self.shared.island_hwnd);
        self.shared.subscriptions.lock().clear();
        *self.shared.rect.write() = None;
        Ok(())
    }
}

impl Drop for WidgetModule {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared() -> Arc<Shared> {
        Arc::new(Shared {
            state: RwLock::new(WidgetState::new(Config::default())),
            hwnd: AtomicIsize::new(0),
            island_hwnd: AtomicIsize::new(0),
            rect: RwLock::new(None),
            hidden: AtomicBool::new(false),
            external_window_events: AtomicBool::new(false),
            action: RwLock::new(None),
            position_provider: RwLock::new(None),
            subscriptions: Mutex::new(Vec::new()),
        })
    }

    #[test]
    fn a_lyric_move_advances_the_highlighted_line() {
        let shared = shared();
        assert!(advance_lyric(&shared, Some(3)));
        assert_eq!(shared.state.read().lyric_index, Some(3));
    }

    #[test]
    fn a_repeated_index_is_not_a_redraw() {
        let shared = shared();
        assert!(advance_lyric(&shared, Some(1)));
        // The playback position is republished several times a second; only the
        // line actually changing may cost a frame.
        assert!(!advance_lyric(&shared, Some(1)));
        assert!(advance_lyric(&shared, Some(2)));
        // Clearing back to the fallback line is a change too.
        assert!(advance_lyric(&shared, None));
        assert!(!advance_lyric(&shared, None));
    }

    /// The regression that mattered: the media module published the moving
    /// lyric cursor and the bar subscribed to media and spectrum events only,
    /// so it kept showing whichever line was current when the track changed.
    #[test]
    fn a_published_lyric_move_reaches_the_bar() {
        use beautify_core::event::EventBus;

        let module = WidgetModule::new();
        let bus = EventBus::new();
        module.subscribe(&bus);

        bus.publish(&Event::LyricLineChanged { index: Some(7) });
        assert_eq!(module.shared.state.read().lyric_index, Some(7));

        bus.publish(&Event::LyricLineChanged { index: Some(8) });
        assert_eq!(
            module.shared.state.read().lyric_index,
            Some(8),
            "the bar must follow the cursor, not just the first value"
        );

        // Unsubscribing on stop must stop the updates.
        module.shared.subscriptions.lock().clear();
        bus.publish(&Event::LyricLineChanged { index: Some(9) });
        assert_eq!(module.shared.state.read().lyric_index, Some(8));
    }
}
