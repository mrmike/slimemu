use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use slim_proto::DiskFormat;
use tracing::{debug, warn};

use crate::error::StorageError;

/// Strategy used when cloning a mutable disk (`userdata.img`, `metadata.img`) for a VM instance.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CowStrategy {
    /// Automatically choose the best zero-copy CoW mechanism for the host OS & filesystem:
    /// - macOS: APFS `clonefile(2)` -> full copy fallback
    /// - Linux: `ioctl(FICLONE)` reflink -> `qcow2` overlay (via `qemu-img`) -> full copy fallback
    #[default]
    Auto,
    /// Require macOS APFS `clonefile(2)`.
    ApfsClonefile,
    /// Require Linux `ioctl(FICLONE)` reflink (btrfs/xfs).
    LinuxReflink,
    /// Create a `qcow2` backing-file overlay using `qemu-img` (supported natively by `crosvm`).
    Qcow2Overlay,
    /// Full file copy (always raw format).
    FullCopy,
}

impl fmt::Display for CowStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::ApfsClonefile => f.write_str("clonefile"),
            Self::LinuxReflink => f.write_str("reflink"),
            Self::Qcow2Overlay => f.write_str("qcow2"),
            Self::FullCopy => f.write_str("copy"),
        }
    }
}

impl FromStr for CowStrategy {
    type Err = StorageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "clonefile" | "apfs" => Ok(Self::ApfsClonefile),
            "reflink" | "ficlone" => Ok(Self::LinuxReflink),
            "qcow2" | "overlay" => Ok(Self::Qcow2Overlay),
            "copy" | "full" => Ok(Self::FullCopy),
            _ => Err(StorageError::InvalidCowStrategy(s.to_string())),
        }
    }
}

/// Concrete cloning mechanism that succeeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CowMethod {
    ApfsClonefile,
    LinuxReflink,
    Qcow2Overlay,
    FullCopy,
}

impl fmt::Display for CowMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApfsClonefile => f.write_str("apfs-clonefile"),
            Self::LinuxReflink => f.write_str("linux-reflink"),
            Self::Qcow2Overlay => f.write_str("qcow2-overlay"),
            Self::FullCopy => f.write_str("full-copy"),
        }
    }
}

/// Result of cloning a base disk image for an ephemeral VM instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClonedDisk {
    pub path: PathBuf,
    pub format: DiskFormat,
    pub method: CowMethod,
}

/// Diagnostic summary of CoW capabilities on the current host filesystem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CowCapabilities {
    pub apfs_clonefile: bool,
    pub linux_reflink: bool,
    pub qcow2_overlay: bool,
    pub recommended: CowMethod,
}

/// Clone `src` disk image to `dst` using the requested CoW strategy.
///
/// Note: When `Qcow2Overlay` is selected (or chosen by `Auto` fallback on Linux), `dst` is created
/// as a `qcow2` file backed by the canonicalized `src` path. `crosvm` opens qcow2 block images
/// transparently, while macOS `Virtualization.framework` requires raw images (`clonefile` or copy).
pub fn clone_disk(
    src: &Path,
    dst: &Path,
    strategy: CowStrategy,
) -> Result<ClonedDisk, StorageError> {
    if !src.exists() {
        return Err(StorageError::Io {
            path: src.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "source disk image does not exist",
            ),
        });
    }

    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|source| StorageError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    if dst.exists() {
        fs::remove_file(dst).map_err(|source| StorageError::Io {
            path: dst.to_path_buf(),
            source,
        })?;
    }

    match strategy {
        CowStrategy::ApfsClonefile => {
            try_apfs_clonefile(src, dst)?;
            Ok(ClonedDisk {
                path: dst.to_path_buf(),
                format: DiskFormat::Raw,
                method: CowMethod::ApfsClonefile,
            })
        }
        CowStrategy::LinuxReflink => {
            try_linux_reflink(src, dst)?;
            Ok(ClonedDisk {
                path: dst.to_path_buf(),
                format: DiskFormat::Raw,
                method: CowMethod::LinuxReflink,
            })
        }
        CowStrategy::Qcow2Overlay => {
            create_qcow2_overlay(src, dst)?;
            Ok(ClonedDisk {
                path: dst.to_path_buf(),
                format: DiskFormat::Qcow2,
                method: CowMethod::Qcow2Overlay,
            })
        }
        CowStrategy::FullCopy => {
            full_copy(src, dst)?;
            Ok(ClonedDisk {
                path: dst.to_path_buf(),
                format: DiskFormat::Raw,
                method: CowMethod::FullCopy,
            })
        }
        CowStrategy::Auto => clone_auto(src, dst),
    }
}

/// Returns `true` if `path` starts with the QCOW2 magic header (`QFI\xfb`).
pub fn is_qcow2_file(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).is_ok() && magic == *b"QFI\xfb"
}

/// Persist `src` into a self-contained standalone raw disk image at `dst` with zero backing-file
/// dependencies.
///
/// Unlike [`clone_disk`], this never produces a `qcow2` overlay pointing at `src`, making it safe
/// for golden snapshots and checkpoints whose source workspace may be deleted or overwritten, and
/// portable across CI caches.
pub fn materialize_standalone_disk(
    src: &Path,
    dst: &Path,
    strategy: CowStrategy,
) -> Result<ClonedDisk, StorageError> {
    if !src.exists() {
        return Err(StorageError::Io {
            path: src.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "source disk image does not exist",
            ),
        });
    }

    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|source| StorageError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    if dst.exists() {
        fs::remove_file(dst).map_err(|source| StorageError::Io {
            path: dst.to_path_buf(),
            source,
        })?;
    }

    if is_qcow2_file(src) {
        convert_qcow2_to_raw(src, dst)?;
        return Ok(ClonedDisk {
            path: dst.to_path_buf(),
            format: DiskFormat::Raw,
            method: CowMethod::FullCopy,
        });
    }

    match strategy {
        CowStrategy::ApfsClonefile | CowStrategy::LinuxReflink | CowStrategy::FullCopy => {
            clone_disk(src, dst, strategy)
        }
        CowStrategy::Qcow2Overlay => clone_disk(src, dst, CowStrategy::FullCopy),
        CowStrategy::Auto => materialize_raw_auto(src, dst),
    }
}

fn materialize_raw_auto(src: &Path, dst: &Path) -> Result<ClonedDisk, StorageError> {
    #[cfg(target_os = "macos")]
    {
        match try_apfs_clonefile(src, dst) {
            Ok(()) => {
                debug!(
                    src = %src.display(),
                    dst = %dst.display(),
                    "materialized standalone disk via APFS clonefile"
                );
                return Ok(ClonedDisk {
                    path: dst.to_path_buf(),
                    format: DiskFormat::Raw,
                    method: CowMethod::ApfsClonefile,
                });
            }
            Err(err) => {
                warn!(error = %err, "APFS clonefile unavailable, falling back to full copy");
                let _ = fs::remove_file(dst);
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        match try_linux_reflink(src, dst) {
            Ok(()) => {
                debug!(
                    src = %src.display(),
                    dst = %dst.display(),
                    "materialized standalone disk via Linux FICLONE reflink"
                );
                return Ok(ClonedDisk {
                    path: dst.to_path_buf(),
                    format: DiskFormat::Raw,
                    method: CowMethod::LinuxReflink,
                });
            }
            Err(err) => {
                debug!(
                    error = %err,
                    "Linux FICLONE reflink unsupported; materializing standalone raw copy"
                );
                let _ = fs::remove_file(dst);
            }
        }
    }

    full_copy(src, dst)?;
    Ok(ClonedDisk {
        path: dst.to_path_buf(),
        format: DiskFormat::Raw,
        method: CowMethod::FullCopy,
    })
}

fn clone_auto(src: &Path, dst: &Path) -> Result<ClonedDisk, StorageError> {
    #[cfg(target_os = "macos")]
    {
        match try_apfs_clonefile(src, dst) {
            Ok(()) => {
                debug!(src = %src.display(), dst = %dst.display(), "cloned disk via APFS clonefile");
                return Ok(ClonedDisk {
                    path: dst.to_path_buf(),
                    format: DiskFormat::Raw,
                    method: CowMethod::ApfsClonefile,
                });
            }
            Err(err) => {
                warn!(error = %err, "APFS clonefile unavailable, falling back to full copy");
                let _ = fs::remove_file(dst);
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        match try_linux_reflink(src, dst) {
            Ok(()) => {
                debug!(src = %src.display(), dst = %dst.display(), "cloned disk via Linux FICLONE reflink");
                return Ok(ClonedDisk {
                    path: dst.to_path_buf(),
                    format: DiskFormat::Raw,
                    method: CowMethod::LinuxReflink,
                });
            }
            Err(err) => {
                debug!(error = %err, "Linux FICLONE reflink unsupported on filesystem");
                let _ = fs::remove_file(dst);
            }
        }

        if has_qemu_img() {
            match create_qcow2_overlay(src, dst) {
                Ok(()) => {
                    debug!(src = %src.display(), dst = %dst.display(), "cloned disk via qcow2 backing-file overlay");
                    return Ok(ClonedDisk {
                        path: dst.to_path_buf(),
                        format: DiskFormat::Qcow2,
                        method: CowMethod::Qcow2Overlay,
                    });
                }
                Err(err) => {
                    warn!(error = %err, "qcow2 overlay creation failed, falling back to full copy");
                    let _ = fs::remove_file(dst);
                }
            }
        }
    }

    full_copy(src, dst)?;
    debug!(src = %src.display(), dst = %dst.display(), "cloned disk via full copy fallback");
    Ok(ClonedDisk {
        path: dst.to_path_buf(),
        format: DiskFormat::Raw,
        method: CowMethod::FullCopy,
    })
}

/// Probe which CoW cloning methods work in `dir` (used by `slim-emu doctor`).
pub fn probe_cow_support(dir: &Path) -> Result<CowCapabilities, StorageError> {
    fs::create_dir_all(dir).map_err(|source| StorageError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    let probe_src = dir.join(format!(".slim-cow-probe-src-{}", std::process::id()));
    let probe_dst = dir.join(format!(".slim-cow-probe-dst-{}", std::process::id()));

    fs::write(&probe_src, vec![0u8; 4096]).map_err(|source| StorageError::Io {
        path: probe_src.clone(),
        source,
    })?;

    let apfs_clonefile = {
        let ok = try_apfs_clonefile(&probe_src, &probe_dst).is_ok();
        let _ = fs::remove_file(&probe_dst);
        ok
    };

    let linux_reflink = {
        let ok = try_linux_reflink(&probe_src, &probe_dst).is_ok();
        let _ = fs::remove_file(&probe_dst);
        ok
    };

    let qcow2_overlay = if has_qemu_img() {
        let ok = create_qcow2_overlay(&probe_src, &probe_dst).is_ok();
        let _ = fs::remove_file(&probe_dst);
        ok
    } else {
        false
    };

    let _ = fs::remove_file(&probe_src);

    let recommended = if apfs_clonefile {
        CowMethod::ApfsClonefile
    } else if linux_reflink {
        CowMethod::LinuxReflink
    } else if cfg!(target_os = "linux") && qcow2_overlay {
        CowMethod::Qcow2Overlay
    } else {
        CowMethod::FullCopy
    };

    Ok(CowCapabilities {
        apfs_clonefile,
        linux_reflink,
        qcow2_overlay,
        recommended,
    })
}

#[cfg(target_os = "macos")]
fn try_apfs_clonefile(src: &Path, dst: &Path) -> Result<(), StorageError> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    extern "C" {
        fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32)
            -> libc::c_int;
    }

    let c_src = CString::new(src.as_os_str().as_bytes()).map_err(|e| StorageError::CowFailed {
        method: "clonefile",
        message: format!("invalid source path: {e}"),
    })?;
    let c_dst = CString::new(dst.as_os_str().as_bytes()).map_err(|e| StorageError::CowFailed {
        method: "clonefile",
        message: format!("invalid destination path: {e}"),
    })?;

    // SAFETY: `c_src` and `c_dst` are valid NUL-terminated C strings.
    let rc = unsafe { clonefile(c_src.as_ptr(), c_dst.as_ptr(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(StorageError::CowFailed {
            method: "clonefile",
            message: std::io::Error::last_os_error().to_string(),
        })
    }
}

#[cfg(not(target_os = "macos"))]
fn try_apfs_clonefile(_src: &Path, _dst: &Path) -> Result<(), StorageError> {
    Err(StorageError::CowFailed {
        method: "clonefile",
        message: "APFS clonefile is only supported on macOS".to_string(),
    })
}

#[cfg(target_os = "linux")]
fn try_linux_reflink(src: &Path, dst: &Path) -> Result<(), StorageError> {
    use std::fs::File;
    use std::os::fd::AsRawFd;

    // Linux `_IOW(0x94, 9, int)` == 0x40049409 on both x86_64 and aarch64.
    const FICLONE: libc::c_ulong = 0x4004_9409;

    let src_file = File::open(src).map_err(|source| StorageError::Io {
        path: src.to_path_buf(),
        source,
    })?;
    let dst_file = File::create(dst).map_err(|source| StorageError::Io {
        path: dst.to_path_buf(),
        source,
    })?;

    // SAFETY: `dst_file` and `src_file` are open regular file descriptors and `FICLONE` takes a
    // single integer file descriptor argument.
    let rc = unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE as _, src_file.as_raw_fd()) };
    if rc == 0 {
        Ok(())
    } else {
        let err = std::io::Error::last_os_error();
        drop(dst_file);
        let _ = fs::remove_file(dst);
        Err(StorageError::CowFailed {
            method: "reflink",
            message: err.to_string(),
        })
    }
}

#[cfg(not(target_os = "linux"))]
fn try_linux_reflink(_src: &Path, _dst: &Path) -> Result<(), StorageError> {
    Err(StorageError::CowFailed {
        method: "reflink",
        message: "Linux FICLONE reflink is only supported on Linux".to_string(),
    })
}

fn has_qemu_img() -> bool {
    Command::new("qemu-img")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn create_qcow2_overlay(src: &Path, dst: &Path) -> Result<(), StorageError> {
    let abs_src = fs::canonicalize(src).map_err(|source| StorageError::Io {
        path: src.to_path_buf(),
        source,
    })?;
    let backing_fmt = if is_qcow2_file(&abs_src) {
        "qcow2"
    } else {
        "raw"
    };

    let output = Command::new("qemu-img")
        .arg("create")
        .arg("-f")
        .arg("qcow2")
        .arg("-F")
        .arg(backing_fmt)
        .arg("-b")
        .arg(&abs_src)
        .arg(dst)
        .output()
        .map_err(|e| StorageError::CowFailed {
            method: "qcow2",
            message: format!("failed to execute qemu-img: {e}"),
        })?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let _ = fs::remove_file(dst);
        Err(StorageError::CowFailed {
            method: "qcow2",
            message: stderr.trim().to_string(),
        })
    }
}

fn convert_qcow2_to_raw(src: &Path, dst: &Path) -> Result<(), StorageError> {
    let output = Command::new("qemu-img")
        .arg("convert")
        .arg("-f")
        .arg("qcow2")
        .arg("-O")
        .arg("raw")
        .arg(src)
        .arg(dst)
        .output()
        .map_err(|e| StorageError::CowFailed {
            method: "qcow2-convert",
            message: format!("failed to execute qemu-img convert: {e}"),
        })?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let _ = fs::remove_file(dst);
        Err(StorageError::CowFailed {
            method: "qcow2-convert",
            message: stderr.trim().to_string(),
        })
    }
}

fn full_copy(src: &Path, dst: &Path) -> Result<(), StorageError> {
    // Ensure clean state on failure.
    if let Err(source) = fs::copy(src, dst) {
        let _ = fs::remove_file(dst);
        return Err(StorageError::Io {
            path: dst.to_path_buf(),
            source,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn clone_disk_auto_and_full_copy() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("userdata-blank.img");
        let payload = b"slim-android-userdata-test-payload";
        fs::write(&src, payload).unwrap();

        let dst_copy = dir.path().join("copy.img");
        let res = clone_disk(&src, &dst_copy, CowStrategy::FullCopy).unwrap();
        assert_eq!(res.format, DiskFormat::Raw);
        assert_eq!(res.method, CowMethod::FullCopy);
        assert_eq!(fs::read(&dst_copy).unwrap(), payload);

        let dst_auto = dir.path().join("auto.img");
        let res_auto = clone_disk(&src, &dst_auto, CowStrategy::Auto).unwrap();
        assert!(res_auto.path.exists());
        if res_auto.format == DiskFormat::Raw {
            assert_eq!(fs::read(&dst_auto).unwrap(), payload);
        }
    }

    #[test]
    fn is_qcow2_file_detects_magic_header() {
        let dir = tempdir().unwrap();
        let qcow2 = dir.path().join("disk.qcow2");
        let raw = dir.path().join("disk.raw");
        fs::write(&qcow2, b"QFI\xfb\x00\x00\x00\x03").unwrap();
        fs::write(&raw, b"raw-ext4-image").unwrap();

        assert!(is_qcow2_file(&qcow2));
        assert!(!is_qcow2_file(&raw));
        assert!(!is_qcow2_file(&dir.path().join("missing.img")));
    }

    #[test]
    fn materialize_standalone_disk_produces_independent_raw_copy() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("ephemeral-userdata.img");
        let payload = b"snapshot-userdata-contents";
        fs::write(&src, payload).unwrap();

        let dst = dir.path().join("golden-userdata.img");
        let res = materialize_standalone_disk(&src, &dst, CowStrategy::Qcow2Overlay).unwrap();
        assert_eq!(res.format, DiskFormat::Raw);
        assert!(!is_qcow2_file(&dst));

        // Deleting the temporary source must not corrupt the committed snapshot disk.
        fs::remove_file(&src).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), payload);
    }

    #[test]
    fn probe_cow_capabilities_succeeds() {
        let dir = tempdir().unwrap();
        let caps = probe_cow_support(dir.path()).unwrap();
        // On any host, probing completes cleanly and returns a valid recommendation.
        assert!(matches!(
            caps.recommended,
            CowMethod::ApfsClonefile
                | CowMethod::LinuxReflink
                | CowMethod::Qcow2Overlay
                | CowMethod::FullCopy
        ));
    }

    #[test]
    fn parse_cow_strategy() {
        assert_eq!("auto".parse::<CowStrategy>().unwrap(), CowStrategy::Auto);
        assert_eq!(
            "clonefile".parse::<CowStrategy>().unwrap(),
            CowStrategy::ApfsClonefile
        );
        assert_eq!(
            "reflink".parse::<CowStrategy>().unwrap(),
            CowStrategy::LinuxReflink
        );
        assert_eq!(
            "qcow2".parse::<CowStrategy>().unwrap(),
            CowStrategy::Qcow2Overlay
        );
        assert_eq!(
            "copy".parse::<CowStrategy>().unwrap(),
            CowStrategy::FullCopy
        );
        assert!("bogus".parse::<CowStrategy>().is_err());
    }
}
