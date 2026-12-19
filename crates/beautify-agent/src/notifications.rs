//! Windows native Toast notification listener (`UserNotificationListener`)
//! so desktop & browser agents (ChatGPT Web/Desktop, Antigravity, dsh-desktop,
//! Claude Desktop, Gemini Web) surface completion and confirmation alerts cleanly.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use beautify_core::model::{AgentSource, AgentTask, AgentWorkState};
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::Management::{
    UserNotificationListener, UserNotificationListenerAccessStatus,
};
use windows::UI::Notifications::{
    KnownNotificationBindings, NotificationKinds, UserNotificationChangedEventArgs,
};

use crate::tracker::now_ms;
use crate::watchers::find_window_for_source;

/// Fallback poll interval if `NotificationChanged` event subscription is unavailable.
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(3);

pub struct NotificationWatcher {
    listener: Option<UserNotificationListener>,
    change_token: Option<i64>,
    dirty: Arc<AtomicBool>,
    last_poll: Instant,
    seen_ids: HashSet<u32>,
    access_denied_logged: bool,
}

impl Default for NotificationWatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for NotificationWatcher {
    fn drop(&mut self) {
        if let (Some(listener), Some(token)) = (self.listener.as_ref(), self.change_token.take()) {
            let _ = listener.RemoveNotificationChanged(token);
        }
    }
}

impl NotificationWatcher {
    pub fn new() -> Self {
        let mut me = Self {
            listener: None,
            change_token: None,
            dirty: Arc::new(AtomicBool::new(false)),
            last_poll: Instant::now() - FALLBACK_POLL_INTERVAL,
            seen_ids: HashSet::new(),
            access_denied_logged: false,
        };
        me.init();
        me
    }

    fn init(&mut self) {
        let Ok(listener) = UserNotificationListener::Current() else {
            return;
        };
        let status = listener
            .RequestAccessAsync()
            .ok()
            .and_then(|op| op.join().ok());
        match status {
            Some(UserNotificationListenerAccessStatus::Allowed) => {
                // Record existing historical notifications silently so startup is quiet.
                if let Ok(list) = listener
                    .GetNotificationsAsync(NotificationKinds::Toast)
                    .and_then(|op| op.join())
                {
                    if let Ok(size) = list.Size() {
                        for i in 0..size {
                            if let Ok(item) = list.GetAt(i) {
                                if let Ok(id) = item.Id() {
                                    self.seen_ids.insert(id);
                                }
                            }
                        }
                    }
                }
                let dirty_flag = Arc::clone(&self.dirty);
                let handler = TypedEventHandler::<
                    UserNotificationListener,
                    UserNotificationChangedEventArgs,
                >::new(move |_, _| {
                    dirty_flag.store(true, Ordering::Release);
                    Ok(())
                });
                if let Ok(token) = listener.NotificationChanged(&handler) {
                    self.change_token = Some(token);
                }
                self.listener = Some(listener);
            }
            other => {
                tracing::debug!(?other, "Windows notification listener access unavailable; falling back to hook/file watchers");
                self.access_denied_logged = true;
            }
        }
    }

    pub fn poll(&mut self) -> Vec<AgentTask> {
        let Some(listener) = self.listener.as_ref() else {
            return Vec::new();
        };
        if self.change_token.is_some() {
            if !self.dirty.swap(false, Ordering::AcqRel) {
                return Vec::new();
            }
        } else if self.last_poll.elapsed() < FALLBACK_POLL_INTERVAL {
            return Vec::new();
        }
        self.last_poll = Instant::now();
        let Ok(op) = listener.GetNotificationsAsync(NotificationKinds::Toast) else {
            return Vec::new();
        };
        let Ok(list) = op.join() else {
            return Vec::new();
        };
        let Ok(size) = list.Size() else {
            return Vec::new();
        };
        let mut live_ids = HashSet::with_capacity(size as usize);
        let mut out = Vec::new();
        for i in 0..size {
            let Ok(notif) = list.GetAt(i) else {
                continue;
            };
            let Ok(id) = notif.Id() else {
                continue;
            };
            live_ids.insert(id);
            if !self.seen_ids.insert(id) {
                continue;
            }
            let app_name = notif
                .AppInfo()
                .ok()
                .and_then(|a| a.DisplayInfo().ok())
                .and_then(|d| d.DisplayName().ok())
                .map(|s| s.to_string_lossy())
                .unwrap_or_default();
            let text = extract_toast_text(&notif);
            if let Some(task) = classify_notification(id, &app_name, &text) {
                out.push(task);
            }
        }
        // Evict dismissed toast IDs so `seen_ids` stays bounded over long uptime.
        self.seen_ids.retain(|id| live_ids.contains(id));
        out
    }
}

fn extract_toast_text(notif: &windows::UI::Notifications::UserNotification) -> String {
    let Ok(visual) = notif.Notification().and_then(|n| n.Visual()) else {
        return String::new();
    };
    let Ok(template) = KnownNotificationBindings::ToastGeneric() else {
        return String::new();
    };
    let Ok(binding) = visual.GetBinding(&template) else {
        return String::new();
    };
    let Ok(elems) = binding.GetTextElements() else {
        return String::new();
    };
    let Ok(count) = elems.Size() else {
        return String::new();
    };
    let mut parts = Vec::new();
    for i in 0..count {
        if let Ok(t) = elems.GetAt(i).and_then(|el| el.Text()) {
            let s = t.to_string_lossy();
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed.to_string());
            }
        }
    }
    parts.join(" · ")
}

/// Pure classifier mapping `(app_display_name, toast_text)` -> `AgentTask` when
/// it belongs to a known AI Agent tool.
pub fn classify_notification(id: u32, app_name: &str, text: &str) -> Option<AgentTask> {
    let app_l = app_name.to_ascii_lowercase();
    let txt_l = text.to_ascii_lowercase();
    let combined = format!("{app_l} {txt_l}");

    let source = if app_l.contains("chatgpt") || combined.contains("chatgpt") {
        AgentSource::ChatGpt
    } else if app_l.contains("antigravity") || txt_l.contains("antigravity") {
        AgentSource::Antigravity
    } else if app_l.contains("deepseek")
        || app_l.contains("dsh")
        || combined.contains("deepseek harness")
    {
        AgentSource::Dsh
    } else if app_l.contains("codex") {
        AgentSource::Codex
    } else if app_l.contains("claude") || combined.contains("claude.ai") {
        AgentSource::Claude
    } else if app_l.contains("cursor") {
        AgentSource::Cursor
    } else if (app_l.contains("chrome") || app_l.contains("edge"))
        && (combined.contains("gemini.google.com") || combined.contains("chatgpt.com"))
    {
        if combined.contains("chatgpt") {
            AgentSource::ChatGpt
        } else {
            AgentSource::Antigravity
        }
    } else {
        return None;
    };

    let state = if combined.contains("error")
        || combined.contains("failed")
        || combined.contains("失败")
        || combined.contains("报错")
    {
        AgentWorkState::Error
    } else if combined.contains("approve")
        || combined.contains("permission")
        || combined.contains("confirm")
        || combined.contains("授权")
        || combined.contains("确认")
        || combined.contains("审批")
    {
        AgentWorkState::WaitingApproval
    } else {
        AgentWorkState::Completed
    };

    let (hwnd_raw, pid) = find_window_for_source(source);
    let summary = if text.trim().is_empty() {
        state.label().to_string()
    } else {
        text.trim().to_string()
    };

    Some(AgentTask {
        id: format!("toast:{}:{id}", source.id()),
        source,
        label: source.display_name().to_string(),
        title: summary,
        detail: String::new(),
        state,
        updated_at_ms: now_ms(),
        hwnd_raw,
        pid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_chatgpt_antigravity_and_dsh_notifications_while_ignoring_unrelated_apps() {
        let chat = classify_notification(1, "ChatGPT", "Deep research report ready").unwrap();
        assert_eq!(chat.source, AgentSource::ChatGpt);
        assert_eq!(chat.state, AgentWorkState::Completed);

        let web =
            classify_notification(2, "Google Chrome", "chatgpt.com · Response finished").unwrap();
        assert_eq!(web.source, AgentSource::ChatGpt);

        let dsh = classify_notification(3, "DeepSeek Harness", "请求确认执行终端命令").unwrap();
        assert_eq!(dsh.source, AgentSource::Dsh);
        assert_eq!(dsh.state, AgentWorkState::WaitingApproval);

        assert!(classify_notification(4, "QQ音乐", "新歌上线").is_none());
    }
}
