//! Linux/Android `AF_VSOCK` server listeners for `slim-agentd` (port 7000) and `slim-streamd` (port 7001).

use std::sync::Arc;

use anyhow::Result;
use tokio::sync::oneshot;

use crate::handler::AgentHandler;
use crate::ui_bridge_client::UiBridgeTarget;

#[cfg(any(target_os = "linux", target_os = "android"))]
pub async fn serve_vsock(
    port: u32,
    handler: Arc<AgentHandler>,
    shutdown: oneshot::Receiver<()>,
) -> Result<()> {
    imp::serve_vsock_with(port, "slim-agentd", shutdown, move |stream| {
        let h = Arc::clone(&handler);
        async move {
            crate::serve_connection(stream, h).await;
        }
    })
    .await
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub async fn serve_stream_vsock(
    port: u32,
    ui_bridge: UiBridgeTarget,
    shutdown: oneshot::Receiver<()>,
) -> Result<()> {
    imp::serve_vsock_with(port, "slim-streamd", shutdown, move |stream| {
        let bridge = ui_bridge.clone();
        async move {
            crate::streamd::serve_stream_connection(stream, bridge).await;
        }
    })
    .await
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    use std::io::{self, Read, Write};
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};

    use anyhow::Result;
    use tokio::io::unix::AsyncFd;
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::sync::oneshot;
    use tracing::{info, warn};

    struct RawFdWrapper(OwnedFd);
    impl AsFd for RawFdWrapper {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.0.as_fd()
        }
    }
    impl AsRawFd for RawFdWrapper {
        fn as_raw_fd(&self) -> RawFd {
            self.0.as_raw_fd()
        }
    }

    pub(super) struct AcceptedVsock {
        inner: AsyncFd<RawFdWrapper>,
    }

    impl Read for &RawFdWrapper {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            // SAFETY: Valid open socket fd and writable slice.
            let n = unsafe {
                libc::read(
                    self.0.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        }
    }

    impl Write for &RawFdWrapper {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            // SAFETY: Valid open socket fd and readable slice.
            let n = unsafe {
                libc::send(
                    self.0.as_raw_fd(),
                    buf.as_ptr().cast::<libc::c_void>(),
                    buf.len(),
                    libc::MSG_NOSIGNAL,
                )
            };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl AsyncRead for AcceptedVsock {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            loop {
                let mut guard = match self.inner.poll_read_ready(cx) {
                    Poll::Ready(Ok(g)) => g,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => return Poll::Pending,
                };
                let unfilled = buf.initialize_unfilled();
                match guard.try_io(|inner| inner.get_ref().read(unfilled)) {
                    Ok(Ok(n)) => {
                        buf.advance(n);
                        return Poll::Ready(Ok(()));
                    }
                    Ok(Err(e)) => return Poll::Ready(Err(e)),
                    Err(_) => continue,
                }
            }
        }
    }

    impl AsyncWrite for AcceptedVsock {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            loop {
                let mut guard = match self.inner.poll_write_ready(cx) {
                    Poll::Ready(Ok(g)) => g,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => return Poll::Pending,
                };
                match guard.try_io(|inner| inner.get_ref().write(buf)) {
                    Ok(res) => return Poll::Ready(res),
                    Err(_) => continue,
                }
            }
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            // SAFETY: Valid open socket fd.
            let _ = unsafe { libc::shutdown(self.inner.as_raw_fd(), libc::SHUT_WR) };
            Poll::Ready(Ok(()))
        }
    }

    pub(super) async fn serve_vsock_with<F, Fut>(
        port: u32,
        label: &'static str,
        mut shutdown: oneshot::Receiver<()>,
        on_client: F,
    ) -> Result<()>
    where
        F: Fn(AcceptedVsock) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        // SAFETY: Standard Linux/Android AF_VSOCK listener socket.
        let raw_fd = unsafe {
            libc::socket(
                libc::AF_VSOCK,
                libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                0,
            )
        };
        if raw_fd < 0 {
            anyhow::bail!("socket(AF_VSOCK) failed: {}", io::Error::last_os_error());
        }
        // SAFETY: Exclusively owned fd returned by socket().
        let listener_owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        // SAFETY: POD C struct zero-initialization.
        let mut addr: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
        addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        addr.svm_cid = libc::VMADDR_CID_ANY;
        addr.svm_port = port;

        // SAFETY: Valid bound fd and sockaddr_vm.
        let rc = unsafe {
            libc::bind(
                listener_owned.as_raw_fd(),
                (&addr as *const libc::sockaddr_vm).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            anyhow::bail!(
                "bind(AF_VSOCK:{port}) failed: {}",
                io::Error::last_os_error()
            );
        }
        // SAFETY: Valid socket fd.
        if unsafe { libc::listen(listener_owned.as_raw_fd(), 32) } < 0 {
            anyhow::bail!(
                "listen(AF_VSOCK:{port}) failed: {}",
                io::Error::last_os_error()
            );
        }

        // SAFETY: `RawFdWrapper` owns the listening fd for the lifetime of `AsyncFd`.
        let async_listener = unsafe { AsyncFd::register(RawFdWrapper(listener_owned)) }?;
        let on_client = Arc::new(on_client);
        info!(port, service = label, "listening on AF_VSOCK");

        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    info!(service = label, "vsock listener shutting down");
                    break;
                }
                ready = async_listener.readable() => {
                    let mut guard = ready?;
                    loop {
                        let client_fd = unsafe {
                            libc::accept4(
                                async_listener.as_raw_fd(),
                                std::ptr::null_mut(),
                                std::ptr::null_mut(),
                                libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                            )
                        };
                        if client_fd < 0 {
                            let err = io::Error::last_os_error();
                            if err.kind() == io::ErrorKind::WouldBlock {
                                guard.clear_ready();
                                break;
                            }
                            warn!(error = %err, service = label, "accept4(AF_VSOCK) failed");
                            break;
                        }
                        // SAFETY: Newly accepted exclusively owned socket fd.
                        let owned = unsafe { OwnedFd::from_raw_fd(client_fd) };
                        match unsafe { AsyncFd::register(RawFdWrapper(owned)) } {
                            Ok(inner) => {
                                let cb = Arc::clone(&on_client);
                                tokio::spawn(async move {
                                    cb(AcceptedVsock { inner }).await;
                                });
                            }
                            Err(err) => warn!(error = %err, service = label, "failed to register accepted vsock client"),
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub async fn serve_vsock(
    _port: u32,
    _handler: Arc<AgentHandler>,
    _shutdown: oneshot::Receiver<()>,
) -> Result<()> {
    anyhow::bail!("AF_VSOCK listener is only supported on Linux/Android; use --unix-socket on host")
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub async fn serve_stream_vsock(
    _port: u32,
    _ui_bridge: UiBridgeTarget,
    _shutdown: oneshot::Receiver<()>,
) -> Result<()> {
    anyhow::bail!(
        "AF_VSOCK stream listener is only supported on Linux/Android; use --stream-unix-socket on host"
    )
}
