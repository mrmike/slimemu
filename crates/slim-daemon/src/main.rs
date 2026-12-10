use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use slim_daemon::{serve_daemon, DaemonConfig, LeaseManager};
use slim_storage::CowStrategy;
use slim_vmm::{BackendKind, CrosvmBackend, VmmBackend, VzBackend};
use tokio::sync::oneshot;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "slim-emud",
    version,
    about = "Slim Android Emulator local lease manager & snapshot daemon"
)]
struct Args {
    /// Unix socket path for daemon IPC.
    #[arg(long)]
    socket: Option<PathBuf>,

    /// Maximum concurrent VM instances.
    #[arg(long)]
    max_instances: Option<usize>,

    /// Maximum total guest RAM budget in MiB.
    #[arg(long)]
    max_total_ram_mb: Option<u32>,

    /// Default idle lease TTL in seconds.
    #[arg(long)]
    idle_ttl_secs: Option<u64>,

    /// VMM backend (`auto`, `crosvm`, `vz`).
    #[arg(long, default_value_t = BackendKind::Auto)]
    backend: BackendKind,

    /// CoW disk cloning strategy (`auto`, `clonefile`, `reflink`, `qcow2`, `copy`).
    #[arg(long, default_value_t = CowStrategy::Auto)]
    cow: CowStrategy,
}

#[tokio::main]
async fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let args = Args::parse();
    let mut cfg = DaemonConfig::default();
    if let Some(s) = args.socket {
        cfg.socket_path = s;
    }
    if let Some(m) = args.max_instances {
        cfg.max_instances = m;
    }
    if let Some(r) = args.max_total_ram_mb {
        cfg.max_total_ram_mb = r;
    }
    if let Some(ttl) = args.idle_ttl_secs {
        cfg.default_idle_ttl = Duration::from_secs(ttl);
    }
    cfg.backend_kind = args.backend;
    cfg.cow_strategy = args.cow;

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
