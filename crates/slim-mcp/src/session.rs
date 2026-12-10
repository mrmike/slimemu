use anyhow::{bail, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use slim_vmm::{AgentClient, AgentEndpoint};

/// Optional parameters passed to `emulator_acquire`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AcquireSessionRequest {
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default)]
    pub ram_mb: Option<u32>,
    #[serde(default)]
    pub offline: Option<bool>,
    #[serde(default)]
    pub ttl_secs: Option<u64>,
    #[serde(default)]
    pub wait_secs: Option<u64>,
}

/// Active emulator session exclusively leased to one MCP client process.
#[derive(Clone)]
pub struct BoundSession {
    pub lease_id: String,
    pub adb_serial: String,
    pub backend: String,
    pub expires_at: Option<String>,
    pub agent: AgentClient,
}

/// Pluggable lifecycle provider backing [`crate::McpServer`].
///
/// Implemented by [`StaticSessionProvider`] (direct agent attachment / standalone tests) and by
/// the `slim-emud` daemon client in Phase 4.
#[async_trait]
pub trait SessionProvider: Send + Sync {
    async fn acquire(&self, req: AcquireSessionRequest) -> Result<BoundSession>;
    async fn release(&self, lease_id: &str) -> Result<()>;
    async fn status(&self, lease_id: &str) -> Result<serde_json::Value>;
    async fn checkpoint_save(&self, lease_id: &str, name: &str) -> Result<serde_json::Value>;
    async fn checkpoint_rollback(&self, lease_id: &str, name: &str) -> Result<serde_json::Value>;
    async fn set_network(&self, lease_id: &str, online: bool) -> Result<serde_json::Value>;
}

/// Direct single-session provider attached to an existing `slim-agentd` endpoint.
pub struct StaticSessionProvider {
    lease_id: String,
    adb_serial: String,
    backend: String,
    endpoint: AgentEndpoint,
}

impl StaticSessionProvider {
    pub fn new(
        lease_id: impl Into<String>,
        adb_serial: impl Into<String>,
        backend: impl Into<String>,
        endpoint: AgentEndpoint,
    ) -> Self {
        Self {
            lease_id: lease_id.into(),
            adb_serial: adb_serial.into(),
            backend: backend.into(),
            endpoint,
        }
    }
}

#[async_trait]
impl SessionProvider for StaticSessionProvider {
    async fn acquire(&self, _req: AcquireSessionRequest) -> Result<BoundSession> {
        Ok(BoundSession {
            lease_id: self.lease_id.clone(),
            adb_serial: self.adb_serial.clone(),
            backend: self.backend.clone(),
            expires_at: None,
            agent: AgentClient::new(self.endpoint.clone()),
        })
    }

    async fn release(&self, _lease_id: &str) -> Result<()> {
        Ok(())
    }

    async fn status(&self, lease_id: &str) -> Result<serde_json::Value> {
        let ping = AgentClient::new(self.endpoint.clone()).ping().await?;
        Ok(serde_json::json!({
            "lease_id": lease_id,
            "adb_serial": self.adb_serial,
            "backend": self.backend,
            "agent": ping,
        }))
    }

    async fn checkpoint_save(&self, _lease_id: &str, name: &str) -> Result<serde_json::Value> {
        bail!(
            "checkpoints require slim-emud daemon (cannot save checkpoint '{name}' in static mode)"
        )
    }

    async fn checkpoint_rollback(&self, _lease_id: &str, name: &str) -> Result<serde_json::Value> {
        bail!("checkpoints require slim-emud daemon (cannot rollback checkpoint '{name}' in static mode)")
    }

    async fn set_network(&self, lease_id: &str, online: bool) -> Result<serde_json::Value> {
        let client = AgentClient::new(self.endpoint.clone());
        match client.set_network_with_fallback(online, None).await? {
            slim_proto::AgentResponse::NetworkStatus { online, ipv4 } => Ok(serde_json::json!({
                "lease_id": lease_id,
                "online": online,
                "ipv4": ipv4,
            })),
            slim_proto::AgentResponse::Error { code, message } => bail!("{code}: {message}"),
            other => bail!("unexpected response to set_network: {other:?}"),
        }
    }
}
