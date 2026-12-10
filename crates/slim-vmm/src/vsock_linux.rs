//! Native Linux `AF_VSOCK` async stream implementation backed by Tokio `AsyncFd`.

#[cfg(target_os = "linux")]
mod imp {
    use std::io::{self, Read, Write};
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use tokio::io::unix::AsyncFd;
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    use crate::types::VmmError;

    struct RawVsockFd(OwnedFd);

    impl AsFd for RawVsockFd {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.0.as_fd()
        }
    }

    impl AsRawFd for RawVsockFd {
        fn as_raw_fd(&self) -> RawFd {
            self.0.as_raw_fd()
        }
    }

    impl Read for &RawVsockFd {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            // SAFETY: valid open socket fd and valid writable buffer slice.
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

    impl Write for &RawVsockFd {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            // SAFETY: valid open socket fd and valid readable buffer slice.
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

    /// Asynchronous Linux `AF_VSOCK` stream connected to `(cid, port)`.
    pub struct VsockStream {
        inner: AsyncFd<RawVsockFd>,
    }

    impl VsockStream {
        /// Open a non-blocking `AF_VSOCK` connection to guest `(cid, port)`.
        pub async fn connect(cid: u32, port: u32) -> Result<Self, VmmError> {
            // SAFETY: Creating a standard Linux AF_VSOCK socket.
            let raw_fd = unsafe {
                libc::socket(
                    libc::AF_VSOCK,
                    libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                    0,
                )
            };
            if raw_fd < 0 {
                return Err(VmmError::VsockConnect {
                    port,
                    message: format!("socket(AF_VSOCK) failed: {}", io::Error::last_os_error()),
                });
            }
            // SAFETY: `raw_fd` was just returned by `socket()` and is exclusively owned here.
            let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };

            // SAFETY: `sockaddr_vm` is a POD C struct; zero-initialization clears reserved/padding fields.
            let mut addr: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
            addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
            addr.svm_port = port;
            addr.svm_cid = cid;

            // SAFETY: `owned` is an open socket fd and `addr` is a valid `sockaddr_vm`.
            let rc = unsafe {
                libc::connect(
                    owned.as_raw_fd(),
                    (&addr as *const libc::sockaddr_vm).cast::<libc::sockaddr>(),
                    std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
                )
            };

            // SAFETY: `RawVsockFd` owns the `OwnedFd` exclusively and keeps the descriptor open
            // and unmodified until `AsyncFd` drops and deregisters it from the reactor.
            let async_fd = unsafe { AsyncFd::register(RawVsockFd(owned)) }.map_err(|e| {
                VmmError::VsockConnect {
                    port,
                    message: format!("failed to register vsock fd with tokio: {e}"),
                }
            })?;

            if rc == 0 {
                return Ok(Self { inner: async_fd });
            }

            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINPROGRESS) {
                return Err(VmmError::VsockConnect {
                    port,
                    message: format!("connect(cid={cid}, port={port}) failed: {err}"),
                });
            }

            // Wait for the non-blocking connect handshake to complete.
            let _guard = async_fd
                .writable()
                .await
                .map_err(|e| VmmError::VsockConnect {
                    port,
                    message: format!("awaiting vsock connect writable failed: {e}"),
                })?;

            let mut so_error: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: `getsockopt(SO_ERROR)` writes a single `c_int` into `so_error`.
            let opt_rc = unsafe {
                libc::getsockopt(
                    async_fd.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_ERROR,
                    (&mut so_error as *mut libc::c_int).cast::<libc::c_void>(),
                    &mut len,
                )
            };
            if opt_rc < 0 {
                return Err(VmmError::VsockConnect {
                    port,
                    message: format!(
                        "getsockopt(SO_ERROR) failed: {}",
                        io::Error::last_os_error()
                    ),
                });
            }
            if so_error != 0 {
                return Err(VmmError::VsockConnect {
                    port,
                    message: format!(
                        "connect(cid={cid}, port={port}) failed: {}",
                        io::Error::from_raw_os_error(so_error)
                    ),
                });
            }

            Ok(Self { inner: async_fd })
        }
    }

    impl AsyncRead for VsockStream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            loop {
                let mut guard = match self.inner.poll_read_ready(cx) {
                    Poll::Ready(Ok(guard)) => guard,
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
                    Err(_would_block) => continue,
                }
            }
        }
    }

    impl AsyncWrite for VsockStream {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            loop {
                let mut guard = match self.inner.poll_write_ready(cx) {
                    Poll::Ready(Ok(guard)) => guard,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => return Poll::Pending,
                };

                match guard.try_io(|inner| inner.get_ref().write(buf)) {
                    Ok(result) => return Poll::Ready(result),
                    Err(_would_block) => continue,
                }
            }
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            // SAFETY: Valid open socket fd.
            let rc = unsafe { libc::shutdown(self.inner.as_raw_fd(), libc::SHUT_WR) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ENOTCONN) {
                    return Poll::Ready(Ok(()));
                }
                return Poll::Ready(Err(err));
            }
            Poll::Ready(Ok(()))
        }
    }
}

#[cfg(target_os = "linux")]
pub use imp::VsockStream;

#[cfg(not(target_os = "linux"))]
pub struct VsockStream;

#[cfg(not(target_os = "linux"))]
impl VsockStream {
    pub async fn connect(_cid: u32, _port: u32) -> Result<Self, crate::types::VmmError> {
        Err(crate::types::VmmError::UnsupportedPlatform(
            "Linux AF_VSOCK is only available on Linux".to_string(),
        ))
    }
}
