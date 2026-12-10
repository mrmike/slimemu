use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use slim_daemon::{
    ensure_daemon_running, serve_daemon, DaemonClient, DaemonConfig, DaemonSessionProvider,
    LeaseManager,
};
use slim_mcp::{run_stdio_server, SessionProvider};
use slim_proto::{AcquireRequest, DaemonRequest, DaemonResponse, DisplaySpec};
use slim_vmm::{BackendKind, CrosvmBackend, VmmBackend, VzBackend};
use tokio::sync::oneshot;

pub async fn daemon_start(
    socket: &Path,
    max_instances: Option<usize>,
    max_total_ram_mb: Option<u32>,
    backend_kind: BackendKind,
) -> Result<()> {
    let mut cfg = DaemonConfig {
        socket_path: socket.to_path_buf(),
        backend_kind,
        ..DaemonConfig::default()
    };
    if let Some(m) = max_instances {
        cfg.max_instances = m;
    }
    if let Some(r) = max_total_ram_mb {
        cfg.max_total_ram_mb = r;
    }

    let backend: Arc<dyn VmmBackend> = match cfg.backend_kind.resolve()? {
        BackendKind::Crosvm => Arc::new(CrosvmBackend::with_defaults()),
        BackendKind::Vz => Arc::new(VzBackend::with_defaults()),
        BackendKind::Auto => unreachable!("resolved above"),
    };

    let manager = Arc::new(LeaseManager::new(cfg, backend));
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = tx.send(());
    });
    serve_daemon(manager, rx).await
}

pub async fn daemon_stop(socket: &Path) -> Result<()> {
    let client = DaemonClient::new(socket);
    client.shutdown().await?;
    println!("Stopped slim-emud at {}", socket.display());
    Ok(())
}

pub async fn daemon_status(socket: &Path, as_json: bool) -> Result<()> {
    let client = DaemonClient::new(socket);
    let st = client.status().await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&st)?);
    } else {
        println!("slim-emud status (PID {})", st.pid);
        println!("  Socket:           {}", st.socket_path);
        println!(
            "  Active Leases:    {}/{}",
            st.active_leases, st.max_instances
        );
        println!(
            "  Guest RAM Used:   {}/{} MiB",
            st.used_ram_mb, st.max_total_ram_mb
        );
        println!("  Golden Snapshots: {}", st.golden_snapshots);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn lease_acquire(
    socket: &Path,
    image: String,
    ram_mb: Option<u32>,
    cpus: Option<u32>,
    display: Option<DisplaySpec>,
    offline: bool,
    ttl_secs: Option<u64>,
    wait_secs: u64,
    no_snapshot: bool,
    as_json: bool,
) -> Result<()> {
    let client = ensure_daemon_running(socket).await?;
    let lease = client
        .acquire(AcquireRequest {
            image,
            ram_mb,
            cpus,
            display,
            offline,
            owner_pid: None,
            idle_ttl_secs: ttl_secs,
            max_lease_ttl_secs: None,
            wait_timeout_secs: wait_secs,
            use_golden_snapshot: !no_snapshot,
        })
        .await?;

    if as_json {
        println!("{}", serde_json::to_string_pretty(&lease)?);
    } else {
        println!("Acquired lease: {}", lease.lease_id);
        println!("  ADB Serial:   {}", lease.adb_serial);
        println!("  Agent Socket: {}", lease.agent_socket);
        println!(
            "  Snapshot:     {}",
            if lease.restored_from_snapshot {
                "restored"
            } else {
                "cold-boot"
            }
        );
        println!("  Export:       export ANDROID_SERIAL={}", lease.adb_serial);
    }
    Ok(())
}

pub async fn lease_release(socket: &Path, lease_id: &str) -> Result<()> {
    let client = DaemonClient::new(socket);
    client.release(lease_id).await?;
    println!("Released lease {lease_id}");
    Ok(())
}

pub async fn lease_list(socket: &Path, as_json: bool) -> Result<()> {
    let client = DaemonClient::new(socket);
    let leases = client.list().await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&leases)?);
        return Ok(());
    }
    if leases.is_empty() {
        println!("No active leases.");
        return Ok(());
    }
    for l in leases {
        println!(
            "{}  adb={}  ram={}MiB  backend={}  snap={}  checkpoints={:?}",
            l.lease_id, l.adb_serial, l.ram_mb, l.backend, l.restored_from_snapshot, l.checkpoints
        );
    }
    Ok(())
}

pub async fn checkpoint_save(socket: &Path, lease_id: &str, name: &str) -> Result<()> {
    let client = DaemonClient::new(socket);
    let path = client.checkpoint_save(lease_id, name).await?;
    println!("Saved checkpoint '{name}' for {lease_id} at {path}");
    Ok(())
}

pub async fn checkpoint_rollback(socket: &Path, lease_id: &str, name: &str) -> Result<()> {
    let client = DaemonClient::new(socket);
    let path = client.checkpoint_rollback(lease_id, name).await?;
    println!("Rolled back {lease_id} to checkpoint '{name}' ({path})");
    Ok(())
}

pub async fn checkpoint_list(socket: &Path, lease_id: &str) -> Result<()> {
    let client = DaemonClient::new(socket);
    let names = client.checkpoint_list(lease_id).await?;
    for n in names {
        println!("{n}");
    }
    Ok(())
}

async fn resolve_lease_id(client: &DaemonClient, lease_id: Option<&str>) -> Result<String> {
    if let Some(id) = lease_id {
        return Ok(id.to_string());
    }
    let leases = client.list().await?;
    match leases.as_slice() {
        [single] => Ok(single.lease_id.clone()),
        [] => anyhow::bail!(
            "no active leases in slim-emud (acquire a lease or pass --agent-socket <path>)"
        ),
        many => {
            let ids: Vec<&str> = many.iter().map(|l| l.lease_id.as_str()).collect();
            anyhow::bail!(
                "multiple active leases ({}); specify <lease_id> explicitly",
                ids.join(", ")
            )
        }
    }
}

pub async fn network_set(
    socket: &Path,
    lease_id: Option<&str>,
    online: bool,
    as_json: bool,
) -> Result<()> {
    let client = DaemonClient::new(socket);
    let resolved = resolve_lease_id(&client, lease_id).await?;
    let (is_online, ipv4) = client.set_network(&resolved, online).await?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "lease_id": resolved,
                "online": is_online,
                "ipv4": ipv4,
            }))?
        );
    } else if is_online {
        match ipv4 {
            Some(ip) => println!("Network online for {resolved} (eth0 ipv4={ip})"),
            None => println!("Network online for {resolved}"),
        }
    } else {
        println!("Network offline for {resolved}");
    }
    Ok(())
}

pub async fn network_status(socket: &Path, lease_id: Option<&str>, as_json: bool) -> Result<()> {
    let client = DaemonClient::new(socket);
    let resolved = resolve_lease_id(&client, lease_id).await?;
    let (is_online, ipv4) = client.network_status(&resolved).await?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "lease_id": resolved,
                "online": is_online,
                "ipv4": ipv4,
            }))?
        );
    } else if is_online {
        match ipv4 {
            Some(ip) => println!("{resolved}: online (eth0 ipv4={ip})"),
            None => println!("{resolved}: online (no ipv4 assigned yet)"),
        }
    } else {
        println!("{resolved}: offline");
    }
    Ok(())
}

pub async fn snapshot_prewarm(
    socket: &Path,
    image: String,
    ram_mb: Option<u32>,
    cpus: Option<u32>,
    display: Option<DisplaySpec>,
    offline: bool,
) -> Result<()> {
    let client = ensure_daemon_running(socket).await?;
    match client
        .call(&DaemonRequest::PrewarmGolden {
            image,
            ram_mb,
            cpus,
            display,
            offline,
        })
        .await?
    {
        DaemonResponse::GoldenReady { key, dir } => {
            println!("Golden snapshot ready: key={key} dir={dir}");
            Ok(())
        }
        other => anyhow::bail!("unexpected response: {other:?}"),
    }
}

pub async fn run_mcp_via_daemon(
    socket: &Path,
    default_image: String,
    default_offline: bool,
) -> Result<()> {
    let client = ensure_daemon_running(socket).await?;
    let provider: Arc<dyn SessionProvider> = Arc::new(DaemonSessionProvider::new(
        client,
        default_image,
        default_offline,
    ));
    run_stdio_server(provider).await
}
