//! In-guest Rust agent daemon (`slim-agentd`, Section 6.2).
//!
//! Listens on `AF_VSOCK` port `7000` inside the Android guest (or a Unix domain socket during host
//! integration testing) and serves length-prefixed JSON RPC frames (`AgentRequest`/`AgentResponse`).
//!
//! Non-UI operations (`ping`, `sync_clock`, `exec_shell`, `push_file`/`pull_file`, `install_apk`,
//! `launch_app`, `clear_app_data`, `logcat`) execute directly in native Rust, while UI operations
//! (`ui_tree`, `screenshot`, `input`, `wait_for_element`) proxy over Unix socket (`@slim_ui_bridge`)
//! to the platform-signed `SlimUiBridge` service.

pub mod handler;
pub mod streamd;
pub mod ui_bridge_client;
pub mod vsock_listener;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use slim_proto::{read_json_frame, write_json_frame, AgentRequest, FrameError, VSOCK_PORT_AGENT};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixListener;
use tokio::sync::oneshot;
use tracing::{debug, info, warn};

pub use handler::AgentHandler;
pub use ui_bridge_client::UiBridgeTarget;

/// Runtime configuration for `slim-agentd`.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// Listen on `AF_VSOCK` port (default `7000`) when `unix_socket` is `None`.
    pub vsock_port: u32,
    /// Optional Unix domain socket path instead of `AF_VSOCK` (for host/CI testing).
    pub unix_socket: Option<PathBuf>,
    /// Target socket for `SlimUiBridge` (default: abstract `@slim_ui_bridge` on Linux/Android).
    pub ui_bridge: UiBridgeTarget,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            vsock_port: VSOCK_PORT_AGENT,
            unix_socket: None,
            ui_bridge: UiBridgeTarget::Abstract("slim_ui_bridge".to_string()),
        }
    }
}

/// Serve a single connected host <-> guest framed RPC stream until EOF.
pub async fn serve_connection<S>(mut stream: S, handler: Arc<AgentHandler>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let req: AgentRequest = match read_json_frame(&mut stream).await {
            Ok(req) => req,
            Err(FrameError::UnexpectedEof) => {
                debug!("agent RPC client disconnected");
                break;
            }
            Err(err) => {
                warn!(error = %err, "failed to decode agent RPC frame");
                break;
            }
        };

        let resp = handler.handle(req).await;
        if let Err(err) = write_json_frame(&mut stream, &resp).await {
            warn!(error = %err, "failed to write agent RPC response");
            break;
        }
    }
}

/// Run `slim-agentd` on a Unix domain socket until `shutdown` resolves.
pub async fn serve_unix_socket(
    socket_path: PathBuf,
    handler: Arc<AgentHandler>,
    mut shutdown: oneshot::Receiver<()>,
) -> Result<()> {
    let _ = std::fs::remove_file(&socket_path);
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let listener = UnixListener::bind(&socket_path)?;
    info!(socket = %socket_path.display(), "slim-agentd listening on Unix socket");

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                info!("slim-agentd shutting down");
                break;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let h = Arc::clone(&handler);
                        tokio::spawn(async move {
                            serve_connection(stream, h).await;
                        });
                    }
                    Err(err) => {
                        warn!(error = %err, "unix socket accept failed");
                    }
                }
            }
        }
    }
    let _ = std::fs::remove_file(&socket_path);
    Ok(())
}

/// Run `slim-agentd` according to [`AgentConfig`].
pub async fn run_agentd(config: AgentConfig, shutdown: oneshot::Receiver<()>) -> Result<()> {
    let handler = Arc::new(AgentHandler::new(config.ui_bridge, Instant::now()));
    if let Some(unix_path) = config.unix_socket {
        serve_unix_socket(unix_path, handler, shutdown).await
    } else {
        vsock_listener::serve_vsock(config.vsock_port, handler, shutdown).await
    }
}
