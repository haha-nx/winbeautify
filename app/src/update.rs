//! Self-update: the tray entry point and the helper-process entry point.
//!
//! Two very different things live here, glued by one argument:
//!
//! * [`check_for_update`] — what the tray menu runs. It resolves the latest
//!   release, stages a verified payload under `%LOCALAPPDATA%\WinBeautify\update\`,
//!   spawns a *helper* and shuts the app down. Toasts are the whole UI: an
//!   update either works (one shell flash) or explains itself in a panel.
//! * [`helper_main`] — what the helper process runs. It re-enters this exe
//!   with `--update-finish <payload>` and must be intercepted in `main`
//!   **before the single-instance claim**: at helper startup the old copy
//!   still holds the mutex (it exits only after the helper is running), so a
//!   helper that ran the normal startup path would immediately conclude
//!   "another copy is running", open the settings window, and exit.
//!
//! The helper's sequence is the one the DLL-lock situation dictates:
//!
//! 1. Wait for the old app to fully exit — it holds its own exe open and
//!    keeps the TAP DLL loaded via `inject`'s `LoadLibraryW`, so nothing in
//!    the install directory can be replaced until it is gone.
//! 2. Restart the shell (`beautify_taskbar::restart_explorer`) — the TAP DLL
//!    stays mapped in explorer for the shell's lifetime, so the shell has to
//!    go for that lock to be released. Best effort: a shell that refuses to
//!    restart is covered by the apply's rename fallback instead.
//! 3. Copy the payload over the install directory.
//! 4. Launch the new exe, which re-injects the new DLL into the fresh shell.
//!
//! The helper logs to `logs/update-helper.log` — it runs before `logging::init`
//! (and before host), so it writes its own trail for the failures nobody
//! is watching.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::host::AppContext;
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::System::Threading::{
    OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
};

/// Flag passed when relaunching after a self-update or installer completion
/// so the newly started process launches silently to the tray.
pub const UPDATED_ARG: &str = "--updated";

/// One update flow at a time: two concurrent checks would stage two payloads
/// and race each other's helper into the install directory.
static UPDATE_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// Shared release-check state displayed on the About page and sidebar dot.
#[derive(Debug, Clone, Default)]
pub struct UpdateCheckState {
    pub checking: bool,
    pub installing: bool,
    pub available: Option<beautify_update::Release>,
    pub checked_once: bool,
    pub last_error: Option<String>,
}

impl UpdateCheckState {
    /// Concise version string shown on the merged About row without an
    /// idle "尚未检查" placeholder.
    pub fn version_summary(&self, current_version: &str) -> (String, bool) {
        let has_update = self.available.is_some();
        if self.installing {
            return (format!("{current_version}（正在准备更新…）"), has_update);
        }
        if self.checking {
            return (format!("{current_version}（正在检查…）"), has_update);
        }
        if let Some(release) = &self.available {
            return (format!("{current_version}（发现新版本 {}）", release.tag), true);
        }
        if self.last_error.is_some() {
            return (format!("{current_version}（检查失败）"), false);
        }
        if self.checked_once {
            return (format!("{current_version}（已是最新版本）"), false);
        }
        (current_version.to_string(), false)
    }
}

/// How long the helper waits for the old app to exit before giving up. The
/// shutdown path tears down every module (which is what restores the taskbar)
/// and normally takes well under two seconds; the budget is generous so a
/// slow disk never turns an update into an abort.
const PARENT_EXIT_TIMEOUT: Duration = Duration::from_secs(15);

/// `CREATE_NO_WINDOW` for the helper spawn. Release builds are a GUI-subsystem
/// image and open nothing anyway, but debug builds (used for testing this
/// whole flow) would otherwise put a console window on screen.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Check for updates silently when the user enables automatic checks
/// (at startup or when toggling the switch on), once per process unless
/// manually re-checked.
pub fn auto_check_if_enabled(app: &AppContext, enabled: bool) {
    if !enabled {
        return;
    }
    let already_done_or_busy = {
        let state = app.state().update_status.read();
        state.checked_once || state.checking || state.installing
    };
    if already_done_or_busy {
        return;
    }
    spawn_check(app, false);
}

/// Manual "检查版本更新" button in About: checks GitHub and updates the status
/// pill + green dot without restarting until the user clicks install.
pub fn check_manual(app: &AppContext) {
    spawn_check(app, true);
}

fn spawn_check(app: &AppContext, notify_user: bool) {
    if UPDATE_IN_PROGRESS
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        if notify_user {
            app.state().notify("更新进行中", "请等当前更新流程结束");
        }
        return;
    }
    {
        let mut status = app.state().update_status.write();
        status.checking = true;
        if notify_user {
            status.last_error = None;
        }
    }
    let app_bg = app.clone();
    if std::thread::Builder::new()
        .name("wb-update-check".into())
        .spawn(move || run_check(app_bg, notify_user))
        .is_err()
    {
        app.state().update_status.write().checking = false;
        UPDATE_IN_PROGRESS.store(false, Ordering::Release);
        tracing::warn!("could not spawn the update check thread");
    }
}

fn apply_check_result(
    state: &crate::state::AppState,
    outcome: Result<Option<beautify_update::Release>, String>,
    record_error: bool,
) -> Result<Option<beautify_update::Release>, String> {
    let mut status = state.update_status.write();
    status.checking = false;
    match &outcome {
        Err(e) => {
            if record_error {
                status.checked_once = true;
                status.last_error = Some(e.clone());
            }
        }
        Ok(None) => {
            status.checked_once = true;
            status.available = None;
            status.last_error = None;
        }
        Ok(Some(release)) => {
            status.checked_once = true;
            status.available = Some(release.clone());
            status.last_error = None;
        }
    }
    outcome
}

fn run_check(app: AppContext, notify_user: bool) {
    let state = app.state();
    let current = env!("CARGO_PKG_VERSION");

    match apply_check_result(state, beautify_update::check(current), notify_user) {
        Err(e) => {
            tracing::debug!(error = %e, "update check failed");
            if notify_user {
                state.notify("检查更新失败", &e);
            }
        }
        Ok(None) => {
            if notify_user {
                state.notify("已是最新版本", &format!("当前版本 v{current}"));
            }
        }
        Ok(Some(release)) => {
            if notify_user {
                state.notify(
                    "发现新版本",
                    &format!("{}，可在「关于」中点击立即更新", release.tag),
                );
            }
        }
    }

    app.dispatch(|ctx| crate::settings::refresh(ctx));
    UPDATE_IN_PROGRESS.store(false, Ordering::Release);
}

/// Tray menu & "立即更新" entry: check if needed, stage, and apply seamlessly.
pub fn check_for_update(app: &AppContext) {
    if UPDATE_IN_PROGRESS
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        app.state().notify("更新进行中", "请等当前更新流程结束");
        return;
    }
    let cached_release = {
        let mut status = app.state().update_status.write();
        status.last_error = None;
        if let Some(release) = status.available.clone() {
            status.installing = true;
            Some(release)
        } else {
            status.checking = true;
            None
        }
    };
    let app_bg = app.clone();
    let spawned = std::thread::Builder::new()
        .name("wb-update".into())
        .spawn(move || run_update(app_bg, cached_release));
    if spawned.is_err() {
        let mut status = app.state().update_status.write();
        status.checking = false;
        status.installing = false;
        UPDATE_IN_PROGRESS.store(false, Ordering::Release);
        tracing::warn!("could not spawn the update thread");
    }
}

/// The update thread's body: resolve release (if not cached) → stage → helper → graceful restart.
fn run_update(app: AppContext, cached: Option<beautify_update::Release>) {
    let state = app.state();
    let current = env!("CARGO_PKG_VERSION");

    let resolved = match cached {
        Some(rel) => Ok(Some(rel)),
        None => apply_check_result(state, beautify_update::check(current), true),
    };

    match resolved {
        Err(e) => {
            state.update_status.write().installing = false;
            app.dispatch(|ctx| crate::settings::refresh(ctx));
            state.notify("检查更新失败", &e);
        }
        Ok(None) => {
            state.update_status.write().installing = false;
            app.dispatch(|ctx| crate::settings::refresh(ctx));
            state.notify("已是最新版本", &format!("当前版本 v{current}"));
        }
        Ok(Some(release)) => {
            state.update_status.write().installing = true;
            app.dispatch(|ctx| crate::settings::refresh(ctx));

            let staging = beautify_core::paths::data_dir().join("update");
            match beautify_update::stage(&release, &staging) {
                Err(e) => {
                    let mut status = state.update_status.write();
                    status.installing = false;
                    status.last_error = Some(e.clone());
                    drop(status);
                    app.dispatch(|ctx| crate::settings::refresh(ctx));
                    state.notify("下载更新失败", &e);
                }
                Ok(setup_exe) => match launch_installer(&setup_exe) {
                    Ok(()) => {
                        app.dispatch(|ctx| crate::shutdown(ctx));
                    }
                    Err(e) => {
                        let mut status = state.update_status.write();
                        status.installing = false;
                        status.last_error = Some(e.clone());
                        drop(status);
                        app.dispatch(|ctx| crate::settings::refresh(ctx));
                        state.notify("启动更新程序失败", &e);
                    }
                },
            }
        }
    }

    UPDATE_IN_PROGRESS.store(false, Ordering::Release);
}

/// Build the NSIS silent-update directory argument (`/D=<dir>`).
/// NSIS requires `/D=` to be the last parameter with NO surrounding quotes,
/// even when the path contains spaces.
fn nsis_dir_raw_arg(install_dir: &Path) -> String {
    let text = install_dir.to_string_lossy();
    let clean = text.strip_prefix(r"\\?\").unwrap_or(&text);
    format!("/D={clean}")
}

/// Spawn the verified NSIS installer in silent update-and-relaunch mode
/// (`/S /R /D=<install_dir>`). The main process shuts down gracefully right
/// after this call returns so the installer can replace files cleanly without
/// forcing a hard kill.
fn launch_installer(setup_exe: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序: {e}"))?;
    let install_dir = exe
        .parent()
        .ok_or_else(|| "无法定位安装目录".to_string())?;
    let dir_arg = nsis_dir_raw_arg(install_dir);
    std::process::Command::new(setup_exe)
        .raw_arg("/S")
        .raw_arg("/R")
        .raw_arg(&dir_arg)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("无法启动安装程序: {e}"))?;
    Ok(())
}

/// The early-main interception: `Some(exit code)` when this launch *is* the
/// update helper (and has therefore already done all of its work), `None`
/// when this is a normal app launch. Called before the single-instance claim
/// — see the module docs for why.
pub fn helper_main<I: IntoIterator<Item = String>>(args: I) -> Option<i32> {
    let (payload, parent, version) = parse_helper_args(args)?;
    Some(run_helper(&payload, parent, version.as_deref()))
}

/// `--update-finish <payload> [--parent <pid>] [--update-version <ver>]`.
fn parse_helper_args<I: IntoIterator<Item = String>>(
    args: I,
) -> Option<(PathBuf, u32, Option<String>)> {
    let args: Vec<String> = args.into_iter().collect();
    let mut payload = None;
    let mut parent = 0u32;
    let mut version = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--update-finish" => {
                payload = args.get(i + 1).cloned();
                i += 2;
            }
            "--parent" => {
                parent = args
                    .get(i + 1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                i += 2;
            }
            "--update-version" => {
                version = args.get(i + 1).cloned();
                i += 2;
            }
            _ => i += 1,
        }
    }
    payload.map(|p| (PathBuf::from(p), parent, version))
}

/// The helper's whole job. Never restarts explorer.exe: TAP DLL is either
/// skipped on matching SHA-256 or moved aside to `.old` cleanly, completing
/// the upgrade with a single silent restart of `winbeautify.exe`.
fn run_helper(payload: &Path, parent: u32, version: Option<&str>) -> i32 {
    use std::os::windows::process::CommandExt;

    helper_log(&format!(
        "helper started: payload={} parent={parent} version={}",
        payload.display(),
        version.unwrap_or("")
    ));

    if parent != 0 {
        match wait_parent_exit(parent) {
            Ok(()) => helper_log("old copy exited"),
            Err(e) => {
                helper_log(&format!("waiting for the old copy failed: {e}"));
                return 1;
            }
        }
    } else {
        helper_log("no parent pid; not waiting (manual run?)");
    }

    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            helper_log(&format!("cannot resolve the install directory: {e}"));
            return 1;
        }
    };
    let Some(install_dir) = exe.parent() else {
        helper_log("cannot resolve the install directory");
        return 1;
    };

    if let Err(e) = beautify_update::apply_payload_with_version(payload, install_dir, version) {
        helper_log(&format!("apply failed: {e}; attempting fallback relaunch"));
        let _ = std::process::Command::new(&exe)
            .arg(UPDATED_ARG)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
        return 1;
    }
    helper_log("payload applied seamlessly");

    match std::process::Command::new(&exe)
        .arg(UPDATED_ARG)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    {
        Ok(_) => {
            helper_log("new version launched silently");
            0
        }
        Err(e) => {
            helper_log(&format!("relaunch failed: {e}"));
            1
        }
    }
}

/// Block until the old app process is gone (or was already). Its death is
/// what releases the two locks the apply needs: the running exe and the
/// `LoadLibraryW` handle on the TAP DLL.
fn wait_parent_exit(pid: u32) -> Result<(), String> {
    match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
        Ok(handle) => {
            let outcome = unsafe { WaitForSingleObject(handle, PARENT_EXIT_TIMEOUT.as_millis() as u32) };
            unsafe {
                let _ = CloseHandle(handle);
            }
            match outcome {
                WAIT_OBJECT_0 => Ok(()),
                WAIT_TIMEOUT => Err(format!("旧进程 (pid {pid}) 没有在期限内退出")),
                code => Err(format!("等待旧进程退出失败: {code:?}")),
            }
        }
        // Cannot open a thing that is not there: already exited, which is
        // exactly what was being waited for.
        Err(_) => Ok(()),
    }
}

/// Sweep the `.old` leftovers a previous update may have left beside the exe,
/// plus any downloaded NSIS installers left in the update staging directory.
/// Called once per startup, after logging is up.
pub fn cleanup_leftovers() {
    let staging = beautify_core::paths::data_dir().join("update");
    beautify_update::sweep_staging(&staging);
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(install_dir) = exe.parent() else {
        return;
    };
    beautify_update::cleanup_old_files(install_dir);
}

/// The helper's own log, written before logging exists. Unix seconds keep the
/// format trivial; ordering is what matters in a post-mortem, not beauty.
fn helper_log(line: &str) {
    let dir = beautify_core::paths::logs_dir();
    let _ = std::fs::create_dir_all(&dir);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("update-helper.log"))
    {
        let _ = writeln!(file, "[{ts}] {line}");
    }
    // Debug builds keep a console, so local test runs see the trail live.
    if cfg!(debug_assertions) {
        println!("update-helper: {line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact argv `launch_helper` produces must parse back into the same
    /// payload and parent — this pair of functions is the entire handoff
    /// between the two processes.
    #[test]
    fn the_helper_argv_round_trips() {
        let argv = vec![
            "--update-finish".to_string(),
            r"C:\staging\0.2.1\payload".to_string(),
            "--parent".to_string(),
            "1234".to_string(),
        ];
        let (payload, parent, version) = parse_helper_args(argv).expect("the flags must be recognized");
        assert_eq!(payload, PathBuf::from(r"C:\staging\0.2.1\payload"));
        assert_eq!(parent, 1234);
        assert_eq!(version, None);

        let argv_ver = vec![
            "--update-finish".to_string(),
            r"C:\staging\0.2.2\payload".to_string(),
            "--parent".to_string(),
            "5678".to_string(),
            "--update-version".to_string(),
            "0.2.2".to_string(),
        ];
        let (p2, pid2, v2) = parse_helper_args(argv_ver).unwrap();
        assert_eq!(p2, PathBuf::from(r"C:\staging\0.2.2\payload"));
        assert_eq!(pid2, 5678);
        assert_eq!(v2.as_deref(), Some("0.2.2"));
    }

    /// No `--update-finish` means "not the helper" — the normal startup path
    /// must run. A stray `--parent` alone must not flip the decision either.
    #[test]
    fn a_normal_launch_is_not_the_helper() {
        assert!(parse_helper_args(Vec::<String>::new()).is_none());
        assert!(parse_helper_args(["--parent".to_string(), "1".to_string()]).is_none());
        assert!(parse_helper_args(["--verbose".to_string()]).is_none());
    }

    /// A missing or malformed value must degrade, not crash or misparse:
    /// the helper is the last code standing between the user and their old
    /// install.
    #[test]
    fn malformed_flags_degrade_safely() {
        // Flag without a value: ignored entirely.
        assert!(parse_helper_args(["--update-finish".to_string()]).is_none());
        // Malformed pid falls back to "no parent", which skips the wait.
        let argv = vec![
            "--update-finish".to_string(),
            "p".to_string(),
            "--parent".to_string(),
            "not-a-pid".to_string(),
        ];
        let (payload, parent, version) = parse_helper_args(argv).unwrap();
        assert_eq!(payload, PathBuf::from("p"));
        assert_eq!(parent, 0);
        assert_eq!(version, None);
    }

    #[test]
    fn update_check_state_reports_dot_only_when_newer_release_available() {
        let mut state = UpdateCheckState::default();
        assert_eq!(state.version_summary("0.2.2"), ("0.2.2".into(), false));

        state.checking = true;
        assert_eq!(
            state.version_summary("0.2.2"),
            ("0.2.2（正在检查…）".into(), false)
        );

        state.checking = false;
        state.checked_once = true;
        assert_eq!(
            state.version_summary("0.2.2"),
            ("0.2.2（已是最新版本）".into(), false)
        );

        state.available = Some(beautify_update::Release {
            tag: "v0.2.3".into(),
            version: "0.2.3".into(),
            setup_url: String::new(),
            sha256_url: String::new(),
        });
        assert_eq!(
            state.version_summary("0.2.2"),
            ("0.2.2（发现新版本 v0.2.3）".into(), true)
        );
    }

    #[test]
    fn nsis_dir_raw_arg_strips_verbatim_prefix_without_quotes() {
        assert_eq!(
            nsis_dir_raw_arg(Path::new(r"\\?\C:\Users\Demo\AppData\Local\WinBeautify")),
            r"/D=C:\Users\Demo\AppData\Local\WinBeautify"
        );
        assert_eq!(
            nsis_dir_raw_arg(Path::new(r"C:\Program Files\WinBeautify")),
            r"/D=C:\Program Files\WinBeautify"
        );
    }
}
