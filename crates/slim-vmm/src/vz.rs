use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use slim_proto::{
    NetworkMode, VzDiskConfig, VzDisplayConfig, VzRequest, VzResponse, VzStartParams,
    VSOCK_PROXY_ERR, VSOCK_PROXY_OK,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::time::{sleep, Instant};
use tracing::{debug, info, warn};

use crate::crosvm::find_in_path;
use crate::types::{build_kernel_cmdline, VmConfig, VmHandle, VmmError};
use crate::usernet::{UserNetConfig, UserNetGateway, UserNetHandle};
use crate::{BoxedAsyncStream, VmmBackend};

/// Configuration for [`VzBackend`].
#[derive(Debug, Clone)]
pub struct VzBackendConfig {
    /// Path to the signed macOS `slim-emu-vz` Swift helper binary.
    pub helper_bin: Option<PathBuf>,
    pub start_timeout: Duration,
}

impl Default for VzBackendConfig {
    fn default() -> Self {
        Self {
            helper_bin: std::env::var_os("SLIM_EMU_VZ_BIN").map(PathBuf::from),
            start_timeout: Duration::from_secs(15),
        }
    }
}

struct RunningVz {
    child: Child,
    control_socket: PathBuf,
    vsock_socket: PathBuf,
    net_gateway: Option<UserNetHandle>,
    net_guest_socket: Option<PathBuf>,
}

/// macOS `Virtualization.framework` VMM backend communicating with `slim-emu-vz` over Unix
/// sockets (Section 4.1).
///
/// Compiles on both macOS and Linux (allowing full protocol & vsock-proxy integration tests
/// against mock Unix-socket helpers on Linux CI).
pub struct VzBackend {
    config: VzBackendConfig,
    instances: Arc<Mutex<HashMap<String, RunningVz>>>,
}

impl VzBackend {
    pub fn new(config: VzBackendConfig) -> Self {
        Self {
            config,
            instances: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(VzBackendConfig::default())
    }

    /// Locate the `slim-emu-vz` Swift helper binary.
    pub fn resolve_helper_bin(&self) -> Result<PathBuf, VmmError> {
        if let Some(bin) = &self.config.helper_bin {
            if bin.is_file() {
                return Ok(bin.clone());
            }
            return Err(VmmError::MissingBinary {
                binary: bin.display().to_string(),
                hint: "build macos/slim-emu-vz via ./macos/slim-emu-vz/build.sh or set SLIM_EMU_VZ_BIN".to_string(),
            });
        }

        // 1. Sibling binary next to `slim-emu`.
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let sibling = dir.join("slim-emu-vz");
                if sibling.is_file() {
                    return Ok(sibling);
                }
            }
        }

        // 2. Local development SwiftPM build paths.
        for candidate in [
            "macos/slim-emu-vz/.build/release/slim-emu-vz",
            "macos/slim-emu-vz/.build/debug/slim-emu-vz",
        ] {
            let p = PathBuf::from(candidate);
            if p.is_file() {
                return Ok(p);
            }
        }

        // 3. System PATH.
        if let Some(found) = find_in_path("slim-emu-vz") {
            return Ok(found);
        }

        Err(VmmError::MissingBinary {
            binary: "slim-emu-vz".to_string(),
            hint: "build macos/slim-emu-vz via ./macos/slim-emu-vz/build.sh or set SLIM_EMU_VZ_BIN"
                .to_string(),
        })
    }

    /// Convert a [`VmConfig`] into the JSON-RPC [`VzStartParams`] payload sent to `slim-emu-vz`.
    pub fn build_start_params(cfg: &VmConfig) -> VzStartParams {
        Self::build_start_params_with_net(cfg, None)
    }

    /// Convert a [`VmConfig`] into [`VzStartParams`], optionally wiring a host userspace NAT
    /// datagram socket path (`net_socket`).
    pub fn build_start_params_with_net(cfg: &VmConfig, net_socket: Option<&Path>) -> VzStartParams {
        let disks = cfg
            .disks
            .ordered()
            .into_iter()
            .map(|d| VzDiskConfig {
                path: d.path.display().to_string(),
                read_only: d.read_only,
            })
            .collect();

        VzStartParams {
            id: cfg.id.clone(),
            kernel: cfg.kernel.display().to_string(),
            initramfs: cfg.initramfs.as_ref().map(|p| p.display().to_string()),
            cmdline: build_kernel_cmdline(cfg),
            ram_mb: cfg.ram_mb,
            cpus: cfg.cpus,
            display: VzDisplayConfig {
                width: cfg.display.width,
                height: cfg.display.height,
                dpi: cfg.display.dpi,
            },
            disks,
            offline: matches!(cfg.network, NetworkMode::Offline),
            serial_log: cfg.serial_log.display().to_string(),
            enable_balloon: cfg.enable_balloon,
            net_socket: net_socket.map(|p| p.display().to_string()),
        }
    }

    fn use_usernet(cfg: &VmConfig) -> bool {
        if matches!(cfg.network, NetworkMode::Offline) {
            return false;
        }
        !matches!(
            std::env::var("SLIM_EMU_VZ_NET").ok().as_deref(),
            Some("nat") | Some("vmnet")
        )
    }

    /// Compute a short host datagram socket path well under macOS's 104-byte `sun_path` limit.
    pub fn resolve_usernet_socket_path(cfg: &VmConfig) -> PathBuf {
        let candidate = cfg.work_dir.join("nh.sock");
        if candidate.as_os_str().len() <= 96 {
            candidate
        } else {
            let mut hasher = DefaultHasher::new();
            cfg.work_dir.hash(&mut hasher);
            cfg.id.hash(&mut hasher);
            let h = hasher.finish();
            PathBuf::from(format!("/tmp/se-{h:010x}-h.sock"))
        }
    }

    fn guest_net_socket_path(host_path: &Path) -> PathBuf {
        let s = host_path.to_string_lossy();
        if let Some(prefix) = s.strip_suffix("h.sock") {
            PathBuf::from(format!("{prefix}g.sock"))
        } else {
            PathBuf::from(format!("{s}.g"))
        }
    }

    async fn maybe_spawn_usernet(
        cfg: &VmConfig,
    ) -> Result<(Option<UserNetHandle>, Option<PathBuf>, Option<PathBuf>), VmmError> {
        if !Self::use_usernet(cfg) {
            return Ok((None, None, None));
        }
        tokio::fs::create_dir_all(&cfg.work_dir).await?;
        let host_sock = Self::resolve_usernet_socket_path(cfg);
        let guest_sock = Self::guest_net_socket_path(&host_sock);
        let net_cfg = UserNetConfig {
            guest_ip: cfg.guest_ip.unwrap_or(Ipv4Addr::new(10, 0, 2, 15)),
            ..UserNetConfig::default()
        };
        let gw = UserNetGateway::spawn_unix_dgram(host_sock.clone(), net_cfg)?;
        Ok((Some(gw), Some(host_sock), Some(guest_sock)))
    }

    async fn cleanup_usernet(gw: Option<UserNetHandle>, guest_sock: Option<PathBuf>) {
        if let Some(handle) = gw {
            handle.shutdown().await;
        }
        if let Some(gs) = guest_sock {
            let _ = std::fs::remove_file(gs);
        }
    }

    async fn spawn_helper(&self, cfg: &VmConfig) -> Result<(Child, PathBuf, PathBuf), VmmError> {
        let bin = self.resolve_helper_bin()?;
        tokio::fs::create_dir_all(&cfg.work_dir).await?;

        let control_socket = cfg.work_dir.join("vz-ctrl.sock");
        let vsock_socket = cfg.work_dir.join("vz-vsock.sock");
        let _ = std::fs::remove_file(&control_socket);
        let _ = std::fs::remove_file(&vsock_socket);

        let stderr_log = cfg.work_dir.join("vz-stderr.log");
        let stderr_file = std::fs::File::create(&stderr_log)?;

        debug!(
            vm_id = %cfg.id,
            bin = %bin.display(),
            ctrl = %control_socket.display(),
            vsock = %vsock_socket.display(),
            "spawning slim-emu-vz helper"
        );

        let mut child = Command::new(&bin)
            .arg("--control-socket")
            .arg(&control_socket)
            .arg("--vsock-socket")
            .arg(&vsock_socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| VmmError::StartFailed {
                id: cfg.id.clone(),
                message: format!("failed to spawn {}: {e}", bin.display()),
            })?;

        let deadline = Instant::now() + self.config.start_timeout;
        while Instant::now() < deadline {
            if control_socket.exists() && UnixStream::connect(&control_socket).await.is_ok() {
                return Ok((child, control_socket, vsock_socket));
            }
            if let Some(status) = child.try_wait()? {
                let stderr_hint = std::fs::read_to_string(&stderr_log).unwrap_or_default();
                return Err(VmmError::StartFailed {
                    id: cfg.id.clone(),
                    message: format!(
                        "slim-emu-vz exited prematurely ({status}): {}",
                        stderr_hint.trim()
                    ),
                });
            }
            sleep(Duration::from_millis(50)).await;
        }

        let _ = child.kill().await;
        Err(VmmError::Timeout {
            what: format!("slim-emu-vz control socket at {}", control_socket.display()),
        })
    }

    /// Send a single newline-delimited JSON-RPC request to a `slim-emu-vz` control socket.
    pub async fn send_rpc(
        control_socket: &Path,
        request: &VzRequest,
    ) -> Result<VzResponse, VmmError> {
        let stream = UnixStream::connect(control_socket).await?;
        let (reader, mut writer) = stream.into_split();

        let mut line = serde_json::to_string(request)?;
        line.push('\n');
        writer.write_all(line.as_bytes()).await?;
        writer.flush().await?;

        let mut buf_reader = BufReader::new(reader);
        let mut resp_line = String::new();
        let n = buf_reader.read_line(&mut resp_line).await?;
        if n == 0 {
            return Err(VmmError::CommandFailed {
                action: "vz rpc".to_string(),
                message: "slim-emu-vz closed control socket without responding".to_string(),
            });
        }

        let resp: VzResponse = serde_json::from_str(&resp_line)?;
        match resp {
            VzResponse::Error { message } => Err(VmmError::CommandFailed {
                action: "vz rpc".to_string(),
                message,
            }),
            ok => Ok(ok),
        }
    }

    /// Connect to a `slim-emu-vz` vsock proxy socket and complete the 4-byte port handshake.
    pub async fn connect_vsock_proxy(
        vsock_socket: &Path,
        port: u32,
    ) -> Result<UnixStream, VmmError> {
        let mut stream =
            UnixStream::connect(vsock_socket)
                .await
                .map_err(|e| VmmError::VsockConnect {
                    port,
                    message: format!("failed to connect to {}: {e}", vsock_socket.display()),
                })?;

        stream
            .write_all(&port.to_be_bytes())
            .await
            .map_err(|e| VmmError::VsockConnect {
                port,
                message: format!("failed to send vsock port header: {e}"),
            })?;

        let mut status = [0u8; 1];
        stream
            .read_exact(&mut status)
            .await
            .map_err(|e| VmmError::VsockConnect {
                port,
                message: format!("failed to read vsock proxy status: {e}"),
            })?;

        match status[0] {
            VSOCK_PROXY_OK => Ok(stream),
            VSOCK_PROXY_ERR => {
                let mut len_buf = [0u8; 2];
                stream
                    .read_exact(&mut len_buf)
                    .await
                    .map_err(|e| VmmError::VsockConnect {
                        port,
                        message: format!("failed to read error length from vsock proxy: {e}"),
                    })?;
                let len = u16::from_be_bytes(len_buf) as usize;
                let mut msg_buf = vec![0u8; len];
                stream
                    .read_exact(&mut msg_buf)
                    .await
                    .map_err(|e| VmmError::VsockConnect {
                        port,
                        message: format!("failed to read error message from vsock proxy: {e}"),
                    })?;
                let message = String::from_utf8_lossy(&msg_buf).into_owned();
                Err(VmmError::VsockConnect { port, message })
            }
            other => Err(VmmError::VsockConnect {
                port,
                message: format!("unexpected vsock proxy status byte: 0x{other:02x}"),
            }),
        }
    }
}

#[async_trait]
impl VmmBackend for VzBackend {
    fn name(&self) -> &'static str {
        "vz"
    }

    async fn start(&self, cfg: VmConfig) -> Result<VmHandle, VmmError> {
        let (net_gateway, host_net_sock, net_guest_socket) =
            Self::maybe_spawn_usernet(&cfg).await?;
        let (mut child, control_socket, vsock_socket) = match self.spawn_helper(&cfg).await {
            Ok(v) => v,
            Err(err) => {
                Self::cleanup_usernet(net_gateway, net_guest_socket).await;
                return Err(err);
            }
        };
        let params = Self::build_start_params_with_net(&cfg, host_net_sock.as_deref());

        if let Err(err) = Self::send_rpc(&control_socket, &VzRequest::Start { params }).await {
            let _ = child.kill().await;
            Self::cleanup_usernet(net_gateway, net_guest_socket).await;
            return Err(VmmError::StartFailed {
                id: cfg.id,
                message: err.to_string(),
            });
        }

        let pid = child.id();
        info!(vm_id = %cfg.id, ?pid, guest_ip = ?cfg.guest_ip, "slim-emu-vz VM started");

        let handle = VmHandle {
            id: cfg.id.clone(),
            backend: self.name().to_string(),
            pid,
            vsock_cid: None,
            control_socket: Some(control_socket.clone()),
            vsock_socket: Some(vsock_socket.clone()),
            work_dir: cfg.work_dir.clone(),
        };

        self.instances.lock().await.insert(
            cfg.id,
            RunningVz {
                child,
                control_socket,
                vsock_socket,
                net_gateway,
                net_guest_socket,
            },
        );

        Ok(handle)
    }

    async fn save_snapshot(&self, handle: &VmHandle, out_dir: &Path) -> Result<(), VmmError> {
        let control_socket = {
            let guard = self.instances.lock().await;
            guard
                .get(&handle.id)
                .map(|i| i.control_socket.clone())
                .or_else(|| handle.control_socket.clone())
                .ok_or_else(|| VmmError::UnknownVm {
                    id: handle.id.clone(),
                })?
        };

        tokio::fs::create_dir_all(out_dir).await?;
        Self::send_rpc(
            &control_socket,
            &VzRequest::SaveSnapshot {
                out_dir: out_dir.display().to_string(),
            },
        )
        .await?;
        Ok(())
    }

    async fn restore_snapshot(&self, cfg: VmConfig, snap_dir: &Path) -> Result<VmHandle, VmmError> {
        let (net_gateway, host_net_sock, net_guest_socket) =
            Self::maybe_spawn_usernet(&cfg).await?;
        let (mut child, control_socket, vsock_socket) = match self.spawn_helper(&cfg).await {
            Ok(v) => v,
            Err(err) => {
                Self::cleanup_usernet(net_gateway, net_guest_socket).await;
                return Err(err);
            }
        };
        let params = Self::build_start_params_with_net(&cfg, host_net_sock.as_deref());

        if let Err(err) = Self::send_rpc(
            &control_socket,
            &VzRequest::RestoreSnapshot {
                params,
                snap_dir: snap_dir.display().to_string(),
            },
        )
        .await
        {
            let _ = child.kill().await;
            Self::cleanup_usernet(net_gateway, net_guest_socket).await;
            return Err(VmmError::StartFailed {
                id: cfg.id,
                message: err.to_string(),
            });
        }

        let pid = child.id();
        let handle = VmHandle {
            id: cfg.id.clone(),
            backend: self.name().to_string(),
            pid,
            vsock_cid: None,
            control_socket: Some(control_socket.clone()),
            vsock_socket: Some(vsock_socket.clone()),
            work_dir: cfg.work_dir.clone(),
        };

        self.instances.lock().await.insert(
            cfg.id,
            RunningVz {
                child,
                control_socket,
                vsock_socket,
                net_gateway,
                net_guest_socket,
            },
        );

        Ok(handle)
    }

    async fn stop(&self, handle: &VmHandle) -> Result<(), VmmError> {
        let mut inst = {
            let mut guard = self.instances.lock().await;
            guard
                .remove(&handle.id)
                .ok_or_else(|| VmmError::UnknownVm {
                    id: handle.id.clone(),
                })?
        };

        let _ = Self::send_rpc(&inst.control_socket, &VzRequest::Stop).await;
        let _ = Self::send_rpc(&inst.control_socket, &VzRequest::Shutdown).await;

        let graceful = tokio::time::timeout(Duration::from_secs(5), inst.child.wait()).await;
        if graceful.is_err() {
            warn!(vm_id = %handle.id, "slim-emu-vz did not exit gracefully; killing");
            let _ = inst.child.kill().await;
            let _ = inst.child.wait().await;
        }

        Self::cleanup_usernet(inst.net_gateway.take(), inst.net_guest_socket.take()).await;
        let _ = std::fs::remove_file(&inst.control_socket);
        let _ = std::fs::remove_file(&inst.vsock_socket);
        info!(vm_id = %handle.id, "slim-emu-vz VM stopped");
        Ok(())
    }

    async fn connect_vsock(
        &self,
        handle: &VmHandle,
        port: u32,
    ) -> Result<BoxedAsyncStream, VmmError> {
        let vsock_socket = {
            let guard = self.instances.lock().await;
            guard
                .get(&handle.id)
                .map(|i| i.vsock_socket.clone())
                .or_else(|| handle.vsock_socket.clone())
                .ok_or_else(|| VmmError::UnknownVm {
                    id: handle.id.clone(),
                })?
        };

        let stream = Self::connect_vsock_proxy(&vsock_socket, port).await?;
        Ok(Box::new(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DiskSpec, VmDisks};
    use slim_proto::{Arch, DiskFormat, DisplaySpec, VzStatus, VzVmState, VSOCK_PORT_ADB};
    use tempfile::tempdir;
    use tokio::net::UnixListener;

    #[test]
    fn usernet_socket_path_respects_unix_sun_path_limit_and_start_params() {
        let short_cfg = VmConfig {
            id: "lease-1".into(),
            arch: Arch::Arm64,
            ram_mb: 768,
            cpus: 2,
            display: DisplaySpec::default(),
            kernel: PathBuf::from("/images/Image"),
            initramfs: None,
            disks: VmDisks {
                super_img: DiskSpec {
                    path: PathBuf::from("/images/super.img"),
                    read_only: true,
                    format: DiskFormat::Raw,
                },
                userdata_img: DiskSpec {
                    path: PathBuf::from("/tmp/run/ud.img"),
                    read_only: false,
                    format: DiskFormat::Raw,
                },
                metadata_img: None,
                extra_disks: Vec::new(),
            },
            network: NetworkMode::default(),
            guest_ip: Some(Ipv4Addr::new(10, 0, 2, 16)),
            vsock_cid: 3,
            work_dir: PathBuf::from("/tmp/s1"),
            serial_log: PathBuf::from("/tmp/s1/console.log"),
            enable_balloon: true,
            extra_cmdline: Vec::new(),
        };

        let p_short = VzBackend::resolve_usernet_socket_path(&short_cfg);
        assert_eq!(p_short, PathBuf::from("/tmp/s1/nh.sock"));
        assert!(p_short.as_os_str().len() <= 96);

        let mut long_cfg = short_cfg.clone();
        long_cfg.work_dir = PathBuf::from(
            "/Users/someuser/Library/Caches/slim-emu/run/instances/very-long-instance-directory-name-exceeding-limit",
        );
        let p_long = VzBackend::resolve_usernet_socket_path(&long_cfg);
        assert!(p_long.as_os_str().len() <= 96);
        assert!(p_long.to_string_lossy().starts_with("/tmp/se-"));
        assert_eq!(
            VzBackend::guest_net_socket_path(&p_short),
            PathBuf::from("/tmp/s1/ng.sock")
        );

        let params = VzBackend::build_start_params_with_net(&short_cfg, Some(&p_short));
        assert_eq!(params.net_socket.as_deref(), Some("/tmp/s1/nh.sock"));
    }

    #[tokio::test]
    async fn vz_control_rpc_and_vsock_proxy_handshake() {
        let dir = tempdir().unwrap();
        let ctrl_path = dir.path().join("ctrl.sock");
        let vsock_path = dir.path().join("vsock.sock");

        // Mock control server simulating `slim-emu-vz`.
        let ctrl_listener = UnixListener::bind(&ctrl_path).unwrap();
        let ctrl_task = tokio::spawn(async move {
            let (stream, _) = ctrl_listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader);
            let mut req_line = String::new();
            lines.read_line(&mut req_line).await.unwrap();
            let req: VzRequest = serde_json::from_str(&req_line).unwrap();
            assert_eq!(req, VzRequest::Status);

            let resp = VzResponse::Ok {
                vm_status: Some(VzStatus {
                    state: VzVmState::Running,
                    active_vsock_connections: 1,
                    pid: 12345,
                }),
            };
            let mut out = serde_json::to_string(&resp).unwrap();
            out.push('\n');
            writer.write_all(out.as_bytes()).await.unwrap();
        });

        let resp = VzBackend::send_rpc(&ctrl_path, &VzRequest::Status)
            .await
            .unwrap();
        assert!(matches!(
            resp,
            VzResponse::Ok {
                vm_status: Some(VzStatus {
                    state: VzVmState::Running,
                    ..
                })
            }
        ));
        ctrl_task.await.unwrap();

        // Mock vsock proxy server simulating `slim-emu-vz` VsockProxy.swift.
        let vsock_listener = UnixListener::bind(&vsock_path).unwrap();
        let vsock_task = tokio::spawn(async move {
            // Connection 1: valid ADB port 5555 -> echo payload.
            let (mut s1, _) = vsock_listener.accept().await.unwrap();
            let mut port_buf = [0u8; 4];
            s1.read_exact(&mut port_buf).await.unwrap();
            assert_eq!(u32::from_be_bytes(port_buf), VSOCK_PORT_ADB);
            s1.write_all(&[VSOCK_PROXY_OK]).await.unwrap();
            let mut msg = [0u8; 4];
            s1.read_exact(&mut msg).await.unwrap();
            s1.write_all(&msg).await.unwrap();

            // Connection 2: unsupported port -> error status.
            let (mut s2, _) = vsock_listener.accept().await.unwrap();
            s2.read_exact(&mut port_buf).await.unwrap();
            let err_msg = b"connection refused";
            s2.write_all(&[VSOCK_PROXY_ERR]).await.unwrap();
            s2.write_all(&(err_msg.len() as u16).to_be_bytes())
                .await
                .unwrap();
            s2.write_all(err_msg).await.unwrap();
        });

        let mut ok_stream = VzBackend::connect_vsock_proxy(&vsock_path, VSOCK_PORT_ADB)
            .await
            .unwrap();
        ok_stream.write_all(b"CNXN").await.unwrap();
        let mut echoed = [0u8; 4];
        ok_stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"CNXN");

        let err = VzBackend::connect_vsock_proxy(&vsock_path, 9999)
            .await
            .unwrap_err();
        assert!(matches!(err, VmmError::VsockConnect { port: 9999, .. }));
        vsock_task.await.unwrap();
    }
}
