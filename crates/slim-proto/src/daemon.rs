use serde::{Deserialize, Serialize};

use crate::types::DisplaySpec;

/// Parameters for acquiring an exclusive emulator lease from `slim-emud` (Section 5 & 7).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcquireRequest {
    pub image: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram_mb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<DisplaySpec>,
    #[serde(default)]
    pub offline: bool,
    /// Calling client process ID monitored by `slim-emud` for automatic orphan reaping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
    /// Idle lease TTL in seconds (default 900s = 15 min).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_ttl_secs: Option<u64>,
    /// Maximum total lease lifetime in seconds (default 7200s = 2 hours).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lease_ttl_secs: Option<u64>,
    /// Max seconds to wait in queue if host RAM/concurrency capacity is full (`0` = fail fast).
    #[serde(default)]
    pub wait_timeout_secs: u64,
    /// Whether to restore from a local golden snapshot when available (default true).
    #[serde(default = "default_true")]
    pub use_golden_snapshot: bool,
}

fn default_true() -> bool {
    true
}

/// Public descriptor of an active emulator lease managed by `slim-emud`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseInfo {
    pub lease_id: String,
    pub image: String,
    pub backend: String,
    pub adb_serial: String,
    pub adb_port: u16,
    pub agent_socket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_socket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vsock_cid: Option<u32>,
    pub ram_mb: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
    pub restored_from_snapshot: bool,
    pub created_at_unix: u64,
    pub expires_at_unix: u64,
    #[serde(default)]
    pub checkpoints: Vec<String>,
}

/// Summary status of the `slim-emud` host orchestrator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub pid: u32,
    pub socket_path: String,
    pub active_leases: usize,
    pub max_instances: usize,
    pub used_ram_mb: u32,
    pub max_total_ram_mb: u32,
    pub golden_snapshots: usize,
}

/// IPC request from `slim-emu` CLI / MCP to `slim-emud` over the local daemon Unix socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DaemonRequest {
    Acquire {
        request: AcquireRequest,
    },
    Release {
        lease_id: String,
    },
    Touch {
        lease_id: String,
    },
    Inspect {
        lease_id: String,
    },
    List,
    Status,
    CheckpointSave {
        lease_id: String,
        name: String,
    },
    CheckpointRollback {
        lease_id: String,
        name: String,
    },
    CheckpointList {
        lease_id: String,
    },
    SetNetwork {
        lease_id: String,
        online: bool,
    },
    NetworkStatus {
        lease_id: String,
    },
    PrewarmGolden {
        image: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ram_mb: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cpus: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<DisplaySpec>,
        #[serde(default)]
        offline: bool,
    },
    Shutdown,
}

/// IPC response returned by `slim-emud`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DaemonResponse {
    Lease {
        lease: LeaseInfo,
    },
    Leases {
        leases: Vec<LeaseInfo>,
    },
    DaemonStatus {
        info: DaemonStatus,
    },
    Checkpoint {
        lease_id: String,
        name: String,
        path: String,
    },
    Checkpoints {
        names: Vec<String>,
    },
    GoldenReady {
        key: String,
        dir: String,
    },
    NetworkStatus {
        lease_id: String,
        online: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ipv4: Option<String>,
    },
    Ok,
    Error {
        code: String,
        message: String,
    },
}
