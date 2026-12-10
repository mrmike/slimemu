//! In-process mock [`VmmBackend`] for deterministic unit & parallel multi-VM integration tests.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

use crate::types::{VmConfig, VmHandle, VmmError};
use crate::{BoxedAsyncStream, VmmBackend};

#[derive(Default)]
pub struct MockVmmBackend {
    running: Arc<Mutex<HashMap<String, VmConfig>>>,
}

impl MockVmmBackend {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl VmmBackend for MockVmmBackend {
    fn name(&self) -> &'static str {
        "mock"
    }

    async fn start(&self, cfg: VmConfig) -> Result<VmHandle, VmmError> {
        let handle = VmHandle {
            id: cfg.id.clone(),
            backend: self.name().to_string(),
            pid: Some(std::process::id()),
            vsock_cid: Some(cfg.vsock_cid),
            control_socket: None,
            vsock_socket: None,
            work_dir: cfg.work_dir.clone(),
        };
        self.running.lock().await.insert(cfg.id.clone(), cfg);
        Ok(handle)
    }

    async fn save_snapshot(&self, handle: &VmHandle, out_dir: &Path) -> Result<(), VmmError> {
        if !self.running.lock().await.contains_key(&handle.id) {
            return Err(VmmError::UnknownVm {
                id: handle.id.clone(),
            });
        }
        tokio::fs::create_dir_all(out_dir).await?;
        tokio::fs::write(out_dir.join("mock.snap"), handle.id.as_bytes()).await?;
        Ok(())
    }

    async fn restore_snapshot(&self, cfg: VmConfig, snap_dir: &Path) -> Result<VmHandle, VmmError> {
        if !snap_dir.join("mock.snap").exists() {
            return Err(VmmError::CommandFailed {
                action: "mock restore_snapshot".to_string(),
                message: "snapshot file missing".to_string(),
            });
        }
        self.start(cfg).await
    }

    async fn stop(&self, handle: &VmHandle) -> Result<(), VmmError> {
        self.running
            .lock()
            .await
            .remove(&handle.id)
            .ok_or_else(|| VmmError::UnknownVm {
                id: handle.id.clone(),
            })?;
        Ok(())
    }

    async fn connect_vsock(
        &self,
        handle: &VmHandle,
        port: u32,
    ) -> Result<BoxedAsyncStream, VmmError> {
        if !self.running.lock().await.contains_key(&handle.id) {
            return Err(VmmError::UnknownVm {
                id: handle.id.clone(),
            });
        }

        let (client, mut server) = tokio::io::duplex(4096);
        let vm_id = handle.id.clone();

        // Echoes back `<vm_id>:<port>:<incoming_bytes>` to prove strict per-VM routing isolation.
        tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            loop {
                match server.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut reply = format!("{vm_id}:{port}:").into_bytes();
                        reply.extend_from_slice(&buf[..n]);
                        if server.write_all(&reply).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });

        Ok(Box::new(client))
    }
}
