//! Fast local Named Pipe transport (`\\.\pipe\winbeautify-agent`) plus CLI
//! entrypoint for `--agent-hook` callbacks and `agent-notify` commands.

use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_WRITE,
    INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_SHARE_NONE, OPEN_EXISTING,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, WaitNamedPipeW, PIPE_READMODE_BYTE,
    PIPE_TYPE_BYTE, PIPE_WAIT,
};

use beautify_core::model::{AgentSource, AgentWorkState};

const PIPE_NAME: &str = r"\\.\pipe\winbeautify-agent";
const PIPE_ACCESS_INBOUND: u32 = 0x00000001;
const MAX_PAYLOAD_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEventPayload {
    pub source: String,
    #[serde(default)]
    pub session_id: String,
    pub state: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub pid: u32,
}

/// Handle `winbeautify --agent-hook <source>` or `winbeautify agent-notify ...`
/// without grabbing the single-instance daemon mutex. Returns `None` for normal launches.
pub fn cli_main<I: IntoIterator<Item = String>>(args: I) -> Option<i32> {
    let args: Vec<String> = args.into_iter().collect();
    let first = args.first()?.as_str();
    match first {
        "--agent-hook" => {
            let source = args.get(1).map(String::as_str).unwrap_or("custom");
            let mut input = String::new();
            let _ = std::io::stdin().read_to_string(&mut input);
            if let Some(payload) = parse_hook_stdin(source, &input) {
                let _ = send_event(&payload);
            }
            // Claude / Codex hooks expect valid JSON `{}` or quiet exit code 0.
            println!("{{}}");
            Some(0)
        }
        "agent-notify" | "--agent-notify" => {
            if let Some(payload) = parse_notify_args(&args[1..]) {
                let _ = send_event(&payload);
            }
            Some(0)
        }
        _ => None,
    }
}

/// Map standard Claude Code / Codex / Cursor hook JSON stdin into a normalized event.
pub fn parse_hook_stdin(source: &str, stdin_json: &str) -> Option<AgentEventPayload> {
    let trimmed = stdin_json.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let event = val
        .get("hook_event_name")
        .or_else(|| val.get("event"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let state = match event {
        "UserPromptSubmit" | "PreToolUse" | "PostToolUse" | "PostToolBatch" | "SubagentStart"
        | "SessionStart" => "working",
        "PermissionRequest" | "Elicitation" => "waiting",
        "Stop" | "SessionEnd" => "completed",
        "StopFailure" | "Interrupt" => "error",
        other => AgentWorkState::from_id(other)?.id_str(),
    };
    let session_id = val
        .get("session_id")
        .or_else(|| val.get("conversation_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("default")
        .to_string();
    let cwd = val
        .get("cwd")
        .and_then(|v| v.as_str())
        .and_then(|p| std::path::Path::new(p).file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let tool_name = val
        .get("tool_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let title = if !cwd.is_empty() {
        cwd
    } else {
        AgentSource::from_id(source).display_name().to_string()
    };
    let detail = if !tool_name.is_empty() && state == "working" {
        format!("正在执行 {tool_name}")
    } else if state == "waiting" {
        "等待确认权限".to_string()
    } else {
        String::new()
    };
    Some(AgentEventPayload {
        source: source.to_string(),
        session_id,
        state: state.to_string(),
        title,
        detail,
        pid: 0,
    })
}

pub fn parse_notify_args(args: &[String]) -> Option<AgentEventPayload> {
    let mut source = "custom".to_string();
    let mut state = "completed".to_string();
    let mut title = String::new();
    let mut detail = String::new();
    let mut session_id = "cli".to_string();

    let mut i = 0;
    while i < args.len() {
        let key = args[i].as_str();
        let next = args.get(i + 1).cloned().unwrap_or_default();
        match key {
            "--source" | "--agent" | "-s" => {
                source = next;
                i += 2;
            }
            "--state" => {
                state = next;
                i += 2;
            }
            "--title" | "-t" => {
                title = next;
                i += 2;
            }
            "--detail" | "-d" => {
                detail = next;
                i += 2;
            }
            "--session" => {
                session_id = next;
                i += 2;
            }
            _ => i += 1,
        }
    }
    AgentWorkState::from_id(&state)?;
    Some(AgentEventPayload {
        source,
        session_id,
        state,
        title,
        detail,
        pid: 0,
    })
}

trait WorkStateExt {
    fn id_str(self) -> &'static str;
}
impl WorkStateExt for AgentWorkState {
    fn id_str(self) -> &'static str {
        match self {
            AgentWorkState::Working => "working",
            AgentWorkState::WaitingApproval => "waiting",
            AgentWorkState::Completed => "completed",
            AgentWorkState::Stopped => "stopped",
            AgentWorkState::Error => "error",
        }
    }
}

/// Non-blocking pipe send (<5ms): silently drops if the daemon is not running.
pub fn send_event(payload: &AgentEventPayload) -> bool {
    send_event_named(PIPE_NAME, payload)
}

pub fn run_pipe_server(stop: Arc<AtomicBool>, on_event: Arc<dyn Fn(AgentEventPayload) + Send + Sync>) {
    run_pipe_server_named(PIPE_NAME, stop, on_event);
}

fn wide_name(name: &str) -> Vec<u16> {
    name.encode_utf16().chain(Some(0)).collect()
}

fn send_event_named(pipe_name: &str, payload: &AgentEventPayload) -> bool {
    let bytes = match serde_json::to_vec(payload) {
        Ok(b) => b,
        Err(_) => return false,
    };
    let name = wide_name(pipe_name);
    let mut handle = unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    };
    if handle.is_err() && unsafe { GetLastError() } == ERROR_PIPE_BUSY {
        let _ = unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), 80) };
        handle = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        };
    }
    let Ok(h) = handle else {
        return false;
    };
    if h == INVALID_HANDLE_VALUE {
        return false;
    }
    let mut written = 0u32;
    let ok = unsafe { WriteFile(h, Some(&bytes), Some(&mut written), None) }.is_ok();
    unsafe {
        let _ = CloseHandle(h);
    }
    ok
}

pub(crate) fn run_pipe_server_named(
    pipe_name: &str,
    stop: Arc<AtomicBool>,
    on_event: Arc<dyn Fn(AgentEventPayload) + Send + Sync>,
) {
    let name = wide_name(pipe_name);
    let mut pipe = INVALID_HANDLE_VALUE;
    let mut buf = vec![0u8; MAX_PAYLOAD_BYTES];

    while !stop.load(Ordering::Acquire) {
        if pipe == INVALID_HANDLE_VALUE {
            pipe = unsafe {
                CreateNamedPipeW(
                    PCWSTR(name.as_ptr()),
                    FILE_FLAGS_AND_ATTRIBUTES(PIPE_ACCESS_INBOUND),
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    8,
                    0,
                    MAX_PAYLOAD_BYTES as u32,
                    200,
                    None,
                )
            };
            if pipe == INVALID_HANDLE_VALUE {
                std::thread::sleep(std::time::Duration::from_millis(250));
                continue;
            }
        }

        // Win32 quirk: if a client connects between CreateNamedPipeW/DisconnectNamedPipe
        // and ConnectNamedPipe, ConnectNamedPipe returns FALSE with ERROR_PIPE_CONNECTED.
        let connect_res = unsafe { ConnectNamedPipe(pipe, None) };
        let connected = connect_res.is_ok()
            || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;

        if stop.load(Ordering::Acquire) {
            unsafe {
                let _ = DisconnectNamedPipe(pipe);
                let _ = CloseHandle(pipe);
            }
            pipe = INVALID_HANDLE_VALUE;
            break;
        }

        if connected {
            let mut total = 0usize;
            while total < buf.len() {
                let mut read = 0u32;
                let ok = unsafe { ReadFile(pipe, Some(&mut buf[total..]), Some(&mut read), None) }.is_ok();
                if !ok || read == 0 {
                    break;
                }
                total += read as usize;
            }
            if total > 0 {
                if let Ok(text) = std::str::from_utf8(&buf[..total]) {
                    for line in text.lines() {
                        if let Ok(payload) = serde_json::from_str::<AgentEventPayload>(line) {
                            on_event(payload);
                        }
                    }
                }
            }
            let _ = unsafe { DisconnectNamedPipe(pipe) };
        } else {
            // Unexpected pipe error — recreate handle on next loop.
            unsafe {
                let _ = DisconnectNamedPipe(pipe);
                let _ = CloseHandle(pipe);
            }
            pipe = INVALID_HANDLE_VALUE;
        }
    }

    if pipe != INVALID_HANDLE_VALUE {
        unsafe {
            let _ = CloseHandle(pipe);
        }
    }
}

/// Wake the blocking `ConnectNamedPipe` loop during shutdown.
pub fn poke_pipe_for_shutdown() {
    poke_pipe_named(PIPE_NAME);
}

fn poke_pipe_named(pipe_name: &str) {
    let name = wide_name(pipe_name);
    if let Ok(h) = unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    } {
        if h != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_claude_and_codex_hooks_non_destructively() {
        let ev = parse_hook_stdin(
            "claude",
            r#"{"hook_event_name":"PermissionRequest","session_id":"s1","cwd":"E:\\backup\\winbeautify","tool_name":"Bash"}"#,
        )
        .unwrap();
        assert_eq!(ev.source, "claude");
        assert_eq!(ev.state, "waiting");
        assert_eq!(ev.title, "winbeautify");

        let done = parse_hook_stdin(
            "codex",
            r#"{"hook_event_name":"Stop","session_id":"s2","cwd":"C:\\proj"}"#,
        )
        .unwrap();
        assert_eq!(done.state, "completed");
        assert_eq!(done.title, "proj");
    }

    #[test]
    fn parses_cli_notify_arguments() {
        let args: Vec<String> = ["--source", "dsh", "--state", "done", "--title", "部署完成"]
            .into_iter()
            .map(String::from)
            .collect();
        let ev = parse_notify_args(&args).unwrap();
        assert_eq!(ev.source, "dsh");
        assert_eq!(ev.state, "done");
        assert_eq!(ev.title, "部署完成");
    }

    #[test]
    fn pipe_server_handles_burst_events_and_stops_promptly() {
        use std::sync::atomic::AtomicUsize;
        use std::time::{Duration, Instant};

        let pipe_name = format!(
            r"\\.\pipe\winbeautify-agent-test-{}",
            std::process::id()
        );
        let stop = Arc::new(AtomicBool::new(false));
        let received = Arc::new(AtomicUsize::new(0));
        let srv_stop = Arc::clone(&stop);
        let srv_rx = Arc::clone(&received);
        let srv_name = pipe_name.clone();
        let server = std::thread::spawn(move || {
            run_pipe_server_named(
                &srv_name,
                srv_stop,
                Arc::new(move |_| {
                    srv_rx.fetch_add(1, Ordering::Relaxed);
                }),
            );
        });
        std::thread::sleep(Duration::from_millis(40));

        let total = 100usize;
        for i in 0..total {
            let payload = AgentEventPayload {
                source: "claude".into(),
                session_id: format!("s{i}"),
                state: "working".into(),
                title: "test".into(),
                detail: String::new(),
                pid: 0,
            };
            let mut sent = false;
            for _ in 0..5 {
                if send_event_named(&pipe_name, &payload) {
                    sent = true;
                    break;
                }
                std::thread::yield_now();
            }
            assert!(sent, "failed to send event {i}");
        }

        let wait_start = Instant::now();
        while received.load(Ordering::Relaxed) < total && wait_start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(received.load(Ordering::Relaxed), total);

        let stop_start = Instant::now();
        stop.store(true, Ordering::Release);
        poke_pipe_named(&pipe_name);
        server.join().expect("server thread panicked");
        assert!(stop_start.elapsed() < Duration::from_millis(500));
    }
}
