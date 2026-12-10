use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use slim_proto::VSOCK_PORT_ADB;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::{oneshot, RwLock};
use tokio::task::JoinHandle;
use tokio::time::{sleep, Instant};
use tracing::{debug, info, warn};

use crate::types::{VmHandle, VmmError};
use crate::VmmBackend;

/// Localhost TCP-to-vsock bridge forwarding `127.0.0.1:<port>` to guest `adbd` over
/// `virtio-vsock` port `5555` (Section 2, 5, 6.1).
///
/// Binding port `0` allocates a collision-free ephemeral port per VM instance so parallel Android
/// VMs expose completely isolated `ANDROID_SERIAL=127.0.0.1:<port>` endpoints.
pub struct AdbBridge {
    local_addr: SocketAddr,
    handle: Arc<RwLock<VmHandle>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl AdbBridge {
    /// Start forwarding `127.0.0.1:<requested_port>` (or an ephemeral port if `0`) to guest
    /// `virtio-vsock` port `5555`.
    pub async fn start(
        backend: Arc<dyn VmmBackend>,
        handle: VmHandle,
        requested_port: u16,
    ) -> Result<Self, VmmError> {
        Self::start_for_port(backend, handle, requested_port, VSOCK_PORT_ADB).await
    }

    /// Start forwarding `127.0.0.1:<requested_port>` to an arbitrary guest `vsock_port`.
    pub async fn start_for_port(
        backend: Arc<dyn VmmBackend>,
        handle: VmHandle,
        requested_port: u16,
        vsock_port: u32,
    ) -> Result<Self, VmmError> {
        let bind_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, requested_port));
        let listener = TcpListener::bind(bind_addr).await?;
        let local_addr = listener.local_addr()?;

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let vm_id = handle.id.clone();
        let shared_handle = Arc::new(RwLock::new(handle));
        let task_handle = Arc::clone(&shared_handle);

        info!(
            vm_id = %vm_id,
            adb_serial = %local_addr,
            vsock_port,
            "ADB TCP-to-vsock bridge listening"
        );

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => {
                        debug!(vm_id = %vm_id, "ADB bridge shutting down");
                        break;
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((mut tcp_stream, peer)) => {
                                let _ = tcp_stream.set_nodelay(true);
                                let backend = Arc::clone(&backend);
                                let current_handle = task_handle.read().await.clone();
                                tokio::spawn(async move {
                                    match backend.connect_vsock(&current_handle, vsock_port).await {
                                        Ok(mut vsock_stream) => {
                                            debug!(vm_id = %current_handle.id, %peer, vsock_port, "bridged TCP <-> vsock");
                                            if let Err(err) = tokio::io::copy_bidirectional(&mut tcp_stream, &mut vsock_stream).await {
                                                debug!(vm_id = %current_handle.id, error = %err, "TCP <-> vsock stream closed");
                                            }
                                        }
                                        Err(err) => {
                                            warn!(vm_id = %current_handle.id, %peer, error = %err, "failed to open guest vsock stream");
                                        }
                                    }
                                });
                            }
                            Err(err) => {
                                warn!(vm_id = %vm_id, error = %err, "ADB bridge accept failed");
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            local_addr,
            handle: shared_handle,
            shutdown_tx: Some(shutdown_tx),
            task: Some(task),
        })
    }

    /// Atomically swap the underlying [`VmHandle`] (e.g. after checkpoint rollback or snapshot restore).
    pub async fn update_handle(&self, new_handle: VmHandle) {
        *self.handle.write().await = new_handle;
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn port(&self) -> u16 {
        self.local_addr.port()
    }

    /// Standard `ANDROID_SERIAL` string (e.g. `"127.0.0.1:41235"`).
    pub fn adb_serial(&self) -> String {
        self.local_addr.to_string()
    }

    /// Stop accepting new connections and terminate the bridge listener task.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for AdbBridge {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Poll `backend.connect_vsock(handle, port)` until the guest service accepts connections or
/// `timeout` expires.
pub async fn wait_for_vsock_port(
    backend: &dyn VmmBackend,
    handle: &VmHandle,
    port: u32,
    timeout: Duration,
) -> Result<(), VmmError> {
    let deadline = Instant::now() + timeout;
    let mut attempt = 0u32;
    while Instant::now() < deadline {
        attempt += 1;
        match backend.connect_vsock(handle, port).await {
            Ok(stream) => {
                drop(stream);
                debug!(vm_id = %handle.id, port, attempt, "guest vsock port ready");
                return Ok(());
            }
            Err(err) => {
                debug!(vm_id = %handle.id, port, attempt, error = %err, "waiting for guest vsock port");
                let interval = if attempt <= 20 {
                    Duration::from_millis(50)
                } else {
                    Duration::from_millis(250)
                };
                sleep(interval).await;
            }
        }
    }
    Err(VmmError::Timeout {
        what: format!("guest vsock port {port} on VM '{}'", handle.id),
    })
}

/// Best-effort `adb connect <serial>` so `adb devices` lists the VM immediately.
pub async fn adb_connect(serial: &str) -> Result<String, VmmError> {
    let output = Command::new("adb")
        .arg("connect")
        .arg(serial)
        .output()
        .await?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if output.status.success() {
        Ok(stdout)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(VmmError::CommandFailed {
            action: format!("adb connect {serial}"),
            message: format!("{stdout} {stderr}").trim().to_string(),
        })
    }
}

/// Best-effort `adb disconnect <serial>` during VM teardown.
pub async fn adb_disconnect(serial: &str) {
    let _ = Command::new("adb")
        .arg("disconnect")
        .arg(serial)
        .output()
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::MockVmmBackend;
    use crate::types::{DiskSpec, VmConfig, VmDisks};
    use slim_proto::{Arch, DiskFormat, DisplaySpec, NetworkMode};
    use std::path::PathBuf;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    fn mock_cfg(id: &str, cid: u32) -> VmConfig {
        VmConfig {
            id: id.to_string(),
            arch: Arch::Arm64,
            ram_mb: 768,
            cpus: 2,
            display: DisplaySpec::default(),
            kernel: PathBuf::from("/mock/Image"),
            initramfs: None,
            disks: VmDisks {
                super_img: DiskSpec {
                    path: PathBuf::from("/mock/super.img"),
                    read_only: true,
                    format: DiskFormat::Raw,
                },
                userdata_img: DiskSpec {
                    path: PathBuf::from(format!("/mock/{id}/userdata.img")),
                    read_only: false,
                    format: DiskFormat::Raw,
                },
                metadata_img: None,
                extra_disks: Vec::new(),
            },
            network: NetworkMode::default(),
            guest_ip: None,
            vsock_cid: cid,
            work_dir: PathBuf::from(format!("/mock/{id}")),
            serial_log: PathBuf::from(format!("/mock/{id}/console.log")),
            enable_balloon: true,
            extra_cmdline: Vec::new(),
        }
    }

    #[tokio::test]
    async fn parallel_vms_have_isolated_adb_serials_and_streams() {
        let backend: Arc<dyn VmmBackend> = Arc::new(MockVmmBackend::new());

        let h1 = backend.start(mock_cfg("vm-alpha", 3)).await.unwrap();
        let h2 = backend.start(mock_cfg("vm-beta", 4)).await.unwrap();

        wait_for_vsock_port(
            backend.as_ref(),
            &h1,
            VSOCK_PORT_ADB,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        wait_for_vsock_port(
            backend.as_ref(),
            &h2,
            VSOCK_PORT_ADB,
            Duration::from_secs(2),
        )
        .await
        .unwrap();

        let b1 = AdbBridge::start(Arc::clone(&backend), h1.clone(), 0)
            .await
            .unwrap();
        let b2 = AdbBridge::start(Arc::clone(&backend), h2.clone(), 0)
            .await
            .unwrap();

        assert_ne!(b1.port(), b2.port());
        assert_ne!(b1.adb_serial(), b2.adb_serial());

        // Verify each TCP serial routes exclusively to its own VM's vsock port 5555.
        let mut c1 = TcpStream::connect(b1.local_addr()).await.unwrap();
        let mut c2 = TcpStream::connect(b2.local_addr()).await.unwrap();

        c1.write_all(b"ping").await.unwrap();
        c2.write_all(b"ping").await.unwrap();

        let mut buf1 = [0u8; 64];
        let mut buf2 = [0u8; 64];
        let n1 = c1.read(&mut buf1).await.unwrap();
        let n2 = c2.read(&mut buf2).await.unwrap();

        assert_eq!(&buf1[..n1], b"vm-alpha:5555:ping");
        assert_eq!(&buf2[..n2], b"vm-beta:5555:ping");

        b1.shutdown().await;
        b2.shutdown().await;
        backend.stop(&h1).await.unwrap();
        backend.stop(&h2).await.unwrap();
    }
}
