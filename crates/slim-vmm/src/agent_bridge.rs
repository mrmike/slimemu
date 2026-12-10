use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::net::UnixListener;
use tokio::sync::{oneshot, RwLock};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::types::{VmHandle, VmmError};
use crate::VmmBackend;

/// Local Unix-socket-to-vsock bridge exposing guest vsock ports (`:7000` `slim-agentd` or `:7001`
/// `slim-streamd`) at a stable per-lease Unix socket path.
///
/// Supports live [`VsockUnixBridge::update_handle`] swaps so checkpoint rollback or snapshot
/// restore preserves the client's socket path while reconnecting cleanly over fresh vsock channels.
pub struct VsockUnixBridge {
    socket_path: PathBuf,
    handle: Arc<RwLock<VmHandle>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl VsockUnixBridge {
    pub async fn start(
        backend: Arc<dyn VmmBackend>,
        handle: VmHandle,
        socket_path: impl AsRef<Path>,
        vsock_port: u32,
    ) -> Result<Self, VmmError> {
        let socket_path = socket_path.as_ref().to_path_buf();
        if let Some(parent) = socket_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)?;

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let vm_id = handle.id.clone();
        let shared_handle = Arc::new(RwLock::new(handle));
        let task_handle = Arc::clone(&shared_handle);
        let cleanup_path = socket_path.clone();

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => {
                        debug!(vm_id = %vm_id, vsock_port, "vsock Unix bridge shutting down");
                        break;
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((mut unix_stream, _)) => {
                                let backend = Arc::clone(&backend);
                                let current_handle = task_handle.read().await.clone();
                                tokio::spawn(async move {
                                    match backend.connect_vsock(&current_handle, vsock_port).await {
                                        Ok(mut vsock_stream) => {
                                            if let Err(err) = tokio::io::copy_bidirectional(&mut unix_stream, &mut vsock_stream).await {
                                                debug!(vm_id = %current_handle.id, vsock_port, error = %err, "Unix <-> vsock stream closed");
                                            }
                                        }
                                        Err(err) => {
                                            warn!(vm_id = %current_handle.id, vsock_port, error = %err, "failed to connect guest vsock port");
                                        }
                                    }
                                });
                            }
                            Err(err) => {
                                warn!(vm_id = %vm_id, error = %err, "Unix bridge accept failed");
                            }
                        }
                    }
                }
            }
            let _ = std::fs::remove_file(&cleanup_path);
        });

        Ok(Self {
            socket_path,
            handle: shared_handle,
            shutdown_tx: Some(shutdown_tx),
            task: Some(task),
        })
    }

    pub async fn update_handle(&self, new_handle: VmHandle) {
        *self.handle.write().await = new_handle;
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

impl Drop for VsockUnixBridge {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}
