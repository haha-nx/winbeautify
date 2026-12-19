//! AI coding agent activity monitor module for WinBeautify Dynamic Island.
//!
//! Combines four layers without injecting into external processes:
//! 1. Native CLI lifecycle hooks (`--agent-hook`) over a local named pipe
//! 2. Filesystem & window heuristics (`ReadDirectoryChanges` / mtime poll for Antigravity & dsh)
//! 3. Windows native `UserNotificationListener` for ChatGPT / desktop / web alerts
//! 4. Open CLI notify command (`agent-notify`) over the same named pipe

pub mod hooks;
pub mod notifications;
pub mod pipe;
pub mod tracker;
pub mod watchers;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use beautify_core::config::Config;
use beautify_core::event::{Event, EventBus};
use beautify_core::model::{AgentSnapshot, AgentSource, AgentTask, AgentWorkState};
use beautify_core::module::{Module, ModuleContext, ModuleResult};
use parking_lot::{Mutex, RwLock};

use pipe::AgentEventPayload;
use tracker::{now_ms, AgentTracker};
use watchers::{find_window_for_source, focus_agent_window, watch_interval, FileAgentWatcher};

struct Shared {
    bus: RwLock<Option<EventBus>>,
    config: RwLock<Config>,
    tracker: Mutex<AgentTracker>,
    stop: Arc<AtomicBool>,
    wake_lock: std::sync::Mutex<()>,
    wake_cv: std::sync::Condvar,
}

impl Shared {
    fn ingest_payload(&self, payload: AgentEventPayload) {
        let cfg = self.config.read().clone();
        let Some(state) = AgentWorkState::from_id(&payload.state) else {
            return;
        };
        let source = AgentSource::from_id(&payload.source);
        if !tracker::source_enabled(&cfg, source) {
            return;
        }
        let session = if payload.session_id.trim().is_empty() {
            "default".to_string()
        } else {
            payload.session_id.trim().to_string()
        };
        let id = format!("{}:{session}", source.id());
        let (hwnd_raw, found_pid) = find_window_for_source(source);
        let pid = if payload.pid != 0 {
            payload.pid
        } else {
            found_pid
        };
        let title = if payload.title.trim().is_empty() {
            source.display_name().to_string()
        } else {
            payload.title.trim().to_string()
        };
        let label = if source == AgentSource::Custom && !payload.source.trim().is_empty() {
            payload.source.trim().to_string()
        } else {
            source.display_name().to_string()
        };

        let task = AgentTask {
            id,
            source,
            label,
            title,
            detail: payload.detail.trim().to_string(),
            state,
            updated_at_ms: now_ms(),
            hwnd_raw,
            pid,
        };
        let changed = {
            let mut tr = self.tracker.lock();
            tr.upsert(task)
        };
        if changed {
            self.publish(&cfg);
        }
    }

    fn ingest_tasks(&self, tasks: Vec<AgentTask>) {
        if tasks.is_empty() {
            return;
        }
        let cfg = self.config.read().clone();
        let changed = {
            let mut tr = self.tracker.lock();
            let mut any = false;
            for t in tasks {
                if tracker::source_enabled(&cfg, t.source) && tr.upsert(t) {
                    any = true;
                }
            }
            any
        };
        if changed {
            self.publish(&cfg);
        }
    }

    fn sweep(&self) {
        let cfg = self.config.read().clone();
        let changed = self.tracker.lock().sweep(&cfg, now_ms());
        if changed {
            self.publish(&cfg);
        }
    }

    fn publish(&self, cfg: &Config) {
        let snapshot = self.tracker.lock().snapshot(cfg);
        if let Some(bus) = self.bus.read().clone() {
            bus.publish(&Event::AgentChanged(Arc::new(snapshot)));
        }
    }
}

pub struct AgentModule {
    shared: Arc<Shared>,
    pipe_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    watch_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Default for AgentModule {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentModule {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                bus: RwLock::new(None),
                config: RwLock::new(Config::default()),
                tracker: Mutex::new(AgentTracker::default()),
                stop: Arc::new(AtomicBool::new(false)),
                wake_lock: std::sync::Mutex::new(()),
                wake_cv: std::sync::Condvar::new(),
            }),
            pipe_thread: Mutex::new(None),
            watch_thread: Mutex::new(None),
        }
    }

    pub fn snapshot(&self) -> AgentSnapshot {
        let cfg = self.shared.config.read().clone();
        self.shared.tracker.lock().snapshot(&cfg)
    }

    /// Bring the window associated with tracked task `id` to the foreground, and
    /// dismiss finished/approval notifications on interaction.
    pub fn activate_task(&self, id: &str) -> bool {
        let task = {
            let cfg = self.shared.config.read().clone();
            self.snapshot()
                .tasks
                .into_iter()
                .find(|t| t.id == id)
                .map(|t| (t, cfg))
        };
        let Some((task, cfg)) = task else {
            return false;
        };
        let focused = focus_agent_window(task.source, task.hwnd_raw, task.pid);
        if task.state != AgentWorkState::Working && self.shared.tracker.lock().dismiss(id) {
            self.shared.publish(&cfg);
        }
        focused
    }
}

impl Module for AgentModule {
    fn name(&self) -> &'static str {
        "agent"
    }

    fn is_enabled(&self, config: &Config) -> bool {
        config.island.enabled && config.island.agent_enabled
    }

    fn start(&self, ctx: ModuleContext) -> ModuleResult {
        let mut pipe_guard = self.pipe_thread.lock();
        if pipe_guard.is_some() {
            return Ok(());
        }
        let cfg = ctx.config.get();
        *self.shared.bus.write() = Some(ctx.bus.clone());
        *self.shared.config.write() = cfg;
        self.shared.stop.store(false, Ordering::Release);

        let shared_for_pipe = Arc::clone(&self.shared);
        let stop_pipe = Arc::clone(&self.shared.stop);
        let shared_stop = Arc::clone(&self.shared);
        *pipe_guard = Some(
            std::thread::Builder::new()
                .name("wb-agent-pipe".into())
                .spawn(move || {
                    pipe::run_pipe_server(
                        stop_pipe,
                        Arc::new(move |payload| {
                            if !shared_stop.stop.load(Ordering::Acquire) {
                                shared_for_pipe.ingest_payload(payload);
                            }
                        }),
                    );
                })?,
        );

        let shared_for_watch = Arc::clone(&self.shared);
        let stop_for_watch = Arc::clone(&self.shared);
        *self.watch_thread.lock() = Some(beautify_core::module::spawn_supervised(
            "wb-agent-watch",
            move || stop_for_watch.stop.load(Ordering::Acquire),
            Some(ctx.bus.clone()),
            Default::default(),
            move || run_watch_thread(Arc::clone(&shared_for_watch)),
        )?);
        Ok(())
    }

    fn apply(&self, config: &Config) -> ModuleResult {
        *self.shared.config.write() = config.clone();
        let changed = self.shared.tracker.lock().sweep(config, now_ms());
        if changed {
            self.shared.publish(config);
        }
        Ok(())
    }

    fn stop(&self) -> ModuleResult {
        let pipe_handle = self.pipe_thread.lock().take();
        let watch_handle = self.watch_thread.lock().take();
        if pipe_handle.is_none() && watch_handle.is_none() {
            return Ok(());
        }
        self.shared.stop.store(true, Ordering::Release);
        {
            let _guard = self
                .shared
                .wake_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.shared.wake_cv.notify_all();
        }
        pipe::poke_pipe_for_shutdown();
        if let Some(h) = watch_handle {
            let _ = h.join();
        }
        if let Some(h) = pipe_handle {
            let _ = h.join();
        }
        let cfg = self.shared.config.read().clone();
        if self.shared.tracker.lock().clear() {
            self.shared.publish(&cfg);
        }
        *self.shared.bus.write() = None;
        Ok(())
    }
}

impl Drop for AgentModule {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

struct ComGuard(bool);

impl ComGuard {
    fn init_mta() -> Self {
        let hr = unsafe {
            windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_MULTITHREADED,
            )
        };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}

fn run_watch_thread(shared: Arc<Shared>) {
    let _com = ComGuard::init_mta();
    let mut file_watcher = FileAgentWatcher::new_for_user();
    let mut notif_watcher = notifications::NotificationWatcher::new();
    let step = watch_interval();

    while !shared.stop.load(Ordering::Acquire) {
        let cfg = shared.config.read().clone();
        if let Some(fw) = file_watcher.as_mut() {
            shared.ingest_tasks(fw.poll(&cfg));
        }
        if cfg.island.agent_enabled {
            let toasts = notif_watcher.poll();
            shared.ingest_tasks(toasts);
        }
        shared.sweep();
        let guard = shared.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !shared.stop.load(Ordering::Acquire) {
            let _ = shared.wake_cv.wait_timeout(guard, step);
        }
    }
}
