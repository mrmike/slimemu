use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use slim_proto::{read_json_frame, write_json_frame, DaemonRequest, DaemonResponse, FrameError};
use tokio::net::UnixListener;
use tokio::sync::oneshot;
use tracing::{debug, info, warn};

use crate::manager::LeaseManager;
use crate::reaper::spawn_reaper;

/// Run the `slim-emud` Unix domain socket IPC server + background auto-reaper until shutdown.
pub async fn serve_daemon(
    manager: Arc<LeaseManager>,
    mut external_shutdown: oneshot::Receiver<()>,
) -> Result<()> {
    let socket_path: PathBuf = manager.config().socket_path.clone();
    if let Some(parent) = socket_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let _ = std::fs::remove_file(&socket_path);
    let listener = UnixListener::bind(&socket_path)?;

    let (reaper_tx, reaper_rx) = oneshot::channel();
    let reaper_handle = spawn_reaper(
        Arc::clone(&manager),
        manager.config().reap_interval,
        reaper_rx,
    );

    let (rpc_shutdown_tx, mut rpc_shutdown_rx) = oneshot::channel::<()>();
    let rpc_shutdown_tx = Arc::new(tokio::sync::Mutex::new(Some(rpc_shutdown_tx)));

    info!(socket = %socket_path.display(), "slim-emud listening");

    loop {
        tokio::select! {
            _ = &mut external_shutdown => {
                info!("slim-emud received shutdown signal");
                break;
            }
            _ = &mut rpc_shutdown_rx => {
                info!("slim-emud received RPC shutdown command");
                break;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((mut stream, _)) => {
                        let mgr = Arc::clone(&manager);
                        let shutdown_trigger = Arc::clone(&rpc_shutdown_tx);
                        tokio::spawn(async move {
                            let req: DaemonRequest = match read_json_frame(&mut stream).await {
                                Ok(r) => r,
                                Err(FrameError::UnexpectedEof) => return,
                                Err(err) => {
                                    warn!(error = %err, "failed to read daemon RPC request");
                                    return;
                                }
                            };

                            let resp = dispatch_request(&mgr, req, &shutdown_trigger).await;
                            if let Err(err) = write_json_frame(&mut stream, &resp).await {
                                debug!(error = %err, "failed to write daemon RPC response");
                            }
                        });
                    }
                    Err(err) => {
                        warn!(error = %err, "daemon socket accept failed");
                    }
                }
            }
        }
    }

    let _ = reaper_tx.send(());
    let _ = reaper_handle.await;
    manager.release_all().await;
    let _ = std::fs::remove_file(&socket_path);
    Ok(())
}

async fn dispatch_request(
    mgr: &LeaseManager,
    req: DaemonRequest,
    shutdown_trigger: &tokio::sync::Mutex<Option<oneshot::Sender<()>>>,
) -> DaemonResponse {
    match req {
        DaemonRequest::Acquire { request } => match mgr.acquire(request).await {
            Ok(lease) => DaemonResponse::Lease { lease },
            Err(err) => DaemonResponse::Error {
                code: "acquire_failed".into(),
                message: err.to_string(),
            },
        },
        DaemonRequest::Release { lease_id } => match mgr.release(&lease_id).await {
            Ok(()) => DaemonResponse::Ok,
            Err(err) => DaemonResponse::Error {
                code: "release_failed".into(),
                message: err.to_string(),
            },
        },
        DaemonRequest::Touch { lease_id } => match mgr.touch(&lease_id).await {
            Ok(()) => DaemonResponse::Ok,
            Err(err) => DaemonResponse::Error {
                code: "touch_failed".into(),
                message: err.to_string(),
            },
        },
        DaemonRequest::Inspect { lease_id } => match mgr.inspect(&lease_id).await {
            Ok(lease) => DaemonResponse::Lease { lease },
            Err(err) => DaemonResponse::Error {
                code: "not_found".into(),
                message: err.to_string(),
            },
        },
        DaemonRequest::List => DaemonResponse::Leases {
            leases: mgr.list().await,
        },
        DaemonRequest::Status => DaemonResponse::DaemonStatus {
            info: mgr.status().await,
        },
        DaemonRequest::CheckpointSave { lease_id, name } => {
            match mgr.checkpoint_save(&lease_id, &name).await {
                Ok(path) => DaemonResponse::Checkpoint {
                    lease_id,
                    name,
                    path: path.display().to_string(),
                },
                Err(err) => DaemonResponse::Error {
                    code: "checkpoint_save_failed".into(),
                    message: err.to_string(),
                },
            }
        }
        DaemonRequest::CheckpointRollback { lease_id, name } => {
            match mgr.checkpoint_rollback(&lease_id, &name).await {
                Ok(path) => DaemonResponse::Checkpoint {
                    lease_id,
                    name,
                    path: path.display().to_string(),
                },
                Err(err) => DaemonResponse::Error {
                    code: "checkpoint_rollback_failed".into(),
                    message: err.to_string(),
                },
            }
        }
        DaemonRequest::CheckpointList { lease_id } => match mgr.checkpoint_list(&lease_id).await {
            Ok(names) => DaemonResponse::Checkpoints { names },
            Err(err) => DaemonResponse::Error {
                code: "checkpoint_list_failed".into(),
                message: err.to_string(),
            },
        },
        DaemonRequest::SetNetwork { lease_id, online } => {
            match mgr.set_network(&lease_id, online).await {
                Ok((online, ipv4)) => DaemonResponse::NetworkStatus {
                    lease_id,
                    online,
                    ipv4,
                },
                Err(err) => DaemonResponse::Error {
                    code: "set_network_failed".into(),
                    message: err.to_string(),
                },
            }
        }
        DaemonRequest::NetworkStatus { lease_id } => match mgr.network_status(&lease_id).await {
            Ok((online, ipv4)) => DaemonResponse::NetworkStatus {
                lease_id,
                online,
                ipv4,
            },
            Err(err) => DaemonResponse::Error {
                code: "network_status_failed".into(),
                message: err.to_string(),
            },
        },
        DaemonRequest::PrewarmGolden {
            image,
            ram_mb,
            cpus,
            display,
            offline,
        } => match mgr
            .prewarm_golden(&image, ram_mb, cpus, display, offline)
            .await
        {
            Ok((key, dir)) => DaemonResponse::GoldenReady {
                key,
                dir: dir.display().to_string(),
            },
            Err(err) => DaemonResponse::Error {
                code: "prewarm_failed".into(),
                message: err.to_string(),
            },
        },
        DaemonRequest::Shutdown => {
            if let Some(tx) = shutdown_trigger.lock().await.take() {
                let _ = tx.send(());
            }
            DaemonResponse::Ok
        }
    }
}
