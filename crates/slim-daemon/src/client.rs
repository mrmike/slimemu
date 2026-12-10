use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use slim_mcp::{AcquireSessionRequest, BoundSession, SessionProvider};
use slim_proto::{
    read_json_frame, write_json_frame, AcquireRequest, DaemonRequest, DaemonResponse, DaemonStatus,
    LeaseInfo,
};
use slim_vmm::{AgentClient, AgentEndpoint};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::time::{sleep, Instant};

use crate::config::default_daemon_socket;

/// Client for talking to the local `slim-emud` Unix domain socket.
#[derive(Debug, Clone)]
pub struct DaemonClient {
    socket_path: PathBuf,
}

impl DaemonClient {
    pub fn new(socket_path: impl AsRef<Path>) -> Self {
        Self {
            socket_path: socket_path.as_ref().to_path_buf(),
        }
    }

    pub fn with_default_socket() -> Self {
        Self::new(default_daemon_socket())
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub async fn call(&self, req: &DaemonRequest) -> Result<DaemonResponse> {
        let mut stream = UnixStream::connect(&self.socket_path)
            .await
            .with_context(|| {
                format!(
                    "failed to connect to slim-emud at {}",
                    self.socket_path.display()
                )
            })?;
        write_json_frame(&mut stream, req).await?;
        let resp: DaemonResponse = read_json_frame(&mut stream).await?;
        if let DaemonResponse::Error { code, message } = resp {
            bail!("{code}: {message}");
        }
        Ok(resp)
    }

    pub async fn status(&self) -> Result<DaemonStatus> {
        match self.call(&DaemonRequest::Status).await? {
            DaemonResponse::DaemonStatus { info } => Ok(info),
            other => bail!("unexpected response: {other:?}"),
        }
    }

    pub async fn list(&self) -> Result<Vec<LeaseInfo>> {
        match self.call(&DaemonRequest::List).await? {
            DaemonResponse::Leases { leases } => Ok(leases),
            other => bail!("unexpected response: {other:?}"),
        }
    }

    pub async fn acquire(&self, request: AcquireRequest) -> Result<LeaseInfo> {
        match self.call(&DaemonRequest::Acquire { request }).await? {
            DaemonResponse::Lease { lease } => Ok(lease),
            other => bail!("unexpected response: {other:?}"),
        }
    }

    pub async fn inspect(&self, lease_id: &str) -> Result<LeaseInfo> {
        match self
            .call(&DaemonRequest::Inspect {
                lease_id: lease_id.to_string(),
            })
            .await?
        {
            DaemonResponse::Lease { lease } => Ok(lease),
            other => bail!("unexpected response: {other:?}"),
        }
    }

    pub async fn release(&self, lease_id: &str) -> Result<()> {
        let _ = self
            .call(&DaemonRequest::Release {
                lease_id: lease_id.to_string(),
            })
            .await?;
        Ok(())
    }

    pub async fn checkpoint_save(&self, lease_id: &str, name: &str) -> Result<String> {
        match self
            .call(&DaemonRequest::CheckpointSave {
                lease_id: lease_id.to_string(),
                name: name.to_string(),
            })
            .await?
        {
            DaemonResponse::Checkpoint { path, .. } => Ok(path),
            other => bail!("unexpected response: {other:?}"),
        }
    }

    pub async fn checkpoint_rollback(&self, lease_id: &str, name: &str) -> Result<String> {
        match self
            .call(&DaemonRequest::CheckpointRollback {
                lease_id: lease_id.to_string(),
                name: name.to_string(),
            })
            .await?
        {
            DaemonResponse::Checkpoint { path, .. } => Ok(path),
            other => bail!("unexpected response: {other:?}"),
        }
    }

    pub async fn checkpoint_list(&self, lease_id: &str) -> Result<Vec<String>> {
        match self
            .call(&DaemonRequest::CheckpointList {
                lease_id: lease_id.to_string(),
            })
            .await?
        {
            DaemonResponse::Checkpoints { names } => Ok(names),
            other => bail!("unexpected response: {other:?}"),
        }
    }

    pub async fn set_network(
        &self,
        lease_id: &str,
        online: bool,
    ) -> Result<(bool, Option<String>)> {
        match self
            .call(&DaemonRequest::SetNetwork {
                lease_id: lease_id.to_string(),
                online,
            })
            .await?
        {
            DaemonResponse::NetworkStatus { online, ipv4, .. } => Ok((online, ipv4)),
            other => bail!("unexpected response: {other:?}"),
        }
    }

    pub async fn network_status(&self, lease_id: &str) -> Result<(bool, Option<String>)> {
        match self
            .call(&DaemonRequest::NetworkStatus {
                lease_id: lease_id.to_string(),
            })
            .await?
        {
            DaemonResponse::NetworkStatus { online, ipv4, .. } => Ok((online, ipv4)),
            other => bail!("unexpected response: {other:?}"),
        }
    }

    pub async fn shutdown(&self) -> Result<()> {
        let _ = self.call(&DaemonRequest::Shutdown).await?;
        Ok(())
    }
}

/// Ensure `slim-emud` is reachable at `socket_path`, spawning it in the background on demand.
pub async fn ensure_daemon_running(socket_path: &Path) -> Result<DaemonClient> {
    let client = DaemonClient::new(socket_path);
    if client.status().await.is_ok() {
        return Ok(client);
    }

    let daemon_bin = resolve_daemon_bin()?;
    let _child = Command::new(&daemon_bin)
        .arg("--socket")
        .arg(socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to auto-start {}", daemon_bin.display()))?;

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if client.status().await.is_ok() {
            return Ok(client);
        }
        sleep(Duration::from_millis(50)).await;
    }

    bail!(
        "timed out waiting for auto-started slim-emud at {}",
        socket_path.display()
    )
}

fn resolve_daemon_bin() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("SLIM_EMU_DAEMON_BIN") {
        return Ok(PathBuf::from(p));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("slim-emud");
            if sibling.is_file() {
                return Ok(sibling);
            }
        }
    }
    Ok(PathBuf::from("slim-emud"))
}

/// `slim-mcp` [`SessionProvider`] backed by `slim-emud`, binding this MCP process's PID so
/// `slim-emud` automatically reaps the emulator if the AI agent exits or crashes (Section 6.3).
pub struct DaemonSessionProvider {
    client: DaemonClient,
    default_image: String,
    default_offline: bool,
}

impl DaemonSessionProvider {
    pub fn new(
        client: DaemonClient,
        default_image: impl Into<String>,
        default_offline: bool,
    ) -> Self {
        Self {
            client,
            default_image: default_image.into(),
            default_offline,
        }
    }
}

#[async_trait]
impl SessionProvider for DaemonSessionProvider {
    async fn acquire(&self, req: AcquireSessionRequest) -> Result<BoundSession> {
        let image = req.image.unwrap_or_else(|| self.default_image.clone());
        let lease = self
            .client
            .acquire(AcquireRequest {
                image,
                ram_mb: req.ram_mb,
                cpus: None,
                display: None,
                offline: req.offline.unwrap_or(self.default_offline),
                owner_pid: Some(std::process::id()),
                idle_ttl_secs: req.ttl_secs,
                max_lease_ttl_secs: None,
                wait_timeout_secs: req.wait_secs.unwrap_or(30),
                use_golden_snapshot: true,
            })
            .await?;

        Ok(BoundSession {
            lease_id: lease.lease_id,
            adb_serial: lease.adb_serial,
            backend: lease.backend,
            expires_at: Some(lease.expires_at_unix.to_string()),
            agent: AgentClient::new(AgentEndpoint::from_unix_socket(&lease.agent_socket)),
        })
    }

    async fn release(&self, lease_id: &str) -> Result<()> {
        self.client.release(lease_id).await
    }

    async fn status(&self, lease_id: &str) -> Result<serde_json::Value> {
        let info = self.client.inspect(lease_id).await?;
        Ok(serde_json::to_value(info)?)
    }

    async fn checkpoint_save(&self, lease_id: &str, name: &str) -> Result<serde_json::Value> {
        let path = self.client.checkpoint_save(lease_id, name).await?;
        Ok(serde_json::json!({
            "lease_id": lease_id,
            "checkpoint": name,
            "path": path,
            "saved": true
        }))
    }

    async fn checkpoint_rollback(&self, lease_id: &str, name: &str) -> Result<serde_json::Value> {
        let path = self.client.checkpoint_rollback(lease_id, name).await?;
        Ok(serde_json::json!({
            "lease_id": lease_id,
            "checkpoint": name,
            "path": path,
            "rolled_back": true
        }))
    }

    async fn set_network(&self, lease_id: &str, online: bool) -> Result<serde_json::Value> {
        let (online, ipv4) = self.client.set_network(lease_id, online).await?;
        Ok(serde_json::json!({
            "lease_id": lease_id,
            "online": online,
            "ipv4": ipv4,
        }))
    }
}
