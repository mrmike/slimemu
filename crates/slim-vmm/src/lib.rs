//! Cross-platform Virtual Machine Monitor abstraction for Slim Android Emulator.
//!
//! Provides a unified [`VmmBackend`] trait implemented by:
//! - [`CrosvmBackend`]: Linux KVM via `crosvm` with rootless networking and `AF_VSOCK`
//! - [`VzBackend`]: macOS Apple Silicon via the `slim-emu-vz` Swift helper (`Virtualization.framework`)
//!
//! Also provides [`AdbBridge`] to forward `127.0.0.1:<port>` TCP connections to guest `adbd`
//! over `virtio-vsock` port 5555, and [`CidAllocator`] for collision-free Linux vsock CIDs.

pub mod adb_bridge;
pub mod agent_bridge;
pub mod agent_client;
pub mod cid;
pub mod crosvm;
#[cfg(any(test, feature = "mock"))]
pub mod mock;
pub mod types;
pub mod usernet;
pub mod vsock_linux;
pub mod vz;

use std::path::Path;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite};

pub use adb_bridge::{adb_connect, adb_disconnect, wait_for_vsock_port, AdbBridge};
pub use agent_bridge::VsockUnixBridge;
pub use agent_client::{AgentClient, AgentEndpoint, INLINE_APK_MAX_BYTES, STREAM_CHUNK_BYTES};
pub use cid::{CidAllocator, CidLease, FIRST_GUEST_CID};
pub use crosvm::{CrosvmBackend, CrosvmConfig, NetHelperKind};
pub use types::{
    build_kernel_cmdline, BackendKind, DiskSpec, VmConfig, VmDisks, VmHandle, VmmError,
};
pub use usernet::{UserNetConfig, UserNetGateway, UserNetHandle};
pub use vz::{VzBackend, VzBackendConfig};

/// Bidirectional asynchronous byte stream returned by [`VmmBackend::connect_vsock`].
pub trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

/// Type-erased async vsock stream.
pub type BoxedAsyncStream = Box<dyn AsyncStream>;

/// Unified cross-platform VMM backend trait (Section 4 of `docs/architecture.md`).
#[async_trait]
pub trait VmmBackend: Send + Sync {
    /// Human-readable backend identifier (e.g. `"crosvm"`, `"vz"`).
    fn name(&self) -> &'static str;

    /// Boot a VM with the given hardware configuration.
    async fn start(&self, cfg: VmConfig) -> Result<VmHandle, VmmError>;

    /// Pause and save a VM snapshot (memory + device state) into `out_dir`.
    async fn save_snapshot(&self, handle: &VmHandle, out_dir: &Path) -> Result<(), VmmError>;

    /// Suspend guest vCPUs and devices (e.g. to keep mutable disks quiescent during snapshot copy).
    ///
    /// Default implementation is a no-op for backends whose `save_snapshot` already pauses the VM.
    async fn suspend(&self, _handle: &VmHandle) -> Result<(), VmmError> {
        Ok(())
    }

    /// Resume guest vCPUs and devices after [`VmmBackend::suspend`].
    async fn resume(&self, _handle: &VmHandle) -> Result<(), VmmError> {
        Ok(())
    }

    /// Restore a VM from a previously saved snapshot in `snap_dir`.
    async fn restore_snapshot(&self, cfg: VmConfig, snap_dir: &Path) -> Result<VmHandle, VmmError>;

    /// Cleanly stop a running VM and any associated helper processes.
    async fn stop(&self, handle: &VmHandle) -> Result<(), VmmError>;

    /// Open a host-to-guest `virtio-vsock` stream to `port` (e.g. `5555` for ADB, `7000` for agent).
    async fn connect_vsock(
        &self,
        handle: &VmHandle,
        port: u32,
    ) -> Result<BoxedAsyncStream, VmmError>;
}
