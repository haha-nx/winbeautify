//! Media module: session tracking, lyrics and the spectrum analyser.
//!
//! # Threading
//!
//! One dedicated thread owns every WinRT object. It blocks on a WinRT-backed
//! auto-reset event, which the GSMTC change handlers signal from their RPC
//! threads, so nothing polls the media session layer while the track is
//! unchanged. The wait timeout is recomputed on every pass to land exactly on
//! the next lyric line, which keeps the on-screen text in sync without a
//! 10 Hz timer.
//!
//! The spectrum analyser runs on a second thread of its own (see
//! [`spectrum`]) because it is driven by the audio engine rather than by WinRT.

pub mod http;
pub mod lrc;
pub mod lyrics;
pub mod providers;
pub mod session;
pub mod spectrum;

use beautify_core::config::{Config, LyricProvider};
use beautify_core::event::Event;
use beautify_core::model::{Lyrics, MediaSnapshot, PlaybackStatus, SpectrumFrame};
use beautify_core::module::{Module, ModuleContext, ModuleResult};
use beautify_core::paths;
use parking_lot::{Condvar, Mutex, RwLock};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;

use lyrics::LyricsResolver;
use session::{Command, GsmtcSession, WakeEvent};
use spectrum::{AudioTarget, SpectrumAnalyzer, SpectrumOptions, SpectrumTargetController};

/// Never wait longer than this between safety refreshes.
const MAX_WAIT_MS: i32 = 2000;
/// Fastest lyric-tracking cadence, in milliseconds.
const MIN_WAIT_MS: i32 = 60;
/// Refuse to re-read GSMTC more often than this on non-signalled polls.
const MIN_REFRESH_MS: u128 = 350;
/// Throttle lightweight timeline-only updates (QQ Music fires ~200ms ticks).
const MIN_TIMELINE_REFRESH_MS: u128 = 450;
/// Maximum wait after a track switch for SMTC to deliver the new track's
/// `EndTime` before firing the online lyric lookup.
const TRACK_DURATION_WAIT_MS: u64 = 320;

/// Settings the media thread consults.
#[derive(Debug, Clone, PartialEq)]
struct Options {
    enabled: bool,
    show_lyrics: bool,
    show_spectrum: bool,
    provider: LyricProvider,
    online_api: String,
    lyric_offset_ms: i32,
    poll_interval_ms: u64,
    demo_mode: bool,
    spectrum: SpectrumOptions,
}

impl Options {
    fn from_config(cfg: &Config) -> Self {
        Self {
            enabled: cfg.media.enabled,
            show_lyrics: cfg.media_uses_island()
                || cfg.media.slot_mode == beautify_core::config::MediaSlotMode::Lyrics,
            show_spectrum: cfg.media.show_spectrum,
            provider: cfg.media.lyric_provider,
            online_api: cfg.media.online_api.clone(),
            lyric_offset_ms: cfg.media.lyric_offset_ms,
            poll_interval_ms: cfg.media.poll_interval_ms,
            demo_mode: cfg.media.demo_mode,
            spectrum: SpectrumOptions {
                bars: beautify_core::model::SPECTRUM_BANDS,
                sensitivity: cfg.media.spectrum_sensitivity,
                smoothing: cfg.media.spectrum_smoothing,
            },
        }
    }
}

struct PendingFetch {
    generation: u64,
    track_key: String,
    provider: LyricProvider,
    online_api: String,
    lyrics_dir: std::path::PathBuf,
    artist: String,
    title: String,
    album: String,
    source_app: String,
    duration_ms: i64,
}

#[derive(Debug, Default)]
struct TrackFetchState {
    last_duration_ms: i64,
    deferred: Option<DeferredTrack>,
    /// Track key whose initial online fetch was sent without a verified track
    /// duration (`duration_ms == 0`) because SMTC had not yet updated `EndTime`
    /// within [`TRACK_DURATION_WAIT_MS`]. Once the true duration arrives for
    /// the same track, we run one refinement lookup.
    pending_duration_refetch_key: Option<String>,
}

#[derive(Debug, Clone)]
struct DeferredTrack {
    key: String,
    started_at: std::time::Instant,
    stale_duration_ms: i64,
}

fn should_defer_track_duration(current_duration_ms: i64, previous_duration_ms: i64) -> bool {
    current_duration_ms <= 0
        || (previous_duration_ms > 0 && current_duration_ms == previous_duration_ms)
}

/// Decide the duration to pass when a deferred fetch fires.
///
/// If SMTC is still reporting `0` or the previous track's stale duration after
/// [`TRACK_DURATION_WAIT_MS`], send `0` (unknown duration) instead of poisoning
/// online scoring with the wrong song's length, and flag the track for a single
/// refinement fetch when the real duration arrives.
fn resolve_deferred_duration_ms(snapshot_duration_ms: i64, stale_duration_ms: i64) -> (i64, bool) {
    let still_stale = snapshot_duration_ms <= 0
        || (stale_duration_ms > 0 && snapshot_duration_ms == stale_duration_ms);
    if still_stale {
        (0, true)
    } else {
        (snapshot_duration_ms, false)
    }
}

fn deferred_remaining_ms(deferred: &DeferredTrack, now: std::time::Instant) -> Option<i32> {
    let elapsed = now
        .saturating_duration_since(deferred.started_at)
        .as_millis() as u64;
    if elapsed >= TRACK_DURATION_WAIT_MS {
        None
    } else {
        Some((TRACK_DURATION_WAIT_MS - elapsed).max(1) as i32)
    }
}

fn track_cache_key(artist: &str, title: &str) -> String {
    format!("{artist}\u{1}{title}")
}

fn should_apply_fetch_result(
    current_gen: u64,
    request_gen: u64,
    resolved_for: Option<&str>,
    track_key: &str,
) -> bool {
    current_gen == request_gen && resolved_for == Some(track_key)
}

/// Compact interpolated clock anchor so readers can query live playback position
/// between GSMTC timeline updates without waking the media thread.
#[derive(Debug, Clone, Copy)]
struct PositionAnchor {
    base_ms: i64,
    at: std::time::Instant,
    playing: bool,
    duration_ms: i64,
}

impl Default for PositionAnchor {
    fn default() -> Self {
        Self {
            base_ms: 0,
            at: std::time::Instant::now(),
            playing: false,
            duration_ms: 0,
        }
    }
}

/// State shared with the UI layer.
struct Shared {
    bus: RwLock<Option<beautify_core::event::EventBus>>,
    options: RwLock<Options>,
    snapshot: RwLock<MediaSnapshot>,
    position_anchor: RwLock<PositionAnchor>,
    lyrics: RwLock<Lyrics>,
    lyric_index: AtomicI64,
    commands: Mutex<Vec<Command>>,
    /// `artist\u{1}title` of the track the current lyrics belong to, so the
    /// resolver is not consulted on every pass.
    resolved_for: RwLock<Option<String>>,
    /// Last online fetch result kept in memory alongside `resolved_for`.
    online_memo: RwLock<Option<(String, Lyrics)>>,
    fetch_gen: AtomicU64,
    fetch_queue: Mutex<Option<PendingFetch>>,
    fetch_wake: Condvar,
    spectrum_target: Arc<SpectrumTargetController>,
    stop: AtomicBool,
    running: AtomicBool,
}

impl Shared {
    fn publish(&self, event: Event) {
        if let Some(bus) = self.bus.read().clone() {
            bus.publish(&event);
        }
    }

    fn update_position_anchor(&self, snapshot: &MediaSnapshot) {
        *self.position_anchor.write() = PositionAnchor {
            base_ms: snapshot.position_ms,
            at: std::time::Instant::now(),
            playing: snapshot.has_session && snapshot.status == PlaybackStatus::Playing,
            duration_ms: snapshot.duration_ms,
        };
    }

    fn set_snapshot(&self, snapshot: MediaSnapshot) {
        self.update_position_anchor(&snapshot);
        let changed = {
            let mut guard = self.snapshot.write();
            if *guard == snapshot {
                false
            } else {
                // A moving playhead is not worth an event: nothing on screen
                // depends on it, and it changes several times a second.
                let only_position = {
                    let mut probe = guard.clone();
                    probe.position_ms = snapshot.position_ms;
                    probe == snapshot
                };
                *guard = snapshot.clone();
                !only_position
            }
        };
        if changed {
            self.publish(Event::MediaChanged(Arc::new(snapshot)));
        }
    }

    /// Highlight `index`, publishing only when it actually changed.
    fn set_lyric_index(&self, index: Option<usize>) {
        let current = index.map(|i| i as i64).unwrap_or(-1);
        let previous = self.lyric_index.swap(current, Ordering::AcqRel);
        if previous != current {
            tracing::debug!(index = current, "lyric cursor moved");
            self.publish(Event::LyricLineChanged { index });
        }
    }

    /// Forget the memoised track, e.g. after the provider setting changed.
    fn forget_track(&self) {
        self.fetch_gen.fetch_add(1, Ordering::AcqRel);
        *self.resolved_for.write() = None;
        *self.online_memo.write() = None;
    }

    fn set_lyrics(&self, new_lyrics: Lyrics, index: Option<usize>) {
        let doc_changed = {
            let mut guard = self.lyrics.write();
            if *guard == new_lyrics {
                false
            } else {
                *guard = new_lyrics.clone();
                true
            }
        };
        if doc_changed {
            self.publish(Event::LyricsChanged(Arc::new(new_lyrics)));
        }
        let previous = self
            .lyric_index
            .swap(index.map(|i| i as i64).unwrap_or(-1), Ordering::AcqRel);
        let current = index.map(|i| i as i64).unwrap_or(-1);
        if previous != current {
            self.publish(Event::LyricLineChanged { index });
        }
    }
}

/// The media module.
pub struct MediaModule {
    shared: Arc<Shared>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    fetch_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    spectrum: Mutex<Option<SpectrumAnalyzer>>,
    /// Signal used to interrupt the media thread's wait. Held here so the UI
    /// thread can poke it for commands and shutdown.
    wake: RwLock<Option<WakeEvent>>,
}

impl Default for MediaModule {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaModule {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                bus: RwLock::new(None),
                options: RwLock::new(Options::from_config(&Config::default())),
                snapshot: RwLock::new(MediaSnapshot::default()),
                position_anchor: RwLock::new(PositionAnchor::default()),
                lyrics: RwLock::new(Lyrics::default()),
                lyric_index: AtomicI64::new(-1),
                commands: Mutex::new(Vec::new()),
                resolved_for: RwLock::new(None),
                online_memo: RwLock::new(None),
                fetch_gen: AtomicU64::new(0),
                fetch_queue: Mutex::new(None),
                fetch_wake: Condvar::new(),
                spectrum_target: Arc::new(SpectrumTargetController::new()),
                stop: AtomicBool::new(false),
                running: AtomicBool::new(false),
            }),
            thread: Mutex::new(None),
            fetch_thread: Mutex::new(None),
            spectrum: Mutex::new(None),
            wake: RwLock::new(None),
        }
    }

    /// Current "now playing" snapshot.
    pub fn snapshot(&self) -> MediaSnapshot {
        self.shared.snapshot.read().clone()
    }

    /// Smoothly interpolated playback position in milliseconds.
    pub fn position_ms(&self) -> i64 {
        let anchor = *self.shared.position_anchor.read();
        session::interpolate(
            anchor.base_ms,
            anchor.at.elapsed().as_millis() as i64,
            anchor.playing,
            anchor.duration_ms,
        )
    }

    /// Lyrics for the current track.
    pub fn lyrics(&self) -> Lyrics {
        self.shared.lyrics.read().clone()
    }

    /// Index of the highlighted lyric line, if any.
    pub fn lyric_index(&self) -> Option<usize> {
        match self.shared.lyric_index.load(Ordering::Acquire) {
            i if i < 0 => None,
            i => Some(i as usize),
        }
    }

    /// Is the spectrum capture actually running? False on machines without an
    /// audio output device.
    pub fn spectrum_running(&self) -> bool {
        self.spectrum
            .lock()
            .as_ref()
            .map(|s| s.is_running())
            .unwrap_or(false)
    }

    /// Queue a transport command. Safe to call from any thread.
    pub fn control(&self, command: Command) {
        self.shared.commands.lock().push(command);
        self.wake();
    }

    /// Forward audio device hotplug / default-device change signal to spectrum capture.
    pub fn notify_audio_device_changed(&self) {
        self.shared.spectrum_target.notify_device_changed();
    }

    fn wake(&self) {
        if let Some(wake) = self.wake.read().as_ref() {
            wake.signal();
        }
    }
}

impl Module for MediaModule {
    fn name(&self) -> &'static str {
        "media"
    }

    fn is_enabled(&self, config: &Config) -> bool {
        config.media.enabled && (config.widget.enabled || config.media_uses_island())
    }

    fn start(&self, ctx: ModuleContext) -> ModuleResult {
        let mut thread_guard = self.thread.lock();
        if thread_guard.is_some() {
            return Ok(());
        }
        let cfg = ctx.config.get();
        *self.shared.bus.write() = Some(ctx.bus.clone());
        *self.shared.options.write() = Options::from_config(&cfg);
        self.shared.stop.store(false, Ordering::Release);
        self.shared.running.store(true, Ordering::Release);

        let wake = WakeEvent::new().ok_or("could not create the media wake event")?;
        *self.wake.write() = Some(wake.clone());

        if cfg.media.show_spectrum {
            let mut spectrum_guard = self.spectrum.lock();
            *spectrum_guard = SpectrumAnalyzer::start(
                ctx.bus.clone(),
                Options::from_config(&cfg).spectrum,
                Arc::clone(&self.shared.spectrum_target),
            );
            if spectrum_guard.is_none() {
                tracing::warn!("spectrum analyser unavailable (no audio output device?)");
            }
        }

        let shared = Arc::clone(&self.shared);
        let stop_check = Arc::clone(&self.shared);
        let wake_for_thread = wake.clone();
        let lyrics_dir = paths::lyrics_dir();
        let provider = cfg.media.lyric_provider;
        let online_api = cfg.media.online_api.clone();
        {
            let shared_fetch = Arc::clone(&self.shared);
            *self.fetch_thread.lock() = std::thread::Builder::new()
                .name("wb-lyrics-fetch".into())
                .spawn(move || run_lyrics_fetch_thread(shared_fetch))
                .ok();
        }
        *thread_guard = Some(beautify_core::module::spawn_supervised(
            "wb-media",
            move || stop_check.stop.load(Ordering::Acquire),
            Some(ctx.bus.clone()),
            Default::default(),
            move || {
                let resolver =
                    LyricsResolver::new(lyrics_dir.clone(), provider, online_api.clone());
                if let Err(e) =
                    run_media_thread(Arc::clone(&shared), wake_for_thread.clone(), resolver)
                {
                    tracing::error!("media thread exited: {e}");
                }
            },
        )?);
        Ok(())
    }

    fn apply(&self, config: &Config) -> ModuleResult {
        let next = Options::from_config(config);
        let (changed, provider_changed) = {
            let mut guard = self.shared.options.write();
            let changed = *guard != next;
            let provider_changed =
                guard.provider != next.provider || guard.online_api != next.online_api;
            *guard = next.clone();
            (changed, provider_changed)
        };

        // The spectrum analyser owns a separate capture stream, so it is only
        // rebuilt when its switch actually flips.
        {
            let mut spectrum = self.spectrum.lock();
            match (config.media.show_spectrum, spectrum.is_some()) {
                (true, false) => {
                    if let Some(bus) = self.shared.bus.read().clone() {
                        *spectrum = SpectrumAnalyzer::start(
                            bus,
                            next.spectrum,
                            Arc::clone(&self.shared.spectrum_target),
                        );
                    }
                }
                (false, true) => {
                    if let Some(mut analyzer) = spectrum.take() {
                        analyzer.stop();
                    }
                }
                (true, true) => {
                    if let Some(analyzer) = spectrum.as_ref() {
                        analyzer.set_options(next.spectrum);
                    }
                }
                (false, false) => {}
            }
        }

        if changed {
            if provider_changed {
                self.shared.forget_track();
            }
            self.wake();
        }
        Ok(())
    }

    fn stop(&self) -> ModuleResult {
        if let Some(mut analyzer) = self.spectrum.lock().take() {
            analyzer.stop();
        }
        let handle = self.thread.lock().take();
        let fetch_handle = self.fetch_thread.lock().take();
        if handle.is_none() && fetch_handle.is_none() {
            return Ok(());
        }
        self.shared.stop.store(true, Ordering::Release);
        self.shared.fetch_gen.fetch_add(1, Ordering::AcqRel);
        self.shared.fetch_wake.notify_all();
        self.wake();
        if let Some(h) = handle {
            let _ = h.join();
        }
        if let Some(fh) = fetch_handle {
            let _ = fh.join();
        }
        *self.wake.write() = None;
        *self.shared.snapshot.write() = MediaSnapshot::default();
        *self.shared.position_anchor.write() = PositionAnchor::default();
        *self.shared.lyrics.write() = Lyrics::default();
        self.shared.lyric_index.store(-1, Ordering::Release);
        self.shared.forget_track();
        self.shared.running.store(false, Ordering::Release);
        Ok(())
    }
}

impl Drop for MediaModule {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn run_media_thread(
    shared: Arc<Shared>,
    wake: WakeEvent,
    mut resolver: LyricsResolver,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    // MTA, not STA: WinRT delivers completion callbacks on RPC threads, and an
    // STA would need this thread to pump messages for `join()` to ever return.
    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    let _com = ComGuard(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok());

    let mut session = GsmtcSession::new().ok();
    if session.is_none() {
        tracing::warn!("media session manager unavailable; retrying when config changes");
    }
    let mut last_refresh = std::time::Instant::now() - std::time::Duration::from_secs(60);
    let mut last_timeline_refresh = last_refresh;
    let mut fetch_state = TrackFetchState::default();
    let demo_clock = std::time::Instant::now();
    let mut demo_seek_offset_ms: i64 = 0;

    while !shared.stop.load(Ordering::Acquire) {
        let options = shared.options.read().clone();

        // --- transport commands ------------------------------------------
        let commands: Vec<Command> = std::mem::take(&mut *shared.commands.lock());
        if !commands.is_empty() {
            if options.demo_mode {
                for command in commands {
                    if let Command::Seek(pos_ms) = command {
                        let base = demo_clock.elapsed().as_millis() as i64;
                        let target = session::clamp_seek_ms(pos_ms, DEMO_LOOP_MS);
                        demo_seek_offset_ms = target - base;
                    }
                }
            } else {
                if session.is_none() {
                    session = GsmtcSession::new().ok();
                }
                if let Some(s) = session.as_mut() {
                    for command in commands {
                        s.control(command);
                    }
                    s.refresh(ARTWORK_BUDGET);
                    shared.set_snapshot(s.snapshot().clone());
                    update_spectrum_target(&shared, Some(s), options.demo_mode);
                }
            }
            let now = std::time::Instant::now();
            last_refresh = now;
            last_timeline_refresh = now;
        }

        if !options.enabled {
            fetch_state = TrackFetchState::default();
            shared.spectrum_target.set_target(None);
            shared.set_snapshot(MediaSnapshot::default());
            shared.set_lyrics(Lyrics::default(), None);
            wake.wait(MAX_WAIT_MS);
            let _ = wake.take_flags();
            continue;
        }

        // --- demo mode short-circuits the real session ---------------------
        if options.demo_mode {
            fetch_state = TrackFetchState::default();
            shared.spectrum_target.set_target(None);
            let elapsed = (demo_clock.elapsed().as_millis() as i64 + demo_seek_offset_ms).max(0);
            let snapshot = demo_snapshot(elapsed);
            let lyrics = demo_lyrics();
            let index = lyrics.index_at(snapshot.position_ms + options.lyric_offset_ms as i64);
            shared.set_snapshot(snapshot);
            shared.set_lyrics(lyrics, index);
            publish_demo_spectrum(&shared, &options, demo_clock.elapsed().as_millis());
            wake.wait(100);
            let _ = wake.take_flags();
            continue;
        }

        // --- refresh the session when Windows says something changed -------
        //
        // High-frequency `TimelinePropertiesChanged` events (e.g. QQ Music's
        // ~200ms ticks) take the fast timeline-only path instead of re-reading
        // every GSMTC session and media property.
        let wait_ms = next_wait_ms(&shared, &options, fetch_state.deferred.as_ref());
        let signalled = wake.wait(wait_ms);
        let flags = wake.take_flags();
        let due = last_refresh.elapsed().as_millis() >= options.poll_interval_ms as u128;
        let want_full = (flags & WakeEvent::FLAG_FULL) != 0 || due;
        let want_timeline = (flags & WakeEvent::FLAG_TIMELINE) != 0;

        if want_full || want_timeline || signalled {
            if session.is_none() {
                session = GsmtcSession::new().ok();
            }
            if let Some(s) = session.as_mut() {
                if want_full {
                    if last_refresh.elapsed().as_millis() >= MIN_REFRESH_MS
                        || (flags & WakeEvent::FLAG_FULL) != 0
                    {
                        s.subscribe(wake.clone());
                        let snapshot = s.refresh(ARTWORK_BUDGET);
                        shared.set_snapshot(snapshot);
                        update_spectrum_target(&shared, Some(s), options.demo_mode);
                        let now = std::time::Instant::now();
                        last_refresh = now;
                        last_timeline_refresh = now;
                    }
                } else if want_timeline
                    && (last_timeline_refresh.elapsed().as_millis() >= MIN_TIMELINE_REFRESH_MS
                        || s.has_pending_seek()
                        || fetch_state.deferred.is_some())
                {
                    if let Some(snapshot) = s.refresh_timeline_only() {
                        shared.set_snapshot(snapshot);
                        last_timeline_refresh = std::time::Instant::now();
                    }
                }
            }
        }

        // --- advance the cursor on every pass, refresh or not ---------------
        advance_cursor(
            &shared,
            &mut resolver,
            session.as_mut(),
            &options,
            &mut fetch_state,
        );
    }

    drop(session);
    shared.spectrum_target.set_target(None);
    Ok(())
}

fn run_lyrics_fetch_thread(shared: Arc<Shared>) {
    loop {
        let req = {
            let mut guard = shared.fetch_queue.lock();
            loop {
                if shared.stop.load(Ordering::Acquire) {
                    return;
                }
                if let Some(pending) = guard.take() {
                    break pending;
                }
                shared.fetch_wake.wait(&mut guard);
            }
        };

        if req.generation != shared.fetch_gen.load(Ordering::Acquire) {
            continue;
        }
        let resolver = LyricsResolver::new(req.lyrics_dir, req.provider, req.online_api);
        let fetched = resolver.fetch_online_uncached(
            &req.artist,
            &req.title,
            &req.album,
            &req.source_app,
            req.duration_ms,
        );
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        let cur_gen = shared.fetch_gen.load(Ordering::Acquire);
        let cur_track = shared.resolved_for.read().clone();
        if !should_apply_fetch_result(
            cur_gen,
            req.generation,
            cur_track.as_deref(),
            &req.track_key,
        ) {
            tracing::debug!(track = %req.track_key, "discarded stale online lyrics fetch");
            continue;
        }

        if let Some(lyrics) = fetched {
            *shared.online_memo.write() = Some((req.track_key.clone(), lyrics.clone()));
            let offset_ms = shared.options.read().lyric_offset_ms as i64;
            let anchor = *shared.position_anchor.read();
            let live_pos = session::interpolate(
                anchor.base_ms,
                anchor.at.elapsed().as_millis() as i64,
                anchor.playing,
                anchor.duration_ms,
            );
            let idx = lyrics.index_at(live_pos + offset_ms);
            tracing::debug!(
                track = %req.track_key,
                lines = lyrics.lines.len(),
                source = %lyrics.source,
                "online lyrics applied"
            );
            shared.set_lyrics(lyrics, idx);
        }
    }
}

fn update_spectrum_target(shared: &Shared, session: Option<&GsmtcSession>, demo_mode: bool) {
    if demo_mode {
        shared.spectrum_target.set_target(None);
        return;
    }
    let next = session.and_then(|s| {
        s.active_source_app().map(|app| AudioTarget {
            source_app: app.to_string(),
            is_playing: s.is_playing(),
        })
    });
    shared.spectrum_target.set_target(next);
}

/// How much album art we are willing to base64 into a snapshot.
const ARTWORK_BUDGET: usize = 512 * 1024;

/// Sleep until the next lyric boundary (or deferred duration wait), clamped to
/// a sane range.
fn next_wait_ms(shared: &Shared, options: &Options, deferred: Option<&DeferredTrack>) -> i32 {
    let mut wait = {
        let snapshot = shared.snapshot.read().clone();
        if !snapshot.has_session || snapshot.status != PlaybackStatus::Playing {
            (options.poll_interval_ms as i32).clamp(MIN_WAIT_MS, MAX_WAIT_MS)
        } else if !options.show_lyrics {
            MAX_WAIT_MS
        } else {
            let lyrics = shared.lyrics.read().clone();
            if lyrics.is_empty() {
                MAX_WAIT_MS
            } else {
                let position = snapshot.position_ms + options.lyric_offset_ms as i64;
                match lyrics.next(position) {
                    Some(line) => (line.time_ms - position)
                        .clamp(MIN_WAIT_MS as i64, MAX_WAIT_MS as i64)
                        as i32,
                    None => MAX_WAIT_MS,
                }
            }
        }
    };
    if let Some(d) = deferred {
        let rem = deferred_remaining_ms(d, std::time::Instant::now()).unwrap_or(MIN_WAIT_MS);
        wait = wait.min(rem.clamp(MIN_WAIT_MS, MAX_WAIT_MS));
    }
    wait
}

fn enqueue_online_fetch(
    shared: &Arc<Shared>,
    key: String,
    snapshot: &MediaSnapshot,
    options: &Options,
    duration_ms: i64,
) {
    let req_gen = shared.fetch_gen.fetch_add(1, Ordering::AcqRel) + 1;
    *shared.fetch_queue.lock() = Some(PendingFetch {
        generation: req_gen,
        track_key: key,
        provider: options.provider,
        online_api: options.online_api.clone(),
        lyrics_dir: paths::lyrics_dir(),
        artist: snapshot.artist.clone(),
        title: snapshot.title.clone(),
        album: snapshot.album.clone(),
        source_app: snapshot.source_app.clone(),
        duration_ms,
    });
    shared.fetch_wake.notify_one();
}

/// Resolve lyrics for the current track if needed, then move the highlight to
/// wherever the interpolated playhead is.
///
/// Called on every pass of the media loop, so it must be cheap: the resolver
/// is consulted once per track and the index lookup is a binary search under
/// a read lock.
fn advance_cursor(
    shared: &Arc<Shared>,
    resolver: &mut LyricsResolver,
    session: Option<&mut GsmtcSession>,
    options: &Options,
    fetch_state: &mut TrackFetchState,
) {
    let Some(session) = session else {
        *fetch_state = TrackFetchState::default();
        shared.set_lyrics(Lyrics::default(), None);
        shared.forget_track();
        return;
    };
    if !session.has_session() {
        *fetch_state = TrackFetchState::default();
        shared.set_lyrics(Lyrics::default(), None);
        shared.forget_track();
        return;
    }

    let snapshot = session.snapshot().clone();
    // A control character as separator, so "A" + "B" cannot collide with
    // a title that happens to contain the separator itself.
    let key = track_cache_key(&snapshot.artist, &snapshot.title);
    let current = shared.resolved_for.read().clone();

    if !options.show_lyrics {
        fetch_state.deferred = None;
        fetch_state.pending_duration_refetch_key = None;
        if current.is_some() {
            shared.set_lyrics(Lyrics::default(), None);
            shared.forget_track();
        }
    } else if current.as_deref() != Some(key.as_str()) {
        // A new track: resolve, and remember which track these lines belong
        // to so the next pass costs nothing.
        fetch_state.deferred = None;
        fetch_state.pending_duration_refetch_key = None;
        resolver.set_provider(options.provider, options.online_api.clone());
        let local_or_memo = resolver
            .resolve_local_only(&snapshot.artist, &snapshot.title)
            .or_else(|| {
                shared
                    .online_memo
                    .read()
                    .as_ref()
                    .filter(|(k, _)| k == &key)
                    .map(|(_, l)| l.clone())
            });

        *shared.resolved_for.write() = Some(key.clone());
        if let Some(lyrics) = local_or_memo {
            shared.fetch_gen.fetch_add(1, Ordering::AcqRel);
            if snapshot.duration_ms > 0 {
                fetch_state.last_duration_ms = snapshot.duration_ms;
            }
            tracing::debug!(
                track = %key,
                lines = lyrics.lines.len(),
                source = %lyrics.source,
                "lyrics resolved locally"
            );
            shared.set_lyrics(lyrics, None);
        } else {
            // Clear stale lyrics immediately on track switch; enqueue online lookup async.
            shared.set_lyrics(Lyrics::default(), None);
            if options.provider.is_online() && !snapshot.title.trim().is_empty() {
                if should_defer_track_duration(snapshot.duration_ms, fetch_state.last_duration_ms) {
                    // Wait briefly for `TimelinePropertiesChanged` to deliver the
                    // new track's true duration before querying online providers.
                    fetch_state.deferred = Some(DeferredTrack {
                        key,
                        started_at: std::time::Instant::now(),
                        stale_duration_ms: snapshot.duration_ms,
                    });
                } else {
                    fetch_state.last_duration_ms = snapshot.duration_ms;
                    enqueue_online_fetch(shared, key, &snapshot, options, snapshot.duration_ms);
                }
            }
        }
    } else if let Some(deferred) = fetch_state.deferred.as_ref() {
        let ready = deferred.key != key
            || (snapshot.duration_ms > 0 && snapshot.duration_ms != deferred.stale_duration_ms)
            || deferred_remaining_ms(deferred, std::time::Instant::now()).is_none();
        if ready {
            let deferred = fetch_state.deferred.take().unwrap();
            if deferred.key == key
                && options.provider.is_online()
                && !snapshot.title.trim().is_empty()
            {
                let (effective_duration, needs_refetch) =
                    resolve_deferred_duration_ms(snapshot.duration_ms, deferred.stale_duration_ms);
                if effective_duration > 0 {
                    fetch_state.last_duration_ms = effective_duration;
                    fetch_state.pending_duration_refetch_key = None;
                } else if needs_refetch {
                    fetch_state.pending_duration_refetch_key = Some(key.clone());
                }
                enqueue_online_fetch(shared, key, &snapshot, options, effective_duration);
            }
        }
    } else if snapshot.duration_ms > 0 {
        let duration_updated = snapshot.duration_ms != fetch_state.last_duration_ms;
        fetch_state.last_duration_ms = snapshot.duration_ms;
        if duration_updated
            && fetch_state.pending_duration_refetch_key.as_deref() == Some(key.as_str())
            && options.provider.is_online()
            && !snapshot.title.trim().is_empty()
        {
            fetch_state.pending_duration_refetch_key = None;
            {
                let mut memo = shared.online_memo.write();
                if memo.as_ref().is_some_and(|(k, _)| k == &key) {
                    *memo = None;
                }
            }
            tracing::debug!(
                track = %key,
                duration_ms = snapshot.duration_ms,
                "true track duration arrived; refining online lyrics"
            );
            enqueue_online_fetch(shared, key, &snapshot, options, snapshot.duration_ms);
        }
    }

    // The interpolated clock, not WinRT's stale reported position.
    let position = session.position_now() + options.lyric_offset_ms as i64;
    // `index_at` returns an index, so the read lock is released here.
    let index = shared.lyrics.read().index_at(position);
    shared.set_lyric_index(index);

    // Keep the stored playhead moving for anything that shows it.
    session.sync_position();
    let updated = session.snapshot().clone();
    shared.update_position_anchor(&updated);
    *shared.snapshot.write() = updated;
}

// ---------------------------------------------------------------------------
// Preview mode
// ---------------------------------------------------------------------------

const DEMO_TRACK: &str = "夜航西飞";
const DEMO_ARTIST: &str = "WinBeautify";
const DEMO_ALBUM: &str = "Preview";
const DEMO_LOOP_MS: i64 = 48_000;

fn demo_snapshot(elapsed_ms: i64) -> MediaSnapshot {
    let position = elapsed_ms.rem_euclid(DEMO_LOOP_MS);
    MediaSnapshot {
        has_session: true,
        title: DEMO_TRACK.to_string(),
        artist: DEMO_ARTIST.to_string(),
        album: DEMO_ALBUM.to_string(),
        source_app: "WinBeautify.Preview".to_string(),
        status: PlaybackStatus::Playing,
        position_ms: position,
        duration_ms: DEMO_LOOP_MS,
        can_play: true,
        can_pause: true,
        can_skip_next: true,
        can_skip_previous: true,
        can_seek: true,
        artwork: None,
    }
}

/// A short synthetic LRC so preview mode exercises the real lyric pipeline
/// (parsing, offsetting, cursor lookup) rather than a stub.
const DEMO_LRC: &str = "\
[00:00.00]WinBeautify 预览模式
[00:04.00]这段文字用来预览歌词滚动效果
[00:08.50]单行居中显示，超出宽度自动省略
[00:13.00]指针移到组件上会显示播放控制
[00:18.00]右侧的频谱来自真实音频回放捕获
[00:23.00]没有播放声音时它会安静地停下
[00:28.00]把指针移开，控制按钮会让位给歌词
[00:34.00]以上均为演示内容
[00:40.00]在设置中心关闭预览模式即可恢复
[00:45.00]感谢使用 WinBeautify
";

fn demo_lyrics() -> Lyrics {
    let mut parsed = lrc::parse(DEMO_LRC);
    parsed.source = "demo".to_string();
    parsed
}

/// Deterministic pseudo-audio so the preview looks alive without playing
/// anything. A couple of sine oscillators plus a beat envelope is enough to
/// exercise the widget's rendering.
fn publish_demo_spectrum(shared: &Shared, options: &Options, elapsed_ms: u128) {
    if !options.show_spectrum {
        return;
    }
    let t = elapsed_ms as f32 / 1000.0;
    let bars = options.spectrum.bars.max(4);
    let beat = (t * 2.4).fract();
    let kick = (1.0 - beat).powi(6);
    let mut bands = Vec::with_capacity(bars);

    for i in 0..bars {
        let f = i as f32 / bars as f32;
        let tone = (t * (1.4 + f * 3.4) + i as f32 * 0.9).sin() * 0.5 + 0.5;
        // Center-weighted rhythmic emphasis matching the Dynamic Island capsule layout.
        let center_weight = (1.0 - ((f - 0.45) * 1.4).abs()).max(0.30);
        let value = ((tone * 0.50 + kick * center_weight * 0.80) * options.spectrum.sensitivity)
            .clamp(0.0, 1.0)
            .powf(1.3);
        bands.push(value);
    }

    shared.publish(Event::Spectrum(Arc::new(SpectrumFrame {
        bands,
        level: 0.5,
    })));
}

#[cfg(test)]
mod tests {
    use super::*;
    use beautify_core::event::EventBus;
    use beautify_core::model::LyricLine;

    #[test]
    fn track_cache_key_uses_control_char_to_avoid_space_collisions() {
        assert_ne!(track_cache_key("A B", "C"), track_cache_key("A", "B C"));
    }

    #[test]
    fn set_lyrics_publishes_lyrics_changed_event_when_document_updates() {
        let bus = EventBus::new();
        let received = Arc::new(Mutex::new(Vec::<String>::new()));
        let rec_clone = Arc::clone(&received);
        let _sub = bus.subscribe(move |ev| {
            if let Event::LyricsChanged(doc) = ev {
                rec_clone.lock().push(doc.source.clone());
            }
        });

        let module = MediaModule::new();
        *module.shared.bus.write() = Some(bus);

        let doc1 = Lyrics {
            lines: vec![LyricLine {
                time_ms: 1000,
                text: "First".into(),
            }],
            source: "local".into(),
        };
        module.shared.set_lyrics(doc1.clone(), Some(0));
        // Duplicate set should not spam another event.
        module.shared.set_lyrics(doc1, Some(0));
        // Different track with same line count/source MUST emit!
        let doc2 = Lyrics {
            lines: vec![LyricLine {
                time_ms: 1000,
                text: "Second".into(),
            }],
            source: "local".into(),
        };
        module.shared.set_lyrics(doc2, Some(0));

        assert_eq!(
            &*received.lock(),
            &["local".to_string(), "local".to_string()]
        );
    }

    #[test]
    fn stale_fetch_generation_is_discarded() {
        assert!(should_apply_fetch_result(2, 2, Some("A\u{1}B"), "A\u{1}B"));
        assert!(!should_apply_fetch_result(3, 2, Some("A\u{1}B"), "A\u{1}B"));
        assert!(!should_apply_fetch_result(
            2,
            2,
            Some("Other\u{1}Track"),
            "A\u{1}B"
        ));
    }

    #[test]
    fn widget_master_switch_gates_media_module_unless_island_takes_over() {
        let m = MediaModule::new();
        let mut cfg = Config::default();
        cfg.widget.enabled = false;
        cfg.media.enabled = true;
        cfg.island.enabled = false;
        assert!(!m.is_enabled(&cfg));
        cfg.island.enabled = true;
        cfg.island.show_media = true;
        assert!(m.is_enabled(&cfg));
        cfg.island.enabled = false;
        cfg.widget.enabled = true;
        assert!(m.is_enabled(&cfg));
    }

    #[test]
    fn switching_lyric_provider_forgets_cached_track() {
        let m = MediaModule::new();
        *m.shared.resolved_for.write() = Some("薛之谦\u{1}像风一样".to_string());

        let mut cfg = Config::default();
        cfg.media.lyric_provider = LyricProvider::Qq;
        m.apply(&cfg).unwrap();

        assert!(
            m.shared.resolved_for.read().is_none(),
            "changing lyric_provider must clear resolved_for so the active track re-fetches"
        );
    }

    #[test]
    fn track_duration_defer_detects_zero_or_stale_previous_duration() {
        assert!(should_defer_track_duration(0, 0));
        assert!(should_defer_track_duration(0, 255_000));
        assert!(should_defer_track_duration(255_000, 255_000));
        assert!(!should_defer_track_duration(185_000, 255_000));
        assert!(!should_defer_track_duration(185_000, 0));
    }

    #[test]
    fn expired_deferred_fetch_never_sends_stale_previous_duration() {
        assert_eq!(resolve_deferred_duration_ms(255_000, 255_000), (0, true));
        assert_eq!(resolve_deferred_duration_ms(0, 255_000), (0, true));
        assert_eq!(resolve_deferred_duration_ms(0, 0), (0, true));
        assert_eq!(
            resolve_deferred_duration_ms(243_000, 255_000),
            (243_000, false)
        );
        assert_eq!(resolve_deferred_duration_ms(243_000, 0), (243_000, false));
    }
}
