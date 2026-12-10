use serde::{Deserialize, Serialize};

/// Status byte sent by `slim-emu-vz` over the vsock proxy Unix socket on connect success.
pub const VSOCK_PROXY_OK: u8 = 0x00;

/// Status byte sent by `slim-emu-vz` over the vsock proxy Unix socket on connect failure
/// (followed by 2-byte big-endian error message length and UTF-8 error string).
pub const VSOCK_PROXY_ERR: u8 = 0x01;

/// Disk attachment specification passed to `slim-emu-vz`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VzDiskConfig {
    pub path: String,
    pub read_only: bool,
}

/// Display scanout geometry passed to `slim-emu-vz`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VzDisplayConfig {
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
}

/// Parameters required by `slim-emu-vz` to configure and boot a `VZVirtualMachine`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VzStartParams {
    pub id: String,
    pub kernel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initramfs: Option<String>,
    pub cmdline: String,
    pub ram_mb: u32,
    pub cpus: u32,
    pub display: VzDisplayConfig,
    pub disks: Vec<VzDiskConfig>,
    pub offline: bool,
    pub serial_log: String,
    #[serde(default = "default_true")]
    pub enable_balloon: bool,
    /// Optional host Unix `SOCK_DGRAM` path backing `VZFileHandleNetworkDeviceAttachment`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_socket: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Newline-delimited JSON-RPC request from Rust `slim-vmm` to Swift `slim-emu-vz`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum VzRequest {
    Start {
        params: VzStartParams,
    },
    Stop,
    Pause,
    Resume,
    SaveSnapshot {
        out_dir: String,
    },
    RestoreSnapshot {
        params: VzStartParams,
        snap_dir: String,
    },
    Status,
    Shutdown,
}

/// Lifecycle state reported by `slim-emu-vz`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VzVmState {
    Idle,
    Starting,
    Running,
    Paused,
    Stopped,
    Error,
}

/// Status payload returned by `VzRequest::Status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VzStatus {
    pub state: VzVmState,
    pub active_vsock_connections: usize,
    pub pid: u32,
}

/// Newline-delimited JSON-RPC response returned by Swift `slim-emu-vz`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum VzResponse {
    Ok {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        vm_status: Option<VzStatus>,
    },
    Error {
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vz_request_serialization_matches_swift_schema() {
        let req = VzRequest::Start {
            params: VzStartParams {
                id: "vm-1".into(),
                kernel: "/images/Image".into(),
                initramfs: Some("/images/initramfs.img".into()),
                cmdline: "console=hvc0".into(),
                ram_mb: 768,
                cpus: 2,
                display: VzDisplayConfig {
                    width: 720,
                    height: 1280,
                    dpi: 320,
                },
                disks: vec![
                    VzDiskConfig {
                        path: "/images/super.img".into(),
                        read_only: true,
                    },
                    VzDiskConfig {
                        path: "/tmp/userdata.img".into(),
                        read_only: false,
                    },
                ],
                offline: false,
                serial_log: "/tmp/console.log".into(),
                enable_balloon: true,
                net_socket: Some("/tmp/nh.sock".into()),
            },
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains(r#""method":"start""#));
        assert!(json.contains(r#""net_socket":"/tmp/nh.sock""#));
        let roundtrip: VzRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, req);
    }
}
