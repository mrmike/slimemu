use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// VirtIO-vsock port for `adbd` (TCP 127.0.0.1:<port> -> vsock :5555).
pub const VSOCK_PORT_ADB: u32 = 5555;

/// VirtIO-vsock port for `slim-agentd` binary RPC.
pub const VSOCK_PORT_AGENT: u32 = 7000;

/// VirtIO-vsock port for on-demand screen frame streaming (`slim-streamd`).
pub const VSOCK_PORT_STREAM: u32 = 7001;

/// Default VM RAM allocation in MiB (architecture target: 512–1024 MiB, default 768 MiB).
pub const DEFAULT_RAM_MB: u32 = 768;

/// Default vCPU count per VM instance.
pub const DEFAULT_CPUS: u32 = 2;

/// Default display width in pixels.
pub const DEFAULT_DISPLAY_WIDTH: u32 = 720;

/// Default display height in pixels.
pub const DEFAULT_DISPLAY_HEIGHT: u32 = 1280;

/// Default display pixel density in DPI.
pub const DEFAULT_DISPLAY_DPI: u32 = 320;

#[derive(Debug, Error)]
pub enum ParseSpecError {
    #[error("unsupported architecture '{0}' (expected 'arm64' or 'x86_64')")]
    InvalidArch(String),
    #[error(
        "invalid display specification '{0}' (expected 'WxH' or 'WxH@DPI', e.g. '720x1280@320')"
    )]
    InvalidDisplay(String),
    #[error("invalid port forward '{0}' (expected 'HOST_PORT:GUEST_PORT', e.g. '8080:8080')")]
    InvalidPortForward(String),
}

/// Guest / host CPU architecture supported by Slim Android Emulator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arch {
    Arm64,
    #[serde(rename = "x86_64")]
    X86_64,
}

impl Arch {
    /// Detect the current host CPU architecture.
    pub fn host() -> Result<Self, ParseSpecError> {
        match std::env::consts::ARCH {
            "aarch64" | "arm64" => Ok(Self::Arm64),
            "x86_64" => Ok(Self::X86_64),
            other => Err(ParseSpecError::InvalidArch(other.to_string())),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Arm64 => "arm64",
            Self::X86_64 => "x86_64",
        }
    }
}

impl fmt::Display for Arch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Arch {
    type Err = ParseSpecError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "arm64" | "aarch64" => Ok(Self::Arm64),
            "x86_64" | "amd64" => Ok(Self::X86_64),
            _ => Err(ParseSpecError::InvalidArch(s.to_string())),
        }
    }
}

/// Virtual display geometry passed to the VMM and guest kernel cmdline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DisplaySpec {
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
}

impl Default for DisplaySpec {
    fn default() -> Self {
        Self {
            width: DEFAULT_DISPLAY_WIDTH,
            height: DEFAULT_DISPLAY_HEIGHT,
            dpi: DEFAULT_DISPLAY_DPI,
        }
    }
}

impl fmt::Display for DisplaySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}@{}", self.width, self.height, self.dpi)
    }
}

impl FromStr for DisplaySpec {
    type Err = ParseSpecError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        let (dims, dpi) = match trimmed.split_once('@') {
            Some((d, dpi_str)) => {
                let dpi = dpi_str
                    .parse::<u32>()
                    .map_err(|_| ParseSpecError::InvalidDisplay(s.to_string()))?;
                (d, dpi)
            }
            None => (trimmed, DEFAULT_DISPLAY_DPI),
        };

        let (w_str, h_str) = dims
            .split_once('x')
            .or_else(|| dims.split_once('X'))
            .ok_or_else(|| ParseSpecError::InvalidDisplay(s.to_string()))?;

        let width = w_str
            .parse::<u32>()
            .map_err(|_| ParseSpecError::InvalidDisplay(s.to_string()))?;
        let height = h_str
            .parse::<u32>()
            .map_err(|_| ParseSpecError::InvalidDisplay(s.to_string()))?;

        if width == 0 || height == 0 || dpi == 0 {
            return Err(ParseSpecError::InvalidDisplay(s.to_string()));
        }

        Ok(Self { width, height, dpi })
    }
}

/// Host-to-guest TCP port forward rule for rootless NAT networking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PortForward {
    pub host_port: u16,
    pub guest_port: u16,
}

impl fmt::Display for PortForward {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.host_port, self.guest_port)
    }
}

impl FromStr for PortForward {
    type Err = ParseSpecError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (h, g) = s
            .trim()
            .split_once(':')
            .ok_or_else(|| ParseSpecError::InvalidPortForward(s.to_string()))?;
        let host_port = h
            .parse::<u16>()
            .map_err(|_| ParseSpecError::InvalidPortForward(s.to_string()))?;
        let guest_port = g
            .parse::<u16>()
            .map_err(|_| ParseSpecError::InvalidPortForward(s.to_string()))?;
        if host_port == 0 || guest_port == 0 {
            return Err(ParseSpecError::InvalidPortForward(s.to_string()));
        }
        Ok(Self {
            host_port,
            guest_port,
        })
    }
}

/// Networking mode for a VM instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum NetworkMode {
    /// Rootless NAT with outbound internet and host loopback access (`10.0.2.2`).
    Nat {
        #[serde(default)]
        port_forwards: Vec<PortForward>,
    },
    /// Hermetic CI mode: omits the `virtio-net` device completely.
    Offline,
}

impl Default for NetworkMode {
    fn default() -> Self {
        Self::Nat {
            port_forwards: Vec::new(),
        }
    }
}

/// On-disk format for a VirtIO block image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskFormat {
    Raw,
    Qcow2,
}

/// Deterministic bundle metadata stored in `manifest.json` alongside VM images.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageManifest {
    pub version: String,
    pub api_level: u32,
    pub arch: Arch,
    pub kernel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initramfs: Option<String>,
    pub super_img: String,
    pub userdata_blank: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_blank: Option<String>,
    #[serde(default = "default_ram_mb")]
    pub default_ram_mb: u32,
    #[serde(default)]
    pub default_display: DisplaySpec,
    /// Optional map of relative filename -> lowercase hex SHA-256 digest.
    #[serde(default)]
    pub sha256: std::collections::BTreeMap<String, String>,
    /// Optional extra kernel command-line tokens specific to this image (e.g. Cuttlefish hardware flags).
    #[serde(default)]
    pub kernel_cmdline: Vec<String>,
}

fn default_ram_mb() -> u32 {
    DEFAULT_RAM_MB
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_arch() {
        assert_eq!("arm64".parse::<Arch>().unwrap(), Arch::Arm64);
        assert_eq!("aarch64".parse::<Arch>().unwrap(), Arch::Arm64);
        assert_eq!("x86_64".parse::<Arch>().unwrap(), Arch::X86_64);
        assert_eq!("amd64".parse::<Arch>().unwrap(), Arch::X86_64);
        assert!("riscv64".parse::<Arch>().is_err());
    }

    #[test]
    fn parse_display_spec() {
        assert_eq!(
            "720x1280@320".parse::<DisplaySpec>().unwrap(),
            DisplaySpec {
                width: 720,
                height: 1280,
                dpi: 320
            }
        );
        assert_eq!(
            "1080X2400".parse::<DisplaySpec>().unwrap(),
            DisplaySpec {
                width: 1080,
                height: 2400,
                dpi: DEFAULT_DISPLAY_DPI
            }
        );
        assert!("0x1280@320".parse::<DisplaySpec>().is_err());
        assert!("bad".parse::<DisplaySpec>().is_err());
    }

    #[test]
    fn parse_port_forward() {
        assert_eq!(
            "8080:9090".parse::<PortForward>().unwrap(),
            PortForward {
                host_port: 8080,
                guest_port: 9090
            }
        );
        assert!("0:80".parse::<PortForward>().is_err());
        assert!("8080".parse::<PortForward>().is_err());
    }
}
