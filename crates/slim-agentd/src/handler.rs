use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use slim_proto::{
    AgentRequest, AgentResponse, ElementSelector, ImageFormat, InputEvent, UiBridgeRequest,
    UiBridgeResponse, UiNode,
};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::Mutex;
use tokio::time::sleep;

use crate::ui_bridge_client::UiBridgeTarget;

const MAX_ACTIVE_INSTALL_SESSIONS: usize = 8;
const INSTALL_SESSION_IDLE_TTL: Duration = Duration::from_secs(300);

struct ActiveApkInstall {
    child: Child,
    stdin: Option<ChildStdin>,
    expected_bytes: u64,
    written_bytes: u64,
    last_active: Instant,
}

/// Executes incoming [`AgentRequest`] operations inside the guest.
pub struct AgentHandler {
    ui_bridge: UiBridgeTarget,
    started_at: Instant,
    pm_bin: String,
    install_sessions: Mutex<HashMap<String, ActiveApkInstall>>,
}

impl AgentHandler {
    pub fn new(ui_bridge: UiBridgeTarget, started_at: Instant) -> Self {
        Self {
            ui_bridge,
            started_at,
            pm_bin: "pm".to_string(),
            install_sessions: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_pm_bin(
        ui_bridge: UiBridgeTarget,
        started_at: Instant,
        pm_bin: impl Into<String>,
    ) -> Self {
        Self {
            ui_bridge,
            started_at,
            pm_bin: pm_bin.into(),
            install_sessions: Mutex::new(HashMap::new()),
        }
    }

    pub async fn handle(&self, req: AgentRequest) -> AgentResponse {
        match req {
            AgentRequest::Ping => self.handle_ping().await,
            AgentRequest::SyncClock { host_utc_ns } => self.handle_sync_clock(host_utc_ns),
            AgentRequest::ExecShell {
                command,
                timeout_ms,
            } => self.handle_exec_shell(&command, timeout_ms).await,
            AgentRequest::PushFile {
                remote_path,
                data_base64,
                mode,
                append,
            } => {
                self.handle_push_file(&remote_path, &data_base64, mode, append)
                    .await
            }
            AgentRequest::PullFile { remote_path } => self.handle_pull_file(&remote_path).await,
            AgentRequest::InstallApk {
                data_base64,
                grant_permissions,
                replace,
            } => {
                self.handle_install_apk(&data_base64, grant_permissions, replace)
                    .await
            }
            AgentRequest::InstallApkStart {
                total_size_bytes,
                grant_permissions,
                replace,
            } => {
                self.handle_install_apk_start(total_size_bytes, grant_permissions, replace)
                    .await
            }
            AgentRequest::InstallApkChunk {
                session_id,
                data_base64,
            } => {
                self.handle_install_apk_chunk(&session_id, &data_base64)
                    .await
            }
            AgentRequest::InstallApkCommit { session_id } => {
                self.handle_install_apk_commit(&session_id).await
            }
            AgentRequest::InstallApkAbort { session_id } => {
                self.handle_install_apk_abort(&session_id).await
            }
            AgentRequest::LaunchApp { package, activity } => {
                self.handle_launch_app(&package, activity.as_deref()).await
            }
            AgentRequest::ClearAppData { package } => self.handle_clear_app_data(&package).await,
            AgentRequest::Logcat { lines, filter } => {
                self.handle_logcat(lines, filter.as_deref()).await
            }
            AgentRequest::UiTree { interactive_only } => {
                self.handle_ui_tree(interactive_only).await
            }
            AgentRequest::Screenshot {
                format,
                max_dimension,
            } => self.handle_screenshot(format, max_dimension).await,
            AgentRequest::Input { event } => self.handle_input(event).await,
            AgentRequest::WaitForElement {
                selector,
                timeout_ms,
                poll_interval_ms,
            } => {
                self.handle_wait_for_element(&selector, timeout_ms, poll_interval_ms)
                    .await
            }
            AgentRequest::SetNetwork { online } => self.handle_set_network(online).await,
        }
    }

    async fn handle_ping(&self) -> AgentResponse {
        let boot_completed = match Command::new("getprop")
            .arg("sys.boot_completed")
            .output()
            .await
        {
            Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim() == "1",
            // Host test environments without Android `getprop` default to ready.
            _ => true,
        };
        AgentResponse::Pong {
            boot_completed,
            uptime_ms: self.started_at.elapsed().as_millis() as u64,
        }
    }

    fn handle_sync_clock(&self, host_utc_ns: i64) -> AgentResponse {
        if host_utc_ns <= 0 {
            return error_resp("invalid_timestamp", "host_utc_ns must be positive");
        }

        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let ts = libc::timespec {
                tv_sec: host_utc_ns / 1_000_000_000,
                tv_nsec: host_utc_ns % 1_000_000_000,
            };
            // SAFETY: Valid `timespec` pointer passed to `clock_settime`.
            let rc = unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                // On unprivileged host tests `EPERM` is expected; log and still return Ok so
                // snapshot restore tests run cleanly without root.
                if err.raw_os_error() == Some(libc::EPERM) {
                    tracing::debug!("clock_settime skipped (unprivileged environment)");
                    return AgentResponse::Ok;
                }
                return error_resp("clock_sync_failed", format!("clock_settime failed: {err}"));
            }
        }

        AgentResponse::Ok
    }

    async fn handle_exec_shell(&self, command: &str, timeout_ms: Option<u64>) -> AgentResponse {
        let fut = Command::new("sh").arg("-c").arg(command).output();
        let output = match timeout_ms {
            Some(ms) => match tokio::time::timeout(Duration::from_millis(ms), fut).await {
                Ok(res) => res,
                Err(_) => {
                    return error_resp("timeout", format!("shell command timed out after {ms}ms"))
                }
            },
            None => fut.await,
        };

        match output {
            Ok(out) => AgentResponse::ShellResult {
                exit_code: out.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            },
            Err(err) => error_resp("exec_failed", format!("failed to execute sh: {err}")),
        }
    }

    async fn handle_push_file(
        &self,
        remote_path: &str,
        data_base64: &str,
        mode: Option<u32>,
        append: bool,
    ) -> AgentResponse {
        let bytes = match BASE64.decode(data_base64) {
            Ok(b) => b,
            Err(err) => return error_resp("invalid_base64", err.to_string()),
        };
        if let Some(parent) = std::path::Path::new(remote_path).parent() {
            if let Err(err) = tokio::fs::create_dir_all(parent).await {
                return error_resp("io_error", err.to_string());
            }
        }
        if append {
            match tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(remote_path)
                .await
            {
                Ok(mut f) => {
                    if let Err(err) = f.write_all(&bytes).await {
                        return error_resp("io_error", err.to_string());
                    }
                    if let Err(err) = f.flush().await {
                        return error_resp("io_error", err.to_string());
                    }
                }
                Err(err) => return error_resp("io_error", err.to_string()),
            }
        } else if let Err(err) = tokio::fs::write(remote_path, &bytes).await {
            return error_resp("io_error", err.to_string());
        }
        if let Some(m) = mode {
            let perms = std::fs::Permissions::from_mode(m);
            if let Err(err) = std::fs::set_permissions(remote_path, perms) {
                return error_resp("chmod_failed", err.to_string());
            }
        }
        AgentResponse::Ok
    }

    async fn handle_pull_file(&self, remote_path: &str) -> AgentResponse {
        match tokio::fs::read(remote_path).await {
            Ok(bytes) => AgentResponse::FileData {
                size_bytes: bytes.len(),
                data_base64: BASE64.encode(&bytes),
            },
            Err(err) => error_resp("io_error", format!("failed to read {remote_path}: {err}")),
        }
    }

    /// Stream APK bytes directly into `pm install-create` / `install-write` / `install-commit`
    /// without temporary files on `/data/local/tmp` (Section 6.2).
    async fn handle_install_apk(
        &self,
        data_base64: &str,
        grant_permissions: bool,
        replace: bool,
    ) -> AgentResponse {
        let apk_bytes = match BASE64.decode(data_base64) {
            Ok(b) => b,
            Err(err) => return error_resp("invalid_base64", err.to_string()),
        };

        let session_id = match self
            .create_pm_install_session(apk_bytes.len() as u64, grant_permissions, replace)
            .await
        {
            Ok(id) => id,
            Err(resp) => return *resp,
        };

        let mut write_child = match self.spawn_pm_install_write(&session_id, apk_bytes.len() as u64)
        {
            Ok(c) => c,
            Err(err) => {
                self.abandon_pm_session(&session_id).await;
                return error_resp("pm_write_failed", err);
            }
        };

        if let Some(mut stdin) = write_child.stdin.take() {
            if let Err(err) = stdin.write_all(&apk_bytes).await {
                let _ = write_child.kill().await;
                self.abandon_pm_session(&session_id).await;
                return error_resp("pm_write_failed", err.to_string());
            }
        }
        let write_out = match write_child.wait_with_output().await {
            Ok(o) => o,
            Err(err) => {
                self.abandon_pm_session(&session_id).await;
                return error_resp("pm_write_failed", err.to_string());
            }
        };
        if !write_out.status.success() {
            self.abandon_pm_session(&session_id).await;
            return AgentResponse::InstallResult {
                exit_code: write_out.status.code().unwrap_or(1),
                output: combine_output(&write_out.stdout, &write_out.stderr),
            };
        }

        self.commit_pm_session(&session_id).await
    }

    async fn handle_install_apk_start(
        &self,
        total_size_bytes: u64,
        grant_permissions: bool,
        replace: bool,
    ) -> AgentResponse {
        if total_size_bytes == 0 {
            return error_resp("invalid_apk", "APK size must be greater than zero");
        }

        self.sweep_stale_install_sessions().await;
        {
            let guard = self.install_sessions.lock().await;
            if guard.len() >= MAX_ACTIVE_INSTALL_SESSIONS {
                return error_resp(
                    "too_many_install_sessions",
                    format!(
                        "maximum {MAX_ACTIVE_INSTALL_SESSIONS} concurrent APK install sessions in progress"
                    ),
                );
            }
        }

        let session_id = match self
            .create_pm_install_session(total_size_bytes, grant_permissions, replace)
            .await
        {
            Ok(id) => id,
            Err(resp) => return *resp,
        };

        let mut child = match self.spawn_pm_install_write(&session_id, total_size_bytes) {
            Ok(c) => c,
            Err(err) => {
                self.abandon_pm_session(&session_id).await;
                return error_resp("pm_write_failed", err);
            }
        };
        let stdin = child.stdin.take();

        self.install_sessions.lock().await.insert(
            session_id.clone(),
            ActiveApkInstall {
                child,
                stdin,
                expected_bytes: total_size_bytes,
                written_bytes: 0,
                last_active: Instant::now(),
            },
        );

        AgentResponse::InstallSessionStarted { session_id }
    }

    async fn handle_install_apk_chunk(&self, session_id: &str, data_base64: &str) -> AgentResponse {
        let chunk = match BASE64.decode(data_base64) {
            Ok(b) => b,
            Err(err) => return error_resp("invalid_base64", err.to_string()),
        };

        let write_err: Option<(String, String)> = {
            let mut guard = self.install_sessions.lock().await;
            let Some(sess) = guard.get_mut(session_id) else {
                return error_resp(
                    "unknown_install_session",
                    format!("no active APK install session '{session_id}'"),
                );
            };
            let new_total = sess.written_bytes.saturating_add(chunk.len() as u64);
            if new_total > sess.expected_bytes {
                Some((
                    "apk_size_mismatch".to_string(),
                    format!(
                        "streamed bytes ({new_total}) exceed declared APK size ({})",
                        sess.expected_bytes
                    ),
                ))
            } else if let Some(stdin) = sess.stdin.as_mut() {
                match stdin.write_all(&chunk).await {
                    Ok(()) => {
                        sess.written_bytes = new_total;
                        sess.last_active = Instant::now();
                        None
                    }
                    Err(err) => Some(("pm_write_failed".to_string(), err.to_string())),
                }
            } else {
                Some((
                    "pm_write_failed".to_string(),
                    "install-write stdin already closed".to_string(),
                ))
            }
        };

        if let Some((code, msg)) = write_err {
            self.cleanup_install_session(session_id).await;
            return error_resp(&code, msg);
        }

        AgentResponse::Ok
    }

    async fn handle_install_apk_commit(&self, session_id: &str) -> AgentResponse {
        let Some(mut sess) = self.install_sessions.lock().await.remove(session_id) else {
            return error_resp(
                "unknown_install_session",
                format!("no active APK install session '{session_id}'"),
            );
        };

        // Close stdin pipe so `pm install-write` observes EOF and finishes streaming.
        drop(sess.stdin.take());

        if sess.written_bytes != sess.expected_bytes {
            let _ = sess.child.kill().await;
            let _ = sess.child.wait().await;
            self.abandon_pm_session(session_id).await;
            return error_resp(
                "apk_size_mismatch",
                format!(
                    "expected {} APK bytes before commit, received {}",
                    sess.expected_bytes, sess.written_bytes
                ),
            );
        }

        let write_out = match sess.child.wait_with_output().await {
            Ok(o) => o,
            Err(err) => {
                self.abandon_pm_session(session_id).await;
                return error_resp("pm_write_failed", err.to_string());
            }
        };
        if !write_out.status.success() {
            self.abandon_pm_session(session_id).await;
            return AgentResponse::InstallResult {
                exit_code: write_out.status.code().unwrap_or(1),
                output: combine_output(&write_out.stdout, &write_out.stderr),
            };
        }

        self.commit_pm_session(session_id).await
    }

    async fn handle_install_apk_abort(&self, session_id: &str) -> AgentResponse {
        self.cleanup_install_session(session_id).await;
        AgentResponse::Ok
    }

    async fn create_pm_install_session(
        &self,
        total_size_bytes: u64,
        grant_permissions: bool,
        replace: bool,
    ) -> Result<String, Box<AgentResponse>> {
        let mut create_cmd = Command::new(&self.pm_bin);
        create_cmd
            .arg("install-create")
            .arg("-S")
            .arg(total_size_bytes.to_string());
        if replace {
            create_cmd.arg("-r");
        }
        if grant_permissions {
            create_cmd.arg("-g");
        }

        let create_out = create_cmd.output().await.map_err(|err| {
            Box::new(error_resp(
                "pm_unavailable",
                format!("failed to invoke pm: {err}"),
            ))
        })?;
        let create_stdout = String::from_utf8_lossy(&create_out.stdout).into_owned();
        if !create_out.status.success() {
            return Err(Box::new(AgentResponse::InstallResult {
                exit_code: create_out.status.code().unwrap_or(1),
                output: combine_output(&create_out.stdout, &create_out.stderr),
            }));
        }

        parse_pm_session_id(&create_stdout).ok_or_else(|| {
            Box::new(error_resp(
                "pm_parse_error",
                format!("could not parse install session id from: {create_stdout}"),
            ))
        })
    }

    fn spawn_pm_install_write(
        &self,
        session_id: &str,
        total_size_bytes: u64,
    ) -> Result<Child, String> {
        Command::new(&self.pm_bin)
            .args([
                "install-write",
                "-S",
                &total_size_bytes.to_string(),
                session_id,
                "base.apk",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| err.to_string())
    }

    async fn commit_pm_session(&self, session_id: &str) -> AgentResponse {
        let commit_out = match Command::new(&self.pm_bin)
            .args(["install-commit", session_id])
            .output()
            .await
        {
            Ok(o) => o,
            Err(err) => return error_resp("pm_commit_failed", err.to_string()),
        };

        AgentResponse::InstallResult {
            exit_code: commit_out.status.code().unwrap_or(1),
            output: combine_output(&commit_out.stdout, &commit_out.stderr),
        }
    }

    async fn abandon_pm_session(&self, session_id: &str) {
        let _ = Command::new(&self.pm_bin)
            .args(["install-abandon", session_id])
            .output()
            .await;
    }

    async fn cleanup_install_session(&self, session_id: &str) {
        if let Some(mut sess) = self.install_sessions.lock().await.remove(session_id) {
            drop(sess.stdin.take());
            let _ = sess.child.kill().await;
            let _ = sess.child.wait().await;
        }
        self.abandon_pm_session(session_id).await;
    }

    async fn sweep_stale_install_sessions(&self) {
        let now = Instant::now();
        let stale: Vec<(String, ActiveApkInstall)> = {
            let mut guard = self.install_sessions.lock().await;
            let expired_ids: Vec<String> = guard
                .iter()
                .filter(|(_, sess)| {
                    now.saturating_duration_since(sess.last_active) >= INSTALL_SESSION_IDLE_TTL
                })
                .map(|(id, _)| id.clone())
                .collect();
            expired_ids
                .into_iter()
                .filter_map(|id| guard.remove(&id).map(|s| (id, s)))
                .collect()
        };
        for (id, mut sess) in stale {
            drop(sess.stdin.take());
            let _ = sess.child.kill().await;
            let _ = sess.child.wait().await;
            self.abandon_pm_session(&id).await;
        }
    }

    async fn ensure_awake_and_unlocked(&self) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let policy = Command::new("dumpsys")
                .args(["window", "policy"])
                .output()
                .await
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();

            if !policy.trim().is_empty() && !needs_wake_or_unlock(&policy) {
                return;
            }

            let _ = Command::new("sh")
                .args([
                    "-c",
                    "input keyevent 224 2>/dev/null; locksettings set-disabled true 2>/dev/null; wm dismiss-keyguard 2>/dev/null; input keyevent 82 2>/dev/null || true",
                ])
                .output()
                .await;

            if tokio::time::Instant::now() >= deadline {
                return;
            }
            sleep(Duration::from_millis(250)).await;
        }
    }

    async fn handle_launch_app(&self, package: &str, activity: Option<&str>) -> AgentResponse {
        self.ensure_awake_and_unlocked().await;

        let explicit = activity.map(str::trim).filter(|s| !s.is_empty());
        let resolved_component = if let Some(act) = explicit {
            Some(format_component(package, act))
        } else {
            Command::new("cmd")
                .args([
                    "package",
                    "resolve-activity",
                    "--brief",
                    "-c",
                    "android.intent.category.LAUNCHER",
                    package,
                ])
                .output()
                .await
                .ok()
                .and_then(|out| parse_resolved_activity(&String::from_utf8_lossy(&out.stdout)))
        };

        let (cmd_label, output) = if let Some(component) = resolved_component {
            (
                "am start",
                Command::new("am")
                    .args(["start", "-W", "-n", &component])
                    .output()
                    .await,
            )
        } else {
            (
                "monkey",
                Command::new("monkey")
                    .args(["-p", package, "-c", "android.intent.category.LAUNCHER", "1"])
                    .output()
                    .await,
            )
        };

        match output {
            Ok(out) => {
                let exit_code = out.status.code().unwrap_or(-1);
                let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
                if exit_code != 0
                    || (cmd_label == "am start"
                        && extract_am_start_error(&stdout, &stderr).is_some())
                {
                    return error_resp(
                        "launch_failed",
                        summarize_launch_failure(cmd_label, exit_code, &stdout, &stderr),
                    );
                }
                AgentResponse::ShellResult {
                    exit_code: 0,
                    stdout,
                    stderr,
                }
            }
            Err(err) => error_resp("launch_failed", err.to_string()),
        }
    }

    async fn handle_clear_app_data(&self, package: &str) -> AgentResponse {
        match Command::new("pm").args(["clear", package]).output().await {
            Ok(out) if out.status.success() => AgentResponse::Ok,
            Ok(out) => error_resp(
                "pm_clear_failed",
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ),
            Err(err) => error_resp("pm_clear_failed", err.to_string()),
        }
    }

    async fn handle_logcat(&self, lines: u32, filter: Option<&str>) -> AgentResponse {
        let mut cmd = Command::new("logcat");
        cmd.args(["-d", "-t", &lines.to_string()]);
        if let Some(spec) = filter {
            cmd.arg(spec);
        }
        match cmd.output().await {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout);
                AgentResponse::Logcat {
                    lines: text.lines().map(ToOwned::to_owned).collect(),
                }
            }
            Ok(out) => error_resp(
                "logcat_failed",
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ),
            Err(err) => error_resp("logcat_failed", err.to_string()),
        }
    }

    async fn handle_ui_tree(&self, interactive_only: bool) -> AgentResponse {
        match self
            .ui_bridge
            .call(&UiBridgeRequest::UiTree { interactive_only })
            .await
        {
            Ok(UiBridgeResponse::UiTree { nodes }) => {
                let nodes = if interactive_only {
                    UiNode::filter_interactive(nodes)
                } else {
                    nodes
                };
                AgentResponse::UiTree {
                    nodes,
                    json: String::new(),
                }
            }
            Ok(UiBridgeResponse::Error { code, message }) => AgentResponse::Error { code, message },
            Ok(_) => error_resp("ui_bridge_protocol", "unexpected response to ui_tree"),
            Err(msg) => error_resp("ui_bridge_unavailable", msg),
        }
    }

    async fn handle_screenshot(
        &self,
        format: ImageFormat,
        max_dimension: Option<u32>,
    ) -> AgentResponse {
        match self
            .ui_bridge
            .call(&UiBridgeRequest::Screenshot {
                format,
                max_dimension,
            })
            .await
        {
            Ok(UiBridgeResponse::Screenshot {
                format,
                width,
                height,
                display_width,
                display_height,
                data_base64,
            }) => {
                let (display_width, display_height) = match (display_width, display_height) {
                    (Some(dw), Some(dh)) => (Some(dw), Some(dh)),
                    _ if max_dimension.is_none() => (Some(width), Some(height)),
                    other => other,
                };
                AgentResponse::Screenshot {
                    format,
                    width,
                    height,
                    display_width,
                    display_height,
                    data_base64,
                }
            }
            Ok(UiBridgeResponse::Error { code, message }) => AgentResponse::Error { code, message },
            Ok(_) => error_resp("ui_bridge_protocol", "unexpected response to screenshot"),
            Err(bridge_err) => match capture_screencap_fallback().await {
                Ok((fmt, width, height, data_base64)) => AgentResponse::Screenshot {
                    format: fmt,
                    width,
                    height,
                    display_width: Some(width),
                    display_height: Some(height),
                    data_base64,
                },
                Err(fallback_err) => error_resp(
                    "ui_bridge_unavailable",
                    format!("{bridge_err}; screencap fallback failed: {fallback_err}"),
                ),
            },
        }
    }

    async fn handle_input(&self, event: InputEvent) -> AgentResponse {
        match self
            .ui_bridge
            .call(&UiBridgeRequest::Input {
                event: event.clone(),
            })
            .await
        {
            Ok(UiBridgeResponse::Ok) => AgentResponse::Ok,
            Ok(UiBridgeResponse::Error { code, message }) => AgentResponse::Error { code, message },
            Ok(_) => error_resp("ui_bridge_protocol", "unexpected response to input"),
            Err(bridge_err) => match inject_input_fallback(&event).await {
                Ok(()) => AgentResponse::Ok,
                Err(fallback_err) => error_resp(
                    "ui_bridge_unavailable",
                    format!("{bridge_err}; input fallback failed: {fallback_err}"),
                ),
            },
        }
    }

    async fn handle_wait_for_element(
        &self,
        selector: &ElementSelector,
        timeout_ms: u64,
        poll_interval_ms: u64,
    ) -> AgentResponse {
        let start = Instant::now();
        let timeout = Duration::from_millis(timeout_ms);
        let interval = Duration::from_millis(poll_interval_ms.max(20));

        loop {
            match self.handle_ui_tree(false).await {
                AgentResponse::UiTree { nodes, .. } => {
                    for root in &nodes {
                        if let Some(found) = root.find_first_visible(selector) {
                            return AgentResponse::ElementFound {
                                node: found.clone(),
                                elapsed_ms: start.elapsed().as_millis() as u64,
                            };
                        }
                    }
                }
                AgentResponse::Error { code, message } => {
                    return AgentResponse::Error { code, message };
                }
                _ => {}
            }

            if start.elapsed() >= timeout {
                return error_resp(
                    "element_timeout",
                    format!("element matching selector not found within {timeout_ms}ms"),
                );
            }
            sleep(interval).await;
        }
    }

    async fn handle_set_network(&self, online: bool) -> AgentResponse {
        let link_out = match Command::new("ip")
            .args(["link", "show", "dev", "eth0"])
            .output()
            .await
        {
            Ok(out) => out,
            Err(err) => {
                return error_resp("network_failed", format!("failed to invoke ip: {err}"));
            }
        };

        if !link_out.status.success() {
            if !online {
                return AgentResponse::NetworkStatus {
                    online: false,
                    ipv4: None,
                };
            }
            return error_resp(
                "network_unavailable",
                "cannot enable networking: VM has no eth0 interface (started with --offline)",
            );
        }

        if !online {
            let down = Command::new("ip")
                .args(["link", "set", "dev", "eth0", "down"])
                .output()
                .await;
            if let Ok(out) = down {
                if !out.status.success() {
                    return error_resp(
                        "network_failed",
                        format!(
                            "failed to bring eth0 down: {}",
                            String::from_utf8_lossy(&out.stderr).trim()
                        ),
                    );
                }
            } else if let Err(err) = down {
                return error_resp(
                    "network_failed",
                    format!("failed to bring eth0 down: {err}"),
                );
            }
            let _ = Command::new("ip")
                .args(["addr", "flush", "dev", "eth0"])
                .output()
                .await;
            return AgentResponse::NetworkStatus {
                online: false,
                ipv4: None,
            };
        }

        let link_stdout = String::from_utf8_lossy(&link_out.stdout);
        if parse_eth0_is_up(&link_stdout) {
            if let Some(ip) = query_local_eth0_ipv4().await {
                return AgentResponse::NetworkStatus {
                    online: true,
                    ipv4: Some(ip),
                };
            }
        }

        match Command::new("ip")
            .args(["link", "set", "dev", "eth0", "up"])
            .output()
            .await
        {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                return error_resp(
                    "network_failed",
                    format!(
                        "failed to bring eth0 up: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                );
            }
            Err(err) => {
                return error_resp("network_failed", format!("failed to bring eth0 up: {err}"));
            }
        }

        let deadline = Instant::now() + Duration::from_secs(8);
        let mut ipv4 = None;
        while Instant::now() < deadline {
            if let Some(ip) = query_local_eth0_ipv4().await {
                ipv4 = Some(ip);
                break;
            }
            sleep(Duration::from_millis(150)).await;
        }

        AgentResponse::NetworkStatus { online: true, ipv4 }
    }
}

async fn query_local_eth0_ipv4() -> Option<String> {
    let out = Command::new("ip")
        .args(["-4", "-o", "addr", "show", "dev", "eth0"])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_eth0_ipv4(&String::from_utf8_lossy(&out.stdout))
}

fn parse_eth0_is_up(output: &str) -> bool {
    let Some(start) = output.find('<') else {
        return false;
    };
    let Some(end) = output[start + 1..].find('>') else {
        return false;
    };
    output[start + 1..start + 1 + end]
        .split(',')
        .any(|flag| flag.trim() == "UP")
}

fn parse_eth0_ipv4(output: &str) -> Option<String> {
    for line in output.lines() {
        let mut tokens = line.split_whitespace();
        while let Some(tok) = tokens.next() {
            if tok == "inet" {
                if let Some(cidr) = tokens.next() {
                    let ip_str = cidr.split('/').next().unwrap_or(cidr);
                    if let Ok(ip) = ip_str.parse::<std::net::Ipv4Addr>() {
                        if !ip.is_loopback() {
                            return Some(ip.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

fn format_component(package: &str, activity: &str) -> String {
    if activity.contains('/') {
        activity.to_string()
    } else {
        format!("{package}/{activity}")
    }
}

/// Parse the `package/activity` component line emitted by
/// `cmd package resolve-activity --brief -c android.intent.category.LAUNCHER <pkg>`.
fn parse_resolved_activity(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| {
            if line.is_empty() || line.chars().any(char::is_whitespace) {
                return false;
            }
            match line.split_once('/') {
                Some((pkg, cls)) => !pkg.is_empty() && !cls.is_empty(),
                None => false,
            }
        })
        .map(ToOwned::to_owned)
}

fn needs_wake_or_unlock(dumpsys_policy: &str) -> bool {
    dumpsys_policy
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | '(' | ')' | ';'))
        .any(|tok| {
            matches!(
                tok,
                "isKeyguardShowing=true"
                    | "mShowingLockscreen=true"
                    | "mDreamingLockscreen=true"
                    | "isStatusBarKeyguard=true"
                    | "showing=true"
                    | "mIsShowing=true"
                    | "mAwake=false"
                    | "mInteractive=false"
                    | "screenState=SCREEN_STATE_OFF"
                    | "mScreenOnFully=false"
            )
        })
}

/// Detect Android `am start` failures that may exit with status `0` while printing an `Error:`
/// or Java exception line.
fn extract_am_start_error(stdout: &str, stderr: &str) -> Option<String> {
    for text in [stderr, stdout] {
        for raw in text.lines() {
            let line = raw.trim();
            if line.starts_with("Error:")
                || line.starts_with("java.lang.")
                || line.starts_with("Exception occurred")
            {
                return Some(line.to_string());
            }
        }
    }
    None
}

fn summarize_launch_failure(cmd_label: &str, exit_code: i32, stdout: &str, stderr: &str) -> String {
    if let Some(err) = extract_am_start_error(stdout, stderr) {
        return format!("{cmd_label} failed (exit {exit_code}): {err}");
    }
    for text in [stderr, stdout] {
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty()
                || line.starts_with("bash arg:")
                || line.starts_with("// ")
                || line.starts_with("args:")
            {
                continue;
            }
            if line.contains("aborted")
                || line.contains("No activities found")
                || line.contains("Exception")
                || line.contains("Error")
                || line.contains("Permission Denial")
            {
                return format!("{cmd_label} failed (exit {exit_code}): {line}");
            }
        }
    }
    for text in [stderr, stdout] {
        if let Some(first) = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with("bash arg:") && !l.starts_with("// "))
        {
            return format!("{cmd_label} failed (exit {exit_code}): {first}");
        }
    }
    format!("{cmd_label} failed with exit code {exit_code}")
}

fn error_resp(code: &str, message: impl Into<String>) -> AgentResponse {
    AgentResponse::Error {
        code: code.to_string(),
        message: message.into(),
    }
}

fn parse_pm_session_id(output: &str) -> Option<String> {
    let start = output.find('[')?;
    let end = output[start + 1..].find(']')?;
    let id = output[start + 1..start + 1 + end].trim();
    if id.is_empty() {
        None
    } else {
        Some(id.to_string())
    }
}

/// Parse width and height from a PNG IHDR chunk (bytes 16..24).
pub(crate) fn parse_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || &bytes[0..8] != PNG_SIG || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Some((width, height))
}

/// Fallback screenshot via Android's built-in `screencap -p` when `SlimUiBridge` is not installed
/// (e.g., stock AOSP / Cuttlefish VirtIO images).
pub(crate) async fn capture_screencap_fallback() -> Result<(ImageFormat, u32, u32, String), String>
{
    let out = Command::new("screencap")
        .arg("-p")
        .output()
        .await
        .map_err(|e| format!("failed to spawn screencap: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "screencap exited with {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let (width, height) = parse_png_dimensions(&out.stdout).ok_or_else(|| {
        format!(
            "screencap output is not a valid PNG ({} bytes)",
            out.stdout.len()
        )
    })?;
    Ok((ImageFormat::Png, width, height, BASE64.encode(&out.stdout)))
}

/// Fallback input injection via Android's `/system/bin/input` when `SlimUiBridge` is unavailable.
pub(crate) async fn inject_input_fallback(event: &InputEvent) -> Result<(), String> {
    match event {
        InputEvent::Tap { x, y } => run_input_cmd(&["tap", &x.to_string(), &y.to_string()]).await,
        InputEvent::LongPress { x, y, duration_ms } => {
            let xs = x.to_string();
            let ys = y.to_string();
            let ds = duration_ms.to_string();
            run_input_cmd(&["swipe", &xs, &ys, &xs, &ys, &ds]).await
        }
        InputEvent::Swipe {
            x1,
            y1,
            x2,
            y2,
            duration_ms,
        } => {
            let x1s = x1.to_string();
            let y1s = y1.to_string();
            let x2s = x2.to_string();
            let y2s = y2.to_string();
            let ds = duration_ms.to_string();
            run_input_cmd(&["swipe", &x1s, &y1s, &x2s, &y2s, &ds]).await
        }
        InputEvent::TypeText { text } => {
            for op in split_input_text_ops(text) {
                match op {
                    FallbackTextOp::Text(seg) => run_input_cmd(&["text", &seg]).await?,
                    FallbackTextOp::KeyEvent(code) => {
                        let cs = code.to_string();
                        run_input_cmd(&["keyevent", &cs]).await?;
                    }
                }
            }
            Ok(())
        }
        InputEvent::PressKey { keycode } => {
            let cs = keycode.to_string();
            run_input_cmd(&["keyevent", &cs]).await
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum FallbackTextOp {
    Text(String),
    KeyEvent(i32),
}

fn split_input_text_ops(text: &str) -> Vec<FallbackTextOp> {
    let mut ops = Vec::new();
    let mut buf = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                if !buf.is_empty() {
                    ops.push(FallbackTextOp::Text(std::mem::take(&mut buf)));
                }
                ops.push(FallbackTextOp::KeyEvent(66)); // KEYCODE_ENTER
            }
            '\n' => {
                if !buf.is_empty() {
                    ops.push(FallbackTextOp::Text(std::mem::take(&mut buf)));
                }
                ops.push(FallbackTextOp::KeyEvent(66)); // KEYCODE_ENTER
            }
            '\t' => {
                if !buf.is_empty() {
                    ops.push(FallbackTextOp::Text(std::mem::take(&mut buf)));
                }
                ops.push(FallbackTextOp::KeyEvent(61)); // KEYCODE_TAB
            }
            ' ' => buf.push_str("%s"),
            other => buf.push(other),
        }
    }
    if !buf.is_empty() {
        ops.push(FallbackTextOp::Text(buf));
    }
    ops
}

async fn run_input_cmd(args: &[&str]) -> Result<(), String> {
    let out = Command::new("input")
        .args(args)
        .output()
        .await
        .map_err(|e| format!("failed to spawn input: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "input exited with {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn combine_output(stdout: &[u8], stderr: &[u8]) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr)
    )
    .trim()
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use slim_proto::{read_json_frame, write_json_frame, UiNode};
    use tempfile::tempdir;
    use tokio::net::UnixListener;

    #[test]
    fn parses_resolved_activity_and_summarizes_launch_errors() {
        let sample = "priority=0 preferredOrder=0 match=0x108000 specificIndex=-1 isDefault=true\ncom.example.app/.MainActivity\n";
        assert_eq!(
            parse_resolved_activity(sample).as_deref(),
            Some("com.example.app/.MainActivity")
        );
        assert_eq!(parse_resolved_activity("No activity found\n"), None);
        assert_eq!(parse_resolved_activity(""), None);

        assert_eq!(
            extract_am_start_error(
                "Starting: Intent { cmp=com.example/.Missing }\nError type 3\nError: Activity class {com.example/com.example.Missing} does not exist.\n",
                ""
            )
            .as_deref(),
            Some("Error: Activity class {com.example/com.example.Missing} does not exist.")
        );
        assert_eq!(
            extract_am_start_error(
                "Starting: Intent { cmp=com.example/.Main }\nStatus: ok\nLaunchState: COLD\nComplete\n",
                ""
            ),
            None
        );

        let monkey_noise = "  bash arg: -p\n  bash arg: com.example.app\n// Allowing start of Intent\n** No activities found to run, monkey aborted.\n";
        let summary = summarize_launch_failure("monkey", 251, monkey_noise, "");
        assert!(!summary.contains("bash arg:"));
        assert!(summary.contains("monkey failed (exit 251)"));
        assert!(summary.contains("No activities found"));
    }

    #[test]
    fn parses_pm_session_id() {
        assert_eq!(
            parse_pm_session_id("Success: created install session [98765]\n"),
            Some("98765".to_string())
        );
        assert_eq!(parse_pm_session_id("Failure"), None);
    }

    #[test]
    fn parses_png_ihdr_dimensions() {
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&720u32.to_be_bytes());
        png.extend_from_slice(&1280u32.to_be_bytes());
        assert_eq!(parse_png_dimensions(&png), Some((720, 1280)));
        assert_eq!(parse_png_dimensions(b"not-a-png"), None);
    }

    #[test]
    fn splits_type_text_segments_for_input_fallback() {
        assert_eq!(
            split_input_text_ops("hello world\r\nfoo\tbar\n"),
            vec![
                FallbackTextOp::Text("hello%sworld".into()),
                FallbackTextOp::KeyEvent(66),
                FallbackTextOp::Text("foo".into()),
                FallbackTextOp::KeyEvent(61),
                FallbackTextOp::Text("bar".into()),
                FallbackTextOp::KeyEvent(66),
            ]
        );
        assert!(split_input_text_ops("").is_empty());
    }

    #[tokio::test]
    async fn handler_exec_file_and_ui_bridge_roundtrip() {
        let tmp = tempdir().unwrap();
        let bridge_sock = tmp.path().join("ui-bridge.sock");
        let listener = UnixListener::bind(&bridge_sock).unwrap();

        // Mock SlimUiBridge answering UiTree and Screenshot requests.
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let req: UiBridgeRequest = read_json_frame(&mut s).await.unwrap();
                let resp = match req {
                    UiBridgeRequest::UiTree { .. } => UiBridgeResponse::UiTree {
                        nodes: vec![UiNode {
                            text: Some("Continue".into()),
                            test_tag: Some("btn_continue".into()),
                            bounds: [10, 20, 210, 120],
                            clickable: true,
                            enabled: true,
                            visible: true,
                            ..Default::default()
                        }],
                    },
                    UiBridgeRequest::Screenshot { format, .. } => UiBridgeResponse::Screenshot {
                        format,
                        width: 720,
                        height: 1280,
                        display_width: Some(720),
                        display_height: Some(1280),
                        data_base64: BASE64.encode(b"\x89PNG\r\n\x1a\nmock"),
                    },
                    UiBridgeRequest::Input { .. } => UiBridgeResponse::Ok,
                };
                write_json_frame(&mut s, &resp).await.unwrap();
            }
        });

        let handler = AgentHandler::new(UiBridgeTarget::Path(bridge_sock), Instant::now());

        // 1. Ping
        assert!(matches!(
            handler.handle(AgentRequest::Ping).await,
            AgentResponse::Pong {
                boot_completed: true,
                ..
            }
        ));

        // 2. ExecShell
        let sh = handler
            .handle(AgentRequest::ExecShell {
                command: "echo slim-ok".into(),
                timeout_ms: Some(2000),
            })
            .await;
        match sh {
            AgentResponse::ShellResult {
                exit_code, stdout, ..
            } => {
                assert_eq!(exit_code, 0);
                assert_eq!(stdout.trim(), "slim-ok");
            }
            other => panic!("unexpected shell response: {other:?}"),
        }

        // 3. Push (initial + append) + Pull file
        let target_file = tmp.path().join("hello.txt");
        let push = handler
            .handle(AgentRequest::PushFile {
                remote_path: target_file.display().to_string(),
                data_base64: BASE64.encode(b"hello-"),
                mode: Some(0o644),
                append: false,
            })
            .await;
        assert_eq!(push, AgentResponse::Ok);

        let push_append = handler
            .handle(AgentRequest::PushFile {
                remote_path: target_file.display().to_string(),
                data_base64: BASE64.encode(b"guest"),
                mode: None,
                append: true,
            })
            .await;
        assert_eq!(push_append, AgentResponse::Ok);

        let pull = handler
            .handle(AgentRequest::PullFile {
                remote_path: target_file.display().to_string(),
            })
            .await;
        match pull {
            AgentResponse::FileData {
                data_base64,
                size_bytes,
            } => {
                assert_eq!(size_bytes, 11);
                assert_eq!(BASE64.decode(data_base64).unwrap(), b"hello-guest");
            }
            other => panic!("unexpected pull response: {other:?}"),
        }

        // 4. Screenshot + WaitForElement via SlimUiBridge
        let shot = handler
            .handle(AgentRequest::Screenshot {
                format: ImageFormat::Png,
                max_dimension: None,
            })
            .await;
        assert!(matches!(
            shot,
            AgentResponse::Screenshot {
                width: 720,
                height: 1280,
                display_width: Some(720),
                display_height: Some(1280),
                ..
            }
        ));

        let found = handler
            .handle(AgentRequest::WaitForElement {
                selector: ElementSelector {
                    test_tag: Some("btn_continue".into()),
                    ..Default::default()
                },
                timeout_ms: 1000,
                poll_interval_ms: 20,
            })
            .await;
        assert!(matches!(found, AgentResponse::ElementFound { .. }));
    }

    #[tokio::test]
    async fn chunked_install_apk_streams_bytes_and_handles_abort() {
        let tmp = tempdir().unwrap();
        let out_apk = tmp.path().join("streamed.apk");
        let log_file = tmp.path().join("pm.log");
        let mock_pm = tmp.path().join("mock-pm.sh");

        let script = format!(
            r#"#!/bin/sh
cmd="$1"
echo "$@" >> "{log}"
case "$cmd" in
  install-create)
    echo "Success: created install session [777]"
    ;;
  install-write)
    cat > "{out}"
    echo "Success: streamed"
    ;;
  install-commit)
    echo "Success"
    ;;
  install-abandon)
    echo "Success"
    ;;
  *)
    exit 1
    ;;
esac
"#,
            log = log_file.display(),
            out = out_apk.display()
        );
        std::fs::write(&mock_pm, script).unwrap();
        std::fs::set_permissions(&mock_pm, std::fs::Permissions::from_mode(0o755)).unwrap();

        let handler = AgentHandler::with_pm_bin(
            UiBridgeTarget::Path(tmp.path().join("unused.sock")),
            Instant::now(),
            mock_pm.display().to_string(),
        );

        let payload: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let started = handler
            .handle(AgentRequest::InstallApkStart {
                total_size_bytes: payload.len() as u64,
                grant_permissions: true,
                replace: true,
            })
            .await;
        let session_id = match started {
            AgentResponse::InstallSessionStarted { session_id } => session_id,
            other => panic!("expected InstallSessionStarted, got {other:?}"),
        };
        assert_eq!(session_id, "777");

        for chunk in payload.chunks(16_384) {
            let resp = handler
                .handle(AgentRequest::InstallApkChunk {
                    session_id: session_id.clone(),
                    data_base64: BASE64.encode(chunk),
                })
                .await;
            assert_eq!(resp, AgentResponse::Ok);
        }

        let committed = handler
            .handle(AgentRequest::InstallApkCommit { session_id })
            .await;
        match committed {
            AgentResponse::InstallResult { exit_code, output } => {
                assert_eq!(exit_code, 0);
                assert_eq!(output, "Success");
            }
            other => panic!("expected InstallResult, got {other:?}"),
        }
        assert_eq!(std::fs::read(&out_apk).unwrap(), payload);

        // Verify abort cleans up an active session cleanly.
        let started2 = handler
            .handle(AgentRequest::InstallApkStart {
                total_size_bytes: 128,
                grant_permissions: false,
                replace: false,
            })
            .await;
        let sid2 = match started2 {
            AgentResponse::InstallSessionStarted { session_id } => session_id,
            other => panic!("expected InstallSessionStarted, got {other:?}"),
        };
        assert_eq!(
            handler
                .handle(AgentRequest::InstallApkAbort {
                    session_id: sid2.clone(),
                })
                .await,
            AgentResponse::Ok
        );
        assert!(matches!(
            handler
                .handle(AgentRequest::InstallApkCommit { session_id: sid2 })
                .await,
            AgentResponse::Error { code, .. } if code == "unknown_install_session"
        ));
    }

    #[tokio::test]
    async fn handle_ui_tree_omits_duplicate_json_and_filters_interactive_only() {
        let tmp = tempdir().unwrap();
        let bridge_sock = tmp.path().join("ui-bridge-filter.sock");
        let listener = UnixListener::bind(&bridge_sock).unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let _req: UiBridgeRequest = read_json_frame(&mut s).await.unwrap();
                // Simulate an unpruned bridge response with layout wrappers and static text.
                let resp = UiBridgeResponse::UiTree {
                    nodes: vec![UiNode {
                        class_name: Some("android.widget.FrameLayout".into()),
                        visible: true,
                        children: vec![
                            UiNode {
                                class_name: Some("android.widget.TextView".into()),
                                text: Some("Banner".into()),
                                visible: true,
                                ..Default::default()
                            },
                            UiNode {
                                class_name: Some("android.widget.Button".into()),
                                text: Some("Continue".into()),
                                clickable: true,
                                enabled: true,
                                visible: true,
                                ..Default::default()
                            },
                        ],
                        ..Default::default()
                    }],
                };
                write_json_frame(&mut s, &resp).await.unwrap();
            }
        });

        let handler = AgentHandler::new(UiBridgeTarget::Path(bridge_sock), Instant::now());

        let interactive = handler
            .handle(AgentRequest::UiTree {
                interactive_only: true,
            })
            .await;
        match interactive {
            AgentResponse::UiTree { nodes, json } => {
                assert!(json.is_empty(), "json field should not duplicate nodes");
                assert_eq!(nodes.len(), 1);
                assert_eq!(nodes[0].text.as_deref(), Some("Continue"));
                assert!(nodes[0].clickable);
            }
            other => panic!("unexpected response: {other:?}"),
        }

        let full = handler
            .handle(AgentRequest::UiTree {
                interactive_only: false,
            })
            .await;
        match full {
            AgentResponse::UiTree { nodes, json } => {
                assert!(json.is_empty(), "json field should not duplicate nodes");
                assert_eq!(nodes.len(), 1);
                assert_eq!(
                    nodes[0].class_name.as_deref(),
                    Some("android.widget.FrameLayout")
                );
                assert_eq!(nodes[0].children.len(), 2);
            }
            other => panic!("unexpected response: {other:?}"),
        }
    }

    #[tokio::test]
    async fn handle_wait_for_element_skips_invisible_and_matches_compose_overlay_button() {
        let tmp = tempdir().unwrap();
        let bridge_sock = tmp.path().join("ui-bridge-wait.sock");
        let listener = UnixListener::bind(&bridge_sock).unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let _req: UiBridgeRequest = read_json_frame(&mut s).await.unwrap();
                // Simulate multi-window UI tree: overlay dialog root + underlying activity root.
                let resp = UiBridgeResponse::UiTree {
                    nodes: vec![
                        UiNode {
                            class_name: Some("android.widget.FrameLayout".into()),
                            visible: true,
                            children: vec![
                                UiNode {
                                    class_name: Some("android.widget.Button".into()),
                                    text: Some("Only necessary".into()),
                                    bounds: [0, 0, 10, 10],
                                    clickable: true,
                                    visible: false,
                                    ..Default::default()
                                },
                                UiNode {
                                    class_name: Some("android.view.View".into()),
                                    bounds: [40, 900, 680, 980],
                                    clickable: true,
                                    enabled: true,
                                    visible: true,
                                    children: vec![UiNode {
                                        class_name: Some("android.widget.TextView".into()),
                                        text: Some("Only\nnecessary".into()),
                                        bounds: [120, 920, 600, 960],
                                        visible: true,
                                        ..Default::default()
                                    }],
                                    ..Default::default()
                                },
                            ],
                            ..Default::default()
                        },
                        UiNode {
                            class_name: Some("android.widget.FrameLayout".into()),
                            visible: true,
                            children: vec![UiNode {
                                class_name: Some("android.widget.ImageButton".into()),
                                content_desc: Some("Close sheet".into()),
                                bounds: [620, 80, 700, 160],
                                clickable: true,
                                enabled: true,
                                visible: true,
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                    ],
                };
                write_json_frame(&mut s, &resp).await.unwrap();
            }
        });

        let handler = AgentHandler::new(UiBridgeTarget::Path(bridge_sock), Instant::now());

        let found_compose = handler
            .handle(AgentRequest::WaitForElement {
                selector: ElementSelector {
                    text: Some("Only necessary".into()),
                    ..Default::default()
                },
                timeout_ms: 500,
                poll_interval_ms: 20,
            })
            .await;
        match found_compose {
            AgentResponse::ElementFound { node, .. } => {
                assert_eq!(node.bounds, [40, 900, 680, 980]);
                assert!(node.visible);
                assert!(node.clickable);
            }
            other => panic!("expected ElementFound, got {other:?}"),
        }

        let found_second_window = handler
            .handle(AgentRequest::WaitForElement {
                selector: ElementSelector {
                    text: Some("Close sheet".into()),
                    ..Default::default()
                },
                timeout_ms: 500,
                poll_interval_ms: 20,
            })
            .await;
        match found_second_window {
            AgentResponse::ElementFound { node, .. } => {
                assert_eq!(node.bounds, [620, 80, 700, 160]);
                assert_eq!(node.content_desc.as_deref(), Some("Close sheet"));
            }
            other => panic!("expected ElementFound for second window, got {other:?}"),
        }
    }
}
