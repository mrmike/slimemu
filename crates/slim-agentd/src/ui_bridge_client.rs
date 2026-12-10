use std::path::PathBuf;

use slim_proto::{read_json_frame, write_json_frame, UiBridgeRequest, UiBridgeResponse};
use tokio::net::UnixStream;

/// Connection target for the platform-signed `SlimUiBridge` service.
#[derive(Debug, Clone)]
pub enum UiBridgeTarget {
    /// Linux/Android abstract Unix domain socket (e.g. `"slim_ui_bridge"` -> `@slim_ui_bridge`).
    Abstract(String),
    /// Filesystem Unix domain socket path (used in host/macOS tests).
    Path(PathBuf),
}

impl UiBridgeTarget {
    pub async fn connect(&self) -> std::io::Result<UnixStream> {
        match self {
            Self::Path(path) => UnixStream::connect(path).await,
            Self::Abstract(name) => connect_abstract(name).await,
        }
    }

    pub async fn call(&self, req: &UiBridgeRequest) -> Result<UiBridgeResponse, String> {
        let mut stream = self
            .connect()
            .await
            .map_err(|e| format!("failed to connect to SlimUiBridge: {e}"))?;
        write_json_frame(&mut stream, req)
            .await
            .map_err(|e| format!("failed to send request to SlimUiBridge: {e}"))?;
        read_json_frame(&mut stream)
            .await
            .map_err(|e| format!("failed to read response from SlimUiBridge: {e}"))
    }
}

/// Persistent Unix-socket client for high-FPS streaming calls to `SlimUiBridge`.
///
/// Reuses one open connection across frames to avoid per-frame socket and worker-thread churn,
/// transparently reconnecting once if the peer closed the connection.
pub struct PersistentUiBridge {
    target: UiBridgeTarget,
    stream: Option<UnixStream>,
}

impl PersistentUiBridge {
    pub fn new(target: UiBridgeTarget) -> Self {
        Self {
            target,
            stream: None,
        }
    }

    pub async fn call(&mut self, req: &UiBridgeRequest) -> Result<UiBridgeResponse, String> {
        for attempt in 0..2 {
            if self.stream.is_none() {
                let s = self
                    .target
                    .connect()
                    .await
                    .map_err(|e| format!("failed to connect to SlimUiBridge: {e}"))?;
                self.stream = Some(s);
            }
            let stream = self.stream.as_mut().expect("stream initialized above");
            match write_json_frame(stream, req).await {
                Ok(()) => match read_json_frame(stream).await {
                    Ok(resp) => return Ok(resp),
                    Err(err) => {
                        self.stream = None;
                        if attempt == 1 {
                            return Err(format!(
                                "failed to read response from SlimUiBridge: {err}"
                            ));
                        }
                    }
                },
                Err(err) => {
                    self.stream = None;
                    if attempt == 1 {
                        return Err(format!("failed to send request to SlimUiBridge: {err}"));
                    }
                }
            }
        }
        unreachable!("loop always returns on attempt 1")
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
async fn connect_abstract(name: &str) -> std::io::Result<UnixStream> {
    #[cfg(target_os = "android")]
    use std::os::android::net::SocketAddrExt;
    #[cfg(target_os = "linux")]
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixStream as StdUnixStream};

    let addr = SocketAddr::from_abstract_name(name.as_bytes())?;
    let std_stream = StdUnixStream::connect_addr(&addr)?;
    std_stream.set_nonblocking(true)?;
    UnixStream::from_std(std_stream)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
async fn connect_abstract(name: &str) -> std::io::Result<UnixStream> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        format!("abstract Unix socket '@{name}' is only supported on Linux/Android"),
    ))
}
