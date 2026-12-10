use std::sync::Arc;
use std::time::Duration;

use slim_daemon::{serve_daemon, DaemonClient, DaemonConfig, DaemonSessionProvider, LeaseManager};
use slim_mcp::{AcquireSessionRequest, SessionProvider};
use slim_proto::AcquireRequest;
use slim_storage::{CowStrategy, StoragePaths};
use slim_vmm::mock::MockVmmBackend;
use tempfile::tempdir;
use tokio::sync::oneshot;

#[tokio::test]
async fn daemon_unix_ipc_and_mcp_session_provider_e2e() {
    let tmp = tempdir().unwrap();
    let img_dir = tmp.path().join("android-36");
    std::fs::create_dir_all(&img_dir).unwrap();
    std::fs::write(img_dir.join("Image"), b"kernel").unwrap();
    std::fs::write(img_dir.join("super.img"), b"super").unwrap();
    std::fs::write(img_dir.join("userdata-blank.img"), b"userdata").unwrap();

    let sock_path = tmp.path().join("slim-emud.sock");
    let cfg = DaemonConfig {
        socket_path: sock_path.clone(),
        paths: StoragePaths {
            cache_dir: tmp.path().join("cache"),
            runtime_dir: tmp.path().join("run"),
        },
        cow_strategy: CowStrategy::FullCopy,
        max_instances: 4,
        max_total_ram_mb: 4096,
        reap_interval: Duration::from_millis(100),
        skip_guest_probes: true,
        ..DaemonConfig::default()
    };

    let manager = Arc::new(LeaseManager::new(cfg, Arc::new(MockVmmBackend::new())));
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server_task = tokio::spawn(async move { serve_daemon(manager, shutdown_rx).await });

    // Wait for daemon Unix socket to bind.
    let client = DaemonClient::new(&sock_path);
    for _ in 0..50 {
        if client.status().await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let st = client.status().await.unwrap();
    assert_eq!(st.active_leases, 0);
    assert_eq!(st.max_instances, 4);

    // Acquire via MCP DaemonSessionProvider + save/rollback checkpoint + release.
    let provider = DaemonSessionProvider::new(client.clone(), img_dir.to_str().unwrap(), true);
    let sess = provider
        .acquire(AcquireSessionRequest::default())
        .await
        .unwrap();
    assert_eq!(client.list().await.unwrap().len(), 1);

    let saved = provider
        .checkpoint_save(&sess.lease_id, "after-login")
        .await
        .unwrap();
    assert_eq!(saved["saved"], true);

    let rolled = provider
        .checkpoint_rollback(&sess.lease_id, "after-login")
        .await
        .unwrap();
    assert_eq!(rolled["rolled_back"], true);

    provider.release(&sess.lease_id).await.unwrap();
    assert_eq!(client.list().await.unwrap().len(), 0);

    // Direct acquire with dead PID gets auto-reaped by background reaper within <500ms!
    let mut child = std::process::Command::new("sh")
        .args(["-c", "exit 0"])
        .spawn()
        .unwrap();
    let dead_pid = child.id();
    let _ = child.wait();

    let _orphan = client
        .acquire(AcquireRequest {
            image: img_dir.to_str().unwrap().into(),
            owner_pid: Some(dead_pid),
            ..Default::default()
        })
        .await
        .unwrap();

    let mut reaped = false;
    for _ in 0..20 {
        if client.list().await.unwrap().is_empty() {
            reaped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        reaped,
        "background auto-reaper should destroy dead-PID lease"
    );

    client.shutdown().await.unwrap();
    let _ = shutdown_tx.send(());
    server_task.await.unwrap().unwrap();
}
