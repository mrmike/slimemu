use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use slim_proto::{Arch, DisplaySpec};
use tracing::debug;

use crate::bundle::ImageBundle;
use crate::cow::{clone_disk, ClonedDisk, CowStrategy};
use crate::error::StorageError;

/// Standard host directories for Slim Android Emulator caches, images, snapshots, and runtime state.
#[derive(Debug, Clone)]
pub struct StoragePaths {
    pub cache_dir: PathBuf,
    pub runtime_dir: PathBuf,
}

impl StoragePaths {
    /// Resolve host-appropriate default directories, honoring `SLIM_EMU_CACHE_DIR` and
    /// `SLIM_EMU_RUNTIME_DIR` overrides.
    pub fn discover() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));

        let cache_dir = std::env::var_os("SLIM_EMU_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                if cfg!(target_os = "macos") {
                    home.join("Library/Caches/slim-emu")
                } else {
                    std::env::var_os("XDG_CACHE_HOME")
                        .map(PathBuf::from)
                        .unwrap_or_else(|| home.join(".cache"))
                        .join("slim-emu")
                }
            });

        let runtime_dir = std::env::var_os("SLIM_EMU_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                if cfg!(target_os = "macos") {
                    cache_dir.join("run")
                } else {
                    std::env::var_os("XDG_RUNTIME_DIR")
                        .map(PathBuf::from)
                        .unwrap_or_else(std::env::temp_dir)
                        .join("slim-emu")
                }
            });

        Self {
            cache_dir,
            runtime_dir,
        }
    }

    pub fn images_dir(&self) -> PathBuf {
        self.cache_dir.join("images")
    }

    pub fn snapshots_dir(&self) -> PathBuf {
        self.cache_dir.join("snapshots")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.cache_dir.join("logs")
    }

    pub fn instances_dir(&self) -> PathBuf {
        self.runtime_dir.join("instances")
    }

    pub fn cids_dir(&self) -> PathBuf {
        self.runtime_dir.join("cids")
    }

    /// Resolve an `--image` argument: either a filesystem path or a named tag under `images_dir()`.
    pub fn resolve_image_path(&self, image_arg: &str) -> PathBuf {
        let candidate = PathBuf::from(image_arg);
        if candidate.exists() {
            candidate
        } else {
            self.images_dir().join(image_arg)
        }
    }
}

/// Deterministic golden snapshot cache key matching Section 5.1 of the architecture spec:
/// `(image_sha256, host_os, arch, ram_mb, display_spec)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SnapshotKey(pub String);

impl SnapshotKey {
    pub fn compute(
        image_fingerprint: &str,
        host_os_version: &str,
        arch: Arch,
        ram_mb: u32,
        display: DisplaySpec,
    ) -> Self {
        Self::compute_for_vm(
            image_fingerprint,
            host_os_version,
            arch,
            ram_mb,
            slim_proto::DEFAULT_CPUS,
            display,
            false,
        )
    }

    /// Compute a snapshot cache key including vCPU count and network mode (`offline`), which
    /// must match identically across save and restore on Apple `Virtualization.framework`.
    pub fn compute_for_vm(
        image_fingerprint: &str,
        host_os_version: &str,
        arch: Arch,
        ram_mb: u32,
        cpus: u32,
        display: DisplaySpec,
        offline: bool,
    ) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(image_fingerprint.as_bytes());
        hasher.update(b"|");
        hasher.update(std::env::consts::OS.as_bytes());
        hasher.update(b"|");
        hasher.update(host_os_version.as_bytes());
        hasher.update(b"|");
        hasher.update(arch.as_str().as_bytes());
        hasher.update(b"|");
        hasher.update(ram_mb.to_string().as_bytes());
        hasher.update(b"|");
        hasher.update(cpus.to_string().as_bytes());
        hasher.update(b"|");
        hasher.update(display.to_string().as_bytes());
        hasher.update(b"|");
        let net_tag: &[u8] = if offline {
            b"offline"
        } else if cfg!(target_os = "macos")
            && !matches!(
                std::env::var("SLIM_EMU_VZ_NET").ok().as_deref(),
                Some("nat") | Some("vmnet")
            )
        {
            b"usernet-v1"
        } else {
            b"nat"
        };
        hasher.update(net_tag);
        let digest = hex::encode(hasher.finalize());
        Self(digest[..24].to_string())
    }

    pub fn dir(&self, paths: &StoragePaths) -> PathBuf {
        paths.snapshots_dir().join(&self.0)
    }
}

/// Ephemeral per-VM disk overlay and runtime workspace.
#[derive(Debug, Clone)]
pub struct InstanceWorkspace {
    pub vm_id: String,
    pub work_dir: PathBuf,
    pub super_img_ro: PathBuf,
    pub userdata: ClonedDisk,
    pub metadata: Option<ClonedDisk>,
    pub serial_log: PathBuf,
}

impl InstanceWorkspace {
    /// Provision a new isolated workspace for `vm_id`, CoW-cloning mutable disks (`userdata` and
    /// optional `metadata`) while sharing the read-only `super.img` directly from the base bundle.
    pub fn prepare(
        paths: &StoragePaths,
        bundle: &ImageBundle,
        vm_id: &str,
        cow_strategy: CowStrategy,
    ) -> Result<Self, StorageError> {
        let work_dir = paths.instances_dir().join(vm_id);
        fs::create_dir_all(&work_dir).map_err(|source| StorageError::Io {
            path: work_dir.clone(),
            source,
        })?;

        let userdata_dst = work_dir.join("userdata.img");
        let userdata = clone_disk(&bundle.userdata_blank, &userdata_dst, cow_strategy)?;
        debug!(
            vm_id,
            method = %userdata.method,
            format = ?userdata.format,
            "provisioned CoW userdata disk"
        );

        let metadata = match &bundle.metadata_blank {
            Some(src) => {
                let dst = work_dir.join("metadata.img");
                let cloned = clone_disk(src, &dst, cow_strategy)?;
                debug!(
                    vm_id,
                    method = %cloned.method,
                    format = ?cloned.format,
                    "provisioned CoW metadata disk"
                );
                Some(cloned)
            }
            None => None,
        };

        let serial_log = work_dir.join("console.log");

        Ok(Self {
            vm_id: vm_id.to_string(),
            work_dir,
            super_img_ro: bundle.super_img.clone(),
            userdata,
            metadata,
            serial_log,
        })
    }

    /// Delete the per-VM overlay directory and all ephemeral sockets/disks.
    pub fn cleanup(&self) -> Result<(), StorageError> {
        cleanup_dir(&self.work_dir)
    }
}

pub fn cleanup_dir(dir: &Path) -> Result<(), StorageError> {
    if dir.exists() {
        fs::remove_dir_all(dir).map_err(|source| StorageError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn instance_workspace_isolates_parallel_vms() {
        let tmp = tempdir().unwrap();
        let img_dir = tmp.path().join("img");
        fs::create_dir_all(&img_dir).unwrap();
        fs::write(img_dir.join("Image"), b"arm64-kernel").unwrap();
        fs::write(img_dir.join("super.img"), b"shared-super").unwrap();
        fs::write(img_dir.join("userdata-blank.img"), b"blank-userdata").unwrap();
        fs::write(img_dir.join("metadata-blank.img"), b"blank-metadata").unwrap();

        let bundle = ImageBundle::open(&img_dir).unwrap();
        let paths = StoragePaths {
            cache_dir: tmp.path().join("cache"),
            runtime_dir: tmp.path().join("run"),
        };

        let ws1 = InstanceWorkspace::prepare(&paths, &bundle, "vm-1", CowStrategy::Auto).unwrap();
        let ws2 = InstanceWorkspace::prepare(&paths, &bundle, "vm-2", CowStrategy::Auto).unwrap();

        assert_eq!(ws1.super_img_ro, ws2.super_img_ro);
        assert_ne!(ws1.userdata.path, ws2.userdata.path);
        assert!(ws1.userdata.path.exists());
        assert!(ws2.userdata.path.exists());

        ws1.cleanup().unwrap();
        assert!(!ws1.work_dir.exists());
        assert!(ws2.work_dir.exists());
        ws2.cleanup().unwrap();
    }

    #[test]
    fn snapshot_key_varies_by_config() {
        let k1 = SnapshotKey::compute("abc", "15.2", Arch::Arm64, 768, DisplaySpec::default());
        let k2 = SnapshotKey::compute("abc", "15.2", Arch::Arm64, 1024, DisplaySpec::default());
        let k3 = SnapshotKey::compute_for_vm(
            "abc",
            "15.2",
            Arch::Arm64,
            768,
            4,
            DisplaySpec::default(),
            false,
        );
        let k4 = SnapshotKey::compute_for_vm(
            "abc",
            "15.2",
            Arch::Arm64,
            768,
            2,
            DisplaySpec::default(),
            true,
        );
        assert_ne!(k1, k2);
        assert_ne!(k1, k3);
        assert_ne!(k1, k4);
        assert_ne!(k3, k4);
        assert_eq!(k1.0.len(), 24);
    }
}
