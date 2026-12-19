//! Global System Media Transport Controls (GSMTC) wrapper.
//!
//! One thing to know before reading further: WinRT events do **not** give you
//! the current position continuously. Sessions report timeline updates every
//! few seconds at best, so the position shown here is interpolated from the
//! last reported value plus wall-clock time while playing. Everything else
//! (track, transport state, capabilities) is event-driven.

use beautify_core::model::{MediaSnapshot, PlaybackStatus};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use windows::core::{IUnknown, Interface, Result as WinResult};
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as WinStatus,
};
use windows::Media::MediaPlaybackType;
use windows::Storage::Streams::{DataReader, IInputStream};

/// A transport command issued by the widget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Play,
    Pause,
    Toggle,
    Next,
    Previous,
    Seek(i64),
}

/// A `HANDLE` that any thread may signal.
///
/// WinRT delivers event callbacks on RPC threads, so the event used to wake the
/// watcher has to cross the thread boundary. A kernel event handle is safe to
/// signal from anywhere; only the Rust type is not `Send` by default. Cloning
/// shares the same handle and the last clone closes it.
#[derive(Clone)]
pub struct WakeEvent(Arc<WakeInner>);

struct WakeInner {
    handle: isize,
    flags: AtomicU8,
}

// SAFETY: a Win32 event handle is a process-wide kernel object. `SetEvent` is
// documented as callable from any thread, and the handle is closed only after
// the last clone is dropped — which happens after the watcher thread joins.
unsafe impl Send for WakeInner {}
unsafe impl Sync for WakeInner {}

impl WakeEvent {
    /// A full session/metadata/playback refresh is required.
    pub const FLAG_FULL: u8 = 1 << 0;
    /// Only the active session's timeline changed (high-frequency on QQ Music).
    pub const FLAG_TIMELINE: u8 = 1 << 1;

    /// Create a manual-reset event, so a signal arriving while the watcher is
    /// busy is not lost.
    pub fn new() -> Option<Self> {
        use windows::Win32::System::Threading::CreateEventW;
        let handle = unsafe { CreateEventW(None, true, false, None) }.ok()?;
        Some(Self(Arc::new(WakeInner {
            handle: handle.0 as isize,
            flags: AtomicU8::new(0),
        })))
    }

    /// The underlying Win32 handle, for `WaitForMultipleObjects`.
    pub fn raw_handle(&self) -> *mut core::ffi::c_void {
        self.0.handle as *mut core::ffi::c_void
    }

    /// Signal a full media refresh (commands, config changes, metadata/playback events).
    pub fn signal(&self) {
        self.0.flags.fetch_or(Self::FLAG_FULL, Ordering::AcqRel);
        self.set_event();
    }

    /// Signal a lightweight timeline-only update.
    pub fn signal_timeline(&self) {
        self.0.flags.fetch_or(Self::FLAG_TIMELINE, Ordering::AcqRel);
        self.set_event();
    }

    /// Atomically drain accumulated wake reason flags.
    pub fn take_flags(&self) -> u8 {
        self.0.flags.swap(0, Ordering::AcqRel)
    }

    fn set_event(&self) {
        use windows::Win32::System::Threading::SetEvent;
        unsafe {
            let _ = SetEvent(windows::Win32::Foundation::HANDLE(self.raw_handle()));
        }
    }

    pub fn reset(&self) {
        use windows::Win32::System::Threading::ResetEvent;
        unsafe {
            let _ = ResetEvent(windows::Win32::Foundation::HANDLE(self.raw_handle()));
        }
    }

    /// Wait until signalled, up to `timeout_ms`.
    ///
    /// Returns true when the event was signalled (and resets it).
    pub fn wait(&self, timeout_ms: i32) -> bool {
        use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::WaitForSingleObject;
        let result =
            unsafe { WaitForSingleObject(HANDLE(self.raw_handle()), timeout_ms.max(0) as u32) };
        if result == WAIT_OBJECT_0 {
            self.reset();
            true
        } else {
            false
        }
    }
}

impl Drop for WakeInner {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        unsafe {
            let _ = CloseHandle(HANDLE(self.handle as *mut core::ffi::c_void));
        }
    }
}

/// Short-lived anchor hold after issuing a WinRT `Seek` so an immediate
/// pre-seek `GetTimelineProperties()` read does not snap the knob back before
/// the player finishes updating its timeline.
const SEEK_HOLD_GRACE_MS: u64 = 1_500;
const SEEK_CONVERGE_TOLERANCE_MS: i64 = 2_000;
const SEEK_STALE_TOLERANCE_MS: i64 = 1_500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PendingSeek {
    pub pre_seek_ms: i64,
    pub target_ms: i64,
    pub issued_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SeekRefreshAction {
    /// Player timeline has caught up near `target_ms`; adopt reported position.
    Confirm,
    /// Player still reports pre-seek timeline within grace window; preserve seek anchor.
    Hold,
    /// Grace window elapsed without seek moving; fall back to live reported position.
    Expire,
}

pub(crate) fn should_hold_pending_seek(
    pending: &PendingSeek,
    reported_ms: i64,
    now: Instant,
) -> SeekRefreshAction {
    if now.saturating_duration_since(pending.issued_at).as_millis() as u64 >= SEEK_HOLD_GRACE_MS {
        return SeekRefreshAction::Expire;
    }
    if (reported_ms - pending.target_ms).abs() <= SEEK_CONVERGE_TOLERANCE_MS {
        return SeekRefreshAction::Confirm;
    }
    if (reported_ms - pending.pre_seek_ms).abs() <= SEEK_STALE_TOLERANCE_MS {
        return SeekRefreshAction::Hold;
    }
    SeekRefreshAction::Confirm
}

/// 100ns ticks between 1601-01-01 (WinRT `DateTime` / `FILETIME`) and
/// 1970-01-01 (Unix epoch).
const WIN_EPOCH_TO_UNIX_TICKS: i64 = 116_444_736_000_000_000;
/// Ignore `LastUpdatedTime` deltas larger than 10 minutes (guards against
/// uninitialized or stale timestamps from broken SMTC providers).
const MAX_PLAUSIBLE_UPDATE_AGE_MS: i64 = 600_000;
/// Fallback extrapolation cap when a player does not report `EndTime`.
const MAX_UNKNOWN_DURATION_AGE_MS: i64 = 300_000;

fn now_windows_ticks() -> i64 {
    let unix_ticks = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_nanos() / 100) as i64)
        .unwrap_or(0);
    WIN_EPOCH_TO_UNIX_TICKS.saturating_add(unix_ticks)
}

/// Compensate a SMTC-reported playback position using `LastUpdatedTime`.
///
/// While playing, `Position` reflects where the player was at `LastUpdatedTime`,
/// not `Instant::now()`. Adding `now - last_updated` removes both QQ Music's
/// ~50–150ms event lag and multi-second staleness when attaching mid-song.
pub(crate) fn compensate_timeline_position(
    reported_ms: i64,
    last_updated_ticks: i64,
    now_win_ticks: i64,
    playing: bool,
    duration_ms: i64,
) -> i64 {
    if !playing || last_updated_ticks <= 0 {
        return reported_ms;
    }
    let age_ms = now_win_ticks.saturating_sub(last_updated_ticks) / 10_000;
    if age_ms <= 0 || age_ms > MAX_PLAUSIBLE_UPDATE_AGE_MS {
        return reported_ms;
    }
    let max_age = if duration_ms > 0 {
        duration_ms
    } else {
        MAX_UNKNOWN_DURATION_AGE_MS
    };
    let effective = reported_ms.saturating_add(age_ms.min(max_age));
    if duration_ms > 0 {
        effective.min(duration_ms)
    } else {
        effective
    }
}

pub(crate) fn normalize_timeline(
    start_ticks: i64,
    end_ticks: i64,
    pos_ticks: i64,
) -> (i64, i64, i64) {
    let start_ms = start_ticks / 10_000;
    let end_ms = end_ticks / 10_000;
    let raw_pos_ms = pos_ticks / 10_000;
    let duration_ms = (end_ms - start_ms).max(0);
    let pos_ms = (raw_pos_ms - start_ms).max(0);
    let pos_ms = if duration_ms > 0 {
        pos_ms.min(duration_ms)
    } else {
        pos_ms
    };
    (start_ms, duration_ms, pos_ms)
}

/// Live connection to the Windows media session layer.
///
/// Must be created, used and dropped on the same thread — it holds WinRT
/// objects whose apartment is that thread's.
pub struct GsmtcSession {
    manager: Manager,
    session: Option<Session>,
    /// Registration tokens for the handlers currently attached to `session`.
    /// WinRT hands back an opaque `i64`; the matching `Remove*` method takes it
    /// back.
    tokens: Vec<i64>,
    manager_token: Option<i64>,
    sessions_token: Option<i64>,
    wake: Option<WakeEvent>,
    /// Last reported position and when we read it, for interpolation.
    anchor: Option<(i64, Instant)>,
    /// The position Windows reported on the previous refresh.
    ///
    /// Sessions repeat the same value for seconds at a time. Re-anchoring the
    /// interpolation on a repeat would pin the playhead to that stale value,
    /// which is exactly what stopped the lyric cursor from advancing.
    last_reported_ms: i64,
    last_updated_ticks: i64,
    start_ms: i64,
    pending_seek: Option<PendingSeek>,
    /// Artwork for the track it belongs to, so we only decode it once.
    artwork_key: String,
    artwork: Option<Arc<[u8]>>,
    /// Album art often is not ready when the metadata arrives, so a failed
    /// fetch is retried a few times before the track is given up on.
    artwork_attempts: u32,
    artwork_next_try: Option<Instant>,
    last: MediaSnapshot,
    session_id: String,
}

impl GsmtcSession {
    pub fn new() -> WinResult<Self> {
        let manager = Manager::RequestAsync()?.join()?;
        Ok(Self {
            manager,
            session: None,
            tokens: Vec::new(),
            manager_token: None,
            sessions_token: None,
            wake: None,
            anchor: None,
            last_reported_ms: -1,
            last_updated_ticks: 0,
            start_ms: 0,
            pending_seek: None,
            artwork_key: String::new(),
            artwork: None,
            artwork_attempts: 0,
            artwork_next_try: None,
            last: MediaSnapshot::default(),
            session_id: String::new(),
        })
    }

    /// Attach change handlers that only signal `wake`.
    ///
    /// Callbacks run on RPC threads and must not touch the session objects, so
    /// signalling the event is the entire body of every handler.
    pub fn subscribe(&mut self, wake: WakeEvent) {
        self.wake = Some(wake.clone());
        if self.manager_token.is_none() {
            let w = wake.clone();
            let handler = TypedEventHandler::new(move |_, _| {
                w.signal();
                Ok(())
            });
            if let Ok(token) = self.manager.CurrentSessionChanged(&handler) {
                self.manager_token = Some(token);
            }
        }
        if self.sessions_token.is_none() {
            let w = wake.clone();
            let handler = TypedEventHandler::new(move |_, _| {
                w.signal();
                Ok(())
            });
            if let Ok(token) = self.manager.SessionsChanged(&handler) {
                self.sessions_token = Some(token);
            }
        }
        if self.tokens.is_empty() && self.session.is_some() {
            self.attach_session_handlers(wake);
        }
    }

    fn attach_session_handlers(&mut self, wake: WakeEvent) {
        self.detach_session_handlers();
        let Some(session) = self.session.as_ref() else {
            return;
        };

        // The three subscriptions are identical apart from which event they
        // hang off, so they are written out rather than abstracted over.
        let w = wake.clone();
        let props = TypedEventHandler::new(move |_, _| {
            w.signal();
            Ok(())
        });
        if let Ok(token) = session.MediaPropertiesChanged(&props) {
            self.tokens.push(token);
        }
        let w = wake.clone();
        let playback = TypedEventHandler::new(move |_, _| {
            w.signal();
            Ok(())
        });
        if let Ok(token) = session.PlaybackInfoChanged(&playback) {
            self.tokens.push(token);
        }
        let w = wake.clone();
        let timeline = TypedEventHandler::new(move |_, _| {
            w.signal_timeline();
            Ok(())
        });
        if let Ok(token) = session.TimelinePropertiesChanged(&timeline) {
            self.tokens.push(token);
        }
    }

    fn detach_session_handlers(&mut self) {
        if let Some(session) = self.session.as_ref() {
            for token in self.tokens.drain(..) {
                // The token is only meaningful to the event it came from, but
                // removing an unknown token is a harmless no-op, so clearing
                // all three is safe and keeps the bookkeeping simple.
                let _ = session.RemoveMediaPropertiesChanged(token);
                let _ = session.RemovePlaybackInfoChanged(token);
                let _ = session.RemoveTimelinePropertiesChanged(token);
            }
        }
        self.tokens.clear();
    }

    /// Re-read everything from Windows and return the current snapshot.
    ///
    /// `artwork_budget` caps how many bytes of album art we are willing to
    /// base64 into the snapshot.
    pub fn refresh(&mut self, artwork_budget: usize) -> MediaSnapshot {
        // Re-resolve across all active sessions, keeping only Music sessions so
        // video players or browser videos never hijack lyrics or spectrum.
        let picked = self.pick_music_session();
        match picked {
            Some((session, id)) => {
                let changed =
                    !same_session(self.session.as_ref(), &session) || id != self.session_id;
                if changed {
                    self.detach_session_handlers();
                    self.session_id = id;
                    self.session = Some(session);
                    self.anchor = None;
                    self.last_reported_ms = -1;
                    self.last_updated_ticks = 0;
                    self.start_ms = 0;
                    self.pending_seek = None;
                    self.artwork_key.clear();
                    self.artwork = None;
                    self.artwork_attempts = 0;
                    self.artwork_next_try = None;
                    if let Some(wake) = self.wake.clone() {
                        self.attach_session_handlers(wake);
                    }
                }
            }
            None => {
                if self.session.is_some() {
                    self.detach_session_handlers();
                    self.session = None;
                    self.session_id.clear();
                    self.anchor = None;
                    self.last_reported_ms = -1;
                    self.last_updated_ticks = 0;
                    self.start_ms = 0;
                    self.pending_seek = None;
                    self.artwork_key.clear();
                    self.artwork = None;
                    self.artwork_attempts = 0;
                    self.artwork_next_try = None;
                }
                self.last = MediaSnapshot::default();
                return self.last.clone();
            }
        }

        let Some(session) = self.session.clone() else {
            self.last = MediaSnapshot::default();
            return self.last.clone();
        };

        let mut snapshot = MediaSnapshot {
            has_session: true,
            source_app: self.session_id.clone(),
            ..Default::default()
        };

        // --- track metadata -------------------------------------------------
        let mut artwork_source = None;
        match session
            .TryGetMediaPropertiesAsync()
            .and_then(|op| op.join())
        {
            Ok(props) => {
                snapshot.title = props
                    .Title()
                    .map(|s| s.to_string_lossy())
                    .unwrap_or_default();
                snapshot.artist = props
                    .Artist()
                    .map(|s| s.to_string_lossy())
                    .unwrap_or_default();
                snapshot.album = props
                    .AlbumTitle()
                    .map(|s| s.to_string_lossy())
                    .unwrap_or_default();
                artwork_source = props.Thumbnail().ok();
            }
            Err(e) => {
                tracing::debug!("media properties unavailable: {e}");
            }
        }

        // --- transport state and capabilities -------------------------------
        if let Ok(info) = session.GetPlaybackInfo() {
            if let Ok(status) = info.PlaybackStatus() {
                snapshot.status = match status {
                    WinStatus::Playing => PlaybackStatus::Playing,
                    WinStatus::Paused => PlaybackStatus::Paused,
                    WinStatus::Stopped => PlaybackStatus::Stopped,
                    WinStatus::Closed => PlaybackStatus::Closed,
                    _ => PlaybackStatus::Unknown,
                };
            }
            if let Ok(controls) = info.Controls() {
                snapshot.can_play = controls.IsPlayEnabled().unwrap_or(false);
                snapshot.can_pause = controls.IsPauseEnabled().unwrap_or(false);
                snapshot.can_skip_next = controls.IsNextEnabled().unwrap_or(false);
                snapshot.can_skip_previous = controls.IsPreviousEnabled().unwrap_or(false);
                snapshot.can_seek = controls.IsPlaybackPositionEnabled().unwrap_or(false);
            }
        }

        // --- track identity check (before timeline anchoring!) ---------------
        let key = format!(
            "{}\u{1}{}\u{1}{}",
            snapshot.title, snapshot.artist, snapshot.album
        );
        let track_changed = key != self.artwork_key;
        if track_changed {
            self.artwork_key = key;
            self.artwork = None;
            self.artwork_attempts = 0;
            // Media apps publish the metadata before the artwork is readable, so
            // the first attempt usually fails. Give it a moment, then retry.
            self.artwork_next_try = Some(Instant::now() + ARTWORK_FIRST_DELAY);
            self.pending_seek = None;
            self.anchor = None;
            self.last_reported_ms = -1;
            self.last_updated_ticks = 0;
        }

        // --- timeline, with LastUpdatedTime compensation & interpolation -----
        let was_playing = self.last.has_session && self.last.status == PlaybackStatus::Playing;
        let now_playing = snapshot.status == PlaybackStatus::Playing;
        let (duration_ms, reported_position, updated_ticks) = self.read_timeline(&session);
        snapshot.duration_ms = duration_ms;
        snapshot.position_ms = self.apply_timeline_update(
            duration_ms,
            reported_position,
            updated_ticks,
            was_playing,
            now_playing,
            track_changed,
        );

        let due = self
            .artwork_next_try
            .map(|at| Instant::now() >= at)
            .unwrap_or(false);
        if self.artwork.is_none() && due && self.artwork_attempts < ARTWORK_MAX_ATTEMPTS {
            self.artwork_attempts += 1;
            self.artwork =
                artwork_source.and_then(|reference| read_artwork(&reference, artwork_budget));
            self.artwork_next_try = if self.artwork.is_none() {
                Some(Instant::now() + ARTWORK_RETRY_DELAY)
            } else {
                None
            };
            if let Some(bytes) = self.artwork.as_ref() {
                tracing::debug!(
                    attempt = self.artwork_attempts,
                    bytes = bytes.len(),
                    "album art resolved"
                );
            } else {
                tracing::debug!(
                    attempt = self.artwork_attempts,
                    "album art not readable yet; will retry"
                );
            }
        }
        snapshot.artwork = self.artwork.clone();

        self.last = snapshot.clone();
        snapshot
    }

    /// Lightweight refresh that only re-reads `GetTimelineProperties()` on the
    /// active session, avoiding full session enumeration and metadata queries on
    /// high-frequency timeline events (e.g. QQ Music ~200ms ticks).
    pub fn refresh_timeline_only(&mut self) -> Option<MediaSnapshot> {
        if !self.last.has_session {
            return None;
        }
        let session = self.session.clone()?;
        let (duration_ms, reported_position, updated_ticks) = self.read_timeline(&session);
        let playing = self.last.status == PlaybackStatus::Playing;
        self.last.duration_ms = duration_ms;
        self.last.position_ms = self.apply_timeline_update(
            duration_ms,
            reported_position,
            updated_ticks,
            playing,
            playing,
            false,
        );
        Some(self.last.clone())
    }

    pub fn has_pending_seek(&self) -> bool {
        self.pending_seek.is_some()
    }

    fn read_timeline(&mut self, session: &Session) -> (i64, i64, i64) {
        if let Ok(timeline) = session.GetTimelineProperties() {
            let start_ticks = timeline.StartTime().map(|t| t.Duration).unwrap_or(0);
            let end_ticks = timeline.EndTime().map(|t| t.Duration).unwrap_or(0);
            let pos_ticks = timeline.Position().map(|t| t.Duration).unwrap_or(0);
            let updated_ticks = timeline
                .LastUpdatedTime()
                .map(|dt| dt.UniversalTime)
                .unwrap_or(0);
            let (start_ms, duration_ms, pos_ms) =
                normalize_timeline(start_ticks, end_ticks, pos_ticks);
            self.start_ms = start_ms;
            (duration_ms, pos_ms, updated_ticks)
        } else {
            (self.last.duration_ms, self.last_reported_ms.max(0), 0)
        }
    }

    fn apply_timeline_update(
        &mut self,
        duration_ms: i64,
        reported_position: i64,
        updated_ticks: i64,
        was_playing: bool,
        now_playing: bool,
        track_changed: bool,
    ) -> i64 {
        let now = Instant::now();
        let effective_pos = compensate_timeline_position(
            reported_position,
            updated_ticks,
            now_windows_ticks(),
            now_playing,
            duration_ms,
        );

        let hold_seek = match self.pending_seek {
            Some(pending) => match should_hold_pending_seek(&pending, reported_position, now) {
                SeekRefreshAction::Hold => true,
                SeekRefreshAction::Confirm | SeekRefreshAction::Expire => {
                    self.pending_seek = None;
                    false
                }
            },
            None => false,
        };

        if !hold_seek {
            let timeline_advanced = reported_position != self.last_reported_ms
                || (updated_ticks > 0 && updated_ticks != self.last_updated_ticks);
            if self.anchor.is_none() || track_changed || timeline_advanced {
                self.anchor = Some((effective_pos, now));
            } else if was_playing && !now_playing {
                // Freeze at the interpolated pause moment instead of snapping back
                // to the stale base timestamp.
                let frozen = self
                    .anchor
                    .map(|(base, at)| {
                        interpolate(base, at.elapsed().as_millis() as i64, true, duration_ms)
                    })
                    .unwrap_or(effective_pos);
                self.anchor = Some((frozen, now));
            } else if !was_playing && now_playing {
                let resumed = self.anchor.map(|(base, _)| base).unwrap_or(effective_pos);
                self.anchor = Some((resumed, now));
            }
            self.last_reported_ms = reported_position;
            self.last_updated_ticks = updated_ticks;
        }

        match self.anchor {
            Some((base, at)) => interpolate(
                base,
                at.elapsed().as_millis() as i64,
                now_playing,
                duration_ms,
            ),
            None => effective_pos,
        }
    }

    /// Where playback is *right now*, interpolated from the last report.
    ///
    /// Sessions report their timeline only every few seconds, so the value
    /// WinRT hands back goes stale almost immediately. Anything that has to
    /// follow the music — the lyric cursor above all — must use this instead.
    pub fn position_now(&self) -> i64 {
        if !self.last.has_session {
            return 0;
        }
        let Some((base, at)) = self.anchor else {
            return self.last.position_ms;
        };
        interpolate(
            base,
            at.elapsed().as_millis() as i64,
            self.last.status == PlaybackStatus::Playing,
            self.last.duration_ms,
        )
    }

    /// Fold the interpolated position back into the stored snapshot, without
    /// touching WinRT.
    pub fn sync_position(&mut self) {
        if !self.last.has_session {
            return;
        }
        let position = self.position_now();
        if self.last.duration_ms > 0 {
            self.last.position_ms = position.min(self.last.duration_ms);
        } else {
            self.last.position_ms = position;
        }
    }

    pub fn has_session(&self) -> bool {
        self.last.has_session
    }

    pub fn active_source_app(&self) -> Option<&str> {
        if self.session.is_some() && !self.session_id.is_empty() {
            Some(&self.session_id)
        } else {
            None
        }
    }

    pub fn is_playing(&self) -> bool {
        self.last.status == PlaybackStatus::Playing
    }

    fn pick_music_session(&self) -> Option<(Session, String)> {
        let sessions = self.manager.GetSessions().ok()?;
        let count = sessions.Size().ok()?;
        if count == 0 {
            return None;
        }
        let current_id = self
            .manager
            .GetCurrentSession()
            .ok()
            .and_then(|s| s.SourceAppUserModelId().ok())
            .map(|s| s.to_string_lossy());

        let mut entries: Vec<(Session, MusicCandidate)> = Vec::with_capacity(count as usize);
        for i in 0..count {
            let Ok(session) = sessions.GetAt(i) else {
                continue;
            };
            let source_id = session
                .SourceAppUserModelId()
                .map(|s| s.to_string_lossy())
                .unwrap_or_default();
            let (is_music, is_playing) = if is_excluded_non_music_source(&source_id) {
                (false, false)
            } else {
                match session.GetPlaybackInfo() {
                    Ok(info) => {
                        let is_music = info.PlaybackType().ok().and_then(|r| r.Value().ok())
                            == Some(MediaPlaybackType::Music);
                        let is_playing = info.PlaybackStatus() == Ok(WinStatus::Playing);
                        (is_music, is_playing)
                    }
                    Err(_) => (false, false),
                }
            };
            entries.push((
                session,
                MusicCandidate {
                    source_id,
                    is_music,
                    is_playing,
                },
            ));
        }

        let candidates: Vec<MusicCandidate> = entries.iter().map(|(_, c)| c.clone()).collect();
        let chosen_idx = select_best_music_index(&candidates, current_id.as_deref())?;
        let (session, cand) = entries.swap_remove(chosen_idx);
        Some((session, cand.source_id))
    }

    pub fn snapshot(&self) -> &MediaSnapshot {
        &self.last
    }

    pub fn control(&mut self, command: Command) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let result = match command {
            Command::Play => session.TryPlayAsync().and_then(|op| op.join()),
            Command::Pause => session.TryPauseAsync().and_then(|op| op.join()),
            Command::Toggle => {
                if self.last.status == PlaybackStatus::Playing {
                    session.TryPauseAsync().and_then(|op| op.join())
                } else {
                    session.TryPlayAsync().and_then(|op| op.join())
                }
            }
            Command::Next => {
                self.pending_seek = None;
                session.TrySkipNextAsync().and_then(|op| op.join())
            }
            Command::Previous => {
                self.pending_seek = None;
                session.TrySkipPreviousAsync().and_then(|op| op.join())
            }
            Command::Seek(pos_ms) => {
                let target_ms = clamp_seek_ms(pos_ms, self.last.duration_ms);
                let ticks = self
                    .start_ms
                    .saturating_add(target_ms)
                    .saturating_mul(10_000);
                let res = session
                    .TryChangePlaybackPositionAsync(ticks)
                    .and_then(|op| op.join());
                if matches!(res, Ok(true)) {
                    let now = Instant::now();
                    self.pending_seek = Some(PendingSeek {
                        pre_seek_ms: self.last_reported_ms,
                        target_ms,
                        issued_at: now,
                    });
                    self.anchor = Some((target_ms, now));
                    self.last.position_ms = target_ms;
                }
                tracing::debug!(
                    target_ms,
                    can_seek = self.last.can_seek,
                    ?res,
                    "media seek command finished"
                );
                res
            }
        };
        if let Err(e) = result {
            tracing::debug!("media command {command:?} failed: {e}");
        }
    }
}

impl Drop for GsmtcSession {
    fn drop(&mut self) {
        self.detach_session_handlers();
        if let Some(token) = self.manager_token.take() {
            let _ = self.manager.RemoveCurrentSessionChanged(token);
        }
        if let Some(token) = self.sessions_token.take() {
            let _ = self.manager.RemoveSessionsChanged(token);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MusicCandidate {
    pub source_id: String,
    pub is_music: bool,
    pub is_playing: bool,
}

const EXCLUDED_NON_MUSIC_STEMS: &[&str] = &[
    // Browsers frequently self-report MediaPlaybackType::Music for HTML5 <video>.
    "chrome",
    "msedge",
    "msedgewebview2",
    "firefox",
    "brave",
    "opera",
    "operagx",
    "vivaldi",
    "qqbrowser",
    "360se",
    "360chrome",
    "360chromex",
    "sogouexplorer",
    "liebao",
    "quark",
    "ucbrowser",
    "centbrowser",
    "chromium",
    "waterfox",
    "librewolf",
    "floorp",
    "zen",
    "arc",
    "tor",
    "308046b0af4a39cb",
    "6f193ccc56814779",
    // Dedicated video / streaming desktop players.
    "bilibili",
    "vlc",
    "potplayer",
    "potplayermini",
    "potplayermini64",
    "mpv",
    "mpc-hc",
    "mpc-hc64",
    "mpc-be",
    "mpc-be64",
    "kmplayer",
    "gom",
    "iqiyi",
    "qqlive",
    "youku",
    "douyin",
    "kodi",
    "plex",
    "emby",
    "jellyfin",
];

const EXCLUDED_BROWSER_PREFIXES: &[&str] = &[
    "chrome",
    "msedge",
    "msedgewebview2",
    "firefox",
    "brave",
    "opera",
    "vivaldi",
    "qqbrowser",
    "chromium",
    "arc",
];

/// Filters out web browsers and dedicated video players whose GSMTC sessions
/// self-report `MediaPlaybackType::Music` (notably Chrome/Edge web video).
pub(crate) fn is_excluded_non_music_source(source_app: &str) -> bool {
    let trimmed = source_app.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    let tail = lower.rsplit(['\\', '/']).next().unwrap_or(&lower);
    let no_exe = tail.strip_suffix(".exe").unwrap_or(tail);
    let stem = no_exe.split(['!', '_']).next().unwrap_or(no_exe);
    let before_crx = no_exe.split("._").next().unwrap_or(no_exe);

    if EXCLUDED_NON_MUSIC_STEMS.contains(&stem)
        || EXCLUDED_NON_MUSIC_STEMS.contains(&before_crx)
        || stem.starts_with("potplayer")
        || stem == "microsoft.zunevideo"
        || stem == "microsoft.microsoftedge"
        || stem.starts_with("microsoft.microsoftedge.")
        || stem == "mozilla.firefox"
    {
        return true;
    }

    if let Some((first_dot, _)) = stem.split_once('.') {
        if EXCLUDED_BROWSER_PREFIXES.contains(&first_dot) {
            return true;
        }
    }
    false
}

pub(crate) fn select_best_music_index(
    candidates: &[MusicCandidate],
    current_id: Option<&str>,
) -> Option<usize> {
    candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.is_music && !is_excluded_non_music_source(&c.source_id))
        .max_by_key(|(idx, c)| {
            let matches_current = current_id
                .is_some_and(|cur| !cur.is_empty() && cur.eq_ignore_ascii_case(&c.source_id));
            (c.is_playing, matches_current, usize::MAX - *idx)
        })
        .map(|(idx, _)| idx)
}

fn same_session(existing: Option<&Session>, candidate: &Session) -> bool {
    let Some(existing) = existing else {
        return false;
    };
    match (existing.cast::<IUnknown>(), candidate.cast::<IUnknown>()) {
        (Ok(a), Ok(b)) => a.as_raw() == b.as_raw(),
        _ => false,
    }
}

/// Advance a reported playhead by the time since it was reported.
///
/// Split out from [`GsmtcSession::position_now`] because this is the piece that
/// decides whether lyrics follow the music, and it should be testable without
/// a live media session.
pub fn interpolate(base_ms: i64, elapsed_ms: i64, playing: bool, duration_ms: i64) -> i64 {
    if !playing {
        // Paused: the playhead is wherever the last report left it.
        return base_ms;
    }
    let position = base_ms.saturating_add(elapsed_ms.max(0));
    if duration_ms > 0 {
        position.min(duration_ms)
    } else {
        position
    }
}

/// Clamp a user-requested seek position (in milliseconds) to `[0, duration_ms]`.
pub fn clamp_seek_ms(target_ms: i64, duration_ms: i64) -> i64 {
    if duration_ms > 0 {
        target_ms.clamp(0, duration_ms)
    } else {
        target_ms.max(0)
    }
}

/// How long to wait before the first album-art attempt, and between retries.
///
/// Apps publish `Title`/`Artist` well before `Thumbnail` is readable, so an
/// immediate first try fails for almost every track change.
const ARTWORK_FIRST_DELAY: std::time::Duration = std::time::Duration::from_millis(250);
const ARTWORK_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(600);
const ARTWORK_MAX_ATTEMPTS: u32 = 12;

/// Read the album art raw encoded bytes directly (no Base64 overhead).
fn read_artwork(
    reference: &windows::Storage::Streams::IRandomAccessStreamReference,
    budget: usize,
) -> Option<Arc<[u8]>> {
    let stream = match reference.OpenReadAsync().ok().and_then(|op| op.join().ok()) {
        Some(stream) => stream,
        None => {
            tracing::debug!("artwork: OpenReadAsync failed");
            return None;
        }
    };
    let size = stream.Size().ok()? as usize;
    if size == 0 || size > budget {
        tracing::debug!(size, budget, "artwork: size rejected");
        return None;
    }

    let input: IInputStream = match stream.cast() {
        Ok(input) => input,
        Err(e) => {
            tracing::debug!("artwork: IInputStream cast failed: {e:?}");
            return None;
        }
    };
    let reader = DataReader::CreateDataReader(&input).ok()?;
    match reader
        .LoadAsync(size as u32)
        .ok()
        .and_then(|op| op.join().ok())
    {
        Some(_) => {}
        None => {
            tracing::debug!("artwork: LoadAsync failed");
            return None;
        }
    }
    let mut buffer = vec![0u8; size];
    reader.ReadBytes(&mut buffer).ok()?;

    Some(Arc::from(buffer))
}

#[cfg(test)]
mod interpolation_tests {
    use super::interpolate;

    #[test]
    fn a_playing_playhead_advances_with_the_clock() {
        // The bug this guards: using the reported position directly makes the
        // lyric sit still between reports and then jump.
        assert_eq!(interpolate(1_000, 500, true, 0), 1_500);
        assert_eq!(interpolate(1_000, 0, true, 0), 1_000);
    }

    #[test]
    fn a_paused_playhead_does_not_move() {
        assert_eq!(interpolate(4_200, 9_999, false, 0), 4_200);
    }

    #[test]
    fn the_playhead_never_passes_the_end_of_the_track() {
        assert_eq!(interpolate(179_000, 5_000, true, 180_000), 180_000);
    }

    #[test]
    fn an_unknown_duration_is_not_treated_as_zero_length() {
        assert_eq!(interpolate(0, 12_345, true, 0), 12_345);
    }

    #[test]
    fn seek_target_clamps_within_track_bounds() {
        assert_eq!(super::clamp_seek_ms(-500, 120_000), 0);
        assert_eq!(super::clamp_seek_ms(45_000, 120_000), 45_000);
        assert_eq!(super::clamp_seek_ms(180_000, 120_000), 120_000);
        assert_eq!(super::clamp_seek_ms(-10, 0), 0);
        assert_eq!(super::clamp_seek_ms(32_000, 0), 32_000);
    }

    #[test]
    fn non_zero_start_time_normalizes_duration_and_position() {
        let (start_ms, dur_ms, pos_ms) =
            super::normalize_timeline(10_000 * 10_000, 190_000 * 10_000, 70_000 * 10_000);
        assert_eq!(start_ms, 10_000);
        assert_eq!(dur_ms, 180_000);
        assert_eq!(pos_ms, 60_000);
    }

    #[test]
    fn pending_seek_holds_against_stale_pre_seek_report_then_confirms_or_expires() {
        use super::{should_hold_pending_seek, PendingSeek, SeekRefreshAction};
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let pending = PendingSeek {
            pre_seek_ms: 40_000,
            target_ms: 120_000,
            issued_at: t0,
        };
        // Immediate refresh returning old pre-seek clock stays anchored on target.
        assert_eq!(
            should_hold_pending_seek(&pending, 40_200, t0 + Duration::from_millis(50)),
            SeekRefreshAction::Hold
        );
        // Once player updates timeline near target, refresh adopts live position.
        assert_eq!(
            should_hold_pending_seek(&pending, 120_300, t0 + Duration::from_millis(200)),
            SeekRefreshAction::Confirm
        );
        // If player never honors seek after grace timeout, fall back cleanly.
        assert_eq!(
            should_hold_pending_seek(&pending, 41_600, t0 + Duration::from_millis(1_600)),
            SeekRefreshAction::Expire
        );
    }

    #[test]
    fn last_updated_time_compensation_advances_playing_but_not_paused() {
        let base_ticks = 133_000_000_000_000_000i64;
        // 1.5s elapsed since LastUpdatedTime while Playing -> advances by 1500ms.
        let pos = super::compensate_timeline_position(
            60_000,
            base_ticks,
            base_ticks + 1_500 * 10_000,
            true,
            180_000,
        );
        assert_eq!(pos, 61_500);

        // Paused -> does not advance past reported position.
        let paused = super::compensate_timeline_position(
            60_000,
            base_ticks,
            base_ticks + 1_500 * 10_000,
            false,
            180_000,
        );
        assert_eq!(paused, 60_000);

        // Clamped to track duration.
        let clamped = super::compensate_timeline_position(
            179_000,
            base_ticks,
            base_ticks + 5_000 * 10_000,
            true,
            180_000,
        );
        assert_eq!(clamped, 180_000);

        // Uninitialized / absurdly stale LastUpdatedTime is ignored safely.
        assert_eq!(
            super::compensate_timeline_position(
                60_000,
                0,
                base_ticks + 5_000 * 10_000,
                true,
                180_000,
            ),
            60_000
        );
        assert_eq!(
            super::compensate_timeline_position(
                60_000,
                base_ticks,
                base_ticks + 900_000 * 10_000,
                true,
                180_000,
            ),
            60_000
        );
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    fn cand(id: &str, music: bool, playing: bool) -> MusicCandidate {
        MusicCandidate {
            source_id: id.to_string(),
            is_music: music,
            is_playing: playing,
        }
    }

    #[test]
    fn excludes_non_music_even_when_playing_and_current() {
        let list = vec![
            cand("msedge.exe", false, true),
            cand("potplayer.exe", false, true),
        ];
        assert_eq!(select_best_music_index(&list, Some("msedge.exe")), None);
    }

    #[test]
    fn prefers_playing_music_over_paused_current() {
        let list = vec![
            cand("msedge.exe", false, true),
            cand("QQMusic.exe", true, false),
            cand("cloudmusic.exe", true, true),
        ];
        assert_eq!(select_best_music_index(&list, Some("QQMusic.exe")), Some(2));
    }

    #[test]
    fn prefers_current_id_among_tied_music_sessions() {
        let list = vec![
            cand("QQMusic.exe", true, true),
            cand("Spotify.exe", true, true),
        ];
        assert_eq!(select_best_music_index(&list, Some("Spotify.exe")), Some(1));
    }

    #[test]
    fn rejects_browsers_and_video_players_even_when_reporting_music() {
        for app in [
            "",
            "chrome.exe",
            "Chrome",
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            "msedge.exe",
            "MSEdge",
            "MSEdge._crx_abcdef",
            "firefox.exe",
            "308046B0AF4A39CB",
            "brave.exe",
            "opera.exe",
            "qqbrowser.exe",
            "bilibili.exe",
            "PotPlayerMini64.exe",
            "vlc.exe",
            "Microsoft.ZuneVideo_8wekyb3d8bbwe!Microsoft.ZuneVideo",
        ] {
            assert!(
                is_excluded_non_music_source(app),
                "{app:?} should be excluded as browser/video source"
            );
        }

        for app in [
            "cloudmusic.exe",
            "QQMusic.exe",
            "Spotify.exe",
            "SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify",
            "AppleInc.AppleMusicWin_nzyj5cx40ttqa!App",
            "Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic",
            "lx-music-desktop.exe",
            "YesPlayMusic.exe",
            "foobar2000.exe",
            "KuGou.exe",
            "QishuiMusic.exe",
        ] {
            assert!(
                !is_excluded_non_music_source(app),
                "{app:?} is a music app and must not be excluded"
            );
        }
    }

    #[test]
    fn select_best_music_ignores_playing_browser_even_if_is_music_true() {
        let browser_only = vec![
            cand("chrome.exe", true, true),
            cand("MSEdge._crx_abcdef", true, true),
        ];
        assert_eq!(
            select_best_music_index(&browser_only, Some("chrome.exe")),
            None
        );

        let mixed = vec![
            cand("chrome.exe", true, true),
            cand("QQMusic.exe", true, false),
        ];
        assert_eq!(select_best_music_index(&mixed, Some("chrome.exe")), Some(1));
    }
}
