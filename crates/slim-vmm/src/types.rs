use std::fmt;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use slim_proto::{Arch, DiskFormat, DisplaySpec, NetworkMode, VSOCK_PORT_ADB};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum VmmError {
    #[error("unsupported platform or backend: {0}")]
    UnsupportedPlatform(String),
    #[error("missing required VMM binary '{binary}': {hint}")]
    MissingBinary { binary: String, hint: String },
    #[error("KVM device /dev/kvm is not accessible: {0}")]
    KvmUnavailable(String),
    #[error("virtio-vsock device /dev/vhost-vsock is not accessible: {0}")]
    VsockUnavailable(String),
    #[error("VM '{id}' is not running or unknown")]
    UnknownVm { id: String },
    #[error("failed to start VM '{id}': {message}")]
    StartFailed { id: String, message: String },
    #[error("VMM command '{action}' failed: {message}")]
    CommandFailed { action: String, message: String },
    #[error("unsupported operation '{action}': {message}")]
    UnsupportedOperation { action: String, message: String },
    #[error("vsock connection to port {port} failed: {message}")]
    VsockConnect { port: u32, message: String },
    #[error("timed out waiting for {what}")]
    Timeout { what: String },
    #[error("no available vsock CID in range {min}..={max}")]
    CidExhausted { min: u32, max: u32 },
    #[error("invalid backend '{0}' (expected auto, crosvm, or vz)")]
    InvalidBackend(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

/// VMM backend selector.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    #[default]
    Auto,
    Crosvm,
    Vz,
}

impl BackendKind {
    /// Resolve `Auto` into the native VMM backend for the current OS.
    pub fn resolve(self) -> Result<Self, VmmError> {
        match self {
            Self::Auto => {
                if cfg!(target_os = "macos") {
                    Ok(Self::Vz)
                } else if cfg!(target_os = "linux") {
                    Ok(Self::Crosvm)
                } else {
                    Err(VmmError::UnsupportedPlatform(
                        std::env::consts::OS.to_string(),
                    ))
                }
            }
            other => Ok(other),
        }
    }
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Crosvm => f.write_str("crosvm"),
            Self::Vz => f.write_str("vz"),
        }
    }
}

impl FromStr for BackendKind {
    type Err = VmmError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "crosvm" | "kvm" => Ok(Self::Crosvm),
            "vz" | "macos" | "virtualization" => Ok(Self::Vz),
            _ => Err(VmmError::InvalidBackend(s.to_string())),
        }
    }
}

/// VirtIO block device attachment specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskSpec {
    pub path: PathBuf,
    pub read_only: bool,
    pub format: DiskFormat,
}

/// Shared VirtIO block device map (Section 3.1):
/// - `vda`: Read-only `super.img` (shared host page cache)
/// - `vdb`: Read-write CoW-cloned `userdata.img`
/// - `vdc`: Optional read-write CoW-cloned `metadata.img`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmDisks {
    pub super_img: DiskSpec,
    pub userdata_img: DiskSpec,
    pub metadata_img: Option<DiskSpec>,
    #[serde(default)]
    pub extra_disks: Vec<DiskSpec>,
}

impl VmDisks {
    /// Return all attached disks in deterministic VirtIO device order (`vda`, `vdb`, `vdc`, ...).
    pub fn ordered(&self) -> Vec<&DiskSpec> {
        let mut out = vec![&self.super_img, &self.userdata_img];
        if let Some(meta) = &self.metadata_img {
            out.push(meta);
        }
        out.extend(self.extra_disks.iter());
        out
    }
}

/// Complete configuration required to start or restore a VM instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmConfig {
    pub id: String,
    pub arch: Arch,
    pub ram_mb: u32,
    pub cpus: u32,
    pub display: DisplaySpec,
    pub kernel: PathBuf,
    pub initramfs: Option<PathBuf>,
    pub disks: VmDisks,
    pub network: NetworkMode,
    /// Optional per-VM guest IPv4 address assigned by the host userspace NAT gateway.
    #[serde(default)]
    pub guest_ip: Option<Ipv4Addr>,
    /// Unique guest vsock CID (`>= 3`) used by Linux `crosvm` (ignored on macOS `VZVirtualMachine`).
    pub vsock_cid: u32,
    pub work_dir: PathBuf,
    pub serial_log: PathBuf,
    pub enable_balloon: bool,
    /// Optional extra kernel command-line parameters appended after the SlimEmu defaults.
    pub extra_cmdline: Vec<String>,
}

/// Handle to a running VM instance returned by [`crate::VmmBackend::start`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmHandle {
    pub id: String,
    pub backend: String,
    pub pid: Option<u32>,
    pub vsock_cid: Option<u32>,
    pub control_socket: Option<PathBuf>,
    pub vsock_socket: Option<PathBuf>,
    pub work_dir: PathBuf,
}

/// Build the shared VirtIO Android kernel command line (Section 3.1 & 3.3).
pub fn build_kernel_cmdline(cfg: &VmConfig) -> String {
    let mut parts: Vec<String> = vec![
        "console=hvc0".to_string(),
        "panic=-1".to_string(),
        "androidboot.console=hvc0".to_string(),
        format!("androidboot.slim.width={}", cfg.display.width),
        format!("androidboot.slim.height={}", cfg.display.height),
        format!("androidboot.slim.dpi={}", cfg.display.dpi),
        format!("androidboot.adb.vsock_port={VSOCK_PORT_ADB}"),
    ];

    // Allow images/users to override `androidboot.boot_devices` (e.g. via manifest or bootconfig).
    // - ARM64: Apple Virtualization.framework (`40000000.pci`) and Linux ARM64 crosvm (`10000.pci`)
    //   expose VirtIO-PCI under `/sys/devices/platform/<addr>.pci/...`, matched by platform name.
    // - x86_64: Linux crosvm exposes VirtIO-PCI directly under `/sys/devices/pci0000:00/0000:00:XX.0/...`
    //   without a `/platform/` segment, so AOSP first-stage `init` requires the explicit PCI slot
    //   path (`pci0000:00/0000:00:XX.0`) to create `/dev/block/by-name/*` symlinks.
    let has_boot_devices_override = cfg
        .extra_cmdline
        .iter()
        .any(|arg| arg.starts_with("androidboot.boot_devices="));
    if !has_boot_devices_override {
        match cfg.arch {
            Arch::X86_64 => {
                let slots: Vec<String> = (1..=10)
                    .map(|slot| format!("pci0000:00/0000:00:{slot:02x}.0"))
                    .collect();
                parts.push(format!(
                    "androidboot.boot_devices={},pci0000:00,virtio-pci",
                    slots.join(",")
                ));
            }
            Arch::Arm64 => {
                parts.push(
                    "androidboot.boot_devices=40000000.pci,pci0000:00,10000.pci,virtio-pci"
                        .to_string(),
                );
            }
        }
    }

    if matches!(cfg.network, NetworkMode::Offline) {
        parts.push("androidboot.slim.offline=1".to_string());
    }

    // Only inject default `androidboot.hardware` if the image or user didn't supply one
    // (e.g. when booting a prebuilt Cuttlefish image with `androidboot.hardware=cutf_cvm`).
    let has_hardware_override = cfg
        .extra_cmdline
        .iter()
        .any(|arg| arg.starts_with("androidboot.hardware="));
    if !has_hardware_override {
        parts.push("androidboot.hardware=slim_virtio".to_string());
    }

    let has_nobootanim = cfg
        .extra_cmdline
        .iter()
        .any(|arg| arg.starts_with("ro.boot.nobootanim="));
    if !has_nobootanim {
        parts.push("ro.boot.nobootanim=1".to_string());
    }

    parts.extend(cfg.extra_cmdline.iter().cloned());
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use slim_proto::DEFAULT_RAM_MB;

    fn sample_cfg(extra: Vec<String>, network: NetworkMode) -> VmConfig {
        VmConfig {
            id: "test-vm".into(),
            arch: Arch::Arm64,
            ram_mb: DEFAULT_RAM_MB,
            cpus: 2,
            display: DisplaySpec::default(),
            kernel: PathBuf::from("/images/Image"),
            initramfs: Some(PathBuf::from("/images/initramfs.img")),
            disks: VmDisks {
                super_img: DiskSpec {
                    path: PathBuf::from("/images/super.img"),
                    read_only: true,
                    format: DiskFormat::Raw,
                },
                userdata_img: DiskSpec {
                    path: PathBuf::from("/run/userdata.img"),
                    read_only: false,
                    format: DiskFormat::Raw,
                },
                metadata_img: None,
                extra_disks: Vec::new(),
            },
            network,
            guest_ip: None,
            vsock_cid: 3,
            work_dir: PathBuf::from("/run/test-vm"),
            serial_log: PathBuf::from("/run/test-vm/console.log"),
            enable_balloon: true,
            extra_cmdline: extra,
        }
    }

    #[test]
    fn kernel_cmdline_includes_display_vsock_and_offline_flag() {
        let cfg = sample_cfg(Vec::new(), NetworkMode::Offline);
        let cmdline = build_kernel_cmdline(&cfg);
        assert!(cmdline.contains("androidboot.slim.width=720"));
        assert!(cmdline.contains("androidboot.slim.height=1280"));
        assert!(cmdline.contains("androidboot.slim.dpi=320"));
        assert!(cmdline.contains("androidboot.adb.vsock_port=5555"));
        assert!(cmdline.contains("androidboot.slim.offline=1"));
        assert!(cmdline.contains("androidboot.hardware=slim_virtio"));
        assert!(cmdline
            .contains("androidboot.boot_devices=40000000.pci,pci0000:00,10000.pci,virtio-pci"));
    }

    #[test]
    fn kernel_cmdline_respects_cuttlefish_hardware_and_boot_devices_override() {
        let cfg = sample_cfg(
            vec![
                "androidboot.hardware=cutf_cvm".into(),
                "androidboot.boot_devices=40000000.pci".into(),
            ],
            NetworkMode::default(),
        );
        let cmdline = build_kernel_cmdline(&cfg);
        assert!(cmdline.contains("androidboot.hardware=cutf_cvm"));
        assert!(!cmdline.contains("androidboot.hardware=slim_virtio"));
        assert!(cmdline.contains("androidboot.boot_devices=40000000.pci"));
        assert!(!cmdline.contains("40000000.pci,pci0000:00"));
    }

    #[test]
    fn kernel_cmdline_x86_64_includes_crosvm_pci_slots() {
        let mut cfg = sample_cfg(Vec::new(), NetworkMode::Offline);
        cfg.arch = Arch::X86_64;
        let cmdline = build_kernel_cmdline(&cfg);
        assert!(cmdline.contains("androidboot.boot_devices=pci0000:00/0000:00:01.0,"));
        assert!(cmdline.contains("pci0000:00/0000:00:0a.0,pci0000:00,virtio-pci"));
    }
}
