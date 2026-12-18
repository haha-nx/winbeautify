//! Safe non-destructive hook installer/uninstaller for Claude Code, Codex, Cursor, and dsh.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

const HOOK_FLAG: &str = "--agent-hook";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookReport {
    pub updated: Vec<&'static str>,
    pub skipped: Vec<&'static str>,
}

impl HookReport {
    pub fn summary(&self, install: bool) -> String {
        let verb = if install { "已接入" } else { "已清理" };
        if self.updated.is_empty() {
            if install {
                "未发现可接入的 Agent 目录，或已完成接入".to_string()
            } else {
                "未发现需要移除的 WinBeautify Hook".to_string()
            }
        } else if install && self.updated.contains(&"dsh") {
            format!("{verb} {} Hook（dsh 重启后生效）", self.updated.join(" / "))
        } else {
            format!("{verb} {} Hook", self.updated.join(" / "))
        }
    }
}

struct HookTarget {
    label: &'static str,
    source: &'static str,
    rel_dir: &'static str,
    rel_file: &'static str,
    events: &'static [&'static str],
    use_cmd_args: bool,
}

const TARGETS: &[HookTarget] = &[
    HookTarget {
        label: "Claude Code",
        source: "claude",
        rel_dir: ".claude",
        rel_file: ".claude/settings.json",
        events: &[
            "UserPromptSubmit",
            "PreToolUse",
            "PermissionRequest",
            "Stop",
            "StopFailure",
            "SessionEnd",
        ],
        use_cmd_args: false,
    },
    HookTarget {
        label: "Codex",
        source: "codex",
        rel_dir: ".codex",
        rel_file: ".codex/hooks.json",
        events: &[
            "UserPromptSubmit",
            "PreToolUse",
            "PermissionRequest",
            "Stop",
            "Interrupt",
        ],
        use_cmd_args: false,
    },
    HookTarget {
        label: "Cursor",
        source: "cursor",
        rel_dir: ".cursor",
        rel_file: ".cursor/hooks.json",
        events: &["beforeSubmitPrompt", "stop"],
        use_cmd_args: false,
    },
];

pub fn install_for_current_exe() -> Result<HookReport, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径: {e}"))?;
    let home = home_dir().ok_or_else(|| "无法定位用户主目录".to_string())?;
    install_in_home(&home, &exe)
}

pub fn remove_for_current_user() -> Result<HookReport, String> {
    let home = home_dir().ok_or_else(|| "无法定位用户主目录".to_string())?;
    remove_in_home(&home)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").map(PathBuf::from)
}

pub fn install_in_home(home: &Path, exe: &Path) -> Result<HookReport, String> {
    let mut updated = Vec::new();
    let mut skipped = Vec::new();
    for target in TARGETS {
        let dir = home.join(target.rel_dir);
        if !dir.is_dir() {
            skipped.push(target.label);
            continue;
        }
        let path = home.join(target.rel_file);
        if upsert_target(&path, target, exe)? {
            updated.push(target.label);
        }
    }
    match install_dsh_bridge(home) {
        Ok(true) => updated.push("dsh"),
        Ok(false) => skipped.push("dsh"),
        Err(e) => return Err(e),
    }
    Ok(HookReport { updated, skipped })
}

pub fn remove_in_home(home: &Path) -> Result<HookReport, String> {
    let mut updated = Vec::new();
    let skipped = Vec::new();
    for target in TARGETS {
        let path = home.join(target.rel_file);
        if path.is_file() && strip_target(&path)? {
            updated.push(target.label);
        }
    }
    if remove_dsh_bridge(home)? {
        updated.push("dsh");
    }
    Ok(HookReport { updated, skipped })
}

fn hook_command_line(exe: &Path, source: &str) -> String {
    format!("\"{}\" {} {}", exe.display(), HOOK_FLAG, source)
}

fn build_hook_entry(exe: &Path, target: &HookTarget) -> Value {
    let cmd = hook_command_line(exe, target.source);
    let inner = if target.use_cmd_args {
        json!({
            "type": "command",
            "command": exe.display().to_string(),
            "args": [HOOK_FLAG, target.source],
            "timeout": 5
        })
    } else {
        json!({
            "type": "command",
            "command": cmd,
            "timeout": 5
        })
    };
    json!({
        "hooks": [inner]
    })
}

fn is_winbeautify_hook(entry: &Value) -> bool {
    let contains_flag = |v: &Value| -> bool {
        if let Some(cmd) = v.get("command").and_then(|c| c.as_str()) {
            if cmd.contains(HOOK_FLAG) {
                return true;
            }
        }
        if let Some(args) = v.get("args").and_then(|a| a.as_array()) {
            if args.iter().any(|x| x.as_str() == Some(HOOK_FLAG)) {
                return true;
            }
        }
        false
    };
    if contains_flag(entry) {
        return true;
    }
    entry
        .get("hooks")
        .and_then(|h| h.as_array())
        .map(|arr| arr.iter().any(contains_flag))
        .unwrap_or(false)
}

fn read_json_object(path: &Path) -> Result<Value, String> {
    if !path.is_file() {
        return Ok(json!({}));
    }
    let raw = std::fs::read_to_string(path).map_err(|e| format!("读取 {} 失败: {e}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&raw).map_err(|e| format!("解析 {} 失败: {e}", path.display()))
}

fn write_json_atomic(path: &Path, root: &Value) -> Result<(), String> {
    if path.is_file() {
        let bak = path.with_extension("json.winbeautify.bak");
        if !bak.exists() {
            let _ = std::fs::copy(path, &bak);
        }
    }
    let formatted = serde_json::to_string_pretty(root).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.wb.tmp");
    std::fs::write(&tmp, formatted).map_err(|e| format!("写入临时文件失败: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("保存 {} 失败: {e}", path.display())
    })?;
    Ok(())
}

fn upsert_target(path: &Path, target: &HookTarget, exe: &Path) -> Result<bool, String> {
    let mut root = read_json_object(path)?;
    let obj = root
        .as_object_mut()
        .ok_or_else(|| format!("{} 顶层不是 JSON 对象", path.display()))?;
    let hooks_val = obj.entry("hooks").or_insert_with(|| json!({}));
    let hooks_obj = hooks_val
        .as_object_mut()
        .ok_or_else(|| format!("{} 的 hooks 字段不是对象", path.display()))?;

    let desired = build_hook_entry(exe, target);
    let mut changed = false;

    for &event in target.events {
        let arr_val = hooks_obj.entry(event).or_insert_with(|| json!([]));
        let arr = arr_val
            .as_array_mut()
            .ok_or_else(|| format!("{} 的 hooks.{event} 不是数组", path.display()))?;
        let had_ours = arr.iter().any(is_winbeautify_hook);
        if had_ours {
            // Update to current exe path cleanly without duplicating.
            let old_len = arr.len();
            arr.retain(|e| !is_winbeautify_hook(e));
            arr.push(desired.clone());
            if old_len != arr.len() || !arr.contains(&desired) {
                changed = true;
            } else {
                changed = true;
            }
        } else {
            arr.push(desired.clone());
            changed = true;
        }
    }

    if changed {
        write_json_atomic(path, &root)?;
    }
    Ok(changed)
}

fn strip_target(path: &Path) -> Result<bool, String> {
    let mut root = read_json_object(path)?;
    let Some(obj) = root.as_object_mut() else {
        return Ok(false);
    };
    let Some(hooks_obj) = obj.get_mut("hooks").and_then(|v| v.as_object_mut()) else {
        return Ok(false);
    };
    let mut changed = false;
    for (_, arr_val) in hooks_obj.iter_mut() {
        if let Some(arr) = arr_val.as_array_mut() {
            let before = arr.len();
            arr.retain(|e| !is_winbeautify_hook(e));
            if arr.len() != before {
                changed = true;
            }
        }
    }
    if changed {
        write_json_atomic(path, &root)?;
    }
    Ok(changed)
}

const DSH_BRIDGE_NAME: &str = "winbeautify-agent-bridge";
const DSH_BRIDGE_PKG_JSON: &str = r#"{
  "name": "winbeautify-agent-bridge",
  "version": "0.1.0",
  "private": true,
  "type": "module",
  "main": "index.mjs",
  "dsh": {
    "bundle": {
      "patch": "./cordis.patch.yml"
    }
  }
}
"#;
const DSH_BRIDGE_PATCH_YML: &str = "- insert:\n    - id: winbeautify-agent-bridge\n      name: winbeautify-agent-bridge\n";
const DSH_BRIDGE_INDEX_MJS: &str = r#"import net from 'node:net'
import path from 'node:path'

const PIPE = '\\\\.\\pipe\\winbeautify-agent'

function send(payload) {
  try {
    const client = net.connect(PIPE, () => {
      try {
        client.end(JSON.stringify(payload) + '\n')
      } catch (_) {}
    })
    client.setTimeout(500, () => {
      try { client.destroy() } catch (_) {}
    })
    client.on('error', () => {})
  } catch (_) {}
}

function titleOf(ctx, session, titles, sid) {
  const cached = titles.get(sid)
  if (cached) return cached
  try {
    const svc = typeof ctx.get === 'function' ? ctx.get('sessionTitle') : null
    const snap = svc && typeof svc.get === 'function' ? svc.get(session) : null
    const raw = typeof snap === 'string' ? snap : (snap && (snap.title || snap.text))
    if (raw && String(raw).trim()) return String(raw).trim().slice(0, 120)
  } catch (_) {}
  const cwd = session && (session.cwd || session.workingDirectory)
  if (cwd && String(cwd).trim()) return path.basename(String(cwd).trim())
  return 'DeepSeek Harness'
}

export default {
  name: 'winbeautify-agent-bridge',
  apply(ctx) {
    const subagents = new Set()
    const titles = new Map()
    const disposers = []

    const tryOn = (ev, fn) => {
      try { disposers.push(ctx.on(ev, fn)) } catch (_) {}
    }

    tryOn('subagent/start', (info) => {
      if (info && info.id) subagents.add(String(info.id))
    })
    tryOn('subagent/end', (info) => {
      if (info && info.id) subagents.add(String(info.id))
    })
    tryOn('session/disposed', (session) => {
      if (session && session.id) {
        const sid = String(session.id)
        subagents.delete(sid)
        titles.delete(sid)
      }
    })
    tryOn('session/event', (session, event) => {
      try {
        const sid = session && session.id ? String(session.id) : 'default'
        if (subagents.has(sid)) return
        const type = String((event && event.type) || '')
        const d = (event && event.data) || {}
        if (type === 'session/title') {
          const ti = String(d.title == null ? '' : d.title).trim()
          if (ti) titles.set(sid, ti.slice(0, 120))
          return
        }
        const title = titleOf(ctx, session, titles, sid)
        if (type === 'turn/start') {
          send({ source: 'dsh', session_id: sid, state: 'working', title, detail: '正在生成处理' })
        } else if (type === 'approval/asked' || (type === 'tool/call' && String(d.name || d.toolName || '') === 'ask_user_question')) {
          send({ source: 'dsh', session_id: sid, state: 'waiting_approval', title, detail: '等待用户确认' })
        } else if (type.startsWith('approval/') || type === 'tool/result') {
          send({ source: 'dsh', session_id: sid, state: 'working', title, detail: '继续执行任务' })
        } else if (type === 'turn/end') {
          const errored = d.reason === 'error' || !!d.error
          send({
            source: 'dsh',
            session_id: sid,
            state: errored ? 'error' : 'completed',
            title,
            detail: errored ? '执行异常' : '本轮输出已完成',
          })
        }
      } catch (_) {}
    })

    ctx.effect(() => () => {
      for (const dispose of disposers) {
        try { dispose() } catch (_) {}
      }
    })
  },
}
"#;

fn write_dsh_bridge_files(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("创建 {} 失败: {e}", dir.display()))?;
    std::fs::write(dir.join("package.json"), DSH_BRIDGE_PKG_JSON)
        .map_err(|e| format!("写入 dsh bridge package.json 失败: {e}"))?;
    std::fs::write(dir.join("cordis.patch.yml"), DSH_BRIDGE_PATCH_YML)
        .map_err(|e| format!("写入 dsh bridge cordis.patch.yml 失败: {e}"))?;
    std::fs::write(dir.join("index.mjs"), DSH_BRIDGE_INDEX_MJS)
        .map_err(|e| format!("写入 dsh bridge index.mjs 失败: {e}"))?;
    Ok(())
}

fn dsh_profile_packages(home: &Path) -> Vec<PathBuf> {
    let profiles_dir = home.join(".dsh/profiles");
    let Ok(entries) = std::fs::read_dir(profiles_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let pkg = e.path().join("package.json");
            pkg.is_file().then_some(pkg)
        })
        .collect()
}

fn install_dsh_bridge(home: &Path) -> Result<bool, String> {
    let profiles = dsh_profile_packages(home);
    if profiles.is_empty() {
        return Ok(false);
    }
    let bridge_src = home.join(".dsh").join(DSH_BRIDGE_NAME);
    write_dsh_bridge_files(&bridge_src)?;

    let mut any_changed = false;
    for pkg_path in profiles {
        let Some(profile_dir) = pkg_path.parent() else {
            continue;
        };
        let mod_dir = profile_dir.join("node_modules").join(DSH_BRIDGE_NAME);
        write_dsh_bridge_files(&mod_dir)?;

        let mut root = read_json_object(&pkg_path)?;
        let Some(obj) = root.as_object_mut() else {
            continue;
        };

        let mut changed = false;
        let deps = obj.entry("dependencies").or_insert_with(|| json!({}));
        if let Some(deps_obj) = deps.as_object_mut() {
            let link_val = json!(format!("link:{}", bridge_src.display()));
            if deps_obj.get(DSH_BRIDGE_NAME) != Some(&link_val) {
                deps_obj.insert(DSH_BRIDGE_NAME.to_string(), link_val);
                changed = true;
            }
        }
        let dsh_cfg = obj.entry("dsh").or_insert_with(|| json!({}));
        if let Some(dsh_obj) = dsh_cfg.as_object_mut() {
            let prof = dsh_obj.entry("profile").or_insert_with(|| json!({}));
            if let Some(prof_obj) = prof.as_object_mut() {
                let bundles = prof_obj.entry("bundles").or_insert_with(|| json!([]));
                if let Some(arr) = bundles.as_array_mut() {
                    if !arr.iter().any(|v| v.as_str() == Some(DSH_BRIDGE_NAME)) {
                        arr.push(json!(DSH_BRIDGE_NAME));
                        changed = true;
                    }
                }
            }
        }
        if changed {
            write_json_atomic(&pkg_path, &root)?;
            any_changed = true;
        }
    }
    Ok(any_changed)
}

fn remove_dsh_bridge(home: &Path) -> Result<bool, String> {
    let mut any_changed = false;
    for pkg_path in dsh_profile_packages(home) {
        let Some(profile_dir) = pkg_path.parent() else {
            continue;
        };
        let mod_dir = profile_dir.join("node_modules").join(DSH_BRIDGE_NAME);
        if mod_dir.exists() && std::fs::remove_dir_all(&mod_dir).is_ok() {
            any_changed = true;
        }

        let mut root = read_json_object(&pkg_path)?;
        let Some(obj) = root.as_object_mut() else {
            continue;
        };
        let mut changed = false;
        if let Some(deps) = obj.get_mut("dependencies").and_then(|v| v.as_object_mut()) {
            if deps.remove(DSH_BRIDGE_NAME).is_some() {
                changed = true;
            }
        }
        if let Some(bundles) = obj
            .get_mut("dsh")
            .and_then(|v| v.get_mut("profile"))
            .and_then(|v| v.get_mut("bundles"))
            .and_then(|v| v.as_array_mut())
        {
            let before = bundles.len();
            bundles.retain(|v| v.as_str() != Some(DSH_BRIDGE_NAME));
            if bundles.len() != before {
                changed = true;
            }
        }
        if changed {
            write_json_atomic(&pkg_path, &root)?;
            any_changed = true;
        }
    }
    let bridge_src = home.join(".dsh").join(DSH_BRIDGE_NAME);
    if bridge_src.exists() && std::fs::remove_dir_all(&bridge_src).is_ok() {
        any_changed = true;
    }
    Ok(any_changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_and_remove_preserve_existing_env_and_third_party_hooks() {
        let dir = std::env::temp_dir().join(format!("wb-hook-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        let settings = dir.join(".claude/settings.json");
        std::fs::write(
            &settings,
            r#"{"env":{"MY_KEY":"val"},"hooks":{"Stop":[{"hooks":[{"type":"command","command":"other-tool"}]}]}}"#,
        )
        .unwrap();

        let exe = Path::new(r"C:\Apps\winbeautify.exe");
        let rep = install_in_home(&dir, exe).unwrap();
        assert_eq!(rep.updated, vec!["Claude Code"]);

        let after: Value = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(after["env"]["MY_KEY"], "val");
        let stop_arr = after["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop_arr.len(), 2, "must preserve other-tool alongside winbeautify hook");

        // Uninstall removes strictly WinBeautify hooks, keeping other-tool intact.
        let rem = remove_in_home(&dir).unwrap();
        assert_eq!(rem.updated, vec!["Claude Code"]);
        let cleaned: Value = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(cleaned["hooks"]["Stop"].as_array().unwrap().len(), 1);
        assert_eq!(
            cleaned["hooks"]["Stop"][0]["hooks"][0]["command"],
            "other-tool"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_and_remove_dsh_bridge_preserve_existing_bundles() {
        let dir = std::env::temp_dir().join(format!("wb-dsh-hook-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let prof = dir.join(".dsh/profiles/desktop");
        std::fs::create_dir_all(&prof).unwrap();
        let pkg = prof.join("package.json");
        std::fs::write(
            &pkg,
            r#"{"name":"dsh-profile-desktop","dsh":{"profile":{"bundles":["dsh-whale-widget"]}},"dependencies":{"dsh-whale-widget":"0.4.2"}}"#,
        )
        .unwrap();

        let exe = Path::new(r"C:\Apps\winbeautify.exe");
        let rep = install_in_home(&dir, exe).unwrap();
        assert!(rep.updated.contains(&"dsh"));
        assert!(prof.join("node_modules/winbeautify-agent-bridge/index.mjs").is_file());

        let after: Value = serde_json::from_str(&std::fs::read_to_string(&pkg).unwrap()).unwrap();
        let bundles = after["dsh"]["profile"]["bundles"].as_array().unwrap();
        assert!(bundles.iter().any(|v| v == "dsh-whale-widget"));
        assert!(bundles.iter().any(|v| v == "winbeautify-agent-bridge"));

        let rem = remove_in_home(&dir).unwrap();
        assert!(rem.updated.contains(&"dsh"));
        assert!(!prof.join("node_modules/winbeautify-agent-bridge").exists());
        let cleaned: Value = serde_json::from_str(&std::fs::read_to_string(&pkg).unwrap()).unwrap();
        let bundles_after = cleaned["dsh"]["profile"]["bundles"].as_array().unwrap();
        assert_eq!(bundles_after.len(), 1);
        assert_eq!(bundles_after[0], "dsh-whale-widget");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
