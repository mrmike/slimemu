use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use slim_proto::{Arch, DisplaySpec, ImageManifest, DEFAULT_RAM_MB};

use crate::error::StorageError;

/// Resolved local VM image bundle ready to boot via `VmmBackend`.
///
/// Supports both:
/// 1. Deterministic SlimEmu bundles containing `manifest.json`
/// 2. Prebuilt Cuttlefish / stock VirtIO Android image directories (Phase 1 workflow)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageBundle {
    pub root: PathBuf,
    pub arch: Arch,
    pub kernel: PathBuf,
    pub initramfs: Option<PathBuf>,
    pub super_img: PathBuf,
    pub userdata_blank: PathBuf,
    pub metadata_blank: Option<PathBuf>,
    pub default_ram_mb: u32,
    pub default_display: DisplaySpec,
    pub extra_cmdline: Vec<String>,
    pub manifest: Option<ImageManifest>,
}

/// Per-file SHA-256 verification outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksumReport {
    pub file: String,
    pub sha256: String,
    pub verified: bool,
}

impl ImageBundle {
    /// Open an image bundle directory.
    ///
    /// Uses `manifest.json` if present; otherwise auto-detects standard VirtIO / Cuttlefish
    /// artifact filenames (`Image`/`bzImage`/`kernel`, `initramfs.img`/`ramdisk.img`,
    /// `super.img`, `userdata-blank.img`/`userdata.img`, `metadata-blank.img`/`metadata.img`).
    pub fn open(root: &Path) -> Result<Self, StorageError> {
        let root = fs::canonicalize(root).map_err(|source| StorageError::Io {
            path: root.to_path_buf(),
            source,
        })?;

        let manifest_path = root.join("manifest.json");
        if manifest_path.exists() {
            return Self::from_manifest(&root, &manifest_path);
        }

        Self::auto_detect(&root)
    }

    fn from_manifest(root: &Path, manifest_path: &Path) -> Result<Self, StorageError> {
        let raw = fs::read_to_string(manifest_path).map_err(|source| StorageError::Io {
            path: manifest_path.to_path_buf(),
            source,
        })?;
        let manifest: ImageManifest =
            serde_json::from_str(&raw).map_err(|source| StorageError::InvalidManifest {
                path: manifest_path.to_path_buf(),
                source,
            })?;

        let kernel = require_file(root, &manifest.kernel, "kernel")?;
        let super_img = require_file(root, &manifest.super_img, "super_img")?;
        let userdata_blank = require_file(root, &manifest.userdata_blank, "userdata_blank")?;

        let initramfs = match &manifest.initramfs {
            Some(rel) => Some(require_file(root, rel, "initramfs")?),
            None => None,
        };
        let metadata_blank = match &manifest.metadata_blank {
            Some(rel) => Some(require_file(root, rel, "metadata_blank")?),
            None => None,
        };

        Ok(Self {
            root: root.to_path_buf(),
            arch: manifest.arch,
            kernel,
            initramfs,
            super_img,
            userdata_blank,
            metadata_blank,
            default_ram_mb: manifest.default_ram_mb,
            default_display: manifest.default_display,
            extra_cmdline: manifest.kernel_cmdline.clone(),
            manifest: Some(manifest),
        })
    }

    fn auto_detect(root: &Path) -> Result<Self, StorageError> {
        let kernel =
            find_first(root, &["Image", "bzImage", "kernel", "vmlinuz"]).ok_or_else(|| {
                StorageError::MissingBundleFile {
                    name: "kernel (Image / bzImage / kernel)",
                    dir: root.to_path_buf(),
                }
            })?;

        let initramfs = find_first(
            root,
            &[
                "initramfs.img",
                "ramdisk.img",
                "initrd.img",
                "vendor_boot-initramfs.img",
            ],
        );

        let super_img = find_first(root, &["super.img", "system.img"]).ok_or_else(|| {
            StorageError::MissingBundleFile {
                name: "super.img",
                dir: root.to_path_buf(),
            }
        })?;

        let userdata_blank =
            find_first(root, &["userdata-blank.img", "userdata.img"]).ok_or_else(|| {
                StorageError::MissingBundleFile {
                    name: "userdata-blank.img / userdata.img",
                    dir: root.to_path_buf(),
                }
            })?;

        let metadata_blank = find_first(root, &["metadata-blank.img", "metadata.img"]);

        // Infer arch from kernel filename when obvious, falling back to host arch.
        let arch = match kernel.file_name().and_then(|n| n.to_str()) {
            Some("Image") => Arch::Arm64,
            Some("bzImage") => Arch::X86_64,
            _ => Arch::host().unwrap_or(Arch::Arm64),
        };

        Ok(Self {
            root: root.to_path_buf(),
            arch,
            kernel,
            initramfs,
            super_img,
            userdata_blank,
            metadata_blank,
            default_ram_mb: DEFAULT_RAM_MB,
            default_display: DisplaySpec::default(),
            extra_cmdline: Vec::new(),
            manifest: None,
        })
    }

    /// Compute a stable identity fingerprint for this image bundle (used for snapshot cache keys).
    pub fn fingerprint(&self) -> Result<String, StorageError> {
        let mut hasher = Sha256::new();
        if let Some(manifest) = &self.manifest {
            if !manifest.sha256.is_empty() {
                for (k, v) in &manifest.sha256 {
                    hasher.update(k.as_bytes());
                    hasher.update(b":");
                    hasher.update(v.as_bytes());
                    hasher.update(b"\n");
                }
                return Ok(hex::encode(hasher.finalize()));
            }
        }

        // Hash file metadata + kernel digest for fast local identification when no manifest exists.
        let kernel_hash = sha256_file(&self.kernel)?;
        hasher.update(kernel_hash.as_bytes());
        if let Ok(meta) = fs::metadata(&self.super_img) {
            hasher.update(meta.len().to_le_bytes());
        }
        if let Ok(meta) = fs::metadata(&self.userdata_blank) {
            hasher.update(meta.len().to_le_bytes());
        }
        Ok(hex::encode(hasher.finalize()))
    }

    /// Verify all SHA-256 checksums declared in `manifest.json`.
    pub fn verify_checksums(&self) -> Result<Vec<ChecksumReport>, StorageError> {
        let Some(manifest) = &self.manifest else {
            return Ok(Vec::new());
        };
        let mut reports = Vec::with_capacity(manifest.sha256.len());
        for (rel, expected) in &manifest.sha256 {
            let path = self.root.join(rel);
            let actual = sha256_file(&path)?;
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(StorageError::ChecksumMismatch {
                    file: rel.clone(),
                    expected: expected.clone(),
                    actual,
                });
            }
            reports.push(ChecksumReport {
                file: rel.clone(),
                sha256: actual,
                verified: true,
            });
        }
        Ok(reports)
    }
}

/// Generate an `ImageManifest` with SHA-256 digests for all detected images in `dir`.
pub fn generate_manifest(
    dir: &Path,
    version: &str,
    api_level: u32,
    arch: Arch,
) -> Result<ImageManifest, StorageError> {
    let bundle = ImageBundle::auto_detect(dir)?;
    let rel = |p: &Path| -> String {
        p.strip_prefix(&bundle.root)
            .unwrap_or(p)
            .to_string_lossy()
            .into_owned()
    };

    let mut sha256 = BTreeMap::new();
    let kernel_rel = rel(&bundle.kernel);
    sha256.insert(kernel_rel.clone(), sha256_file(&bundle.kernel)?);

    let initramfs_rel = match &bundle.initramfs {
        Some(p) => {
            let r = rel(p);
            sha256.insert(r.clone(), sha256_file(p)?);
            Some(r)
        }
        None => None,
    };

    let super_rel = rel(&bundle.super_img);
    sha256.insert(super_rel.clone(), sha256_file(&bundle.super_img)?);

    let userdata_rel = rel(&bundle.userdata_blank);
    sha256.insert(userdata_rel.clone(), sha256_file(&bundle.userdata_blank)?);

    let metadata_rel = match &bundle.metadata_blank {
        Some(p) => {
            let r = rel(p);
            sha256.insert(r.clone(), sha256_file(p)?);
            Some(r)
        }
        None => None,
    };

    Ok(ImageManifest {
        version: version.to_string(),
        api_level,
        arch,
        kernel: kernel_rel,
        initramfs: initramfs_rel,
        super_img: super_rel,
        userdata_blank: userdata_rel,
        metadata_blank: metadata_rel,
        default_ram_mb: DEFAULT_RAM_MB,
        default_display: DisplaySpec::default(),
        sha256,
        kernel_cmdline: Vec::new(),
    })
}

/// Stream-compute the lowercase hex SHA-256 digest of a file.
pub fn sha256_file(path: &Path) -> Result<String, StorageError> {
    let mut file = File::open(path).map_err(|source| StorageError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|source| StorageError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn require_file(root: &Path, rel: &str, name: &'static str) -> Result<PathBuf, StorageError> {
    let p = root.join(rel);
    if p.exists() {
        Ok(p)
    } else {
        Err(StorageError::MissingBundleFile {
            name,
            dir: root.to_path_buf(),
        })
    }
}

fn find_first(root: &Path, candidates: &[&str]) -> Option<PathBuf> {
    candidates
        .iter()
        .map(|name| root.join(name))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn auto_detect_and_manifest_roundtrip() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("bzImage"), b"kernel-bytes").unwrap();
        fs::write(dir.path().join("initramfs.img"), b"initrd-bytes").unwrap();
        fs::write(dir.path().join("super.img"), b"super-erofs").unwrap();
        fs::write(dir.path().join("userdata-blank.img"), b"userdata-ext4").unwrap();
        fs::write(dir.path().join("metadata-blank.img"), b"metadata-ext4").unwrap();

        let detected = ImageBundle::open(dir.path()).unwrap();
        assert_eq!(detected.arch, Arch::X86_64);
        assert!(detected.initramfs.is_some());
        assert!(detected.metadata_blank.is_some());

        let manifest = generate_manifest(dir.path(), "0.1.0", 36, Arch::X86_64).unwrap();
        fs::write(
            dir.path().join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let from_manifest = ImageBundle::open(dir.path()).unwrap();
        assert!(from_manifest.manifest.is_some());
        let reports = from_manifest.verify_checksums().unwrap();
        assert_eq!(reports.len(), 5);
        assert!(reports.iter().all(|r| r.verified));

        // Corrupt a file and verify checksum failure is caught.
        fs::write(dir.path().join("super.img"), b"tampered").unwrap();
        let err = from_manifest.verify_checksums().unwrap_err();
        assert!(matches!(err, StorageError::ChecksumMismatch { .. }));
    }
}
