use std::path::PathBuf;
use std::time::Duration;

use slim_proto::DEFAULT_RAM_MB;
use slim_storage::{CowStrategy, StoragePaths};
use slim_vmm::BackendKind;

/// Resolve the default `slim-emud` Unix domain socket path (Section 7):
/// - Linux: `$XDG_RUNTIME_DIR/slim-emu.sock` (or `/tmp/slim-emu.sock` fallback)
/// - macOS: `~/Library/Caches/slim-emu/daemon.sock`
///
/// Overridable via `SLIM_EMU_DAEMON_SOCKET`.
pub fn default_daemon_socket() -> PathBuf {
    if let Some(p) = std::env::var_os("SLIM_EMU_DAEMON_SOCKET") {
        return PathBuf::from(p);
    }

    if cfg!(target_os = "macos") {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        home.join("Library/Caches/slim-emu/daemon.sock")
    } else if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") {
        PathBuf::from(xdg).join("slim-emu.sock")
    } else {
        std::env::temp_dir().join("slim-emu.sock")
    }
}

/// Detect total host physical RAM in MiB (used for Section 7 default concurrency & RAM governor).
pub fn detect_host_ram_mb() -> u32 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") {
            for line in meminfo.lines() {
                if let Some(rest) = line.strip_prefix("MemTotal:") {
                    if let Some(kb_str) = rest.split_whitespace().next() {
                        if let Ok(kb) = kb_str.parse::<u64>() {
                            return (kb / 1024).clamp(512, u32::MAX as u64) as u32;
                        }
                    }
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
        {
            if out.status.success() {
                if let Ok(bytes) = String::from_utf8_lossy(&out.stdout).trim().parse::<u64>() {
                    return (bytes / (1024 * 1024)).clamp(512, u32::MAX as u64) as u32;
                }
            }
        }
    }

    8192
}

/// Configuration for [`crate::LeaseManager`] and `slim-emud`.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub socket_path: PathBuf,
    pub paths: StoragePaths,
    pub backend_kind: BackendKind,
    pub cow_strategy: CowStrategy,
    pub max_instances: usize,
    pub max_total_ram_mb: u32,
    pub default_idle_ttl: Duration,
    pub default_max_lease_ttl: Duration,
    pub reap_interval: Duration,
    pub boot_timeout: Duration,
    /// When `true`, skips `adb connect` / `adb disconnect` and vsock readiness waits (mock tests).
    pub skip_guest_probes: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        let host_ram_mb = detect_host_ram_mb();
        // Section 7 formula: min(8, floor(host_ram * 0.5 / default_vm_ram))
        let half_ram = (host_ram_mb / 2).max(DEFAULT_RAM_MB);
        let max_instances = ((half_ram / DEFAULT_RAM_MB) as usize).clamp(1, 8);
        Self {
            socket_path: default_daemon_socket(),
            paths: StoragePaths::discover(),
            backend_kind: BackendKind::Auto,
            cow_strategy: CowStrategy::Auto,
            max_instances,
            max_total_ram_mb: half_ram,
            default_idle_ttl: Duration::from_secs(15 * 60),
            default_max_lease_ttl: Duration::from_secs(2 * 60 * 60),
            reap_interval: Duration::from_secs(3),
            boot_timeout: Duration::from_secs(120),
            skip_guest_probes: false,
        }
    }
}
