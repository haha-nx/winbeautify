//! Debounced state aggregation and TTL eviction for tracked agent tasks.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use beautify_core::config::Config;
use beautify_core::model::{AgentSnapshot, AgentSource, AgentTask, AgentWorkState};

/// Auto-promote `Working` file-watched sessions to `Completed` once writes pause
/// briefly, and drop stale `Working` entries when no ping arrives for too long.
const WORKING_STALE_MS: u64 = 180_000;
const APPROVAL_STALE_MS: u64 = 900_000;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Default)]
pub struct AgentTracker {
    tasks: HashMap<String, AgentTask>,
}

impl AgentTracker {
    pub fn upsert(&mut self, mut task: AgentTask) -> bool {
        if task.updated_at_ms == 0 {
            task.updated_at_ms = now_ms();
        }
        if task.label.trim().is_empty() {
            task.label = task.source.display_name().to_string();
        }
        let key = task.id.clone();
        if self.tasks.get(&key) == Some(&task) {
            return false;
        }
        self.tasks.insert(key, task);
        true
    }

    pub fn dismiss(&mut self, id: &str) -> bool {
        self.tasks.remove(id).is_some()
    }

    pub fn clear(&mut self) -> bool {
        if self.tasks.is_empty() {
            return false;
        }
        self.tasks.clear();
        true
    }

    /// Evict expired completed/error alerts and stale working entries, respecting
    /// current per-source configuration filters.
    pub fn sweep(&mut self, cfg: &Config, now: u64) -> bool {
        let done_ttl_ms = (cfg.island.agent_done_seconds.clamp(2, 12) as u64) * 1000;
        let before = self.tasks.len();
        self.tasks.retain(|_, task| {
            if !source_enabled(cfg, task.source) {
                return false;
            }
            let age = now.saturating_sub(task.updated_at_ms);
            match task.state {
                AgentWorkState::Working => age < WORKING_STALE_MS,
                AgentWorkState::WaitingApproval => age < APPROVAL_STALE_MS,
                AgentWorkState::Completed | AgentWorkState::Stopped | AgentWorkState::Error => {
                    age < done_ttl_ms
                }
            }
        });
        self.tasks.len() != before
    }

    pub fn snapshot(&self, cfg: &Config) -> AgentSnapshot {
        let mut tasks: Vec<AgentTask> = self
            .tasks
            .values()
            .filter(|t| source_enabled(cfg, t.source))
            .cloned()
            .collect();
        tasks.sort_by(|a, b| {
            b.state
                .rank()
                .cmp(&a.state.rank())
                .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
                .then_with(|| a.id.cmp(&b.id))
        });
        AgentSnapshot { tasks }
    }
}

pub fn source_enabled(cfg: &Config, source: AgentSource) -> bool {
    if !cfg.island.enabled || !cfg.island.agent_enabled {
        return false;
    }
    match source {
        AgentSource::Antigravity => cfg.island.agent_antigravity,
        AgentSource::Dsh => cfg.island.agent_dsh,
        AgentSource::ChatGpt
        | AgentSource::Codex
        | AgentSource::Claude
        | AgentSource::Cursor
        | AgentSource::Custom => cfg.island.agent_other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, source: AgentSource, state: AgentWorkState, ts: u64) -> AgentTask {
        AgentTask {
            id: id.into(),
            source,
            label: source.display_name().into(),
            title: "Build task".into(),
            detail: String::new(),
            state,
            updated_at_ms: ts,
            hwnd_raw: 0,
            pid: 0,
        }
    }

    #[test]
    fn tracker_sorts_by_urgency_and_expires_completed_after_configured_seconds() {
        let mut cfg = Config::default();
        cfg.island.enabled = true;
        cfg.island.agent_done_seconds = 3;

        let mut tracker = AgentTracker::default();
        assert!(tracker.upsert(task("a", AgentSource::Dsh, AgentWorkState::Working, 10_000)));
        assert!(tracker.upsert(task(
            "b",
            AgentSource::Claude,
            AgentWorkState::WaitingApproval,
            9_000
        )));
        assert!(tracker.upsert(task(
            "c",
            AgentSource::Antigravity,
            AgentWorkState::Completed,
            10_500
        )));

        let snap = tracker.snapshot(&cfg);
        assert_eq!(snap.tasks[0].id, "b");
        assert_eq!(snap.tasks[1].id, "c");
        assert_eq!(snap.tasks[2].id, "a");

        // Completed item expires once elapsed >= 3000ms.
        assert!(tracker.sweep(&cfg, 14_000));
        let after = tracker.snapshot(&cfg);
        assert_eq!(after.tasks.len(), 2);
        assert!(after.tasks.iter().all(|t| t.id != "c"));
    }

    #[test]
    fn disabled_source_filters_out_tracked_tasks() {
        let mut cfg = Config::default();
        cfg.island.enabled = true;
        cfg.island.agent_dsh = false;

        let mut tracker = AgentTracker::default();
        tracker.upsert(task("a", AgentSource::Dsh, AgentWorkState::Working, 1_000));
        assert!(tracker.snapshot(&cfg).is_empty());
    }
}
