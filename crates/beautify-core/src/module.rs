//! The module contract every feature crate implements.
//!
//! Modules are shared as `Arc<dyn Module>` because two things need them at
//! once: the host's lifecycle registry (start / apply / stop) and the UI layer,
//! which calls query and control methods on the concrete type. Every method is
//! therefore `&self`, and a module keeps its mutable state behind its own locks
//! — which is what it has to do anyway, since its worker threads outlive the
//! call that started them.

use crate::config::Config;
use crate::event::{Event, EventBus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Restart backoff and circuit-breaker policy for supervised worker threads.
#[derive(Debug, Clone)]
pub struct RestartPolicy {
    pub backoffs: &'static [Duration],
    pub max_panics: usize,
    pub window: Duration,
}

const DEFAULT_BACKOFFS: &[Duration] = &[
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(15),
];

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            backoffs: DEFAULT_BACKOFFS,
            max_panics: 3,
            window: Duration::from_secs(600),
        }
    }
}

/// A stop signal paired with a `Condvar` so supervised threads exit promptly
/// even while waiting inside a restart backoff delay or periodic loop.
#[derive(Default)]
pub struct StopSignal {
    stopped: AtomicBool,
    lock: Mutex<()>,
    cv: Condvar,
}

impl StopSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&self) {
        self.stopped.store(false, Ordering::Release);
    }

    pub fn trigger(&self) {
        self.stopped.store(true, Ordering::Release);
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.cv.notify_all();
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub fn wait_timeout(&self, duration: Duration) -> bool {
        if self.is_stopped() {
            return true;
        }
        let guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_stopped() {
            return true;
        }
        let _ = self.cv.wait_timeout(guard, duration);
        self.is_stopped()
    }
}

fn format_panic_payload(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Spawn a background worker thread with panic recovery, exponential backoff,
/// and a sliding-window circuit breaker.
pub fn spawn_supervised<S, F>(
    name: &'static str,
    should_stop: S,
    bus: Option<EventBus>,
    policy: RestartPolicy,
    mut body: F,
) -> std::io::Result<std::thread::JoinHandle<()>>
where
    S: Fn() -> bool + Send + 'static,
    F: FnMut() + Send + 'static,
{
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let mut recent_panics: Vec<Instant> = Vec::new();
            while !should_stop() {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut body));
                match result {
                    Ok(()) => break,
                    Err(payload) => {
                        let message = format_panic_payload(&*payload);
                        let now = Instant::now();
                        recent_panics
                            .retain(|t| now.saturating_duration_since(*t) <= policy.window);
                        recent_panics.push(now);
                        let count = recent_panics.len();
                        tracing::error!(
                            worker = name,
                            panics_in_window = count,
                            "supervised worker panicked: {message}"
                        );
                        if count >= policy.max_panics || should_stop() {
                            if count >= policy.max_panics {
                                tracing::error!(
                                worker = name,
                                "supervised worker circuit breaker tripped after {count} panics"
                            );
                                if let Some(ref b) = bus {
                                    b.publish(&Event::ModuleFaulted {
                                        module: name,
                                        message,
                                    });
                                }
                            }
                            break;
                        }
                        let delay = policy
                            .backoffs
                            .get(count.saturating_sub(1))
                            .copied()
                            .or_else(|| policy.backoffs.last().copied())
                            .unwrap_or(Duration::from_secs(1));
                        let start = Instant::now();
                        while !should_stop() && start.elapsed() < delay {
                            let remaining = delay.saturating_sub(start.elapsed());
                            std::thread::sleep(remaining.min(Duration::from_millis(50)));
                        }
                    }
                }
            }
        })
}

/// Everything a module needs from the host at startup.
#[derive(Clone)]
pub struct ModuleContext {
    /// Shared publish/subscribe bus.
    pub bus: EventBus,
    /// The live configuration.
    pub config: Arc<crate::config::ConfigManager>,
}

impl ModuleContext {
    pub fn new(bus: EventBus, config: Arc<crate::config::ConfigManager>) -> Self {
        Self { bus, config }
    }

    /// Take an owned snapshot of the current config.
    pub fn snapshot(&self) -> Config {
        self.config.get()
    }
}

pub type ModuleResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// A feature module (taskbar, media, clipboard, todo).
pub trait Module: Send + Sync {
    /// Stable identifier, also used as the config section name.
    fn name(&self) -> &'static str;

    /// True when the user has the module switched on in its config section.
    fn is_enabled(&self, config: &Config) -> bool;

    /// Spin up threads, hooks and native resources. Idempotent: calling it on a
    /// running module is a no-op.
    fn start(&self, ctx: ModuleContext) -> ModuleResult;

    /// Re-read the config. Must be cheap and must not restart threads.
    fn apply(&self, config: &Config) -> ModuleResult;

    /// Release everything acquired in [`Module::start`]. Idempotent.
    fn stop(&self) -> ModuleResult;
}

/// Ordered collection of modules with panic isolation.
///
/// A module that fails to start is logged and skipped rather than aborting the
/// process: losing the taskbar accent is annoying, losing the clipboard history
/// because of it would be worse.
#[derive(Clone, Default)]
pub struct Registry {
    modules: Vec<Arc<dyn Module>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, module: Arc<dyn Module>) -> &mut Self {
        self.modules.push(module);
        self
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.modules.iter().map(|m| m.name()).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.modules.is_empty()
    }

    /// Start every enabled module.
    pub fn start_all(&self, ctx: ModuleContext) {
        let config = ctx.config.get();
        for module in &self.modules {
            if !module.is_enabled(&config) {
                tracing::debug!(module = module.name(), "disabled by config; not starting");
                continue;
            }
            let started = std::time::Instant::now();
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                module.start(ctx.clone())
            })) {
                Ok(Ok(())) => tracing::info!(
                    module = module.name(),
                    ms = started.elapsed().as_millis() as u64,
                    "module started"
                ),
                Ok(Err(e)) => tracing::error!(module = module.name(), "start failed: {e}"),
                Err(_) => tracing::error!(module = module.name(), "panicked during start"),
            }
        }
    }

    /// Push new settings into every module, honouring enable/disable flips.
    ///
    /// A module an earlier apply disabled has had its threads joined, so an
    /// enabled module is started before the config is applied: [`Module::start`]
    /// is contractually idempotent, which makes that a no-op for one already
    /// running and a revival for one that is not.
    pub fn apply_all(&self, ctx: &ModuleContext, config: &Config) {
        for module in &self.modules {
            let enabled = module.is_enabled(config);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if enabled {
                    module.start(ctx.clone())?;
                    module.apply(config)
                } else {
                    module.stop()
                }
            }));
            match result {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::error!(module = module.name(), "apply failed: {e}"),
                Err(_) => tracing::error!(module = module.name(), "panicked during apply"),
            }
        }
    }

    /// Best-effort shutdown; used on exit and on session logout.
    pub fn stop_all(&self) {
        // Reverse order so modules that depend on earlier ones tear down first.
        for module in self.modules.iter().rev() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| module.stop()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// A module whose enable flag and lifecycle counters the test drives
    /// directly, bypassing any real config file. `start`/`stop` honour the
    /// trait's idempotency contract the way every real module must: a start
    /// while running is a no-op, so the counters only move on real flips.
    struct CountingModule {
        enabled: AtomicBool,
        running: AtomicBool,
        starts: AtomicUsize,
        applies: AtomicUsize,
        stops: AtomicUsize,
    }

    impl CountingModule {
        fn new() -> Self {
            Self {
                enabled: AtomicBool::new(false),
                running: AtomicBool::new(false),
                starts: AtomicUsize::new(0),
                applies: AtomicUsize::new(0),
                stops: AtomicUsize::new(0),
            }
        }

        fn set_enabled(&self, enabled: bool) {
            self.enabled.store(enabled, Ordering::Release);
        }

        fn starts(&self) -> usize {
            self.starts.load(Ordering::Acquire)
        }

        fn stops(&self) -> usize {
            self.stops.load(Ordering::Acquire)
        }
    }

    impl Module for CountingModule {
        fn name(&self) -> &'static str {
            "counting"
        }

        fn is_enabled(&self, _config: &Config) -> bool {
            self.enabled.load(Ordering::Acquire)
        }

        fn start(&self, _ctx: ModuleContext) -> ModuleResult {
            if self.running.swap(true, Ordering::AcqRel) {
                return Ok(());
            }
            self.starts.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }

        fn apply(&self, _config: &Config) -> ModuleResult {
            self.applies.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }

        fn stop(&self) -> ModuleResult {
            if !self.running.swap(false, Ordering::AcqRel) {
                return Ok(());
            }
            self.stops.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    fn ctx() -> ModuleContext {
        ModuleContext::new(
            EventBus::new(),
            Arc::new(crate::config::ConfigManager::new(std::path::PathBuf::from(
                "unused.toml",
            ))),
        )
    }

    /// The regression behind "turn the widget off and on in settings and it
    /// never comes back": disabling joins the module's threads, so re-enabling
    /// has to start it again — `apply` alone cannot, by contract.
    #[test]
    fn supervised_worker_restarts_after_transient_panic() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let a = Arc::clone(&attempts);
        const BACKOFFS: &[Duration] = &[Duration::from_millis(10)];
        let policy = RestartPolicy {
            backoffs: BACKOFFS,
            max_panics: 3,
            window: Duration::from_secs(10),
        };
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let handle = spawn_supervised(
            "test-transient",
            move || stop.load(Ordering::Acquire),
            None,
            policy,
            move || {
                let n = a.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    panic!("boom once");
                }
            },
        )
        .expect("spawn");
        handle.join().expect("join");
        std::panic::set_hook(prev);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn supervised_worker_trips_circuit_breaker_and_publishes_fault() {
        let bus = EventBus::new();
        let faulted = Arc::new(AtomicBool::new(false));
        let f = Arc::clone(&faulted);
        let _sub = bus.subscribe(move |ev| {
            if matches!(
                ev,
                Event::ModuleFaulted {
                    module: "test-loop",
                    ..
                }
            ) {
                f.store(true, Ordering::SeqCst);
            }
        });
        let attempts = Arc::new(AtomicUsize::new(0));
        let a = Arc::clone(&attempts);
        let stop = Arc::new(AtomicBool::new(false));
        const BACKOFFS: &[Duration] = &[Duration::from_millis(5)];
        let policy = RestartPolicy {
            backoffs: BACKOFFS,
            max_panics: 3,
            window: Duration::from_secs(10),
        };
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let handle = spawn_supervised(
            "test-loop",
            move || stop.load(Ordering::Acquire),
            Some(bus),
            policy,
            move || {
                a.fetch_add(1, Ordering::SeqCst);
                panic!("persistent failure");
            },
        )
        .expect("spawn");
        handle.join().expect("join");
        std::panic::set_hook(prev);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert!(faulted.load(Ordering::SeqCst));
    }

    #[test]
    fn re_enabling_a_stopped_module_starts_it_again() {
        let module = Arc::new(CountingModule::new());
        let mut registry = Registry::new();
        registry.register(Arc::clone(&module) as Arc<dyn Module>);
        let context = ctx();

        module.set_enabled(true);
        registry.apply_all(&context, &Config::default());
        assert_eq!(module.starts(), 1, "first enable must start the module");

        module.set_enabled(false);
        registry.apply_all(&context, &Config::default());
        assert_eq!(module.stops(), 1, "disabling must stop the module");

        module.set_enabled(true);
        registry.apply_all(&context, &Config::default());
        assert_eq!(
            module.starts(),
            2,
            "re-enabling must start the module again, not only apply the config"
        );
    }

    /// The flip side: a module that stayed enabled must not be restarted by an
    /// unrelated config change — a restart would drop live state (and, for the
    /// todo store, re-run carry-over).
    #[test]
    fn an_enabled_module_is_not_restarted_by_a_config_change() {
        let module = Arc::new(CountingModule::new());
        let mut registry = Registry::new();
        registry.register(Arc::clone(&module) as Arc<dyn Module>);
        let context = ctx();

        module.set_enabled(true);
        registry.apply_all(&context, &Config::default());
        registry.apply_all(&context, &Config::default());
        registry.apply_all(&context, &Config::default());
        assert_eq!(module.starts(), 1);
        assert_eq!(module.stops(), 0);
    }
}
