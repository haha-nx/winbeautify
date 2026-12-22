//! Non-intrusive filesystem, SQLite, & OS window watcher for Antigravity and DeepSeek Harness (`dsh`).

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use beautify_core::config::Config;
use beautify_core::model::{AgentSource, AgentTask, AgentWorkState};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
    SetForegroundWindow, ShowWindow, SW_RESTORE,
};

use crate::tracker::now_ms;

/// Fallback settle delay when no SQLite DB or structured turn metadata exists
/// (e.g. legacy `.pb` files).
const IDLE_SETTLE_FALLBACK_MS: u64 = 12_000;
/// Short confirmation grace after an apparent end-of-turn `PLANNER_RESPONSE`
/// before declaring the overall Antigravity task completed.
const AGY_FINAL_DEBOUNCE_MS: u64 = 1_200;
/// Periodically refresh `updated_at_ms` for confirmed active tasks so multi-minute
/// shell builds never hit `AgentTracker`'s working stale eviction.
const HEARTBEAT_REFRESH_MS: u64 = 25_000;
/// Maximum silence duration with zero file writes before an apparently active Antigravity
/// session (e.g. force-killed without final status commit) settles as Stopped.
const AGY_RUNNING_SILENT_CEILING_MS: u64 = 300_000;
/// Safety ceiling if a `.zstd` or `workspace.json` activity pulse lacks an explicit close event.
const DSH_FALLBACK_SETTLE_MS: u64 = 20_000;
/// Window at startup during which pre-existing running sessions are adopted live.
const STARTUP_ACTIVE_WINDOW: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: SystemTime,
}

#[derive(Debug, Clone)]
struct AgyActivity {
    last_change_ms: u64,
    last_emit_ms: u64,
    final_since_ms: Option<u64>,
    interstep_idle_since_ms: Option<u64>,
    active: bool,
    last_errored: bool,
}

#[derive(Debug, Clone)]
struct DshActivity {
    last_change_ms: u64,
    last_emit_ms: u64,
    state: AgentWorkState,
    title: String,
    active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgyTurnSignal {
    Running,
    InterStepIdle,
    Completed,
    Stopped,
    Errored,
    Unknown,
}

pub struct FileAgentWatcher {
    home: PathBuf,
    stamps: HashMap<PathBuf, FileStamp>,
    dsh_seq: Option<u64>,
    dsh_known_sessions: HashSet<String>,
    dsh_sessions: HashMap<String, DshActivity>,
    agy_activity: HashMap<String, AgyActivity>,
}

impl FileAgentWatcher {
    pub fn new_for_user() -> Option<Self> {
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from)?;
        Some(Self::new(home))
    }

    pub fn new(home: PathBuf) -> Self {
        let mut me = Self {
            home,
            stamps: HashMap::new(),
            dsh_seq: None,
            dsh_known_sessions: HashSet::new(),
            dsh_sessions: HashMap::new(),
            agy_activity: HashMap::new(),
        };
        me.seed_baseline();
        me
    }

    /// Snapshot pre-existing files so historical conversations stay silent, while
    /// adopting genuinely live in-progress turns on startup.
    fn seed_baseline(&mut self) {
        let now = now_ms();
        self.dsh_seq = read_dsh_turn_seq(&self.home.join(".dsh/.dshw-turn.json"));

        let ws_path = self.home.join(".dsh/storages/workspace.json");
        if let Some(st) = file_stamp(&ws_path) {
            self.stamps.insert(ws_path.clone(), st);
        }
        for sid in read_dsh_workspace_sessions(&ws_path) {
            self.dsh_known_sessions.insert(sid);
        }

        for path in self.candidate_dsh_projcache_files() {
            if let Some(st) = file_stamp(&path) {
                let recent = is_recent(st.modified, STARTUP_ACTIVE_WINDOW);
                self.stamps.insert(path.clone(), st);
                if recent {
                    if let Some(parsed) = parse_dsh_projcache(&path) {
                        self.dsh_known_sessions.insert(parsed.sid.clone());
                        if parsed.waiting_user || parsed.turn_open {
                            let state = if parsed.waiting_user {
                                AgentWorkState::WaitingApproval
                            } else {
                                AgentWorkState::Working
                            };
                            self.dsh_sessions.insert(
                                parsed.sid,
                                DshActivity {
                                    last_change_ms: now,
                                    last_emit_ms: 0,
                                    state,
                                    title: parsed.title,
                                    active: true,
                                },
                            );
                        }
                    }
                }
            }
        }
        for (path, sid) in self.candidate_dsh_session_logs() {
            if let Some(st) = file_stamp(&path) {
                self.stamps.insert(path, st);
            }
            if let Some(sid) = sid {
                self.dsh_known_sessions.insert(sid);
            }
        }

        for (cid, paths, newest_mtime) in self.candidate_antigravity_convs() {
            for p in &paths {
                if let Some(st) = file_stamp(p) {
                    self.stamps.insert(p.clone(), st);
                }
            }
            if let Some(tr) = self.antigravity_transcript_path(&cid) {
                if let Some(st) = file_stamp(&tr) {
                    self.stamps.insert(tr, st);
                }
            }
            if is_recent(newest_mtime, STARTUP_ACTIVE_WINDOW)
                && self.inspect_antigravity_turn(&cid) == AgyTurnSignal::Running
            {
                self.agy_activity.insert(
                    cid,
                    AgyActivity {
                        last_change_ms: now,
                        last_emit_ms: 0,
                        final_since_ms: None,
                        interstep_idle_since_ms: None,
                        active: true,
                        last_errored: false,
                    },
                );
            }
        }
    }

    fn candidate_dsh_projcache_files(&self) -> Vec<PathBuf> {
        let dir = self.home.join(".dsh/storages/session_projcache/sessions");
        newest_n_files(&dir, 8, |p| {
            p.extension().and_then(|e| e.to_str()) == Some("json")
        })
    }

    fn candidate_dsh_session_logs(&self) -> Vec<(PathBuf, Option<String>)> {
        let mut files = Vec::new();
        let sessions_root = self.home.join(".dsh/sessions");
        let Ok(workspaces) = std::fs::read_dir(&sessions_root) else {
            return files;
        };
        for ws in workspaces.flatten() {
            let ws_path = ws.path();
            if !ws_path.is_dir() {
                continue;
            }
            // DSH stores session files two levels down:
            // `.dsh/sessions/<encoded-workspace>/<session-id>/session.v4.jsonl.zstd`
            let mut newest: Option<(SystemTime, PathBuf, Option<String>)> = None;
            if let Ok(sess_dirs) = std::fs::read_dir(&ws_path) {
                for sess in sess_dirs.flatten() {
                    let s_path = sess.path();
                    if s_path.is_dir() {
                        let sid = s_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(|s| s.to_string());
                        if let Some(f) = newest_file_in_dir(&s_path) {
                            if let Ok(mt) = f.metadata().and_then(|m| m.modified()) {
                                if newest.as_ref().map(|(t, _, _)| mt > *t).unwrap_or(true) {
                                    newest = Some((mt, f, sid));
                                }
                            }
                        }
                    } else if s_path.is_file() {
                        if let Ok(mt) = s_path.metadata().and_then(|m| m.modified()) {
                            if newest.as_ref().map(|(t, _, _)| mt > *t).unwrap_or(true) {
                                newest = Some((mt, s_path, None));
                            }
                        }
                    }
                }
            }
            if let Some((_, p, sid)) = newest {
                files.push((p, sid));
            }
        }
        files
    }

    fn candidate_antigravity_convs(&self) -> Vec<(String, Vec<PathBuf>, SystemTime)> {
        let conv_dir = self.home.join(".gemini/antigravity/conversations");
        let Ok(entries) = std::fs::read_dir(&conv_dir) else {
            return Vec::new();
        };
        let mut grouped: HashMap<String, (SystemTime, Vec<PathBuf>)> = HashMap::new();
        for e in entries.flatten() {
            let p = e.path();
            if !p.is_file() {
                continue;
            }
            let Some(cid) = antigravity_conv_id(&p) else {
                continue;
            };
            let Ok(mtime) = e.metadata().and_then(|m| m.modified()) else {
                continue;
            };
            let entry = grouped.entry(cid).or_insert_with(|| (mtime, Vec::new()));
            if mtime > entry.0 {
                entry.0 = mtime;
            }
            entry.1.push(p);
        }
        let mut ranked: Vec<(SystemTime, String, Vec<PathBuf>)> = grouped
            .into_iter()
            .map(|(cid, (mtime, paths))| (mtime, cid, paths))
            .collect();
        ranked.sort_by_key(|a| std::cmp::Reverse(a.0));
        ranked
            .into_iter()
            .take(6)
            .map(|(mt, cid, paths)| (cid, paths, mt))
            .collect()
    }

    fn antigravity_transcript_path(&self, cid: &str) -> Option<PathBuf> {
        let p = self
            .home
            .join(".gemini/antigravity/brain")
            .join(cid)
            .join(".system_generated/logs/transcript.jsonl");
        p.is_file().then_some(p)
    }

    fn inspect_antigravity_turn(&self, cid: &str) -> AgyTurnSignal {
        let db_path = self
            .home
            .join(".gemini/antigravity/conversations")
            .join(format!("{cid}.db"));
        let transcript_path = self
            .home
            .join(".gemini/antigravity/brain")
            .join(cid)
            .join(".system_generated/logs/transcript.jsonl");
        inspect_antigravity_db_and_transcript(&db_path, &transcript_path)
    }

    pub fn poll(&mut self, cfg: &Config) -> Vec<AgentTask> {
        let mut updates = Vec::new();
        if !cfg.island.enabled || !cfg.island.agent_enabled {
            return updates;
        }
        let now = now_ms();

        if cfg.island.agent_dsh {
            updates.extend(self.poll_dsh(now));
        }
        if cfg.island.agent_antigravity {
            updates.extend(self.poll_antigravity(now));
        }
        updates
    }

    fn poll_dsh(&mut self, now: u64) -> Vec<AgentTask> {
        let mut updates = Vec::new();
        let mut cached_window: Option<(isize, u32)> = None;
        let mut dsh_window =
            || *cached_window.get_or_insert_with(|| find_window_for_source(AgentSource::Dsh));

        // 1) Check structured `session_projcache/sessions/session-*.json` files first:
        //    they contain explicit `turnOpen`, `openTurnStartSeq`, and `userQuestions.active`.
        let mut explicit_closed_sids = HashSet::new();
        for path in self.candidate_dsh_projcache_files() {
            let Some(st) = file_stamp(&path) else {
                continue;
            };
            let changed = self.stamps.insert(path.clone(), st.clone()).as_ref() != Some(&st);
            if !changed {
                if let Some(sid) = path.file_stem().and_then(|s| s.to_str()) {
                    if let Some(act) = self.dsh_sessions.get_mut(sid) {
                        if act.active
                            && now.saturating_sub(act.last_emit_ms) >= HEARTBEAT_REFRESH_MS
                        {
                            act.last_emit_ms = now;
                            let (hwnd_raw, pid) = dsh_window();
                            updates.push(make_dsh_task(
                                sid, &act.title, act.state, now, hwnd_raw, pid,
                            ));
                        }
                    }
                }
                continue;
            }
            let parsed = parse_dsh_projcache(&path);
            let Some(info) = parsed else {
                continue;
            };
            self.dsh_known_sessions.insert(info.sid.clone());

            if info.waiting_user || info.turn_open {
                let target_state = if info.waiting_user {
                    AgentWorkState::WaitingApproval
                } else {
                    AgentWorkState::Working
                };
                self.dsh_sessions.insert(
                    info.sid.clone(),
                    DshActivity {
                        last_change_ms: now,
                        last_emit_ms: now,
                        state: target_state,
                        title: info.title.clone(),
                        active: true,
                    },
                );
                let (hwnd_raw, pid) = dsh_window();
                updates.push(make_dsh_task(
                    &info.sid,
                    &info.title,
                    target_state,
                    now,
                    hwnd_raw,
                    pid,
                ));
            } else {
                explicit_closed_sids.insert(info.sid.clone());
                let was_active = self.dsh_sessions.get(&info.sid).is_some_and(|a| a.active);
                if was_active || info.recent_finish {
                    self.dsh_sessions.insert(
                        info.sid.clone(),
                        DshActivity {
                            last_change_ms: now,
                            last_emit_ms: now,
                            state: AgentWorkState::Completed,
                            title: info.title.clone(),
                            active: false,
                        },
                    );
                    let (hwnd_raw, pid) = dsh_window();
                    updates.push(make_dsh_task(
                        &info.sid,
                        &info.title,
                        AgentWorkState::Completed,
                        now,
                        hwnd_raw,
                        pid,
                    ));
                }
            }
        }

        // 2) Detect new sessions created in `workspace.json` right when the user starts a chat.
        let ws_path = self.home.join(".dsh/storages/workspace.json");
        if let Some(st) = file_stamp(&ws_path) {
            if self.stamps.insert(ws_path.clone(), st.clone()).as_ref() != Some(&st) {
                for sid in read_dsh_workspace_sessions(&ws_path) {
                    if self.dsh_known_sessions.insert(sid.clone())
                        && !explicit_closed_sids.contains(&sid)
                    {
                        let title = "DeepSeek Harness".to_string();
                        self.dsh_sessions.insert(
                            sid.clone(),
                            DshActivity {
                                last_change_ms: now,
                                last_emit_ms: now,
                                state: AgentWorkState::Working,
                                title: title.clone(),
                                active: true,
                            },
                        );
                        let (hwnd_raw, pid) = dsh_window();
                        updates.push(make_dsh_task(
                            &sid,
                            &title,
                            AgentWorkState::Working,
                            now,
                            hwnd_raw,
                            pid,
                        ));
                    }
                }
            }
        }

        // 3) Monitor 2-level `.dsh/sessions/<proj>/<sid>/session.v4.jsonl.zstd` writes.
        for (path, opt_sid) in self.candidate_dsh_session_logs() {
            let Some(st) = file_stamp(&path) else {
                continue;
            };
            if self.stamps.insert(path.clone(), st.clone()).as_ref() != Some(&st) {
                let sid = opt_sid.unwrap_or_else(|| "default".to_string());
                self.dsh_known_sessions.insert(sid.clone());
                if explicit_closed_sids.contains(&sid) {
                    continue;
                }
                let title = project_hint_from_zstd_path(&path)
                    .unwrap_or_else(|| "DeepSeek Harness".to_string());
                self.dsh_sessions.insert(
                    sid.clone(),
                    DshActivity {
                        last_change_ms: now,
                        last_emit_ms: now,
                        state: AgentWorkState::Working,
                        title: title.clone(),
                        active: true,
                    },
                );
                let (hwnd_raw, pid) = dsh_window();
                updates.push(make_dsh_task(
                    &sid,
                    &title,
                    AgentWorkState::Working,
                    now,
                    hwnd_raw,
                    pid,
                ));
            }
        }

        // 4) Monitor `.dsh/.dshw-turn.json` (`seq` bump means a turn just completed).
        let turn_path = self.home.join(".dsh/.dshw-turn.json");
        let turn_file_changed = file_stamp(&turn_path)
            .map(|st| self.stamps.insert(turn_path.clone(), st.clone()).as_ref() != Some(&st))
            .unwrap_or(false);
        let new_seq = if turn_file_changed || self.dsh_seq.is_none() {
            read_dsh_turn_seq(&turn_path)
        } else {
            self.dsh_seq
        };
        let seq_bumped = new_seq.is_some() && new_seq != self.dsh_seq;
        if let Some(seq) = new_seq {
            self.dsh_seq = Some(seq);
        }
        if seq_bumped || turn_file_changed {
            let active_sids: Vec<String> = self
                .dsh_sessions
                .iter()
                .filter(|(_, a)| a.active)
                .map(|(k, _)| k.clone())
                .collect();
            if active_sids.is_empty() {
                // Only synthesize fallback completed event when seq genuinely bumped.
                if seq_bumped {
                    let (hwnd_raw, pid) = dsh_window();
                    updates.push(make_dsh_task(
                        "default",
                        "DeepSeek Harness",
                        AgentWorkState::Completed,
                        now,
                        hwnd_raw,
                        pid,
                    ));
                }
            } else {
                let (hwnd_raw, pid) = dsh_window();
                for sid in active_sids {
                    if let Some(act) = self.dsh_sessions.get_mut(&sid) {
                        act.active = false;
                        act.state = AgentWorkState::Completed;
                        act.last_emit_ms = now;
                        updates.push(make_dsh_task(
                            &sid,
                            &act.title,
                            AgentWorkState::Completed,
                            now,
                            hwnd_raw,
                            pid,
                        ));
                    }
                }
            }
        }

        // 5) Fallback settle for file-only `Working` pulses without explicit turn-end signal.
        for (sid, act) in self.dsh_sessions.iter_mut() {
            if act.active
                && act.state == AgentWorkState::Working
                && now.saturating_sub(act.last_change_ms) >= DSH_FALLBACK_SETTLE_MS
            {
                // If projcache explicitly still says turnOpen=true, keep Working instead of settling.
                let proj = self
                    .home
                    .join(".dsh/storages/session_projcache/sessions")
                    .join(format!("{sid}.json"));
                if parse_dsh_projcache(&proj).is_some_and(|p| p.turn_open || p.waiting_user) {
                    act.last_change_ms = now;
                    continue;
                }
                act.active = false;
                act.state = AgentWorkState::Completed;
                act.last_emit_ms = now;
                let (hwnd_raw, pid) = dsh_window();
                updates.push(make_dsh_task(
                    sid,
                    &act.title,
                    AgentWorkState::Completed,
                    now,
                    hwnd_raw,
                    pid,
                ));
            }
        }
        // Bound stamp cache size across long-running sessions.
        if self.stamps.len() > 256 {
            self.stamps.retain(|p, _| p.exists());
        }
        updates
    }

    fn poll_antigravity(&mut self, now: u64) -> Vec<AgentTask> {
        let mut updates = Vec::new();
        let candidates = self.candidate_antigravity_convs();
        let mut touched_ids = HashSet::new();

        for (cid, paths, _) in &candidates {
            let mut changed = false;
            for path in paths {
                if let Some(st) = file_stamp(path) {
                    if self.stamps.insert(path.clone(), st.clone()).as_ref() != Some(&st) {
                        changed = true;
                    }
                }
            }
            if let Some(tr) = self.antigravity_transcript_path(cid) {
                if let Some(st) = file_stamp(&tr) {
                    if self.stamps.insert(tr, st.clone()).as_ref() != Some(&st) {
                        changed = true;
                    }
                }
            }
            if changed {
                touched_ids.insert(cid.clone());
            }
        }

        let to_inspect: Vec<String> = self
            .agy_activity
            .iter()
            .filter(|(_, a)| a.active)
            .map(|(id, _)| id.clone())
            .chain(touched_ids.iter().cloned())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        if to_inspect.is_empty() {
            return updates;
        }

        let (hwnd_raw, pid) = find_window_for_source(AgentSource::Antigravity);
        let fallback_title = clean_agy_window_title(window_title_hint(hwnd_raw));

        for cid in to_inspect {
            let signal = self.inspect_antigravity_turn(&cid);
            let just_touched = touched_ids.contains(&cid);
            let title = read_antigravity_annotation_title(&self.home, &cid)
                .unwrap_or_else(|| fallback_title.clone());

            match signal {
                AgyTurnSignal::Running => {
                    let act = self.agy_activity.entry(cid.clone()).or_insert(AgyActivity {
                        last_change_ms: now,
                        last_emit_ms: 0,
                        final_since_ms: None,
                        interstep_idle_since_ms: None,
                        active: true,
                        last_errored: false,
                    });
                    act.active = true;
                    act.final_since_ms = None;
                    act.interstep_idle_since_ms = None;
                    act.last_errored = false;
                    if just_touched {
                        act.last_change_ms = now;
                    }
                    if now.saturating_sub(act.last_change_ms) >= AGY_RUNNING_SILENT_CEILING_MS {
                        act.active = false;
                        act.last_emit_ms = now;
                        updates.push(make_agy_task(
                            &cid,
                            &title,
                            AgentWorkState::Stopped,
                            "任务已停止",
                            now,
                            hwnd_raw,
                            pid,
                        ));
                    } else if act.last_emit_ms == 0
                        || now.saturating_sub(act.last_emit_ms) >= HEARTBEAT_REFRESH_MS
                        || just_touched
                    {
                        act.last_emit_ms = now;
                        updates.push(make_agy_task(
                            &cid,
                            &title,
                            AgentWorkState::Working,
                            "正在执行多步任务",
                            now,
                            hwnd_raw,
                            pid,
                        ));
                    }
                }
                AgyTurnSignal::InterStepIdle => {
                    let act = self.agy_activity.entry(cid.clone()).or_insert(AgyActivity {
                        last_change_ms: now,
                        last_emit_ms: 0,
                        final_since_ms: None,
                        interstep_idle_since_ms: Some(now),
                        active: just_touched,
                        last_errored: false,
                    });
                    if just_touched {
                        act.last_change_ms = now;
                        act.interstep_idle_since_ms = Some(now);
                    }
                    if !act.active {
                        continue;
                    }
                    act.final_since_ms = None;
                    let idle_since = *act.interstep_idle_since_ms.get_or_insert(now);
                    if now.saturating_sub(idle_since) >= IDLE_SETTLE_FALLBACK_MS {
                        act.active = false;
                        act.last_emit_ms = now;
                        updates.push(make_agy_task(
                            &cid,
                            &title,
                            AgentWorkState::Stopped,
                            "任务已停止",
                            now,
                            hwnd_raw,
                            pid,
                        ));
                    } else if act.last_emit_ms == 0 {
                        act.last_emit_ms = now;
                        updates.push(make_agy_task(
                            &cid,
                            &title,
                            AgentWorkState::Working,
                            "正在执行多步任务",
                            now,
                            hwnd_raw,
                            pid,
                        ));
                    }
                }
                AgyTurnSignal::Stopped => {
                    let was_active = self.agy_activity.get(&cid).is_some_and(|a| a.active);
                    if just_touched || was_active {
                        self.agy_activity.insert(
                            cid.clone(),
                            AgyActivity {
                                last_change_ms: now,
                                last_emit_ms: now,
                                final_since_ms: None,
                                interstep_idle_since_ms: None,
                                active: false,
                                last_errored: false,
                            },
                        );
                        updates.push(make_agy_task(
                            &cid,
                            &title,
                            AgentWorkState::Stopped,
                            "任务已停止",
                            now,
                            hwnd_raw,
                            pid,
                        ));
                    }
                }
                AgyTurnSignal::Completed | AgyTurnSignal::Errored => {
                    let errored = signal == AgyTurnSignal::Errored;
                    let act = self.agy_activity.entry(cid.clone()).or_insert(AgyActivity {
                        last_change_ms: now,
                        last_emit_ms: 0,
                        final_since_ms: Some(now),
                        interstep_idle_since_ms: None,
                        active: just_touched,
                        last_errored: errored,
                    });
                    if just_touched {
                        act.last_change_ms = now;
                    }
                    if !act.active {
                        continue;
                    }
                    act.interstep_idle_since_ms = None;
                    act.last_errored = errored;
                    let since = *act.final_since_ms.get_or_insert(now);
                    if now.saturating_sub(since) >= AGY_FINAL_DEBOUNCE_MS {
                        act.active = false;
                        act.last_emit_ms = now;
                        let st = if errored {
                            AgentWorkState::Error
                        } else {
                            AgentWorkState::Completed
                        };
                        let detail = if errored {
                            "任务执行失败"
                        } else {
                            "整个任务已完成"
                        };
                        updates.push(make_agy_task(&cid, &title, st, detail, now, hwnd_raw, pid));
                    } else if act.last_emit_ms == 0 {
                        act.last_emit_ms = now;
                        updates.push(make_agy_task(
                            &cid,
                            &title,
                            AgentWorkState::Working,
                            "正在完成收尾",
                            now,
                            hwnd_raw,
                            pid,
                        ));
                    }
                }
                AgyTurnSignal::Unknown => {
                    // Pure `.pb` fallback without SQLite DB: keep longer settle delay so steps don't flap.
                    if just_touched {
                        let act = self.agy_activity.entry(cid.clone()).or_insert(AgyActivity {
                            last_change_ms: now,
                            last_emit_ms: 0,
                            final_since_ms: None,
                            interstep_idle_since_ms: None,
                            active: true,
                            last_errored: false,
                        });
                        act.active = true;
                        act.last_change_ms = now;
                        act.final_since_ms = None;
                        act.interstep_idle_since_ms = None;
                        if act.last_emit_ms == 0
                            || now.saturating_sub(act.last_emit_ms) >= HEARTBEAT_REFRESH_MS
                        {
                            act.last_emit_ms = now;
                            updates.push(make_agy_task(
                                &cid,
                                &title,
                                AgentWorkState::Working,
                                "Agent 正在执行",
                                now,
                                hwnd_raw,
                                pid,
                            ));
                        }
                    } else if let Some(act) = self.agy_activity.get_mut(&cid) {
                        if act.active
                            && now.saturating_sub(act.last_change_ms) >= IDLE_SETTLE_FALLBACK_MS
                        {
                            act.active = false;
                            act.last_emit_ms = now;
                            updates.push(make_agy_task(
                                &cid,
                                &title,
                                AgentWorkState::Completed,
                                "任务已响应",
                                now,
                                hwnd_raw,
                                pid,
                            ));
                        }
                    }
                }
            }
        }
        updates
    }
}

fn make_dsh_task(
    sid: &str,
    title: &str,
    state: AgentWorkState,
    now: u64,
    hwnd_raw: isize,
    pid: u32,
) -> AgentTask {
    let detail = match state {
        AgentWorkState::Working => "正在生成处理",
        AgentWorkState::WaitingApproval => "等待确认操作",
        AgentWorkState::Completed => "本轮输出已完成",
        AgentWorkState::Stopped => "任务已停止",
        AgentWorkState::Error => "执行失败",
    };
    AgentTask {
        id: format!("dsh:{sid}"),
        source: AgentSource::Dsh,
        label: "dsh".into(),
        title: if title.trim().is_empty() {
            "DeepSeek Harness".into()
        } else {
            title.trim().to_string()
        },
        detail: detail.into(),
        state,
        updated_at_ms: now,
        hwnd_raw,
        pid,
    }
}

fn make_agy_task(
    cid: &str,
    title: &str,
    state: AgentWorkState,
    detail: &str,
    now: u64,
    hwnd_raw: isize,
    pid: u32,
) -> AgentTask {
    AgentTask {
        id: format!("antigravity:{cid}"),
        source: AgentSource::Antigravity,
        label: "Antigravity".into(),
        title: title.to_string(),
        detail: detail.to_string(),
        state,
        updated_at_ms: now,
        hwnd_raw,
        pid,
    }
}

fn is_recent(mtime: SystemTime, window: Duration) -> bool {
    SystemTime::now()
        .duration_since(mtime)
        .map(|d| d <= window)
        .unwrap_or(false)
}

fn antigravity_conv_id(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    if name.ends_with(".db-shm") {
        return None;
    }
    if let Some(stem) = name.strip_suffix(".db-wal") {
        return (!stem.is_empty()).then(|| stem.to_string());
    }
    if let Some(stem) = name.strip_suffix(".db") {
        return (!stem.is_empty()).then(|| stem.to_string());
    }
    if let Some(stem) = name.strip_suffix(".pb") {
        return (!stem.is_empty()).then(|| stem.to_string());
    }
    None
}

fn inspect_antigravity_db_and_transcript(db_path: &Path, transcript_path: &Path) -> AgyTurnSignal {
    if !db_path.is_file() {
        return AgyTurnSignal::Unknown;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(conn) = Connection::open_with_flags(db_path, flags) else {
        return AgyTurnSignal::Unknown;
    };
    let _ = conn.busy_timeout(Duration::from_millis(25));

    let latest: Option<(i64, i64, i64)> = conn
        .query_row(
            "SELECT idx, step_type, status FROM steps ORDER BY idx DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    let Some((last_idx, step_type, status)) = latest else {
        return AgyTurnSignal::Unknown;
    };

    // step_type 14 = USER_INPUT, 15 = PLANNER_RESPONSE;
    // status 1/2 = PENDING/RUNNING, 3 = DONE, 6 = CANCELED, 7 = ERROR.
    const STEP_PLANNER_RESPONSE: i64 = 15;
    const STATUS_DONE: i64 = 3;
    const STATUS_CANCELED: i64 = 6;
    const STATUS_ERROR: i64 = 7;

    if status == STATUS_CANCELED {
        return AgyTurnSignal::Stopped;
    }

    // Scope active/canceled checks to steps at or after the latest turn/planner boundary
    // so long-running background daemon steps from earlier batches never keep an idle
    // conversation stuck in `Working` after a later PLANNER_RESPONSE finishes.
    let last_boundary_idx: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(idx), 0) FROM steps WHERE step_type IN (14, 15)",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let canceled_in_batch: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM steps WHERE idx >= ?1 AND status = 6",
            [last_boundary_idx],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if canceled_in_batch > 0 {
        return AgyTurnSignal::Stopped;
    }

    let active_in_batch: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM steps WHERE idx >= ?1 AND status IN (1, 2)",
            [last_boundary_idx],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if active_in_batch > 0 {
        return AgyTurnSignal::Running;
    }

    let tail = read_transcript_last_step(transcript_path);
    if let Some(ref t) = tail {
        if t.status.eq_ignore_ascii_case("CANCELED") || t.status.eq_ignore_ascii_case("CANCELLED") {
            return AgyTurnSignal::Stopped;
        }
    }

    if step_type != STEP_PLANNER_RESPONSE {
        // Recent tool execution finished and no active row remains yet; hold briefly
        // while model starts next step, or settle to Stopped if user aborted mid-turn.
        return AgyTurnSignal::InterStepIdle;
    }
    if status == STATUS_ERROR {
        return AgyTurnSignal::Errored;
    }
    if status != STATUS_DONE {
        return AgyTurnSignal::Running;
    }

    if let Some(tail) = tail {
        if tail.step_index < last_idx {
            // Transcript log still catching up with DB step commit.
            return AgyTurnSignal::Running;
        }
        if tail.msg_type != "PLANNER_RESPONSE" || tail.has_tools || tail.status != "DONE" {
            return AgyTurnSignal::InterStepIdle;
        }
    }

    AgyTurnSignal::Completed
}

struct TranscriptTail {
    step_index: i64,
    msg_type: String,
    status: String,
    has_tools: bool,
}

fn read_transcript_last_step(path: &Path) -> Option<TranscriptTail> {
    if !path.is_file() {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    let read_len = len.min(65_536);
    file.seek(SeekFrom::Start(len - read_len)).ok()?;
    let mut buf = Vec::with_capacity(read_len as usize);
    file.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let last_line = text.lines().rev().find(|l| !l.trim().is_empty())?;
    let val: Value = serde_json::from_str(last_line).ok()?;
    let step_index = val.get("step_index").and_then(|v| v.as_i64())?;
    let msg_type = val
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let status = val
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let has_tools = val
        .get("tool_calls")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty());
    Some(TranscriptTail {
        step_index,
        msg_type,
        status,
        has_tools,
    })
}

fn read_antigravity_annotation_title(home: &Path, cid: &str) -> Option<String> {
    let path = home
        .join(".gemini/antigravity/annotations")
        .join(format!("{cid}.pbtxt"));
    let text = std::fs::read_to_string(path).ok()?;
    let idx = text.find("title:\"")?;
    let rest = &text[idx + 7..];
    let end = rest.find('"')?;
    let title = rest[..end].trim();
    (!title.is_empty()).then(|| title.to_string())
}

fn clean_agy_window_title(raw: Option<String>) -> String {
    let Some(t) = raw else {
        return "Antigravity".to_string();
    };
    let mut s = t.trim();
    if let Some(after_paren) = s.strip_prefix('(') {
        if let Some(close) = after_paren.find(") ") {
            if after_paren[..close].chars().all(|c| c.is_ascii_digit()) {
                s = after_paren[close + 2..].trim();
            }
        }
    }
    if let Some(prefix) = s.strip_suffix(" - Antigravity") {
        s = prefix.trim();
    }
    if s.is_empty() {
        "Antigravity".to_string()
    } else {
        s.to_string()
    }
}

struct DshProjcacheState {
    sid: String,
    turn_open: bool,
    waiting_user: bool,
    recent_finish: bool,
    title: String,
}

fn parse_dsh_projcache(path: &Path) -> Option<DshProjcacheState> {
    let sid = path.file_stem()?.to_str()?.to_string();
    let text = std::fs::read_to_string(path).ok()?;
    let root: Value = serde_json::from_str(&text).ok()?;
    let rows = root.get("record")?.get("rows")?;

    let turn_open_approval = rows
        .get("approvalState")
        .and_then(|v| v.get("val"))
        .and_then(|v| v.get("turnOpen"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let open_turn_seq = rows
        .get("turnBoundary")
        .and_then(|v| v.get("val"))
        .and_then(|v| v.get("openTurnStartSeq"))
        .is_some_and(|v| !v.is_null());
    let open_step = rows
        .get("sessionStats")
        .and_then(|v| v.get("val"))
        .and_then(|v| v.get("openStep"))
        .is_some_and(|v| !v.is_null());
    let pending_calls = rows
        .get("sessionStats")
        .and_then(|v| v.get("val"))
        .and_then(|v| v.get("pendingCalls"))
        .and_then(|v| v.as_object())
        .is_some_and(|m| !m.is_empty());

    let questions_active = rows
        .get("userQuestions")
        .and_then(|v| v.get("val"))
        .and_then(|v| v.get("questions"))
        .and_then(|v| v.get("active"))
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty());
    let proposals_active = rows
        .get("actionCards")
        .and_then(|v| v.get("val"))
        .and_then(|v| v.get("view"))
        .and_then(|v| v.get("proposals"))
        .and_then(|v| v.as_object())
        .is_some_and(|m| !m.is_empty());

    let last_boundary_end = rows
        .get("turnBoundary")
        .and_then(|v| v.get("val"))
        .and_then(|v| v.get("lastStepBoundary"))
        .and_then(|v| v.get("kind"))
        .and_then(|v| v.as_str())
        == Some("end");
    let turns = rows
        .get("sessionStats")
        .and_then(|v| v.get("val"))
        .and_then(|v| v.get("turns"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let title_str = rows
        .get("title")
        .and_then(|v| v.get("val"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            rows.get("workingDirectory")
                .and_then(|v| v.get("val"))
                .and_then(|v| v.as_str())
                .and_then(|dir| Path::new(dir).file_name().and_then(|n| n.to_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "DeepSeek Harness".to_string());

    Some(DshProjcacheState {
        sid,
        turn_open: turn_open_approval || open_turn_seq || open_step || pending_calls,
        waiting_user: questions_active || proposals_active,
        recent_finish: last_boundary_end && turns > 0 && !(turn_open_approval || open_turn_seq),
        title: title_str,
    })
}

fn read_dsh_workspace_sessions(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(root) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(workspaces) = root
        .get("tables")
        .and_then(|t| t.get("workspaces"))
        .and_then(|w| w.as_object())
    {
        for (_, ws) in workspaces {
            if let Some(arr) = ws.get("sessionIds").and_then(|v| v.as_array()) {
                for id in arr {
                    if let Some(s) = id.as_str() {
                        out.push(s.to_string());
                    }
                }
            }
        }
    }
    out
}

fn project_hint_from_zstd_path(path: &Path) -> Option<String> {
    for ancestor in path.ancestors().skip(1) {
        if let Some(name) = ancestor.file_name().and_then(|s| s.to_str()) {
            if name.starts_with("--") {
                return Some(clean_project_folder(name));
            }
            if name == "sessions" {
                break;
            }
        }
    }
    None
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        len: meta.len(),
        modified: meta.modified().ok()?,
    })
}

fn newest_n_files(dir: &Path, limit: usize, filter: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut ranked: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if !p.is_file() || !filter(&p) {
                return None;
            }
            let mtime = e.metadata().ok()?.modified().ok()?;
            Some((mtime, p))
        })
        .collect();
    ranked.sort_by_key(|a| std::cmp::Reverse(a.0));
    ranked.into_iter().take(limit).map(|(_, p)| p).collect()
}

fn newest_file_in_dir(dir: &Path) -> Option<PathBuf> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return None;
    };
    for e in entries.flatten() {
        let p = e.path();
        if !p.is_file() {
            continue;
        }
        if let Ok(mtime) = e.metadata().and_then(|m| m.modified()) {
            if best.as_ref().map(|(t, _)| mtime > *t).unwrap_or(true) {
                best = Some((mtime, p));
            }
        }
    }
    best.map(|(_, p)| p)
}

fn read_dsh_turn_seq(path: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&text).ok()?;
    val.get("seq").and_then(|v| v.as_u64())
}

fn clean_project_folder(encoded: &str) -> String {
    let trimmed = encoded.trim_matches('-');
    trimmed
        .rsplit('-')
        .find(|seg| !seg.is_empty())
        .unwrap_or(trimmed)
        .replace("~0020", " ")
}

/// Locate a visible top-level window matching `source` and return `(hwnd, pid)`.
///
/// Native executable matches (priority 2) always beat title-only matches
/// (priority 1) so a terminal/editor or unrelated app further back in Z-order
/// never loses to a mismatched window, and browsers cannot hijack non-web agents.
pub fn find_window_for_source(source: AgentSource) -> (isize, u32) {
    struct Search {
        source: AgentSource,
        best_priority: u8,
        found_hwnd: isize,
        found_pid: u32,
    }
    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if !unsafe { IsWindowVisible(hwnd).as_bool() } {
            return BOOL(1);
        }
        let search = unsafe { &mut *(lparam.0 as *mut Search) };
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == 0 {
            return BOOL(1);
        }
        let exe_name = process_exe_stem(pid).unwrap_or_default();
        let title = read_hwnd_title(hwnd);
        if title.is_empty() {
            return BOOL(1);
        }
        let prio = agent_window_match_priority(search.source, &exe_name, &title);
        if prio > search.best_priority {
            search.best_priority = prio;
            search.found_hwnd = hwnd.0 as isize;
            search.found_pid = pid;
            if prio >= 2 {
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    let mut state = Search {
        source,
        best_priority: 0,
        found_hwnd: 0,
        found_pid: 0,
    };
    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM(&mut state as *mut Search as isize));
    }
    (state.found_hwnd, state.found_pid)
}

pub fn focus_agent_window(source: AgentSource, hwnd_raw: isize, _pid: u32) -> bool {
    let target = if hwnd_raw != 0
        && unsafe { IsWindow(Some(HWND(hwnd_raw as *mut core::ffi::c_void))).as_bool() }
    {
        hwnd_raw
    } else {
        find_window_for_source(source).0
    };
    if target == 0 {
        return false;
    }
    let hwnd = HWND(target as *mut core::ffi::c_void);
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd).as_bool()
    }
}

fn process_exe_stem(pid: u32) -> Option<String> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = [0u16; 260];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .is_ok();
    unsafe {
        let _ = windows::Win32::Foundation::CloseHandle(handle);
    }
    if !ok || len == 0 {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    Path::new(&full)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
}

fn read_hwnd_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

fn window_title_hint(hwnd_raw: isize) -> Option<String> {
    if hwnd_raw == 0 {
        return None;
    }
    let title = read_hwnd_title(HWND(hwnd_raw as *mut core::ffi::c_void));
    let trimmed = title.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn is_browser_exe(exe_stem: &str) -> bool {
    matches!(
        exe_stem,
        "chrome"
            | "msedge"
            | "firefox"
            | "brave"
            | "opera"
            | "operagx"
            | "vivaldi"
            | "arc"
            | "chromium"
            | "qqbrowser"
            | "360chrome"
            | "360chromex"
            | "360se"
            | "sogouexplorer"
            | "centbrowser"
            | "quark"
            | "ucbrowser"
            | "waterfox"
            | "librewolf"
            | "floorp"
            | "zen"
    )
}

fn contains_ascii_word(lower_text: &str, word: &str) -> bool {
    lower_text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| token == word)
}

fn exe_matches_dsh(exe_stem: &str) -> bool {
    exe_stem.contains("deepseek")
        || exe_stem == "dsh"
        || exe_stem.starts_with("dsh-")
        || exe_stem.starts_with("dsh_")
}

/// Rank how strongly a window belongs to `source`:
/// - `2`: native executable match
/// - `1`: non-browser title fallback (or browser tab for `ChatGpt`)
/// - `0`: not a match
fn agent_window_match_priority(source: AgentSource, exe_stem: &str, title: &str) -> u8 {
    let lower_title = title.to_ascii_lowercase();
    match source {
        AgentSource::Antigravity => u8::from(exe_stem.contains("antigravity")) * 2,
        AgentSource::Dsh => {
            if exe_matches_dsh(exe_stem) {
                2
            } else if !is_browser_exe(exe_stem)
                && (lower_title.contains("deepseek") || contains_ascii_word(&lower_title, "dsh"))
            {
                1
            } else {
                0
            }
        }
        AgentSource::ChatGpt => {
            if exe_stem.contains("chatgpt") {
                2
            } else if (exe_stem == "chrome" || exe_stem == "msedge")
                && lower_title.contains("chatgpt")
            {
                1
            } else {
                0
            }
        }
        AgentSource::Codex => {
            if exe_stem.contains("codex") {
                2
            } else if !is_browser_exe(exe_stem) && contains_ascii_word(&lower_title, "codex") {
                1
            } else {
                0
            }
        }
        AgentSource::Claude => {
            if exe_stem.contains("claude") {
                2
            } else if !is_browser_exe(exe_stem) && contains_ascii_word(&lower_title, "claude") {
                1
            } else {
                0
            }
        }
        AgentSource::Cursor => u8::from(exe_stem.contains("cursor")) * 2,
        AgentSource::Custom => 0,
    }
}

pub fn watch_interval() -> Duration {
    Duration::from_millis(750)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_project_folder_extracts_tail_segment() {
        assert_eq!(
            clean_project_folder("--E-backup-AAA_code-winbeautify--"),
            "winbeautify"
        );
        assert_eq!(
            clean_agy_window_title(Some(
                "(1) Project Code Review And Optimization - Antigravity".into()
            )),
            "Project Code Review And Optimization"
        );
    }

    #[test]
    fn watcher_ignores_baseline_and_tracks_nested_dsh_projcache_and_turn_bump() {
        let root = std::env::temp_dir().join(format!("wb-watch-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proj_dir = root.join(".dsh/storages/session_projcache/sessions");
        let sess_dir = root.join(".dsh/sessions/--E-backup-winbeautify--/session-abc");
        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::create_dir_all(&sess_dir).unwrap();

        let turn_file = root.join(".dsh/.dshw-turn.json");
        std::fs::write(&turn_file, r#"{"seq":10,"updatedAt":"t0"}"#).unwrap();

        let mut watcher = FileAgentWatcher::new(root.clone());
        let mut cfg = Config::default();
        cfg.island.enabled = true;

        assert!(watcher.poll(&cfg).is_empty());

        // Starting a live turn in session_projcache reports `Working` with real session title.
        let proj_file = proj_dir.join("session-abc.json");
        std::fs::write(
            &proj_file,
            r#"{"record":{"rows":{"title":{"val":"重构测试"},"workingDirectory":{"val":"E:\\code\\winbeautify"},"turnBoundary":{"val":{"openTurnStartSeq":5}},"approvalState":{"val":{"turnOpen":true}},"sessionStats":{"val":{"turns":0,"openStep":6,"pendingCalls":{}}}}}}"#,
        )
        .unwrap();

        let working = watcher.poll(&cfg);
        assert_eq!(working.len(), 1);
        assert_eq!(working[0].id, "dsh:session-abc");
        assert_eq!(working[0].title, "重构测试");
        assert_eq!(working[0].state, AgentWorkState::Working);

        // Nested 2-level session zstd update keeps working instead of closing.
        std::fs::write(sess_dir.join("session.v4.jsonl.zstd"), b"chunk1").unwrap();
        let nested = watcher.poll(&cfg);
        assert!(nested.iter().all(|t| t.state == AgentWorkState::Working));

        // Explicit turn close flips `dsh:session-abc` cleanly to `Completed`.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(
            &proj_file,
            r#"{"record":{"rows":{"title":{"val":"重构测试"},"workingDirectory":{"val":"E:\\code\\winbeautify"},"turnBoundary":{"val":{"openTurnStartSeq":null,"lastStepBoundary":{"kind":"end"}}},"approvalState":{"val":{"turnOpen":false}},"sessionStats":{"val":{"turns":1,"openStep":null,"pendingCalls":{}}}}}}"#,
        )
        .unwrap();
        std::fs::write(&turn_file, r#"{"seq":11,"updatedAt":"t1"}"#).unwrap();
        let done = watcher.poll(&cfg);
        assert!(done
            .iter()
            .any(|t| t.id == "dsh:session-abc" && t.state == AgentWorkState::Completed));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn antigravity_stays_working_across_intermediate_steps_and_completes_only_at_final_planner_reply(
    ) {
        let root = std::env::temp_dir().join(format!("wb-agy-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let conv_dir = root.join(".gemini/antigravity/conversations");
        let log_dir = root.join(".gemini/antigravity/brain/cid1/.system_generated/logs");
        let ann_dir = root.join(".gemini/antigravity/annotations");
        std::fs::create_dir_all(&conv_dir).unwrap();
        std::fs::create_dir_all(&log_dir).unwrap();
        std::fs::create_dir_all(&ann_dir).unwrap();
        std::fs::write(ann_dir.join("cid1.pbtxt"), "title:\"Test Task\" ").unwrap();

        let db = conv_dir.join("cid1.db");
        let transcript = log_dir.join("transcript.jsonl");
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, status INTEGER NOT NULL)",
            [],
        )
        .unwrap();
        // Step 1: PLANNER_RESPONSE (DONE) with tool_calls; Step 2: GENERIC (RUNNING = 2).
        conn.execute("INSERT INTO steps VALUES (1, 15, 3)", [])
            .unwrap();
        conn.execute("INSERT INTO steps VALUES (2, 132, 2)", [])
            .unwrap();
        std::fs::write(
            &transcript,
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"run\"}]}\n",
        )
        .unwrap();
        assert_eq!(
            inspect_antigravity_db_and_transcript(&db, &transcript),
            AgyTurnSignal::Running
        );

        // Even when step 2 finishes (0 active rows) before step 3 starts, it MUST remain InterStepIdle (not Completed)!
        conn.execute("UPDATE steps SET status = 3 WHERE idx = 2", [])
            .unwrap();
        std::fs::write(
            &transcript,
            "{\"step_index\":2,\"type\":\"GENERIC\",\"status\":\"DONE\"}\n",
        )
        .unwrap();
        assert_eq!(
            inspect_antigravity_db_and_transcript(&db, &transcript),
            AgyTurnSignal::InterStepIdle
        );

        // Force-stopping step 2 (`status = 6`) transitions immediately to Stopped even if
        // transcript still reads `RUNNING`.
        conn.execute("UPDATE steps SET status = 6 WHERE idx = 2", [])
            .unwrap();
        std::fs::write(
            &transcript,
            "{\"step_index\":2,\"type\":\"GENERIC\",\"status\":\"RUNNING\"}\n",
        )
        .unwrap();
        assert_eq!(
            inspect_antigravity_db_and_transcript(&db, &transcript),
            AgyTurnSignal::Stopped
        );

        // Only final PLANNER_RESPONSE with DONE and NO tool_calls completes the whole task!
        conn.execute("INSERT INTO steps VALUES (3, 15, 3)", [])
            .unwrap();
        std::fs::write(
            &transcript,
            "{\"step_index\":3,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\"}\n",
        )
        .unwrap();
        assert_eq!(
            inspect_antigravity_db_and_transcript(&db, &transcript),
            AgyTurnSignal::Completed
        );

        // An earlier daemon/background step still marked RUNNING (status = 2) before the latest
        // completed PLANNER_RESPONSE must NOT resurrect the finished conversation as Running.
        conn.execute("INSERT INTO steps VALUES (4, 132, 2)", [])
            .unwrap();
        conn.execute("INSERT INTO steps VALUES (5, 15, 3)", [])
            .unwrap();
        std::fs::write(
            &transcript,
            "{\"step_index\":5,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\"}\n",
        )
        .unwrap();
        assert_eq!(
            inspect_antigravity_db_and_transcript(&db, &transcript),
            AgyTurnSignal::Completed
        );

        drop(conn);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn browser_tabs_never_hijack_dsh_codex_or_claude_windows() {
        assert_eq!(
            agent_window_match_priority(AgentSource::Dsh, "chrome", "DeepSeek - Google Chrome"),
            0
        );
        assert_eq!(
            agent_window_match_priority(AgentSource::Dsh, "msedge", "dsh docs - Microsoft Edge"),
            0
        );
        assert_eq!(
            agent_window_match_priority(AgentSource::Dsh, "deepseek harness", "DeepSeek Harness"),
            2
        );
        assert_eq!(
            agent_window_match_priority(AgentSource::Dsh, "windowsterminal", "dsh — winbeautify"),
            1
        );
        assert_eq!(
            agent_window_match_priority(AgentSource::Dsh, "windowsterminal", "dashboard"),
            0
        );
        assert_eq!(
            agent_window_match_priority(AgentSource::Codex, "chrome", "OpenAI Codex - Chrome"),
            0
        );
        assert_eq!(
            agent_window_match_priority(AgentSource::Claude, "chrome", "Claude - Google Chrome"),
            0
        );
        assert_eq!(
            agent_window_match_priority(AgentSource::ChatGpt, "chrome", "ChatGPT - Google Chrome"),
            1
        );
    }
}
