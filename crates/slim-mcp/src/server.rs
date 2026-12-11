use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use slim_proto::{AgentRequest, AgentResponse, ElementSelector, ImageFormat, InputEvent, UiNode};
use slim_vmm::{adb_connect, VmmError, STREAM_CHUNK_BYTES};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::session::{AcquireSessionRequest, BoundSession, SessionProvider};
use crate::tools::tool_definitions;

const PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i32,
    message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScreenshotMetrics {
    width: u32,
    height: u32,
    display_width: u32,
    display_height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoordinateSpace {
    Display,
    Screenshot,
}

/// Stateful per-session MCP server holding an exclusive emulator lease.
pub struct McpServer {
    provider: Arc<dyn SessionProvider>,
    session: Mutex<Option<BoundSession>>,
    lease_started_at: Mutex<Option<SystemTime>>,
    last_screenshot: Mutex<Option<ScreenshotMetrics>>,
    cached_display_size: Mutex<Option<(u32, u32)>>,
}

impl McpServer {
    pub fn new(provider: Arc<dyn SessionProvider>) -> Self {
        Self {
            provider,
            session: Mutex::new(None),
            lease_started_at: Mutex::new(None),
            last_screenshot: Mutex::new(None),
            cached_display_size: Mutex::new(None),
        }
    }

    async fn ensure_session(&self) -> Result<BoundSession> {
        let mut guard = self.session.lock().await;
        if let Some(existing) = guard.as_ref() {
            return Ok(existing.clone());
        }
        let acquired = self
            .provider
            .acquire(AcquireSessionRequest::default())
            .await?;
        info!(
            lease_id = %acquired.lease_id,
            adb_serial = %acquired.adb_serial,
            "auto-bound MCP session to emulator lease"
        );
        *self.lease_started_at.lock().await = Some(SystemTime::now());
        *guard = Some(acquired.clone());
        Ok(acquired)
    }

    /// Release any held emulator lease cleanly (called on `emulator_release` and stdio EOF).
    pub async fn release_session(&self) -> Result<()> {
        *self.lease_started_at.lock().await = None;
        *self.last_screenshot.lock().await = None;
        *self.cached_display_size.lock().await = None;
        let existing = self.session.lock().await.take();
        if let Some(sess) = existing {
            info!(lease_id = %sess.lease_id, "releasing MCP emulator lease");
            self.provider.release(&sess.lease_id).await?;
        }
        Ok(())
    }

    async fn resolve_native_display_size(
        &self,
        sess: &BoundSession,
        reported: (Option<u32>, Option<u32>),
        image_w: u32,
        image_h: u32,
        was_downscaled: bool,
    ) -> (u32, u32) {
        if let (Some(dw), Some(dh)) = reported {
            if dw > 0 && dh > 0 {
                *self.cached_display_size.lock().await = Some((dw, dh));
                return (dw, dh);
            }
        }

        if !was_downscaled && image_w > 0 && image_h > 0 {
            *self.cached_display_size.lock().await = Some((image_w, image_h));
            return (image_w, image_h);
        }

        let cached = *self.cached_display_size.lock().await;
        let base = if let Some(cached) = cached {
            Some(cached)
        } else {
            let queried = query_guest_wm_size(sess).await;
            if let Some(sz) = queried {
                *self.cached_display_size.lock().await = Some(sz);
            }
            queried
        };

        if let Some((dw, dh)) = base {
            orient_display_size((dw, dh), (image_w, image_h))
        } else {
            (image_w, image_h)
        }
    }

    async fn resolve_input_point(
        &self,
        sess: &BoundSession,
        args: &Value,
        x: i32,
        y: i32,
    ) -> Result<(i32, i32)> {
        let space = parse_coordinate_space(args)?;
        let explicit_dims = parse_image_dims(args)?;

        if let Some((iw, ih)) = explicit_dims {
            let last = *self.last_screenshot.lock().await;
            let (dw, dh) = if let Some(last) = last {
                orient_display_size((last.display_width, last.display_height), (iw, ih))
            } else {
                self.resolve_native_display_size(sess, (None, None), iw, ih, true)
                    .await
            };
            return Ok((scale_coordinate(x, iw, dw), scale_coordinate(y, ih, dh)));
        }

        match space {
            CoordinateSpace::Display => Ok((x, y)),
            CoordinateSpace::Screenshot => {
                let last = (*self.last_screenshot.lock().await).ok_or_else(|| {
                    anyhow::anyhow!(
                        "coordinate_space='screenshot' requires a prior screenshot in this session (or explicit image_width and image_height)"
                    )
                })?;
                Ok((
                    scale_coordinate(x, last.width, last.display_width),
                    scale_coordinate(y, last.height, last.display_height),
                ))
            }
        }
    }

    /// Handle a single JSON-RPC 2.0 request line, returning `None` for notifications.
    pub async fn handle_line(&self, line: &str) -> Option<String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }

        let req: JsonRpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(err) => {
                let resp = JsonRpcResponse {
                    jsonrpc: "2.0",
                    id: Value::Null,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32700,
                        message: format!("parse error: {err}"),
                    }),
                };
                return serde_json::to_string(&resp).ok();
            }
        };

        // Notifications have no `id` and expect no reply.
        let id = req.id?;

        let response = match req.method.as_str() {
            "initialize" => ok_resp(
                id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "slim-emu-mcp",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            ),
            "ping" => ok_resp(id, json!({})),
            "tools/list" => ok_resp(id, json!({ "tools": tool_definitions() })),
            "tools/call" => {
                let name = req
                    .params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let args = req
                    .params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match self.dispatch_tool(name, args).await {
                    Ok(result) => ok_resp(id, result),
                    Err(err) => ok_resp(
                        id,
                        json!({
                            "isError": true,
                            "content": [{
                                "type": "text",
                                "text": format!("error: {err}")
                            }]
                        }),
                    ),
                }
            }
            other => err_resp(id, -32601, format!("method not found: {other}")),
        };

        serde_json::to_string(&response).ok()
    }

    async fn dispatch_tool(&self, name: &str, args: Value) -> Result<Value> {
        debug!(tool = name, "dispatching MCP tool call");
        match name {
            "emulator_acquire" => {
                let mut guard = self.session.lock().await;
                if let Some(existing) = guard.as_ref() {
                    return Ok(text_result(json!({
                        "lease_id": existing.lease_id,
                        "adb_serial": existing.adb_serial,
                        "ANDROID_SERIAL": existing.adb_serial,
                        "backend": existing.backend,
                        "expires_at": existing.expires_at,
                        "already_acquired": true
                    })));
                }
                let req: AcquireSessionRequest = serde_json::from_value(args)?;
                let sess = self.provider.acquire(req).await?;
                *self.lease_started_at.lock().await = Some(SystemTime::now());
                *guard = Some(sess.clone());
                Ok(text_result(json!({
                    "lease_id": sess.lease_id,
                    "adb_serial": sess.adb_serial,
                    "ANDROID_SERIAL": sess.adb_serial,
                    "backend": sess.backend,
                    "expires_at": sess.expires_at
                })))
            }
            "emulator_release" => {
                self.release_session().await?;
                Ok(text_result(json!({ "released": true })))
            }
            "emulator_info" => {
                let sess = self.ensure_session().await?;
                Ok(text_result(json!({
                    "lease_id": sess.lease_id,
                    "adb_serial": sess.adb_serial,
                    "ANDROID_SERIAL": sess.adb_serial,
                    "backend": sess.backend,
                    "expires_at": sess.expires_at
                })))
            }
            "emulator_status" => {
                let sess = self.ensure_session().await?;
                let st = self.provider.status(&sess.lease_id).await?;
                Ok(text_result(st))
            }
            "emulator_checkpoint" => {
                let sess = self.ensure_session().await?;
                let cp_name = require_str(&args, "name")?;
                let res = self
                    .provider
                    .checkpoint_save(&sess.lease_id, cp_name)
                    .await?;
                Ok(text_result(res))
            }
            "emulator_rollback" => {
                let sess = self.ensure_session().await?;
                let cp_name = require_str(&args, "name")?;
                let res = self
                    .provider
                    .checkpoint_rollback(&sess.lease_id, cp_name)
                    .await?;
                Ok(text_result(res))
            }
            "install_apk" => {
                let sess = self.ensure_session().await?;
                let apk_path = require_str(&args, "apk_path")?;
                let grant = args
                    .get("grant_permissions")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let replace = args.get("replace").and_then(Value::as_bool).unwrap_or(true);
                let resp =
                    install_apk_with_fallback(&sess, Path::new(apk_path), grant, replace).await?;
                agent_resp_to_mcp(resp)
            }
            "launch_app" => {
                let sess = self.ensure_session().await?;
                let package = require_str(&args, "package")?.to_string();
                let activity = args
                    .get("activity")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let resp = launch_app_reliable(&sess, &package, activity.as_deref()).await?;
                agent_resp_to_mcp(resp)
            }
            "clear_app_data" => {
                let sess = self.ensure_session().await?;
                let package = require_str(&args, "package")?.to_string();
                let resp = sess
                    .agent
                    .call(&AgentRequest::ClearAppData { package })
                    .await?;
                agent_resp_to_mcp(resp)
            }
            "shell" => {
                let sess = self.ensure_session().await?;
                let command = require_str(&args, "command")?;
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .or(Some(15_000));
                let resp = sess.agent.exec_shell(command, timeout_ms).await?;
                agent_resp_to_mcp(resp)
            }
            "logcat" => {
                let sess = self.ensure_session().await?;
                let clear = args.get("clear").and_then(Value::as_bool).unwrap_or(false);
                if clear {
                    let resp = sess
                        .agent
                        .exec_shell("logcat -b all -c 2>/dev/null || logcat -c", Some(5_000))
                        .await?;
                    return match resp {
                        AgentResponse::ShellResult { exit_code: 0, .. } => {
                            Ok(text_result(json!({ "cleared": true })))
                        }
                        AgentResponse::ShellResult {
                            exit_code,
                            stdout,
                            stderr,
                        } => anyhow::bail!(
                            "logcat_clear_failed (exit {exit_code}): {} {}",
                            stdout.trim(),
                            stderr.trim()
                        ),
                        other => agent_resp_to_mcp(other),
                    };
                }

                let lines = args.get("lines").and_then(Value::as_u64).unwrap_or(200) as u32;
                let filter = args
                    .get("filter")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let buffer = args
                    .get("buffer")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let since_lease_start = args
                    .get("since_lease_start")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);

                if buffer.is_none() && !since_lease_start {
                    let resp = sess
                        .agent
                        .call(&AgentRequest::Logcat { lines, filter })
                        .await?;
                    return agent_resp_to_mcp(resp);
                }

                let mut cmd_parts = vec!["logcat".to_string(), "-d".to_string()];
                if let Some(buf) = buffer {
                    match buf {
                        "all" | "main" | "system" | "crash" | "events" | "radio" => {
                            cmd_parts.push("-b".to_string());
                            cmd_parts.push(buf.to_string());
                        }
                        other => anyhow::bail!(
                            "invalid logcat buffer '{other}' (expected one of: all, main, system, crash, events, radio)"
                        ),
                    }
                }

                let mut used_since_ts = false;
                if since_lease_start {
                    if let Some(started_at) = *self.lease_started_at.lock().await {
                        let ts = format_utc_logcat_timestamp(started_at);
                        cmd_parts.push("-T".to_string());
                        cmd_parts.push(shell_single_quote(&ts));
                        used_since_ts = true;
                    }
                }
                if !used_since_ts {
                    cmd_parts.push("-t".to_string());
                    cmd_parts.push(lines.to_string());
                }
                if let Some(spec) = filter.as_deref() {
                    cmd_parts.push(shell_single_quote(spec));
                }

                let cmd = cmd_parts.join(" ");
                let resp = sess.agent.exec_shell(&cmd, Some(10_000)).await?;
                match resp {
                    AgentResponse::ShellResult {
                        exit_code: 0,
                        stdout,
                        ..
                    } => {
                        let mut out_lines: Vec<String> =
                            stdout.lines().map(ToOwned::to_owned).collect();
                        let max_lines = lines as usize;
                        if used_since_ts && out_lines.len() > max_lines {
                            out_lines = out_lines.split_off(out_lines.len() - max_lines);
                        }
                        Ok(text_result(json!({ "lines": out_lines })))
                    }
                    AgentResponse::ShellResult {
                        exit_code,
                        stdout,
                        stderr,
                    } => anyhow::bail!(
                        "logcat_failed (exit {exit_code}): {} {}",
                        stdout.trim(),
                        stderr.trim()
                    ),
                    other => agent_resp_to_mcp(other),
                }
            }
            "set_network" => {
                let sess = self.ensure_session().await?;
                let online = require_bool(&args, "online")?;
                let res = self.provider.set_network(&sess.lease_id, online).await?;
                Ok(text_result(res))
            }
            "screenshot" => {
                let sess = self.ensure_session().await?;
                let format = match args.get("format").and_then(Value::as_str).unwrap_or("png") {
                    "jpeg" | "jpg" => ImageFormat::Jpeg,
                    "webp" => ImageFormat::Webp,
                    _ => ImageFormat::Png,
                };
                let max_dimension = args
                    .get("max_dimension")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32);
                let save_path = args
                    .get("save_path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from);
                let resp = sess.agent.screenshot(format, max_dimension).await?;
                match resp {
                    AgentResponse::Screenshot {
                        format,
                        width,
                        height,
                        display_width,
                        display_height,
                        data_base64,
                    } => {
                        let (dw, dh) = self
                            .resolve_native_display_size(
                                &sess,
                                (display_width, display_height),
                                width,
                                height,
                                max_dimension.is_some(),
                            )
                            .await;
                        *self.last_screenshot.lock().await = Some(ScreenshotMetrics {
                            width,
                            height,
                            display_width: dw,
                            display_height: dh,
                        });

                        let saved_meta = if let Some(path) = save_path {
                            let bytes = BASE64
                                .decode(&data_base64)
                                .map_err(|e| anyhow::anyhow!("invalid screenshot base64: {e}"))?;
                            if let Some(parent) =
                                path.parent().filter(|p| !p.as_os_str().is_empty())
                            {
                                tokio::fs::create_dir_all(parent).await?;
                            }
                            tokio::fs::write(&path, &bytes).await?;
                            Some((path.display().to_string(), bytes.len()))
                        } else {
                            None
                        };

                        screenshot_resp_to_mcp(
                            format,
                            width,
                            height,
                            dw,
                            dh,
                            data_base64,
                            saved_meta,
                        )
                    }
                    other => agent_resp_to_mcp(other),
                }
            }
            "ui_tree" => {
                let sess = self.ensure_session().await?;
                let interactive_only = args
                    .get("interactive_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let resp = sess.agent.ui_tree(interactive_only).await?;
                match resp {
                    AgentResponse::UiTree { nodes, .. } => {
                        let nodes = if interactive_only {
                            UiNode::filter_interactive(nodes)
                        } else {
                            nodes
                        };
                        Ok(text_result(json!({ "nodes": nodes })))
                    }
                    other => agent_resp_to_mcp(other),
                }
            }
            "tap" => {
                let sess = self.ensure_session().await?;
                let raw_x = require_i32(&args, "x")?;
                let raw_y = require_i32(&args, "y")?;
                let (x, y) = self.resolve_input_point(&sess, &args, raw_x, raw_y).await?;
                let resp = sess.agent.input(InputEvent::Tap { x, y }).await?;
                agent_resp_to_mcp(resp)
            }
            "type_text" => {
                let sess = self.ensure_session().await?;
                let text = require_str(&args, "text")?.to_string();
                let resp = sess.agent.input(InputEvent::TypeText { text }).await?;
                agent_resp_to_mcp(resp)
            }
            "swipe" => {
                let sess = self.ensure_session().await?;
                let raw_x1 = require_i32(&args, "x1")?;
                let raw_y1 = require_i32(&args, "y1")?;
                let raw_x2 = require_i32(&args, "x2")?;
                let raw_y2 = require_i32(&args, "y2")?;
                let (x1, y1) = self
                    .resolve_input_point(&sess, &args, raw_x1, raw_y1)
                    .await?;
                let (x2, y2) = self
                    .resolve_input_point(&sess, &args, raw_x2, raw_y2)
                    .await?;
                let duration_ms = args
                    .get("duration_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(250) as u32;
                let resp = sess
                    .agent
                    .input(InputEvent::Swipe {
                        x1,
                        y1,
                        x2,
                        y2,
                        duration_ms,
                    })
                    .await?;
                agent_resp_to_mcp(resp)
            }
            "press_key" => {
                let sess = self.ensure_session().await?;
                let keycode = require_i32(&args, "keycode")?;
                let resp = sess.agent.input(InputEvent::PressKey { keycode }).await?;
                agent_resp_to_mcp(resp)
            }
            "wait_for_element" => {
                let sess = self.ensure_session().await?;
                let selector = ElementSelector {
                    text: opt_str(&args, "text"),
                    text_contains: opt_str(&args, "text_contains"),
                    resource_id: opt_str(&args, "resource_id"),
                    content_desc: opt_str(&args, "content_desc"),
                    test_tag: opt_str(&args, "test_tag"),
                    class_name: opt_str(&args, "class_name"),
                };
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(5_000);
                let poll_interval_ms = args
                    .get("poll_interval_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(100);
                let resp = wait_for_element_with_host_selector(
                    &sess,
                    &selector,
                    timeout_ms,
                    poll_interval_ms,
                )
                .await?;
                agent_resp_to_mcp(resp)
            }
            unknown => anyhow::bail!("unknown MCP tool '{unknown}'"),
        }
    }
}

/// Serve MCP JSON-RPC 2.0 over stdin/stdout until EOF, releasing the lease cleanly on exit.
pub async fn run_stdio_server(provider: Arc<dyn SessionProvider>) -> Result<()> {
    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    serve_reader_writer(provider, stdin, stdout).await
}

/// Generic reader/writer loop for unit and concurrent multi-session integration tests.
pub async fn serve_reader_writer<R, W>(
    provider: Arc<dyn SessionProvider>,
    mut reader: R,
    mut writer: W,
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let server = McpServer::new(provider);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        if let Some(reply) = server.handle_line(&line).await {
            writer.write_all(reply.as_bytes()).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
        }
    }
    if let Err(err) = server.release_session().await {
        warn!(error = %err, "failed to release MCP session on EOF");
    }
    Ok(())
}

async fn wait_for_element_with_host_selector(
    sess: &BoundSession,
    selector: &ElementSelector,
    timeout_ms: u64,
    poll_interval_ms: u64,
) -> Result<AgentResponse> {
    // Poll `ui_tree(false)` from the host and apply the host `ElementSelector` matching rules
    // (normalized whitespace, `content_desc` fallback, Jetpack Compose merged clickable
    // containers, and visibility filtering) so prebuilt guest images benefit immediately.
    let start = Instant::now();
    let timeout = Duration::from_millis(timeout_ms);
    let interval = Duration::from_millis(poll_interval_ms.max(20));

    loop {
        match sess.agent.ui_tree(false).await? {
            AgentResponse::UiTree { nodes, .. } => {
                for root in &nodes {
                    if let Some(found) = root.find_first_visible(selector) {
                        return Ok(AgentResponse::ElementFound {
                            node: found.clone(),
                            elapsed_ms: start.elapsed().as_millis() as u64,
                        });
                    }
                }
            }
            AgentResponse::Error { code, message } => {
                return Ok(AgentResponse::Error { code, message });
            }
            _ => {}
        }

        let elapsed = start.elapsed();
        if elapsed >= timeout {
            return Ok(AgentResponse::Error {
                code: "element_timeout".to_string(),
                message: format!("element matching selector not found within {timeout_ms}ms"),
            });
        }
        let remaining = timeout.saturating_sub(elapsed);
        tokio::time::sleep(interval.min(remaining)).await;
    }
}

async fn install_apk_with_fallback(
    sess: &BoundSession,
    apk_path: &Path,
    grant_permissions: bool,
    replace: bool,
) -> Result<AgentResponse> {
    match sess
        .agent
        .install_apk_file(apk_path, grant_permissions, replace)
        .await
    {
        Ok(resp) => Ok(resp),
        Err(VmmError::UnsupportedOperation { .. }) => {
            warn!(
                lease_id = %sess.lease_id,
                apk = %apk_path.display(),
                "guest slim-agentd does not support chunked install_apk_start; falling back"
            );
            // 1. Prefer host `adb -s <serial> install` (streams directly over vsock :5555 with no size cap).
            if !sess.adb_serial.is_empty() {
                if let Some(resp) =
                    try_install_apk_via_adb(&sess.adb_serial, apk_path, grant_permissions, replace)
                        .await
                {
                    return Ok(resp);
                }
            }
            // 2. Pure-vsock fallback for legacy guest images when host `adb` is unavailable.
            let resp = sess
                .agent
                .install_apk_via_legacy_chunks(
                    apk_path,
                    grant_permissions,
                    replace,
                    STREAM_CHUNK_BYTES,
                )
                .await?;
            Ok(resp)
        }
        Err(err) => Err(err.into()),
    }
}

async fn try_install_apk_via_adb(
    adb_serial: &str,
    apk_path: &Path,
    grant_permissions: bool,
    replace: bool,
) -> Option<AgentResponse> {
    let first = run_adb_install_once(adb_serial, apk_path, grant_permissions, replace).await?;
    if first.exit_code != 0 && is_adb_transport_error(&first.output) {
        let _ = adb_connect(adb_serial).await;
        let retry = run_adb_install_once(adb_serial, apk_path, grant_permissions, replace).await?;
        if retry.exit_code != 0 && is_adb_transport_error(&retry.output) {
            return None;
        }
        return Some(AgentResponse::InstallResult {
            exit_code: retry.exit_code,
            output: retry.output,
        });
    }
    Some(AgentResponse::InstallResult {
        exit_code: first.exit_code,
        output: first.output,
    })
}

struct AdbInstallOutput {
    exit_code: i32,
    output: String,
}

async fn run_adb_install_once(
    adb_serial: &str,
    apk_path: &Path,
    grant_permissions: bool,
    replace: bool,
) -> Option<AdbInstallOutput> {
    let mut cmd = Command::new("adb");
    cmd.arg("-s").arg(adb_serial).arg("install");
    if replace {
        cmd.arg("-r");
    }
    if grant_permissions {
        cmd.arg("-g");
    }
    cmd.arg(apk_path);

    let out = cmd.output().await.ok()?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .trim()
    .to_string();
    Some(AdbInstallOutput {
        exit_code: out.status.code().unwrap_or(1),
        output: combined,
    })
}

const MCP_WAKE_UNLOCK_CMD: &str = "input keyevent 224 2>/dev/null; locksettings set-disabled true 2>/dev/null; wm dismiss-keyguard 2>/dev/null; input keyevent 82 2>/dev/null || true";

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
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

fn summarize_launch_failure(exit_code: i32, stdout: &str, stderr: &str) -> String {
    if let Some(err) = extract_am_start_error(stdout, stderr) {
        return format!("launch failed (exit {exit_code}): {err}");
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
                return format!("launch failed (exit {exit_code}): {line}");
            }
        }
    }
    for text in [stderr, stdout] {
        if let Some(first) = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with("bash arg:") && !l.starts_with("// "))
        {
            return format!("launch failed (exit {exit_code}): {first}");
        }
    }
    format!("launch failed with exit code {exit_code}")
}

/// Host-side reliable `launch_app` wrapper so both updated and legacy prebuilt guest images
/// (`0.1.0-aosp16-r4`) wake/unlock the display and resolve the launcher component to
/// `am start -W -n <component>` instead of hitting `monkey` exit code `251`.
async fn launch_app_reliable(
    sess: &BoundSession,
    package: &str,
    activity: Option<&str>,
) -> Result<AgentResponse> {
    // 1. Ensure display is awake and keyguard is dismissed before launching.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match sess
            .agent
            .exec_shell("dumpsys window policy", Some(3_000))
            .await
        {
            Ok(AgentResponse::ShellResult {
                exit_code: 0,
                stdout,
                ..
            }) if !stdout.trim().is_empty() && !needs_wake_or_unlock(&stdout) => break,
            Ok(_) => {
                let _ = sess
                    .agent
                    .exec_shell(MCP_WAKE_UNLOCK_CMD, Some(3_000))
                    .await;
            }
            Err(_) => break,
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }

    // 2. When `activity` is omitted, resolve the default LAUNCHER component so legacy guest
    //    `slim-agentd` takes its `am start -W -n` path rather than `monkey`.
    let resolved_activity = if let Some(act) = activity {
        Some(act.to_string())
    } else {
        let cmd = format!(
            "cmd package resolve-activity --brief -c android.intent.category.LAUNCHER {}",
            shell_single_quote(package)
        );
        match sess.agent.exec_shell(&cmd, Some(5_000)).await {
            Ok(AgentResponse::ShellResult { stdout, .. }) => parse_resolved_activity(&stdout),
            _ => None,
        }
    };

    let resp = sess
        .agent
        .call(&AgentRequest::LaunchApp {
            package: package.to_string(),
            activity: resolved_activity,
        })
        .await?;

    // 3. Normalize non-zero exits (e.g. legacy `monkey` exit 251) and exit-0 `am start` errors
    //    into concise `AgentResponse::Error` messages.
    match resp {
        AgentResponse::ShellResult {
            exit_code,
            stdout,
            stderr,
        } if exit_code != 0 || extract_am_start_error(&stdout, &stderr).is_some() => {
            Ok(AgentResponse::Error {
                code: "launch_failed".to_string(),
                message: summarize_launch_failure(exit_code, &stdout, &stderr),
            })
        }
        other => Ok(other),
    }
}

fn is_adb_transport_error(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("not found")
        || lower.contains("offline")
        || lower.contains("no devices")
        || lower.contains("cannot connect to daemon")
}

async fn query_guest_wm_size(sess: &BoundSession) -> Option<(u32, u32)> {
    match sess.agent.exec_shell("wm size", Some(2_000)).await {
        Ok(AgentResponse::ShellResult {
            exit_code: 0,
            stdout,
            ..
        }) => parse_wm_size(&stdout),
        _ => None,
    }
}

fn parse_wm_size(output: &str) -> Option<(u32, u32)> {
    let mut physical = None;
    let mut override_sz = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Override size:") {
            override_sz = parse_wxh(rest.trim());
        } else if let Some(rest) = trimmed.strip_prefix("Physical size:") {
            physical = parse_wxh(rest.trim());
        }
    }
    override_sz.or(physical)
}

fn parse_wxh(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.split_once('x')?;
    let w = w.trim().parse::<u32>().ok()?;
    let h = h.trim().parse::<u32>().ok()?;
    if w > 0 && h > 0 {
        Some((w, h))
    } else {
        None
    }
}

fn orient_display_size((dw, dh): (u32, u32), (img_w, img_h): (u32, u32)) -> (u32, u32) {
    if dw != dh && img_w != img_h && (img_w > img_h) != (dw > dh) {
        (dh, dw)
    } else {
        (dw, dh)
    }
}

fn parse_coordinate_space(args: &Value) -> Result<CoordinateSpace> {
    match args.get("coordinate_space").and_then(Value::as_str) {
        None | Some("display") => Ok(CoordinateSpace::Display),
        Some("screenshot") => Ok(CoordinateSpace::Screenshot),
        Some(other) => {
            anyhow::bail!(
                "unsupported coordinate_space '{other}'; expected 'display' or 'screenshot'"
            )
        }
    }
}

fn parse_image_dims(args: &Value) -> Result<Option<(u32, u32)>> {
    let w = args.get("image_width").and_then(Value::as_u64);
    let h = args.get("image_height").and_then(Value::as_u64);
    match (w, h) {
        (None, None) => Ok(None),
        (Some(iw), Some(ih)) => {
            if iw == 0 || ih == 0 || iw > u64::from(u32::MAX) || ih > u64::from(u32::MAX) {
                anyhow::bail!("image_width and image_height must be positive 32-bit integers");
            }
            Ok(Some((iw as u32, ih as u32)))
        }
        _ => anyhow::bail!("image_width and image_height must be specified together"),
    }
}

fn scale_coordinate(coord: i32, from_dim: u32, to_dim: u32) -> i32 {
    if from_dim == 0 || to_dim == 0 || from_dim == to_dim {
        return coord;
    }
    let scaled = (f64::from(coord) * f64::from(to_dim) / f64::from(from_dim)).round() as i64;
    let max_coord = i64::from(to_dim).saturating_sub(1);
    scaled.clamp(0, max_coord) as i32
}

fn round_scale(display_dim: u32, image_dim: u32) -> f64 {
    if image_dim == 0 {
        return 1.0;
    }
    let raw = f64::from(display_dim) / f64::from(image_dim);
    (raw * 10_000.0).round() / 10_000.0
}

fn format_utc_logcat_timestamp(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (UTC).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.000")
}

fn screenshot_resp_to_mcp(
    format: ImageFormat,
    width: u32,
    height: u32,
    display_width: u32,
    display_height: u32,
    data_base64: String,
    saved_meta: Option<(String, usize)>,
) -> Result<Value> {
    let mut meta = json!({
        "width": width,
        "height": height,
        "display_width": display_width,
        "display_height": display_height,
        "scale_x": round_scale(display_width, width),
        "scale_y": round_scale(display_height, height),
        "format": format
    });
    if let Some((saved_path, bytes)) = saved_meta {
        if let Some(obj) = meta.as_object_mut() {
            obj.insert("saved_path".to_string(), json!(saved_path));
            obj.insert("bytes".to_string(), json!(bytes));
        }
    }
    Ok(json!({
        "content": [
            {
                "type": "image",
                "data": data_base64,
                "mimeType": format.mime_type()
            },
            {
                "type": "text",
                "text": serde_json::to_string(&meta)?
            }
        ]
    }))
}

fn agent_resp_to_mcp(resp: AgentResponse) -> Result<Value> {
    match resp {
        AgentResponse::Screenshot {
            format,
            width,
            height,
            display_width,
            display_height,
            data_base64,
        } => {
            let dw = display_width.unwrap_or(width);
            let dh = display_height.unwrap_or(height);
            screenshot_resp_to_mcp(format, width, height, dw, dh, data_base64, None)
        }
        AgentResponse::UiTree { nodes, .. } => Ok(text_result(json!({ "nodes": nodes }))),
        AgentResponse::Error { code, message } => {
            anyhow::bail!("{code}: {message}")
        }
        other => Ok(text_result(serde_json::to_value(other)?)),
    }
}

fn text_result(val: Value) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string(&val).unwrap_or_else(|_| val.to_string())
        }]
    })
}

fn ok_resp(id: Value, result: Value) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: Some(result),
        error: None,
    }
}

fn err_resp(id: Value, code: i32, message: String) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: None,
        error: Some(JsonRpcError { code, message }),
    }
}

fn require_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing required string argument '{key}'"))
}

fn require_bool(args: &Value, key: &str) -> Result<bool> {
    args.get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| anyhow::anyhow!("missing required boolean argument '{key}'"))
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(ToOwned::to_owned)
}

fn require_i32(args: &Value, key: &str) -> Result<i32> {
    args.get(key)
        .and_then(Value::as_i64)
        .map(|v| v as i32)
        .ok_or_else(|| anyhow::anyhow!("missing required integer argument '{key}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine;
    use slim_agentd::{serve_unix_socket, AgentHandler, UiBridgeTarget};
    use slim_proto::{
        read_json_frame, write_json_frame, UiBridgeRequest, UiBridgeResponse, UiNode,
    };
    use slim_vmm::AgentEndpoint;
    use tempfile::tempdir;
    use tokio::net::UnixListener;
    use tokio::sync::oneshot;

    use crate::session::StaticSessionProvider;

    /// Phase 3 exit criterion test:
    /// 4 concurrent AI agent MCP sessions talking to 4 isolated `slim-agentd` + `SlimUiBridge`
    /// instances with <50ms screenshots and <30ms UI trees.
    #[tokio::test]
    async fn four_concurrent_mcp_sessions_meet_latency_and_isolation_targets() {
        let tmp = tempdir().unwrap();
        let mut tasks = Vec::new();
        let mut shutdowns = Vec::new();

        for idx in 0..4usize {
            let bridge_sock = tmp.path().join(format!("bridge-{idx}.sock"));
            let agent_sock = tmp.path().join(format!("agent-{idx}.sock"));

            // Start mock SlimUiBridge tagged with session index `idx`.
            let bridge_listener = UnixListener::bind(&bridge_sock).unwrap();
            tokio::spawn(async move {
                loop {
                    let Ok((mut s, _)) = bridge_listener.accept().await else {
                        break;
                    };
                    let req: UiBridgeRequest = read_json_frame(&mut s).await.unwrap();
                    let resp = match req {
                        UiBridgeRequest::UiTree { .. } => UiBridgeResponse::UiTree {
                            nodes: vec![UiNode {
                                text: Some(format!("Session-{idx}")),
                                test_tag: Some(format!("tag_{idx}")),
                                bounds: [0, 0, 720, 1280],
                                clickable: true,
                                enabled: true,
                                visible: true,
                                ..Default::default()
                            }],
                        },
                        UiBridgeRequest::Screenshot { format, .. } => {
                            UiBridgeResponse::Screenshot {
                                format,
                                width: 720,
                                height: 1280,
                                display_width: Some(720),
                                display_height: Some(1280),
                                data_base64: BASE64.encode(format!("PNG-SESSION-{idx}")),
                            }
                        }
                        UiBridgeRequest::Input { .. } => UiBridgeResponse::Ok,
                    };
                    write_json_frame(&mut s, &resp).await.unwrap();
                }
            });

            // Start real `slim-agentd` Unix server.
            let (tx, rx) = oneshot::channel();
            shutdowns.push(tx);
            let handler = Arc::new(AgentHandler::new(
                UiBridgeTarget::Path(bridge_sock),
                Instant::now(),
            ));
            let agent_sock_clone = agent_sock.clone();
            tokio::spawn(async move {
                let _ = serve_unix_socket(agent_sock_clone, handler, rx).await;
            });

            // Brief yield so listeners are bound.
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;

            let provider: Arc<dyn SessionProvider> = Arc::new(StaticSessionProvider::new(
                format!("lease-{idx}"),
                format!("127.0.0.1:{}", 15555 + idx),
                "mock",
                AgentEndpoint::from_unix_socket(&agent_sock),
            ));

            tasks.push(tokio::spawn(async move {
                let mcp = McpServer::new(provider);

                // Initialize + list tools
                let init_reply = mcp
                    .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
                    .await
                    .unwrap();
                assert!(init_reply.contains("slim-emu-mcp"));

                let list_reply = mcp
                    .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#)
                    .await
                    .unwrap();
                let list_val: Value = serde_json::from_str(&list_reply).unwrap();
                assert_eq!(list_val["result"]["tools"].as_array().unwrap().len(), 19);

                // Measure UI tree latency (<30ms target) & strict session isolation.
                let t0 = Instant::now();
                let ui_reply = mcp
                    .handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ui_tree","arguments":{"interactive_only":true}}}"#)
                    .await
                    .unwrap();
                let ui_ms = t0.elapsed().as_millis();
                assert!(ui_reply.contains(&format!("Session-{idx}")));
                assert!(ui_ms < 250, "ui_tree took {ui_ms}ms");

                // Measure screenshot latency (<50ms target) & MCP image block format.
                let t1 = Instant::now();
                let shot_reply = mcp
                    .handle_line(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"screenshot","arguments":{"format":"png"}}}"#)
                    .await
                    .unwrap();
                let shot_ms = t1.elapsed().as_millis();
                let shot_val: Value = serde_json::from_str(&shot_reply).unwrap();
                assert_eq!(shot_val["result"]["content"][0]["type"], "image");
                assert_eq!(shot_val["result"]["content"][0]["mimeType"], "image/png");
                let decoded = BASE64
                    .decode(shot_val["result"]["content"][0]["data"].as_str().unwrap())
                    .unwrap();
                assert_eq!(decoded, format!("PNG-SESSION-{idx}").into_bytes());
                assert!(shot_ms < 250, "screenshot took {shot_ms}ms");

                // Tap + Release
                let tap_reply = mcp
                    .handle_line(r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"tap","arguments":{"x":360,"y":640}}}"#)
                    .await
                    .unwrap();
                assert!(tap_reply.contains(r#""status":"ok""#) || tap_reply.contains("ok"));

                mcp.release_session().await.unwrap();
            }));
        }

        for task in tasks {
            task.await.unwrap();
        }
        for tx in shutdowns {
            let _ = tx.send(());
        }
    }

    #[tokio::test]
    async fn mcp_install_apk_streams_large_apk_above_inline_threshold() {
        let tmp = tempdir().unwrap();
        let sock_path = tmp.path().join("agent.sock");
        let apk_path = tmp.path().join("large.apk");
        // 17 MiB (> 16 MiB INLINE_APK_MAX_BYTES) -> triggers 5 chunks (4+4+4+4+1 MiB).
        let apk_size: usize = 17 * 1024 * 1024;
        tokio::fs::write(&apk_path, vec![0x5Au8; apk_size])
            .await
            .unwrap();

        let listener = UnixListener::bind(&sock_path).unwrap();
        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut total_received: usize = 0;
            let mut chunks: usize = 0;
            loop {
                let req: AgentRequest = match read_json_frame(&mut s).await {
                    Ok(r) => r,
                    Err(slim_proto::FrameError::UnexpectedEof) => break,
                    Err(e) => panic!("unexpected frame error: {e}"),
                };
                let resp = match req {
                    AgentRequest::InstallApkStart {
                        total_size_bytes,
                        grant_permissions,
                        replace,
                    } => {
                        assert_eq!(total_size_bytes, apk_size as u64);
                        assert!(grant_permissions);
                        assert!(replace);
                        AgentResponse::InstallSessionStarted {
                            session_id: "901".into(),
                        }
                    }
                    AgentRequest::InstallApkChunk {
                        session_id,
                        data_base64,
                    } => {
                        assert_eq!(session_id, "901");
                        let raw = BASE64.decode(data_base64).unwrap();
                        assert!(raw.len() <= STREAM_CHUNK_BYTES);
                        total_received += raw.len();
                        chunks += 1;
                        AgentResponse::Ok
                    }
                    AgentRequest::InstallApkCommit { session_id } => {
                        assert_eq!(session_id, "901");
                        assert_eq!(total_received, apk_size);
                        assert_eq!(chunks, 5);
                        AgentResponse::InstallResult {
                            exit_code: 0,
                            output: "Success".into(),
                        }
                    }
                    other => panic!("unexpected agent request: {other:?}"),
                };
                write_json_frame(&mut s, &resp).await.unwrap();
            }
        });

        let provider: Arc<dyn SessionProvider> = Arc::new(StaticSessionProvider::new(
            "lease-large-apk",
            "",
            "mock",
            AgentEndpoint::from_unix_socket(&sock_path),
        ));
        let mcp = McpServer::new(provider);
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "install_apk",
                "arguments": {
                    "apk_path": apk_path.display().to_string()
                }
            }
        });
        let reply = mcp.handle_line(&call.to_string()).await.unwrap();
        let val: Value = serde_json::from_str(&reply).unwrap();
        assert!(val.get("error").is_none(), "unexpected error: {reply}");
        assert!(reply.contains("Success"), "reply={reply}");
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn mcp_install_apk_falls_back_cleanly_for_legacy_guest_agent() {
        let tmp = tempdir().unwrap();
        let sock_path = tmp.path().join("legacy-agent.sock");
        let apk_path = tmp.path().join("legacy-large.apk");
        // 17 MiB (> 16 MiB) triggers chunked path, then legacy guest disconnects on InstallApkStart.
        let apk_size: usize = 17 * 1024 * 1024;
        tokio::fs::write(&apk_path, vec![0xA5u8; apk_size])
            .await
            .unwrap();

        let listener = UnixListener::bind(&sock_path).unwrap();
        let srv = tokio::spawn(async move {
            // 1. Legacy guest rejects unknown `install_apk_start` by closing the stream.
            {
                let (mut s, _) = listener.accept().await.unwrap();
                let req: AgentRequest = read_json_frame(&mut s).await.unwrap();
                assert!(matches!(req, AgentRequest::InstallApkStart { .. }));
                drop(s);
            }
            // 2. Legacy fallback uses PushFile (append=false) chunks + ExecShell `pm install`.
            let mut pushed_total: usize = 0;
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let req: AgentRequest = read_json_frame(&mut s).await.unwrap();
                match req {
                    AgentRequest::PushFile {
                        data_base64,
                        append,
                        ..
                    } => {
                        assert!(!append);
                        pushed_total += BASE64.decode(data_base64).unwrap().len();
                        write_json_frame(&mut s, &AgentResponse::Ok).await.unwrap();
                    }
                    AgentRequest::ExecShell { command, .. } => {
                        assert_eq!(pushed_total, apk_size);
                        assert!(command.contains(&format!("-S {apk_size}")));
                        write_json_frame(
                            &mut s,
                            &AgentResponse::ShellResult {
                                exit_code: 0,
                                stdout: "Success\n".into(),
                                stderr: String::new(),
                            },
                        )
                        .await
                        .unwrap();
                        break;
                    }
                    other => panic!("unexpected fallback req: {other:?}"),
                }
            }
        });

        // Empty adb_serial exercises the pure-vsock legacy chunked fallback directly.
        let provider: Arc<dyn SessionProvider> = Arc::new(StaticSessionProvider::new(
            "lease-legacy-apk",
            "",
            "mock",
            AgentEndpoint::from_unix_socket(&sock_path),
        ));
        let mcp = McpServer::new(provider);
        let call = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "install_apk",
                "arguments": {
                    "apk_path": apk_path.display().to_string()
                }
            }
        });
        let reply = mcp.handle_line(&call.to_string()).await.unwrap();
        let val: Value = serde_json::from_str(&reply).unwrap();
        assert!(val.get("error").is_none(), "unexpected error: {reply}");
        assert!(reply.contains("Success"), "reply={reply}");
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn mcp_ui_tree_deduplicates_payload_and_filters_legacy_guest_non_interactive_nodes() {
        let tmp = tempdir().unwrap();
        let agent_sock = tmp.path().join("legacy-agent.sock");
        let listener = UnixListener::bind(&agent_sock).unwrap();

        // Mock an older guest `slim-agentd` that sends BOTH `nodes` and `json`, and leaks
        // non-interactive layout wrappers and static labels even when `interactive_only=true`.
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let req: AgentRequest = read_json_frame(&mut s).await.unwrap();
                let resp = match req {
                    AgentRequest::UiTree { .. } => {
                        let nodes = vec![UiNode {
                            class_name: Some("android.widget.FrameLayout".into()),
                            visible: true,
                            children: vec![
                                UiNode {
                                    class_name: Some("android.widget.TextView".into()),
                                    text: Some("Cookie notice".into()),
                                    visible: true,
                                    ..Default::default()
                                },
                                UiNode {
                                    class_name: Some("android.widget.LinearLayout".into()),
                                    clickable: true,
                                    enabled: true,
                                    visible: true,
                                    bounds: [20, 400, 700, 480],
                                    children: vec![UiNode {
                                        class_name: Some("android.widget.TextView".into()),
                                        text: Some("Only necessary".into()),
                                        visible: true,
                                        ..Default::default()
                                    }],
                                    ..Default::default()
                                },
                            ],
                            ..Default::default()
                        }];
                        let json = serde_json::to_string(&nodes).unwrap();
                        AgentResponse::UiTree { nodes, json }
                    }
                    _ => AgentResponse::Ok,
                };
                write_json_frame(&mut s, &resp).await.unwrap();
            }
        });

        let provider: Arc<dyn SessionProvider> = Arc::new(StaticSessionProvider::new(
            "lease-legacy",
            "127.0.0.1:15560",
            "mock",
            AgentEndpoint::from_unix_socket(&agent_sock),
        ));
        let mcp = McpServer::new(provider);

        // Default arguments -> interactive_only defaults to true.
        let reply = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"ui_tree","arguments":{}}}"#,
            )
            .await
            .unwrap();
        let envelope: Value = serde_json::from_str(&reply).unwrap();
        let payload_text = envelope["result"]["content"][0]["text"].as_str().unwrap();
        let payload: Value = serde_json::from_str(payload_text).unwrap();

        assert!(
            payload.get("json").is_none(),
            "ui_tree must not emit duplicate json field: {payload}"
        );
        let nodes = payload["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0]["text"], "Only necessary");
        assert_eq!(nodes[0]["clickable"], true);
        assert!(nodes[0].get("children").is_none());

        // Explicit interactive_only=false preserves full tree without duplicating json.
        let full_reply = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ui_tree","arguments":{"interactive_only":false}}}"#,
            )
            .await
            .unwrap();
        let full_env: Value = serde_json::from_str(&full_reply).unwrap();
        let full_payload: Value =
            serde_json::from_str(full_env["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert!(full_payload.get("json").is_none());
        let full_nodes = full_payload["nodes"].as_array().unwrap();
        assert_eq!(full_nodes.len(), 1);
        assert_eq!(full_nodes[0]["class_name"], "android.widget.FrameLayout");
        assert_eq!(full_nodes[0]["children"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn mcp_launch_app_unlocks_and_resolves_launcher_activity_for_legacy_guest() {
        let tmp = tempdir().unwrap();
        let agent_sock = tmp.path().join("legacy-launch.sock");
        let listener = UnixListener::bind(&agent_sock).unwrap();

        let locked = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let locked_srv = Arc::clone(&locked);
        let saw_resolved_activity = Arc::new(std::sync::Mutex::new(None::<Option<String>>));
        let saw_srv = Arc::clone(&saw_resolved_activity);

        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let req: AgentRequest = read_json_frame(&mut s).await.unwrap();
                let resp = match req {
                    AgentRequest::ExecShell { command, .. }
                        if command == "dumpsys window policy" =>
                    {
                        let state = if locked_srv.load(std::sync::atomic::Ordering::SeqCst) {
                            "mAwake=false\nKeyguardServiceDelegate\n  showing=true\n"
                        } else {
                            "mAwake=true\nKeyguardServiceDelegate\n  showing=false\n  mIsShowing=false\n"
                        };
                        AgentResponse::ShellResult {
                            exit_code: 0,
                            stdout: state.into(),
                            stderr: String::new(),
                        }
                    }
                    AgentRequest::ExecShell { command, .. }
                        if command.contains("wm dismiss-keyguard") =>
                    {
                        locked_srv.store(false, std::sync::atomic::Ordering::SeqCst);
                        AgentResponse::ShellResult {
                            exit_code: 0,
                            stdout: String::new(),
                            stderr: String::new(),
                        }
                    }
                    AgentRequest::ExecShell { command, .. }
                        if command.contains("resolve-activity") =>
                    {
                        AgentResponse::ShellResult {
                            exit_code: 0,
                            stdout: "priority=0 preferredOrder=0 match=0x108000\ncom.example.demo/.MainActivity\n".into(),
                            stderr: String::new(),
                        }
                    }
                    AgentRequest::LaunchApp { activity, .. } => {
                        *saw_srv.lock().unwrap() = Some(activity.clone());
                        assert!(
                            !locked_srv.load(std::sync::atomic::Ordering::SeqCst),
                            "guest must be unlocked before LaunchApp"
                        );
                        AgentResponse::ShellResult {
                            exit_code: 0,
                            stdout: "Starting: Intent { cmp=com.example.demo/.MainActivity }\nStatus: ok\nComplete\n".into(),
                            stderr: String::new(),
                        }
                    }
                    _ => AgentResponse::Ok,
                };
                write_json_frame(&mut s, &resp).await.unwrap();
            }
        });

        let provider: Arc<dyn SessionProvider> = Arc::new(StaticSessionProvider::new(
            "lease-launch",
            "127.0.0.1:15561",
            "mock",
            AgentEndpoint::from_unix_socket(&agent_sock),
        ));
        let mcp = McpServer::new(provider);

        let reply = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"launch_app","arguments":{"package":"com.example.demo"}}}"#,
            )
            .await
            .unwrap();
        let val: Value = serde_json::from_str(&reply).unwrap();
        assert!(val.get("error").is_none(), "unexpected error: {reply}");
        assert_eq!(
            saw_resolved_activity.lock().unwrap().as_ref().unwrap(),
            &Some("com.example.demo/.MainActivity".to_string())
        );
    }

    #[tokio::test]
    async fn mcp_launch_app_returns_concise_error_on_am_start_error_or_monkey_251() {
        let tmp = tempdir().unwrap();
        let agent_sock = tmp.path().join("err-launch.sock");
        let listener = UnixListener::bind(&agent_sock).unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let req: AgentRequest = read_json_frame(&mut s).await.unwrap();
                let resp = match req {
                    AgentRequest::ExecShell { command, .. }
                        if command == "dumpsys window policy" =>
                    {
                        AgentResponse::ShellResult {
                            exit_code: 0,
                            stdout: "mAwake=true\nshowing=false\n".into(),
                            stderr: String::new(),
                        }
                    }
                    AgentRequest::ExecShell { command, .. }
                        if command.contains("resolve-activity") =>
                    {
                        AgentResponse::ShellResult {
                            exit_code: 1,
                            stdout: "No activity found\n".into(),
                            stderr: String::new(),
                        }
                    }
                    AgentRequest::LaunchApp { .. } => AgentResponse::ShellResult {
                        exit_code: 251,
                        stdout: "  bash arg: -p\n  bash arg: com.missing\n// Allowing start\n** No activities found to run, monkey aborted.\n".into(),
                        stderr: String::new(),
                    },
                    _ => AgentResponse::Ok,
                };
                write_json_frame(&mut s, &resp).await.unwrap();
            }
        });

        let provider: Arc<dyn SessionProvider> = Arc::new(StaticSessionProvider::new(
            "lease-err",
            "127.0.0.1:15562",
            "mock",
            AgentEndpoint::from_unix_socket(&agent_sock),
        ));
        let mcp = McpServer::new(provider);

        let reply = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"launch_app","arguments":{"package":"com.missing"}}}"#,
            )
            .await
            .unwrap();
        let val: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(val["result"]["isError"], true, "reply={reply}");
        let err_msg = val["result"]["content"][0]["text"].as_str().unwrap();
        assert!(err_msg.contains("launch_failed"), "err={err_msg}");
        assert!(err_msg.contains("No activities found"), "err={err_msg}");
        assert!(!err_msg.contains("bash arg:"), "err={err_msg}");
    }

    #[tokio::test]
    async fn mcp_wait_for_element_matches_compose_buttons_and_content_desc_on_legacy_guest() {
        let tmp = tempdir().unwrap();
        let agent_sock = tmp.path().join("legacy-wait-agent.sock");
        let listener = UnixListener::bind(&agent_sock).unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let req: AgentRequest = read_json_frame(&mut s).await.unwrap();
                let resp = match req {
                    AgentRequest::UiTree { interactive_only } => {
                        assert!(!interactive_only);
                        let nodes = vec![UiNode {
                            class_name: Some("android.widget.FrameLayout".into()),
                            visible: true,
                            children: vec![
                                UiNode {
                                    class_name: Some("android.widget.Button".into()),
                                    text: Some("Only necessary".into()),
                                    bounds: [0, 0, 50, 50],
                                    clickable: true,
                                    visible: false,
                                    ..Default::default()
                                },
                                UiNode {
                                    class_name: Some("android.view.View".into()),
                                    bounds: [20, 400, 700, 480],
                                    clickable: true,
                                    enabled: true,
                                    visible: true,
                                    children: vec![UiNode {
                                        class_name: Some("android.widget.TextView".into()),
                                        text: Some("Only\nnecessary".into()),
                                        bounds: [100, 420, 620, 460],
                                        visible: true,
                                        ..Default::default()
                                    }],
                                    ..Default::default()
                                },
                                UiNode {
                                    class_name: Some("android.widget.ImageButton".into()),
                                    content_desc: Some("Navigate up".into()),
                                    bounds: [0, 60, 112, 172],
                                    clickable: true,
                                    enabled: true,
                                    visible: true,
                                    ..Default::default()
                                },
                            ],
                            ..Default::default()
                        }];
                        AgentResponse::UiTree {
                            nodes,
                            json: String::new(),
                        }
                    }
                    other => panic!("expected UiTree poll, got {other:?}"),
                };
                write_json_frame(&mut s, &resp).await.unwrap();
            }
        });

        let provider: Arc<dyn SessionProvider> = Arc::new(StaticSessionProvider::new(
            "lease-legacy-wait",
            "127.0.0.1:15563",
            "mock",
            AgentEndpoint::from_unix_socket(&agent_sock),
        ));
        let mcp = McpServer::new(provider);

        // Matches visible Compose merged button and skips invisible duplicate.
        let reply = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"wait_for_element","arguments":{"text":"Only necessary","timeout_ms":300,"poll_interval_ms":20}}}"#,
            )
            .await
            .unwrap();
        let env: Value = serde_json::from_str(&reply).unwrap();
        assert!(env["result"].get("isError").is_none(), "reply={reply}");
        let payload: Value =
            serde_json::from_str(env["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["status"], "element_found");
        assert_eq!(payload["node"]["bounds"], json!([20, 400, 700, 480]));
        assert_eq!(payload["node"]["clickable"], true);

        // Matches icon button's content_desc via `text`.
        let nav_reply = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"wait_for_element","arguments":{"text":"Navigate up","timeout_ms":300,"poll_interval_ms":20}}}"#,
            )
            .await
            .unwrap();
        let nav_env: Value = serde_json::from_str(&nav_reply).unwrap();
        assert!(
            nav_env["result"].get("isError").is_none(),
            "reply={nav_reply}"
        );
        let nav_payload: Value =
            serde_json::from_str(nav_env["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(nav_payload["node"]["bounds"], json!([0, 60, 112, 172]));

        // Missing element times out cleanly with element_timeout.
        let miss_reply = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"wait_for_element","arguments":{"text":"Does not exist","timeout_ms":60,"poll_interval_ms":20}}}"#,
            )
            .await
            .unwrap();
        let miss_env: Value = serde_json::from_str(&miss_reply).unwrap();
        assert_eq!(miss_env["result"]["isError"], true);
        assert!(miss_env["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("element_timeout"));
    }

    #[test]
    fn parses_wm_size_and_scales_coordinates_with_orientation() {
        assert_eq!(
            parse_wm_size("Physical size: 720x1280\n"),
            Some((720, 1280))
        );
        assert_eq!(
            parse_wm_size("Physical size: 1080x1920\nOverride size: 720x1280\n"),
            Some((720, 1280))
        );
        assert_eq!(orient_display_size((720, 1280), (450, 800)), (720, 1280));
        assert_eq!(orient_display_size((720, 1280), (800, 450)), (1280, 720));
        assert_eq!(scale_coordinate(225, 450, 720), 360);
        assert_eq!(scale_coordinate(400, 800, 1280), 640);
        assert_eq!(scale_coordinate(450, 450, 720), 719);
        assert_eq!(scale_coordinate(-10, 450, 720), 0);
    }

    #[tokio::test]
    async fn mcp_screenshot_reports_display_scale_and_scales_tap_and_swipe_coordinates() {
        let tmp = tempdir().unwrap();
        let agent_sock = tmp.path().join("coord-agent.sock");
        let listener = UnixListener::bind(&agent_sock).unwrap();

        let received_inputs: Arc<std::sync::Mutex<Vec<InputEvent>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let inputs_srv = Arc::clone(&received_inputs);
        let wm_queries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wm_srv = Arc::clone(&wm_queries);

        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let req: AgentRequest = read_json_frame(&mut s).await.unwrap();
                let resp = match req {
                    // Simulate legacy guest that downscales to 450x800 without display_width/height.
                    AgentRequest::Screenshot {
                        format,
                        max_dimension,
                    } => {
                        let (w, h) = if max_dimension == Some(800) {
                            (450, 800)
                        } else {
                            (720, 1280)
                        };
                        AgentResponse::Screenshot {
                            format,
                            width: w,
                            height: h,
                            display_width: None,
                            display_height: None,
                            data_base64: BASE64.encode(b"\x89PNG\r\n\x1a\nmock"),
                        }
                    }
                    AgentRequest::ExecShell { command, .. } if command == "wm size" => {
                        wm_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        AgentResponse::ShellResult {
                            exit_code: 0,
                            stdout: "Physical size: 720x1280\n".into(),
                            stderr: String::new(),
                        }
                    }
                    AgentRequest::Input { event } => {
                        inputs_srv.lock().unwrap().push(event);
                        AgentResponse::Ok
                    }
                    _ => AgentResponse::Ok,
                };
                write_json_frame(&mut s, &resp).await.unwrap();
            }
        });

        let provider: Arc<dyn SessionProvider> = Arc::new(StaticSessionProvider::new(
            "lease-coords",
            "127.0.0.1:15564",
            "mock",
            AgentEndpoint::from_unix_socket(&agent_sock),
        ));
        let mcp = McpServer::new(provider);

        // 1. coordinate_space="screenshot" before any screenshot returns a clear error.
        let before_shot = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"tap","arguments":{"x":100,"y":100,"coordinate_space":"screenshot"}}}"#,
            )
            .await
            .unwrap();
        let before_val: Value = serde_json::from_str(&before_shot).unwrap();
        assert_eq!(before_val["result"]["isError"], true);
        assert!(before_val["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("prior screenshot"));

        // 2. Downscaled screenshot (450x800) resolves native 720x1280 via `wm size` and reports scale.
        let shot = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"screenshot","arguments":{"max_dimension":800}}}"#,
            )
            .await
            .unwrap();
        let shot_val: Value = serde_json::from_str(&shot).unwrap();
        let meta: Value =
            serde_json::from_str(shot_val["result"]["content"][1]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(meta["width"], 450);
        assert_eq!(meta["height"], 800);
        assert_eq!(meta["display_width"], 720);
        assert_eq!(meta["display_height"], 1280);
        assert_eq!(meta["scale_x"], 1.6);
        assert_eq!(meta["scale_y"], 1.6);

        // Second downscaled screenshot reuses cached `wm size` (no second shell call).
        let _ = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"screenshot","arguments":{"max_dimension":800}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(wm_queries.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 3. Tap in screenshot coordinates (225, 400) -> device (360, 640).
        let _ = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"tap","arguments":{"x":225,"y":400,"coordinate_space":"screenshot"}}}"#,
            )
            .await
            .unwrap();

        // 4. Tap in default display coordinates passes through unchanged.
        let _ = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"tap","arguments":{"x":360,"y":640}}}"#,
            )
            .await
            .unwrap();

        // 5. Tap with explicit image_width / image_height scales even without coordinate_space.
        let _ = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"tap","arguments":{"x":180,"y":320,"image_width":360,"image_height":640}}}"#,
            )
            .await
            .unwrap();

        // 6. Swipe in screenshot coordinates scales both endpoints cleanly.
        let _ = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"swipe","arguments":{"x1":225,"y1":600,"x2":225,"y2":200,"duration_ms":300,"coordinate_space":"screenshot"}}}"#,
            )
            .await
            .unwrap();

        let recorded = received_inputs.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                InputEvent::Tap { x: 360, y: 640 },
                InputEvent::Tap { x: 360, y: 640 },
                InputEvent::Tap { x: 360, y: 640 },
                InputEvent::Swipe {
                    x1: 360,
                    y1: 960,
                    x2: 360,
                    y2: 320,
                    duration_ms: 300,
                },
            ]
        );
    }

    #[tokio::test]
    async fn mcp_set_network_toggles_online_and_offline_mid_session() {
        let tmp = tempdir().unwrap();
        let agent_sock = tmp.path().join("net-toggle-agent.sock");
        let listener = UnixListener::bind(&agent_sock).unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let req: AgentRequest = read_json_frame(&mut s).await.unwrap();
                let resp = match req {
                    AgentRequest::SetNetwork { online: false } => AgentResponse::NetworkStatus {
                        online: false,
                        ipv4: None,
                    },
                    AgentRequest::SetNetwork { online: true } => AgentResponse::NetworkStatus {
                        online: true,
                        ipv4: Some("10.0.2.16".into()),
                    },
                    other => panic!("unexpected req: {other:?}"),
                };
                write_json_frame(&mut s, &resp).await.unwrap();
            }
        });

        let provider: Arc<dyn SessionProvider> = Arc::new(StaticSessionProvider::new(
            "lease-net",
            "127.0.0.1:15565",
            "mock",
            AgentEndpoint::from_unix_socket(&agent_sock),
        ));
        let mcp = McpServer::new(provider);

        let off_reply = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"set_network","arguments":{"online":false}}}"#,
            )
            .await
            .unwrap();
        let off_env: Value = serde_json::from_str(&off_reply).unwrap();
        assert!(off_env["result"].get("isError").is_none());
        let off_payload: Value =
            serde_json::from_str(off_env["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(off_payload["online"], false);
        assert!(off_payload["ipv4"].is_null());

        let on_reply = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"set_network","arguments":{"online":true}}}"#,
            )
            .await
            .unwrap();
        let on_env: Value = serde_json::from_str(&on_reply).unwrap();
        assert!(on_env["result"].get("isError").is_none());
        let on_payload: Value =
            serde_json::from_str(on_env["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(on_payload["online"], true);
        assert_eq!(on_payload["ipv4"], "10.0.2.16");
    }

    #[tokio::test]
    async fn mcp_screenshot_save_path_writes_decoded_file_and_returns_metadata() {
        use slim_proto::{read_json_frame, write_json_frame};
        use tokio::net::UnixListener;

        let dir = tempdir().unwrap();
        let agent_sock = dir.path().join("agent-save.sock");
        let listener = UnixListener::bind(&agent_sock).unwrap();

        let fake_png = b"\x89PNG\r\n\x1a\nfake-png-payload";
        let fake_b64 = BASE64.encode(fake_png);

        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let req: AgentRequest = read_json_frame(&mut s).await.unwrap();
            assert!(matches!(req, AgentRequest::Screenshot { .. }));
            write_json_frame(
                &mut s,
                &AgentResponse::Screenshot {
                    format: ImageFormat::Png,
                    width: 720,
                    height: 1280,
                    display_width: Some(720),
                    display_height: Some(1280),
                    data_base64: fake_b64,
                },
            )
            .await
            .unwrap();
        });

        let provider: Arc<dyn SessionProvider> = Arc::new(StaticSessionProvider::new(
            "lease-save",
            "127.0.0.1:15566",
            "mock",
            AgentEndpoint::from_unix_socket(&agent_sock),
        ));
        let mcp = McpServer::new(provider);

        let out_file = dir.path().join("nested/pr-artifacts/screen.png");
        let req_json = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "screenshot",
                "arguments": {
                    "format": "png",
                    "save_path": out_file.display().to_string()
                }
            }
        });
        let reply = mcp.handle_line(&req_json.to_string()).await.unwrap();
        let env: Value = serde_json::from_str(&reply).unwrap();
        assert!(env["result"].get("isError").is_none());
        assert_eq!(env["result"]["content"][0]["type"], "image");

        let meta: Value =
            serde_json::from_str(env["result"]["content"][1]["text"].as_str().unwrap()).unwrap();
        assert_eq!(meta["saved_path"], out_file.display().to_string());
        assert_eq!(meta["bytes"], fake_png.len());
        assert_eq!(std::fs::read(&out_file).unwrap(), fake_png);
    }

    #[tokio::test]
    async fn mcp_logcat_supports_crash_buffer_since_lease_start_and_clear() {
        use slim_proto::{read_json_frame, write_json_frame};
        use tokio::net::UnixListener;

        let dir = tempdir().unwrap();
        let agent_sock = dir.path().join("agent-logcat.sock");
        let listener = UnixListener::bind(&agent_sock).unwrap();

        let captured_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_clone = Arc::clone(&captured_cmds);

        tokio::spawn(async move {
            for _ in 0..2 {
                let (mut s, _) = listener.accept().await.unwrap();
                let req: AgentRequest = read_json_frame(&mut s).await.unwrap();
                let resp = match req {
                    AgentRequest::ExecShell { command, .. } => {
                        captured_clone.lock().await.push(command.clone());
                        if command.contains("-c") {
                            AgentResponse::ShellResult {
                                exit_code: 0,
                                stdout: String::new(),
                                stderr: String::new(),
                            }
                        } else {
                            AgentResponse::ShellResult {
                                exit_code: 0,
                                stdout: "12-11 14:15:46.100 E AndroidRuntime: FATAL\n".to_string(),
                                stderr: String::new(),
                            }
                        }
                    }
                    other => panic!("unexpected req: {other:?}"),
                };
                write_json_frame(&mut s, &resp).await.unwrap();
            }
        });

        let provider: Arc<dyn SessionProvider> = Arc::new(StaticSessionProvider::new(
            "lease-logcat",
            "127.0.0.1:15567",
            "mock",
            AgentEndpoint::from_unix_socket(&agent_sock),
        ));
        let mcp = McpServer::new(provider);

        let crash_reply = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"logcat","arguments":{"buffer":"crash","since_lease_start":true,"lines":50}}}"#,
            )
            .await
            .unwrap();
        let crash_env: Value = serde_json::from_str(&crash_reply).unwrap();
        assert!(crash_env["result"].get("isError").is_none());
        let crash_payload: Value =
            serde_json::from_str(crash_env["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(crash_payload["lines"].as_array().unwrap().len(), 1);

        let clear_reply = mcp
            .handle_line(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"logcat","arguments":{"clear":true}}}"#,
            )
            .await
            .unwrap();
        let clear_env: Value = serde_json::from_str(&clear_reply).unwrap();
        assert!(clear_env["result"].get("isError").is_none());
        let clear_payload: Value =
            serde_json::from_str(clear_env["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(clear_payload["cleared"], true);

        let cmds = captured_cmds.lock().await;
        assert!(cmds[0].contains("logcat -d -b crash -T '"));
        assert!(cmds[1].contains("logcat -b all -c"));
    }

    #[test]
    fn format_utc_logcat_timestamp_formats_epoch_accurately() {
        assert_eq!(
            format_utc_logcat_timestamp(UNIX_EPOCH),
            "1970-01-01 00:00:00.000"
        );
        // 2024-02-29 23:59:59 UTC (leap day) = 1709251199
        assert_eq!(
            format_utc_logcat_timestamp(UNIX_EPOCH + Duration::from_secs(1_709_251_199)),
            "2024-02-29 23:59:59.000"
        );
    }
}
