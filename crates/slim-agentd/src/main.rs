use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use slim_agentd::streamd::serve_stream_unix_socket;
use slim_agentd::vsock_listener::serve_stream_vsock;
use slim_agentd::{run_agentd, AgentConfig, UiBridgeTarget};
use slim_proto::{VSOCK_PORT_AGENT, VSOCK_PORT_STREAM};
use tokio::sync::oneshot;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "slim-agentd",
    version,
    about = "SlimEmu guest agent & on-demand stream daemon"
)]
struct Args {
    /// VirtIO-vsock port to listen on for RPC (ignored when `--unix-socket` is set).
    #[arg(long, default_value_t = VSOCK_PORT_AGENT)]
    vsock_port: u32,

    /// VirtIO-vsock port to listen on for on-demand `:7001` frame streaming (`slim-streamd`).
    #[arg(long, default_value_t = VSOCK_PORT_STREAM)]
    stream_vsock_port: u32,

    /// Optional Unix domain socket path for agent RPC (host/CI testing mode).
    #[arg(long)]
    unix_socket: Option<PathBuf>,

    /// Optional Unix domain socket path for on-demand `:7001` frame streaming (`slim-streamd`).
    #[arg(long)]
    stream_unix_socket: Option<PathBuf>,

    /// SlimUiBridge Unix socket (`@slim_ui_bridge` for abstract socket or filesystem path).
    #[arg(long, default_value = "@slim_ui_bridge")]
    ui_bridge_socket: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let args = Args::parse();
    let ui_bridge = if let Some(name) = args.ui_bridge_socket.strip_prefix('@') {
        UiBridgeTarget::Abstract(name.to_string())
    } else {
        UiBridgeTarget::Path(PathBuf::from(args.ui_bridge_socket))
    };

    let (tx, rx) = oneshot::channel();
    let (stream_tx, stream_rx) = oneshot::channel();

    if let Some(stream_sock) = args.stream_unix_socket {
        let bridge = ui_bridge.clone();
        tokio::spawn(async move {
            let _ = serve_stream_unix_socket(stream_sock, bridge, stream_rx).await;
        });
    } else if args.unix_socket.is_none() {
        let bridge = ui_bridge.clone();
        let stream_port = args.stream_vsock_port;
        tokio::spawn(async move {
            if let Err(err) = serve_stream_vsock(stream_port, bridge, stream_rx).await {
                tracing::warn!(port = stream_port, error = %err, "stream vsock listener exited");
            }
        });
    }

    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = tx.send(());
        let _ = stream_tx.send(());
        tokio::time::sleep(Duration::from_secs(2)).await;
    });

    run_agentd(
        AgentConfig {
            vsock_port: args.vsock_port,
            unix_socket: args.unix_socket,
            ui_bridge,
        },
        rx,
    )
    .await
}
