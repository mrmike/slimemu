use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use slim_proto::{Arch, DisplaySpec};

use crate::cow::{clone_disk, ClonedDisk, CowStrategy};
use crate::error::StorageError;
use crate::store::{cleanup_dir, SnapshotKey, StoragePaths};

/// Metadata persisted alongside a local host-generated golden VM snapshot (Section 5.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoldenSnapshotMeta {
    pub key: String,
    pub image_fingerprint: String,
    pub host_os: String,
    pub host_os_version: String,
    pub arch: Arch,
    pub ram_mb: u32,
    pub display: DisplaySpec,
    pub created_at_unix: u64,
}

/// On-disk golden snapshot bundle containing VMM state + post-boot base disks.
#[derive(Debug, Clone)]
pub struct GoldenSnapshotEntry {
    pub dir: PathBuf,
    pub vm_state_dir: PathBuf,
    pub userdata_img: PathBuf,
    pub metadata_img: Option<PathBuf>,
    pub meta: GoldenSnapshotMeta,
}

/// Manages locally generated golden snapshots under `<cache_dir>/snapshots/<key>/`.
#[derive(Debug, Clone)]
pub struct GoldenSnapshotStore {
    paths: StoragePaths,
}

impl GoldenSnapshotStore {
    pub fn new(paths: StoragePaths) -> Self {
        Self { paths }
    }

    pub fn entry_dir(&self, key: &SnapshotKey) -> PathBuf {
        key.dir(&self.paths)
    }

    /// Look up a valid committed golden snapshot for `key`.
    pub fn lookup(&self, key: &SnapshotKey) -> Option<GoldenSnapshotEntry> {
        let dir = self.entry_dir(key);
        let meta_path = dir.join("golden.json");
        let vm_state_dir = dir.join("vm_state");
        let userdata_img = dir.join("userdata.img");

        if !meta_path.is_file() || !vm_state_dir.is_dir() || !userdata_img.is_file() {
            return None;
        }

        let raw = fs::read_to_string(&meta_path).ok()?;
        let meta: GoldenSnapshotMeta = serde_json::from_str(&raw).ok()?;
        let metadata_candidate = dir.join("metadata.img");
        let metadata_img = metadata_candidate.is_file().then_some(metadata_candidate);

        Some(GoldenSnapshotEntry {
            dir,
            vm_state_dir,
            userdata_img,
            metadata_img,
            meta,
        })
    }

    /// Commit a freshly captured golden snapshot (`vm_state_dir` + CoW-cloned `userdata`/`metadata`).
    pub fn commit(
        &self,
        key: &SnapshotKey,
        meta: GoldenSnapshotMeta,
        source_vm_state_dir: &Path,
        source_userdata: &Path,
        source_metadata: Option<&Path>,
        cow_strategy: CowStrategy,
    ) -> Result<GoldenSnapshotEntry, StorageError> {
        let dir = self.entry_dir(key);
        let _ = cleanup_dir(&dir);
        fs::create_dir_all(&dir).map_err(|source| StorageError::Io {
            path: dir.clone(),
            source,
        })?;

        let vm_state_dir = dir.join("vm_state");
        if source_vm_state_dir != vm_state_dir {
            copy_dir_recursive(source_vm_state_dir, &vm_state_dir)?;
        }

        let userdata_dst = dir.join("userdata.img");
        clone_disk(source_userdata, &userdata_dst, cow_strategy)?;

        let metadata_img = match source_metadata {
            Some(src) => {
                let dst = dir.join("metadata.img");
                clone_disk(src, &dst, cow_strategy)?;
                Some(dst)
            }
            None => None,
        };

        let meta_path = dir.join("golden.json");
        let serialized = serde_json::to_string_pretty(&meta).unwrap_or_default();
        fs::write(&meta_path, serialized).map_err(|source| StorageError::Io {
            path: meta_path,
            source,
        })?;

        Ok(GoldenSnapshotEntry {
            dir,
            vm_state_dir,
            userdata_img: userdata_dst,
            metadata_img,
            meta,
        })
    }

    /// Zero-copy CoW clone golden `userdata.img` and optional `metadata.img` into a new instance
    /// workspace for fast (`~1-2s`) snapshot restore.
    pub fn clone_disks_for_restore(
        &self,
        entry: &GoldenSnapshotEntry,
        dst_work_dir: &Path,
        cow_strategy: CowStrategy,
    ) -> Result<(ClonedDisk, Option<ClonedDisk>), StorageError> {
        fs::create_dir_all(dst_work_dir).map_err(|source| StorageError::Io {
            path: dst_work_dir.to_path_buf(),
            source,
        })?;
        let userdata = clone_disk(
            &entry.userdata_img,
            &dst_work_dir.join("userdata.img"),
            cow_strategy,
        )?;
        let metadata = match &entry.metadata_img {
            Some(src) => Some(clone_disk(
                src,
                &dst_work_dir.join("metadata.img"),
                cow_strategy,
            )?),
            None => None,
        };
        Ok((userdata, metadata))
    }

    /// Delete an invalid or stale golden snapshot entry (used on restore fallback).
    pub fn invalidate(&self, key: &SnapshotKey) -> Result<(), StorageError> {
        cleanup_dir(&self.entry_dir(key))
    }

    /// Count all valid golden snapshot entries in the cache.
    pub fn count(&self) -> usize {
        let root = self.paths.snapshots_dir();
        let Ok(rd) = fs::read_dir(root) else {
            return 0;
        };
        rd.flatten()
            .filter(|e| e.path().join("golden.json").is_file())
            .count()
    }
}

/// Mid-session checkpoint directory inside a single leased VM's workspace.
#[derive(Debug, Clone)]
pub struct CheckpointEntry {
    pub name: String,
    pub dir: PathBuf,
    pub vm_state_dir: PathBuf,
    pub userdata_img: PathBuf,
    pub metadata_img: Option<PathBuf>,
}

/// Manages per-lease named checkpoints (`slim-emu checkpoint save/rollback`).
pub struct CheckpointStore;

impl CheckpointStore {
    pub fn checkpoint_dir(work_dir: &Path, name: &str) -> PathBuf {
        work_dir.join("checkpoints").join(sanitize_name(name))
    }

    pub fn save_disks(
        work_dir: &Path,
        name: &str,
        live_userdata: &Path,
        live_metadata: Option<&Path>,
        cow_strategy: CowStrategy,
    ) -> Result<CheckpointEntry, StorageError> {
        let dir = Self::checkpoint_dir(work_dir, name);
        let vm_state_dir = dir.join("vm_state");
        fs::create_dir_all(&vm_state_dir).map_err(|source| StorageError::Io {
            path: vm_state_dir.clone(),
            source,
        })?;

        let userdata_dst = dir.join("userdata.img");
        clone_disk(live_userdata, &userdata_dst, cow_strategy)?;

        let metadata_img = match live_metadata {
            Some(src) => {
                let dst = dir.join("metadata.img");
                clone_disk(src, &dst, cow_strategy)?;
                Some(dst)
            }
            None => None,
        };

        Ok(CheckpointEntry {
            name: name.to_string(),
            dir,
            vm_state_dir,
            userdata_img: userdata_dst,
            metadata_img,
        })
    }

    pub fn lookup(work_dir: &Path, name: &str) -> Option<CheckpointEntry> {
        let dir = Self::checkpoint_dir(work_dir, name);
        let vm_state_dir = dir.join("vm_state");
        let userdata_img = dir.join("userdata.img");
        if !vm_state_dir.is_dir() || !userdata_img.is_file() {
            return None;
        }
        let meta_cand = dir.join("metadata.img");
        Some(CheckpointEntry {
            name: name.to_string(),
            dir,
            vm_state_dir,
            userdata_img,
            metadata_img: meta_cand.is_file().then_some(meta_cand),
        })
    }

    pub fn list(work_dir: &Path) -> Vec<String> {
        let root = work_dir.join("checkpoints");
        let Ok(rd) = fs::read_dir(root) else {
            return Vec::new();
        };
        let mut names: Vec<String> = rd
            .flatten()
            .filter(|e| e.path().join("vm_state").is_dir())
            .filter_map(|e| e.file_name().to_str().map(ToOwned::to_owned))
            .collect();
        names.sort();
        names
    }
}

/// Detect host OS kernel/version string so golden snapshots automatically invalidate across host
/// macOS or Linux kernel updates (Section 5.1 & Technical Risk #1).
pub fn host_os_version() -> String {
    if cfg!(target_os = "macos") {
        if let Ok(out) = Command::new("sw_vers").arg("-productVersion").output() {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !s.is_empty() {
                    return s;
                }
            }
        }
    }
    if let Ok(out) = Command::new("uname").arg("-r").output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    "unknown".to_string()
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn sanitize_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), StorageError> {
    fs::create_dir_all(dst).map_err(|source| StorageError::Io {
        path: dst.to_path_buf(),
        source,
    })?;
    for entry in fs::read_dir(src).map_err(|source| StorageError::Io {
        path: src.to_path_buf(),
        source,
    })? {
        let entry = entry.map_err(|source| StorageError::Io {
            path: src.to_path_buf(),
            source,
        })?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path).map_err(|source| StorageError::Io {
                path: dst_path,
                source,
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn golden_snapshot_store_commit_lookup_and_clone() {
        let tmp = tempdir().unwrap();
        let paths = StoragePaths {
            cache_dir: tmp.path().join("cache"),
            runtime_dir: tmp.path().join("run"),
        };
        let store = GoldenSnapshotStore::new(paths);

        let key = SnapshotKey::compute("img-fp", "15.2", Arch::Arm64, 768, DisplaySpec::default());
        assert!(store.lookup(&key).is_none());

        let state_src = tmp.path().join("captured_state");
        fs::create_dir_all(&state_src).unwrap();
        fs::write(state_src.join("vm.snap"), b"state-bytes").unwrap();
        let ud_src = tmp.path().join("golden_ud.img");
        fs::write(&ud_src, b"golden-userdata").unwrap();

        let meta = GoldenSnapshotMeta {
            key: key.0.clone(),
            image_fingerprint: "img-fp".into(),
            host_os: std::env::consts::OS.into(),
            host_os_version: host_os_version(),
            arch: Arch::Arm64,
            ram_mb: 768,
            display: DisplaySpec::default(),
            created_at_unix: now_unix_secs(),
        };

        let entry = store
            .commit(&key, meta, &state_src, &ud_src, None, CowStrategy::FullCopy)
            .unwrap();
        assert_eq!(store.count(), 1);
        assert!(store.lookup(&key).is_some());

        let restore_dir = tmp.path().join("restored-vm");
        let (cloned_ud, _) = store
            .clone_disks_for_restore(&entry, &restore_dir, CowStrategy::FullCopy)
            .unwrap();
        assert_eq!(fs::read(&cloned_ud.path).unwrap(), b"golden-userdata");

        store.invalidate(&key).unwrap();
        assert_eq!(store.count(), 0);
    }
}
