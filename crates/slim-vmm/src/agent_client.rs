//! Host-side client for communicating with in-guest `slim-agentd` over `virtio-vsock:7000`
//! (or a Unix domain socket in tests/standalone setups).

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use slim_proto::{
    read_json_frame, write_json_frame, AgentRequest, AgentResponse, ElementSelector, FrameError,
    ImageFormat, InputEvent, VSOCK_PORT_AGENT,
};
use tokio::io::AsyncReadExt;
use tokio::net::UnixStream;

use crate::types::{VmHandle, VmmError};
use crate::{BoxedAsyncStream, VmmBackend};

/// Maximum raw APK size sent inline in a single `AgentRequest::InstallApk` JSON frame (16 MiB raw
/// ≈ 21.3 MiB Base64, comfortably below the 64 MiB framed RPC limit). Larger APKs automatically
/// stream in bounded chunks.
pub const INLINE_APK_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Raw byte chunk size used when streaming large APKs or files over vsock (4 MiB raw ≈ 5.33 MiB
/// Base64 per frame).
pub const STREAM_CHUNK_BYTES: usize = 4 * 1024 * 1024;

static LEGACY_UPLOAD_NONCE: AtomicU64 = AtomicU64::new(1);

/// Transport endpoint for reaching an instance's `slim-agentd`.
#[derive(Clone)]
pub enum AgentEndpoint {
    Vmm {
        backend: Arc<dyn VmmBackend>,
        handle: VmHandle,
        port: u32,
    },
    UnixSocket(PathBuf),
}

impl AgentEndpoint {
    pub fn from_vmm(backend: Arc<dyn VmmBackend>, handle: VmHandle) -> Self {
        Self::Vmm {
            backend,
            handle,
            port: VSOCK_PORT_AGENT,
        }
    }

    pub fn from_unix_socket(path: impl AsRef<Path>) -> Self {
        Self::UnixSocket(path.as_ref().to_path_buf())
    }

    async fn open_stream(&self) -> Result<BoxedAsyncStream, VmmError> {
        match self {
            Self::Vmm {
                backend,
                handle,
                port,
            } => backend.connect_vsock(handle, *port).await,
            Self::UnixSocket(path) => {
                let s = UnixStream::connect(path).await?;
                Ok(Box::new(s))
            }
        }
    }
}

/// Low-latency host RPC client for `slim-agentd`.
#[derive(Clone)]
pub struct AgentClient {
    endpoint: AgentEndpoint,
}

impl AgentClient {
    pub fn new(endpoint: AgentEndpoint) -> Self {
        Self { endpoint }
    }

    /// Execute a single framed [`AgentRequest`] against `slim-agentd`.
    pub async fn call(&self, req: &AgentRequest) -> Result<AgentResponse, VmmError> {
        let mut stream = self.endpoint.open_stream().await?;
        Self::call_on_stream(&mut stream, req).await
    }

    async fn call_on_stream(
        stream: &mut BoxedAsyncStream,
        req: &AgentRequest,
    ) -> Result<AgentResponse, VmmError> {
        write_json_frame(stream, req)
            .await
            .map_err(|e| VmmError::CommandFailed {
                action: "agent write_frame".to_string(),
                message: e.to_string(),
            })?;
        let resp: AgentResponse =
            read_json_frame(stream)
                .await
                .map_err(|e| VmmError::CommandFailed {
                    action: "agent read_frame".to_string(),
                    message: e.to_string(),
                })?;
        Ok(resp)
    }

    pub async fn ping(&self) -> Result<AgentResponse, VmmError> {
        self.call(&AgentRequest::Ping).await
    }

    pub async fn sync_clock_now(&self) -> Result<AgentResponse, VmmError> {
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as i64;
        self.call(&AgentRequest::SyncClock {
            host_utc_ns: now_ns,
        })
        .await
    }

    pub async fn exec_shell(
        &self,
        command: impl Into<String>,
        timeout_ms: Option<u64>,
    ) -> Result<AgentResponse, VmmError> {
        self.call(&AgentRequest::ExecShell {
            command: command.into(),
            timeout_ms,
        })
        .await
    }

    pub async fn screenshot(
        &self,
        format: ImageFormat,
        max_dimension: Option<u32>,
    ) -> Result<AgentResponse, VmmError> {
        self.call(&AgentRequest::Screenshot {
            format,
            max_dimension,
        })
        .await
    }

    pub async fn ui_tree(&self, interactive_only: bool) -> Result<AgentResponse, VmmError> {
        self.call(&AgentRequest::UiTree { interactive_only }).await
    }

    pub async fn input(&self, event: InputEvent) -> Result<AgentResponse, VmmError> {
        self.call(&AgentRequest::Input { event }).await
    }

    pub async fn wait_for_element(
        &self,
        selector: ElementSelector,
        timeout_ms: u64,
        poll_interval_ms: u64,
    ) -> Result<AgentResponse, VmmError> {
        self.call(&AgentRequest::WaitForElement {
            selector,
            timeout_ms,
            poll_interval_ms,
        })
        .await
    }

    /// Send native `AgentRequest::SetNetwork`, returning [`VmmError::UnsupportedOperation`] if the
    /// guest runs an older `slim-agentd` that closes the connection on unknown ops.
    pub async fn set_network(&self, online: bool) -> Result<AgentResponse, VmmError> {
        let mut stream = self.endpoint.open_stream().await?;
        write_json_frame(&mut stream, &AgentRequest::SetNetwork { online })
            .await
            .map_err(|e| VmmError::CommandFailed {
                action: "agent write_frame".to_string(),
                message: e.to_string(),
            })?;
        match read_json_frame(&mut stream).await {
            Ok(resp) => Ok(resp),
            Err(FrameError::UnexpectedEof) => Err(VmmError::UnsupportedOperation {
                action: "set_network".to_string(),
                message: "guest slim-agentd closed connection on set_network".to_string(),
            }),
            Err(err) => Err(VmmError::CommandFailed {
                action: "agent read_frame".to_string(),
                message: err.to_string(),
            }),
        }
    }

    /// Toggle guest Ethernet (`eth0`) networking mid-session, falling back transparently to
    /// `ExecShell` on prebuilt guest images that do not yet implement `AgentRequest::SetNetwork`.
    ///
    /// When `online == true` and DHCP has not assigned an IPv4 address within the wait window,
    /// an optional `static_fallback_ip` (known to `slim-emud`) is applied with gateway `10.0.2.2`.
    pub async fn set_network_with_fallback(
        &self,
        online: bool,
        static_fallback_ip: Option<Ipv4Addr>,
    ) -> Result<AgentResponse, VmmError> {
        match self.set_network(online).await {
            Ok(AgentResponse::NetworkStatus {
                online: true,
                ipv4: None,
            }) => {
                if let Some(ip) = static_fallback_ip {
                    let applied = self.apply_static_eth0_fallback(ip).await?;
                    return Ok(AgentResponse::NetworkStatus {
                        online: true,
                        ipv4: applied.or_else(|| Some(ip.to_string())),
                    });
                }
                Ok(AgentResponse::NetworkStatus {
                    online: true,
                    ipv4: None,
                })
            }
            Ok(resp) => Ok(resp),
            Err(VmmError::UnsupportedOperation { .. }) => {
                self.set_network_via_shell(online, static_fallback_ip).await
            }
            Err(err) => Err(err),
        }
    }

    /// Inspect current guest Ethernet (`eth0`) link and IPv4 address state.
    pub async fn network_status(&self) -> Result<AgentResponse, VmmError> {
        let Some(link_out) = self.query_eth0_link().await? else {
            return Ok(AgentResponse::NetworkStatus {
                online: false,
                ipv4: None,
            });
        };
        let is_up = parse_eth0_is_up(&link_out);
        let ipv4 = if is_up {
            self.query_eth0_ipv4().await?
        } else {
            None
        };
        Ok(AgentResponse::NetworkStatus {
            online: is_up,
            ipv4,
        })
    }

    async fn set_network_via_shell(
        &self,
        online: bool,
        static_fallback_ip: Option<Ipv4Addr>,
    ) -> Result<AgentResponse, VmmError> {
        let Some(link_out) = self.query_eth0_link().await? else {
            if !online {
                return Ok(AgentResponse::NetworkStatus {
                    online: false,
                    ipv4: None,
                });
            }
            return Ok(AgentResponse::Error {
                code: "network_unavailable".to_string(),
                message:
                    "cannot enable networking: VM has no eth0 interface (started with --offline)"
                        .to_string(),
            });
        };

        if !online {
            match self
                .exec_shell(
                    "ip link set dev eth0 down && ip addr flush dev eth0",
                    Some(5_000),
                )
                .await?
            {
                AgentResponse::ShellResult { exit_code: 0, .. } => {
                    return Ok(AgentResponse::NetworkStatus {
                        online: false,
                        ipv4: None,
                    });
                }
                AgentResponse::ShellResult {
                    exit_code,
                    stdout,
                    stderr,
                } => {
                    return Ok(AgentResponse::Error {
                        code: "network_failed".to_string(),
                        message: format!(
                            "failed to disable eth0 (exit {exit_code}): {}",
                            format!("{stdout}{stderr}").trim()
                        ),
                    });
                }
                other => return Ok(other),
            }
        }

        if parse_eth0_is_up(&link_out) {
            if let Some(ip) = self.query_eth0_ipv4().await? {
                return Ok(AgentResponse::NetworkStatus {
                    online: true,
                    ipv4: Some(ip),
                });
            }
        }

        match self
            .exec_shell("ip link set dev eth0 up", Some(5_000))
            .await?
        {
            AgentResponse::ShellResult { exit_code: 0, .. } => {}
            AgentResponse::ShellResult {
                exit_code,
                stdout,
                stderr,
            } => {
                return Ok(AgentResponse::Error {
                    code: "network_failed".to_string(),
                    message: format!(
                        "failed to enable eth0 (exit {exit_code}): {}",
                        format!("{stdout}{stderr}").trim()
                    ),
                });
            }
            other => return Ok(other),
        }

        let deadline = Instant::now() + Duration::from_secs(6);
        let mut ipv4 = None;
        while Instant::now() < deadline {
            if let Some(ip) = self.query_eth0_ipv4().await? {
                ipv4 = Some(ip);
                break;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }

        if ipv4.is_none() {
            if let Some(fallback_ip) = static_fallback_ip {
                ipv4 = self
                    .apply_static_eth0_fallback(fallback_ip)
                    .await?
                    .or_else(|| Some(fallback_ip.to_string()));
            }
        }

        Ok(AgentResponse::NetworkStatus { online: true, ipv4 })
    }

    async fn apply_static_eth0_fallback(
        &self,
        lease_ip: Ipv4Addr,
    ) -> Result<Option<String>, VmmError> {
        let cmd = format!(
            "ip addr replace {lease_ip}/24 dev eth0 && ip link set dev eth0 up && ip route replace default via 10.0.2.2 dev eth0"
        );
        let _ = self.exec_shell(cmd, Some(5_000)).await?;
        self.query_eth0_ipv4().await
    }

    async fn query_eth0_link(&self) -> Result<Option<String>, VmmError> {
        match self
            .exec_shell("ip link show dev eth0", Some(3_000))
            .await?
        {
            AgentResponse::ShellResult {
                exit_code: 0,
                stdout,
                ..
            } => Ok(Some(stdout)),
            AgentResponse::ShellResult { .. } => Ok(None),
            AgentResponse::Error { code, message } => Err(VmmError::CommandFailed {
                action: format!("network query ({code})"),
                message,
            }),
            _ => Ok(None),
        }
    }

    async fn query_eth0_ipv4(&self) -> Result<Option<String>, VmmError> {
        match self
            .exec_shell("ip -4 -o addr show dev eth0", Some(3_000))
            .await?
        {
            AgentResponse::ShellResult {
                exit_code: 0,
                stdout,
                ..
            } => Ok(parse_eth0_ipv4(&stdout)),
            _ => Ok(None),
        }
    }

    /// Push a local file to `remote_path` in bounded chunks so arbitrarily large files stay well
    /// below the 64 MiB RPC frame limit.
    pub async fn push_file_from_path(
        &self,
        local_path: &Path,
        remote_path: &str,
        mode: Option<u32>,
    ) -> Result<AgentResponse, VmmError> {
        self.push_file_from_path_with_chunk_size(local_path, remote_path, mode, STREAM_CHUNK_BYTES)
            .await
    }

    pub async fn push_file_from_path_with_chunk_size(
        &self,
        local_path: &Path,
        remote_path: &str,
        mode: Option<u32>,
        chunk_bytes: usize,
    ) -> Result<AgentResponse, VmmError> {
        let mut file = tokio::fs::File::open(local_path).await?;
        let mut stream = self.endpoint.open_stream().await?;
        let mut buf = vec![0u8; chunk_bytes.max(1024)];
        let mut first = true;

        loop {
            let n = read_up_to(&mut file, &mut buf).await?;
            if n == 0 && !first {
                break;
            }
            let resp = Self::call_on_stream(
                &mut stream,
                &AgentRequest::PushFile {
                    remote_path: remote_path.to_string(),
                    data_base64: BASE64.encode(&buf[..n]),
                    mode: if first { mode } else { None },
                    append: !first,
                },
            )
            .await?;
            if !matches!(resp, AgentResponse::Ok) {
                return Ok(resp);
            }
            first = false;
            if n == 0 {
                break;
            }
        }

        Ok(AgentResponse::Ok)
    }

    /// Install an APK file from disk.
    ///
    /// Small APKs (`<= 16 MiB`) use the single-frame `InstallApk` RPC. Larger APKs stream in 4 MiB
    /// chunks directly into `pm install-write` over a single persistent vsock stream. Returns
    /// [`VmmError::UnsupportedOperation`] if the guest runs an older `slim-agentd` that does not
    /// implement `InstallApkStart`.
    pub async fn install_apk_file(
        &self,
        apk_path: &Path,
        grant_permissions: bool,
        replace: bool,
    ) -> Result<AgentResponse, VmmError> {
        self.install_apk_file_with_limits(
            apk_path,
            grant_permissions,
            replace,
            INLINE_APK_MAX_BYTES,
            STREAM_CHUNK_BYTES,
        )
        .await
    }

    pub async fn install_apk_file_with_limits(
        &self,
        apk_path: &Path,
        grant_permissions: bool,
        replace: bool,
        inline_max_bytes: u64,
        chunk_bytes: usize,
    ) -> Result<AgentResponse, VmmError> {
        let meta = tokio::fs::metadata(apk_path).await?;
        let total_size_bytes = meta.len();

        if total_size_bytes <= inline_max_bytes {
            let bytes = tokio::fs::read(apk_path).await?;
            return self
                .call(&AgentRequest::InstallApk {
                    data_base64: BASE64.encode(&bytes),
                    grant_permissions,
                    replace,
                })
                .await;
        }

        let mut stream = self.endpoint.open_stream().await?;
        let start_req = AgentRequest::InstallApkStart {
            total_size_bytes,
            grant_permissions,
            replace,
        };
        write_json_frame(&mut stream, &start_req)
            .await
            .map_err(|e| VmmError::CommandFailed {
                action: "agent write_frame".to_string(),
                message: e.to_string(),
            })?;

        let start_resp: AgentResponse = match read_json_frame(&mut stream).await {
            Ok(resp) => resp,
            Err(FrameError::UnexpectedEof) => {
                // Legacy guest `slim-agentd` binaries disconnect on unknown `op: install_apk_start`.
                return Err(VmmError::UnsupportedOperation {
                    action: "install_apk_start".to_string(),
                    message: "guest slim-agentd closed connection on chunked install_apk_start"
                        .to_string(),
                });
            }
            Err(err) => {
                return Err(VmmError::CommandFailed {
                    action: "agent read_frame".to_string(),
                    message: err.to_string(),
                });
            }
        };

        let session_id = match start_resp {
            AgentResponse::InstallSessionStarted { session_id } => session_id,
            other => return Ok(other),
        };

        let mut file = tokio::fs::File::open(apk_path).await?;
        let mut buf = vec![0u8; chunk_bytes.max(1024)];

        loop {
            let n = match read_up_to(&mut file, &mut buf).await {
                Ok(n) => n,
                Err(err) => {
                    let _ = self
                        .call(&AgentRequest::InstallApkAbort {
                            session_id: session_id.clone(),
                        })
                        .await;
                    return Err(VmmError::Io(err));
                }
            };
            if n == 0 {
                break;
            }
            let chunk_req = AgentRequest::InstallApkChunk {
                session_id: session_id.clone(),
                data_base64: BASE64.encode(&buf[..n]),
            };
            match Self::call_on_stream(&mut stream, &chunk_req).await {
                Ok(AgentResponse::Ok) => {}
                Ok(other) => {
                    let _ = self
                        .call(&AgentRequest::InstallApkAbort {
                            session_id: session_id.clone(),
                        })
                        .await;
                    return Ok(other);
                }
                Err(err) => {
                    let _ = self
                        .call(&AgentRequest::InstallApkAbort {
                            session_id: session_id.clone(),
                        })
                        .await;
                    return Err(err);
                }
            }
        }

        Self::call_on_stream(&mut stream, &AgentRequest::InstallApkCommit { session_id }).await
    }

    /// Backwards-compatible pure-vsock fallback for installing large APKs on older guest images
    /// that do not yet support `InstallApkStart` (and when host `adb` is unavailable).
    ///
    /// Uploads numbered 4 MiB part files using legacy single-shot `PushFile` (`append: false`) and
    /// streams them through `pm install -S <size>` via `ExecShell`, cleaning up the staging dir.
    pub async fn install_apk_via_legacy_chunks(
        &self,
        apk_path: &Path,
        grant_permissions: bool,
        replace: bool,
        chunk_bytes: usize,
    ) -> Result<AgentResponse, VmmError> {
        let meta = tokio::fs::metadata(apk_path).await?;
        let total_size = meta.len();
        let nonce = LEGACY_UPLOAD_NONCE.fetch_add(1, Ordering::Relaxed);
        let stage_dir = format!("/data/local/tmp/.slim-apk-{}-{nonce}", std::process::id());

        let mut file = tokio::fs::File::open(apk_path).await?;
        let mut buf = vec![0u8; chunk_bytes.max(1024)];
        let mut part_idx: usize = 0;

        loop {
            let n = read_up_to(&mut file, &mut buf).await?;
            if n == 0 {
                break;
            }
            let part_path = format!("{stage_dir}/part-{part_idx:06}");
            part_idx += 1;

            let resp = self
                .call(&AgentRequest::PushFile {
                    remote_path: part_path,
                    data_base64: BASE64.encode(&buf[..n]),
                    mode: Some(0o644),
                    append: false,
                })
                .await?;
            if !matches!(resp, AgentResponse::Ok) {
                let _ = self
                    .exec_shell(format!("rm -rf '{stage_dir}'"), Some(5_000))
                    .await;
                return Ok(resp);
            }
        }

        let mut flags = String::new();
        if replace {
            flags.push_str(" -r");
        }
        if grant_permissions {
            flags.push_str(" -g");
        }
        let cmd = format!(
            "cat '{stage_dir}'/part-* | pm install{flags} -S {total_size}; rc=$?; rm -rf '{stage_dir}'; exit $rc"
        );
        match self.exec_shell(cmd, Some(180_000)).await? {
            AgentResponse::ShellResult {
                exit_code,
                stdout,
                stderr,
            } => Ok(AgentResponse::InstallResult {
                exit_code,
                output: format!("{stdout}{stderr}").trim().to_string(),
            }),
            other => Ok(other),
        }
    }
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
                    if let Ok(ip) = ip_str.parse::<Ipv4Addr>() {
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

async fn read_up_to(file: &mut tokio::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..]).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn install_apk_file_streams_chunks_over_single_connection() {
        let tmp = tempdir().unwrap();
        let sock_path = tmp.path().join("agent.sock");
        let apk_path = tmp.path().join("big.apk");
        let apk_bytes: Vec<u8> = (0..10_000u32).map(|i| (i % 241) as u8).collect();
        tokio::fs::write(&apk_path, &apk_bytes).await.unwrap();

        let listener = UnixListener::bind(&sock_path).unwrap();
        let received = Arc::new(tokio::sync::Mutex::new(Vec::<u8>::new()));
        let rec_clone = Arc::clone(&received);

        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut chunk_count = 0usize;
            loop {
                let req: AgentRequest = match read_json_frame(&mut stream).await {
                    Ok(r) => r,
                    Err(FrameError::UnexpectedEof) => break,
                    Err(e) => panic!("unexpected frame err: {e}"),
                };
                let resp = match req {
                    AgentRequest::InstallApkStart {
                        total_size_bytes, ..
                    } => {
                        assert_eq!(total_size_bytes, 10_000);
                        AgentResponse::InstallSessionStarted {
                            session_id: "55".into(),
                        }
                    }
                    AgentRequest::InstallApkChunk {
                        session_id,
                        data_base64,
                    } => {
                        assert_eq!(session_id, "55");
                        chunk_count += 1;
                        let mut guard = rec_clone.lock().await;
                        guard.extend_from_slice(&BASE64.decode(data_base64).unwrap());
                        AgentResponse::Ok
                    }
                    AgentRequest::InstallApkCommit { session_id } => {
                        assert_eq!(session_id, "55");
                        assert_eq!(chunk_count, 4);
                        AgentResponse::InstallResult {
                            exit_code: 0,
                            output: "Success".into(),
                        }
                    }
                    other => panic!("unexpected req: {other:?}"),
                };
                write_json_frame(&mut stream, &resp).await.unwrap();
            }
        });

        let client = AgentClient::new(AgentEndpoint::from_unix_socket(&sock_path));
        let resp = client
            .install_apk_file_with_limits(&apk_path, true, true, 2048, 3000)
            .await
            .unwrap();
        assert_eq!(
            resp,
            AgentResponse::InstallResult {
                exit_code: 0,
                output: "Success".into()
            }
        );
        srv.await.unwrap();
        assert_eq!(*received.lock().await, apk_bytes);
    }

    #[tokio::test]
    async fn legacy_guest_closing_on_install_apk_start_returns_unsupported_and_legacy_fallback_works(
    ) {
        let tmp = tempdir().unwrap();
        let sock_path = tmp.path().join("legacy-agent.sock");
        let apk_path = tmp.path().join("legacy-big.apk");
        let apk_bytes: Vec<u8> = (0..7_000u32).map(|i| (i % 199) as u8).collect();
        tokio::fs::write(&apk_path, &apk_bytes).await.unwrap();

        let listener = UnixListener::bind(&sock_path).unwrap();
        let pushed_bytes = Arc::new(tokio::sync::Mutex::new(Vec::<u8>::new()));
        let pushed_clone = Arc::clone(&pushed_bytes);

        let srv = tokio::spawn(async move {
            // 1. First connection: legacy guest fails to deserialize InstallApkStart -> disconnects.
            {
                let (mut s, _) = listener.accept().await.unwrap();
                let req: AgentRequest = read_json_frame(&mut s).await.unwrap();
                assert!(matches!(req, AgentRequest::InstallApkStart { .. }));
                drop(s);
            }

            // 2. Subsequent connections: legacy PushFile chunks + ExecShell pm install.
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let req: AgentRequest = read_json_frame(&mut s).await.unwrap();
                match req {
                    AgentRequest::PushFile {
                        data_base64,
                        append,
                        ..
                    } => {
                        assert!(!append, "legacy fallback must not rely on append=true");
                        pushed_clone
                            .lock()
                            .await
                            .extend_from_slice(&BASE64.decode(data_base64).unwrap());
                        write_json_frame(&mut s, &AgentResponse::Ok).await.unwrap();
                    }
                    AgentRequest::ExecShell { command, .. } => {
                        assert!(command.contains("pm install -r -g -S 7000"));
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
                    other => panic!("unexpected req: {other:?}"),
                }
            }
        });

        let client = AgentClient::new(AgentEndpoint::from_unix_socket(&sock_path));
        let err = client
            .install_apk_file_with_limits(&apk_path, true, true, 1024, 2048)
            .await
            .unwrap_err();
        assert!(matches!(err, VmmError::UnsupportedOperation { .. }));

        let fallback_resp = client
            .install_apk_via_legacy_chunks(&apk_path, true, true, 2048)
            .await
            .unwrap();
        assert_eq!(
            fallback_resp,
            AgentResponse::InstallResult {
                exit_code: 0,
                output: "Success".into()
            }
        );
        srv.await.unwrap();
        assert_eq!(*pushed_bytes.lock().await, apk_bytes);
    }

    #[tokio::test]
    async fn set_network_falls_back_to_exec_shell_for_legacy_guest_and_reports_status() {
        let tmp = tempdir().unwrap();
        let sock_path = tmp.path().join("legacy-net-agent.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let eth0_up = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let eth0_up_srv = Arc::clone(&eth0_up);

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let req: AgentRequest = match read_json_frame(&mut s).await {
                    Ok(r) => r,
                    Err(_) => break,
                };
                match req {
                    // Simulate legacy guest disconnecting on unknown SetNetwork op.
                    AgentRequest::SetNetwork { .. } => {
                        drop(s);
                    }
                    AgentRequest::ExecShell { command, .. }
                        if command == "ip link show dev eth0" =>
                    {
                        let flags = if eth0_up_srv.load(Ordering::SeqCst) {
                            "<BROADCAST,MULTICAST,UP,LOWER_UP> state UP"
                        } else {
                            "<BROADCAST,MULTICAST> state DOWN"
                        };
                        write_json_frame(
                            &mut s,
                            &AgentResponse::ShellResult {
                                exit_code: 0,
                                stdout: format!("2: eth0: {flags}\n"),
                                stderr: String::new(),
                            },
                        )
                        .await
                        .unwrap();
                    }
                    AgentRequest::ExecShell { command, .. }
                        if command == "ip link set dev eth0 down && ip addr flush dev eth0" =>
                    {
                        eth0_up_srv.store(false, Ordering::SeqCst);
                        write_json_frame(
                            &mut s,
                            &AgentResponse::ShellResult {
                                exit_code: 0,
                                stdout: String::new(),
                                stderr: String::new(),
                            },
                        )
                        .await
                        .unwrap();
                    }
                    AgentRequest::ExecShell { command, .. }
                        if command == "ip link set dev eth0 up" =>
                    {
                        eth0_up_srv.store(true, Ordering::SeqCst);
                        write_json_frame(
                            &mut s,
                            &AgentResponse::ShellResult {
                                exit_code: 0,
                                stdout: String::new(),
                                stderr: String::new(),
                            },
                        )
                        .await
                        .unwrap();
                    }
                    AgentRequest::ExecShell { command, .. }
                        if command == "ip -4 -o addr show dev eth0" =>
                    {
                        let stdout = if eth0_up_srv.load(Ordering::SeqCst) {
                            "2: eth0    inet 10.0.2.16/24 brd 10.0.2.255 scope global dynamic eth0\n"
                                .to_string()
                        } else {
                            String::new()
                        };
                        write_json_frame(
                            &mut s,
                            &AgentResponse::ShellResult {
                                exit_code: 0,
                                stdout,
                                stderr: String::new(),
                            },
                        )
                        .await
                        .unwrap();
                    }
                    other => panic!("unexpected req: {other:?}"),
                }
            }
        });

        let client = AgentClient::new(AgentEndpoint::from_unix_socket(&sock_path));

        // Initial status -> online with 10.0.2.16.
        assert_eq!(
            client.network_status().await.unwrap(),
            AgentResponse::NetworkStatus {
                online: true,
                ipv4: Some("10.0.2.16".into()),
            }
        );

        // Toggle offline via legacy fallback.
        assert_eq!(
            client.set_network_with_fallback(false, None).await.unwrap(),
            AgentResponse::NetworkStatus {
                online: false,
                ipv4: None,
            }
        );
        assert_eq!(
            client.network_status().await.unwrap(),
            AgentResponse::NetworkStatus {
                online: false,
                ipv4: None,
            }
        );

        // Toggle back online -> restores IPv4 via DHCP poll.
        assert_eq!(
            client.set_network_with_fallback(true, None).await.unwrap(),
            AgentResponse::NetworkStatus {
                online: true,
                ipv4: Some("10.0.2.16".into()),
            }
        );

        srv.abort();
    }
}
