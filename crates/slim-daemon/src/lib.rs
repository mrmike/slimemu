//! Host orchestrator daemon (`slim-emud`, Sections 5 & 7 of `docs/architecture.md`).
//!
//! Responsibilities:
//! - Exclusive emulator leases with RAM & concurrency caps and optional wait queue
//! - Local golden snapshot generation & fast restore with post-restore vsock reconnect + clock sync
//!   and automatic cold-boot fallback
//! - Mid-session named checkpoints (`checkpoint save` / `checkpoint rollback`)
//! - Automatic orphan reaping via `owner_pid` liveness checks (`kill(pid, 0)`) and idle/max TTLs
//! - Unix domain socket IPC server & client + `slim_mcp::SessionProvider` integration

pub mod client;
pub mod config;
pub mod manager;
pub mod reaper;
pub mod server;

pub use client::{ensure_daemon_running, DaemonClient, DaemonSessionProvider};
pub use config::{default_daemon_socket, detect_host_ram_mb, DaemonConfig};
pub use manager::LeaseManager;
pub use reaper::{is_pid_alive, spawn_reaper};
pub use server::serve_daemon;
