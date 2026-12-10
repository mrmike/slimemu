use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use crate::types::VmmError;

/// First non-reserved `AF_VSOCK` guest Context Identifier (0=hypervisor, 1=local, 2=host).
pub const FIRST_GUEST_CID: u32 = 3;

/// Upper bound of the automatic CID allocation range.
pub const MAX_GUEST_CID: u32 = 4096;

/// Process-safe `virtio-vsock` CID allocator backed by advisory `flock(2)` lock files.
///
/// Multiple concurrent `slim-emu` processes on Linux KVM share the same lock directory, ensuring
/// zero CID collisions across parallel VMs. If a process crashes, the OS kernel automatically
/// releases its file lock.
#[derive(Debug, Clone)]
pub struct CidAllocator {
    lock_dir: PathBuf,
    min_cid: u32,
    max_cid: u32,
}

impl CidAllocator {
    pub fn new(lock_dir: impl AsRef<Path>) -> Self {
        Self {
            lock_dir: lock_dir.as_ref().to_path_buf(),
            min_cid: FIRST_GUEST_CID,
            max_cid: MAX_GUEST_CID,
        }
    }

    pub fn with_range(lock_dir: impl AsRef<Path>, min_cid: u32, max_cid: u32) -> Self {
        Self {
            lock_dir: lock_dir.as_ref().to_path_buf(),
            min_cid: min_cid.max(FIRST_GUEST_CID),
            max_cid,
        }
    }

    /// Acquire the lowest available guest CID and hold its advisory lock until [`CidLease`] drops.
    pub fn allocate(&self) -> Result<CidLease, VmmError> {
        fs::create_dir_all(&self.lock_dir)?;

        for cid in self.min_cid..=self.max_cid {
            let lock_path = self.lock_dir.join(format!("cid-{cid}.lock"));
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&lock_path)?;

            // SAFETY: `file` is a valid open file descriptor.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(CidLease {
                    cid,
                    _lock_file: file,
                    lock_path,
                });
            }
        }

        Err(VmmError::CidExhausted {
            min: self.min_cid,
            max: self.max_cid,
        })
    }
}

/// RAII lease for an allocated vsock CID. Releases the lock on drop.
#[derive(Debug)]
pub struct CidLease {
    cid: u32,
    _lock_file: File,
    lock_path: PathBuf,
}

impl CidLease {
    pub fn cid(&self) -> u32 {
        self.cid
    }

    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }
}

impl Drop for CidLease {
    fn drop(&mut self) {
        // File descriptor close automatically releases flock; we leave or best-effort clean up
        // without racing against another waiter by keeping the lock file lightweight.
        let _ = unsafe { libc::flock(self._lock_file.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn allocates_distinct_cids_and_reuses_after_drop() {
        let dir = tempdir().unwrap();
        let alloc = CidAllocator::with_range(dir.path(), 10, 12);

        let lease1 = alloc.allocate().unwrap();
        let lease2 = alloc.allocate().unwrap();
        let lease3 = alloc.allocate().unwrap();
        assert_eq!(lease1.cid(), 10);
        assert_eq!(lease2.cid(), 11);
        assert_eq!(lease3.cid(), 12);

        assert!(matches!(
            alloc.allocate().unwrap_err(),
            VmmError::CidExhausted { min: 10, max: 12 }
        ));

        drop(lease2);
        let lease4 = alloc.allocate().unwrap();
        assert_eq!(lease4.cid(), 11);
    }
}
