use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use slim_proto::{Arch, ImageManifest};
use tracing::{debug, info};

use crate::bundle::{sha256_file, ImageBundle};
use crate::error::StorageError;
use crate::store::{cleanup_dir, StoragePaths};

/// Cloudflare R2 primary image registry URL (zero egress, global CDN).
pub const R2_REGISTRY_BASE: &str = "https://images.slimemu.dev/latest";

/// GitHub Releases mirror URL using a dedicated `images-latest` tag so CLI `v*` releases
/// never overwrite image downloads.
pub const GITHUB_REGISTRY_BASE: &str =
    "https://github.com/mrmike/slimemu/releases/download/images-latest";

/// Default base URL for SlimEmu image bundles (overridable via `--source`, `--registry`,
/// or `SLIM_EMU_REGISTRY`).
pub const DEFAULT_REGISTRY_BASE: &str = R2_REGISTRY_BASE;

/// Embedded Ed25519 release public key (base64-encoded 32-byte verifying key) used to verify
/// `<archive>.sha256.sig` before extraction on remote HTTP/HTTPS registries.
///
/// Generated via `slim-emu image keygen`; callers can also override via `--public-key` /
/// `SLIM_EMU_IMAGE_PUBLIC_KEY` or bypass with `--insecure-skip-verify`.
pub const DEFAULT_IMAGE_PUBLIC_KEY: Option<&str> =
    Some("9CyzpkpKbnxhmYF4+t7fbkrINl8ccJDqJfsaGP3pFrw=");

/// Named built-in image registry sources for `slim-emu image pull --source`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrySource {
    R2,
    GitHub,
}

impl RegistrySource {
    pub fn base_url(self) -> &'static str {
        match self {
            Self::R2 => R2_REGISTRY_BASE,
            Self::GitHub => GITHUB_REGISTRY_BASE,
        }
    }
}

impl fmt::Display for RegistrySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::R2 => f.write_str("r2"),
            Self::GitHub => f.write_str("github"),
        }
    }
}

impl FromStr for RegistrySource {
    type Err = StorageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "r2" | "cloudflare" => Ok(Self::R2),
            "github" | "gh" => Ok(Self::GitHub),
            other => Err(StorageError::InvalidRegistrySource(other.to_string())),
        }
    }
}

/// Resolve the effective registry base URL from CLI `--registry`, `--source`, and
/// `SLIM_EMU_REGISTRY`. Named aliases (`r2`, `cloudflare`, `github`, `gh`) are expanded.
pub fn resolve_registry_url(
    source: Option<RegistrySource>,
    registry: Option<&str>,
    env_registry: Option<&str>,
) -> String {
    if let Some(raw) = registry.map(str::trim).filter(|s| !s.is_empty()) {
        return expand_registry_alias(raw);
    }
    if let Some(src) = source {
        return src.base_url().to_string();
    }
    if let Some(raw) = env_registry.map(str::trim).filter(|s| !s.is_empty()) {
        return expand_registry_alias(raw);
    }
    DEFAULT_REGISTRY_BASE.to_string()
}

fn expand_registry_alias(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "r2" | "cloudflare" => R2_REGISTRY_BASE.to_string(),
        "github" | "gh" => GITHUB_REGISTRY_BASE.to_string(),
        _ => raw.to_string(),
    }
}

/// Integrity and signature verification options for [`pull_image_bundle_with_options`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullOptions {
    /// Optional pinned SHA-256 hex digest of the downloaded `.tar.zst` / `.tar.gz` archive.
    pub expected_sha256: Option<String>,
    /// Optional base64-encoded 32-byte Ed25519 verifying key (overrides [`DEFAULT_IMAGE_PUBLIC_KEY`]).
    pub public_key_base64: Option<String>,
    /// Skip Ed25519 signature enforcement (still checks `--sha256` and manifest checksums).
    pub skip_signature_verify: bool,
}

impl PullOptions {
    fn explicit_public_key(&self) -> Option<&str> {
        if self.skip_signature_verify {
            return None;
        }
        self.public_key_base64
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn effective_public_key(&self) -> Option<&str> {
        if self.skip_signature_verify {
            return None;
        }
        self.explicit_public_key().or(DEFAULT_IMAGE_PUBLIC_KEY)
    }
}

/// Result returned by [`generate_signing_keypair`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigningKeypair {
    pub public_key_base64: String,
    pub private_key_path: PathBuf,
}

/// Result returned by [`sign_image_archive`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedArchiveReport {
    pub archive_path: PathBuf,
    pub sha256: String,
    pub sha256_path: PathBuf,
    pub sig_path: PathBuf,
    pub public_key_base64: String,
}

/// Generate a fresh Ed25519 signing keypair, saving the private key (base64 32-byte seed, mode
/// `0600` on Unix) to `out_private_key` and returning the base64 public key.
pub fn generate_signing_keypair(out_private_key: &Path) -> Result<SigningKeypair, StorageError> {
    let mut seed = [0u8; 32];
    getrandom::getrandom(&mut seed).map_err(|err| StorageError::CowFailed {
        method: "keygen",
        message: format!("OS RNG failure: {err}"),
    })?;

    let signing = SigningKey::from_bytes(&seed);
    let public_key_base64 = BASE64.encode(signing.verifying_key().to_bytes());

    if let Some(parent) = out_private_key.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|source| StorageError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
    }

    let encoded_private = format!("{}\n", BASE64.encode(seed));
    fs::write(out_private_key, encoded_private).map_err(|source| StorageError::Io {
        path: out_private_key.to_path_buf(),
        source,
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(out_private_key, fs::Permissions::from_mode(0o600)).map_err(
            |source| StorageError::Io {
                path: out_private_key.to_path_buf(),
                source,
            },
        )?;
    }

    Ok(SigningKeypair {
        public_key_base64,
        private_key_path: out_private_key.to_path_buf(),
    })
}

/// Hash `archive_path` into `<archive>.sha256` and sign those exact checksum bytes with the
/// Ed25519 private key at `private_key_path`, writing `<archive>.sha256.sig`.
pub fn sign_image_archive(
    archive_path: &Path,
    private_key_path: &Path,
) -> Result<SignedArchiveReport, StorageError> {
    let signing = load_signing_key(private_key_path)?;
    let sha256 = sha256_file(archive_path)?;
    let filename = archive_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("bundle.tar.zst");

    let sha256_contents = format!("{sha256}  {filename}\n");
    let sha256_path = append_extension(archive_path, ".sha256");
    fs::write(&sha256_path, &sha256_contents).map_err(|source| StorageError::Io {
        path: sha256_path.clone(),
        source,
    })?;

    let sig = signing.sign(sha256_contents.as_bytes());
    let sig_path = append_extension(&sha256_path, ".sig");
    fs::write(&sig_path, format!("{}\n", BASE64.encode(sig.to_bytes()))).map_err(|source| {
        StorageError::Io {
            path: sig_path.clone(),
            source,
        }
    })?;

    Ok(SignedArchiveReport {
        archive_path: archive_path.to_path_buf(),
        sha256,
        sha256_path,
        sig_path,
        public_key_base64: BASE64.encode(signing.verifying_key().to_bytes()),
    })
}

fn load_signing_key(path: &Path) -> Result<SigningKey, StorageError> {
    let raw = fs::read_to_string(path).map_err(|source| StorageError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let decoded = BASE64
        .decode(raw.trim())
        .map_err(|err| StorageError::SignatureInvalid {
            file: path.display().to_string(),
            message: format!("invalid base64 private key: {err}"),
        })?;
    let seed: [u8; 32] = decoded
        .try_into()
        .map_err(|_| StorageError::SignatureInvalid {
            file: path.display().to_string(),
            message: "Ed25519 private key must decode to exactly 32 bytes".to_string(),
        })?;
    Ok(SigningKey::from_bytes(&seed))
}

fn append_extension(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Summary of a locally cached image bundle under `~/.cache/slim-emu/images/`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedImageSummary {
    pub tag: String,
    pub path: PathBuf,
    pub arch: Arch,
    pub has_manifest: bool,
    pub version: Option<String>,
}

/// Pull a versioned image bundle into `<cache_dir>/images/<tag>/`, verifying SHA-256 digests
/// (Section 8.2).
///
/// Supports:
/// - Local directory or `file://` registry mirrors (copies/extracts `.tar.zst`, `.tar.gz`, or
///   staged bundle directory with `manifest.json`)
/// - HTTPS registries such as Cloudflare R2 (`https://images.slimemu.dev/latest`) and GitHub
///   Releases (`<registry>/<tag>-<arch>.tar.zst` + optional `.sha256` / `.sha256.sig` sidecars)
pub fn pull_image_bundle(
    paths: &StoragePaths,
    tag: &str,
    arch: Arch,
    registry: &str,
) -> Result<ImageBundle, StorageError> {
    pull_image_bundle_with_options(paths, tag, arch, registry, &PullOptions::default())
}

/// Pull a versioned image bundle with explicit SHA-256 pinning and Ed25519 signature verification.
pub fn pull_image_bundle_with_options(
    paths: &StoragePaths,
    tag: &str,
    arch: Arch,
    registry: &str,
    opts: &PullOptions,
) -> Result<ImageBundle, StorageError> {
    let dst_dir = paths.images_dir().join(tag);
    let stage_dir = paths
        .images_dir()
        .join(format!(".pull-{tag}-{}", std::process::id()));
    let _ = cleanup_dir(&stage_dir);
    fs::create_dir_all(&stage_dir).map_err(|source| StorageError::Io {
        path: stage_dir.clone(),
        source,
    })?;

    let pull_res = if let Some(local_root) = registry.strip_prefix("file://") {
        pull_from_local_registry(Path::new(local_root), tag, arch, &stage_dir, opts)
    } else if Path::new(registry).exists() {
        pull_from_local_registry(Path::new(registry), tag, arch, &stage_dir, opts)
    } else {
        pull_from_http_registry(registry, tag, arch, &stage_dir, opts)
    };

    if let Err(err) = pull_res {
        let _ = cleanup_dir(&stage_dir);
        return Err(err);
    }

    // Verify integrity before atomically swapping into `<cache_dir>/images/<tag>`.
    let staged_bundle = ImageBundle::open(&stage_dir)?;
    if staged_bundle.manifest.is_some() {
        staged_bundle.verify_checksums()?;
    }

    let _ = cleanup_dir(&dst_dir);
    if let Some(parent) = dst_dir.parent() {
        fs::create_dir_all(parent).map_err(|source| StorageError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    fs::rename(&stage_dir, &dst_dir).map_err(|source| StorageError::Io {
        path: dst_dir.clone(),
        source,
    })?;

    info!(tag, arch = %arch, dir = %dst_dir.display(), "pulled and verified image bundle");
    ImageBundle::open(&dst_dir)
}

/// List all cached image bundles under `<cache_dir>/images/`.
pub fn list_cached_images(paths: &StoragePaths) -> Vec<CachedImageSummary> {
    let root = paths.images_dir();
    let Ok(rd) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(tag) = entry.file_name().to_str().map(ToOwned::to_owned) else {
            continue;
        };
        if tag.starts_with('.') {
            continue;
        }
        if let Ok(bundle) = ImageBundle::open(&path) {
            out.push(CachedImageSummary {
                tag,
                path,
                arch: bundle.arch,
                has_manifest: bundle.manifest.is_some(),
                version: bundle.manifest.map(|m| m.version),
            });
        }
    }
    out.sort_by(|a, b| a.tag.cmp(&b.tag));
    out
}

/// Remove a cached image bundle by tag.
pub fn remove_cached_image(paths: &StoragePaths, tag: &str) -> Result<(), StorageError> {
    cleanup_dir(&paths.images_dir().join(tag))
}

fn pull_from_local_registry(
    registry_dir: &Path,
    tag: &str,
    arch: Arch,
    stage_dir: &Path,
    opts: &PullOptions,
) -> Result<(), StorageError> {
    let arch_str = arch.as_str();

    // Check compressed `.tar.zst` or `.tar.gz` archives first when signature/SHA-256 verification
    // is requested, or if no flat directory exists.
    let mut found_archive = None;
    for ext in ["tar.zst", "tar.gz"] {
        let archive = registry_dir.join(format!("{tag}-{arch_str}.{ext}"));
        if archive.is_file() {
            found_archive = Some(archive);
            break;
        }
    }

    if let Some(archive) = found_archive {
        let sha256_path = append_extension(&archive, ".sha256");
        let sig_path = append_extension(&sha256_path, ".sig");
        let sha256_bytes = fs::read(&sha256_path).ok();
        let sig_bytes = fs::read(&sig_path).ok();
        // On local `file://` dev mirrors, enforce the embedded release public key only when
        // a `.sha256.sig` sidecar is present (or when `--public-key` was explicitly passed).
        let local_opts = if opts.explicit_public_key().is_none() && sig_bytes.is_none() {
            PullOptions {
                skip_signature_verify: true,
                ..opts.clone()
            }
        } else {
            opts.clone()
        };
        verify_archive_integrity(
            &archive,
            sha256_bytes.as_deref(),
            sig_bytes.as_deref(),
            &local_opts,
        )?;
        extract_archive(&archive, stage_dir)?;
        return Ok(());
    }

    let candidates = [
        registry_dir.join(format!("{tag}-{arch_str}")),
        registry_dir.join(format!("slim-{tag}-{arch_str}")),
        registry_dir.join(tag),
    ];

    for dir in &candidates {
        if dir.is_dir() {
            if opts.expected_sha256.is_some() || opts.explicit_public_key().is_some() {
                return Err(StorageError::SignatureInvalid {
                    file: dir.display().to_string(),
                    message: "archive --sha256 / signature verification requires a .tar.zst or .tar.gz bundle archive"
                        .to_string(),
                });
            }
            copy_dir_flat(dir, stage_dir)?;
            return Ok(());
        }
    }

    Err(StorageError::MissingBundleFile {
        name: "bundle directory or .tar.zst archive",
        dir: registry_dir.to_path_buf(),
    })
}

fn pull_from_http_registry(
    registry_base: &str,
    tag: &str,
    arch: Arch,
    stage_dir: &Path,
    opts: &PullOptions,
) -> Result<(), StorageError> {
    let base = registry_base.trim_end_matches('/');
    let arch_str = arch.as_str();

    // Strategy 1: download `<base>/<tag>-<arch>.tar.zst` archive (+ sidecar checksum/signature).
    let archive_name = format!("{tag}-{arch_str}.tar.zst");
    let archive_url = format!("{base}/{archive_name}");
    let archive_dst = stage_dir.join(&archive_name);
    if curl_download(&archive_url, &archive_dst).is_ok() {
        let sha256_url = format!("{archive_url}.sha256");
        let sha256_dst = stage_dir.join(format!("{archive_name}.sha256"));
        let sha256_bytes = if curl_download(&sha256_url, &sha256_dst).is_ok() {
            let bytes = fs::read(&sha256_dst).ok();
            let _ = fs::remove_file(&sha256_dst);
            bytes
        } else {
            None
        };

        let sig_url = format!("{sha256_url}.sig");
        let sig_dst = stage_dir.join(format!("{archive_name}.sha256.sig"));
        let sig_bytes = if curl_download(&sig_url, &sig_dst).is_ok() {
            let bytes = fs::read(&sig_dst).ok();
            let _ = fs::remove_file(&sig_dst);
            bytes
        } else {
            None
        };

        let verify_res = verify_archive_integrity(
            &archive_dst,
            sha256_bytes.as_deref(),
            sig_bytes.as_deref(),
            opts,
        );
        if let Err(err) = verify_res {
            let _ = fs::remove_file(&archive_dst);
            return Err(err);
        }

        let extract_res = extract_archive(&archive_dst, stage_dir);
        let _ = fs::remove_file(&archive_dst);
        return extract_res;
    }

    if opts.expected_sha256.is_some() || opts.effective_public_key().is_some() {
        return Err(StorageError::SignatureInvalid {
            file: archive_url,
            message:
                "failed to download signed .tar.zst archive (refusing unverified manifest fallback)"
                    .to_string(),
        });
    }

    // Strategy 2: download `<base>/<tag>-<arch>/manifest.json` + referenced files.
    let manifest_url = format!("{base}/{tag}-{arch_str}/manifest.json");
    let manifest_dst = stage_dir.join("manifest.json");
    curl_download(&manifest_url, &manifest_dst)?;

    let raw = fs::read_to_string(&manifest_dst).map_err(|source| StorageError::Io {
        path: manifest_dst.clone(),
        source,
    })?;
    let manifest: ImageManifest =
        serde_json::from_str(&raw).map_err(|source| StorageError::InvalidManifest {
            path: manifest_dst,
            source,
        })?;

    let mut files = vec![
        manifest.kernel.as_str(),
        manifest.super_img.as_str(),
        manifest.userdata_blank.as_str(),
    ];
    if let Some(initrd) = manifest.initramfs.as_deref() {
        files.push(initrd);
    }
    if let Some(meta) = manifest.metadata_blank.as_deref() {
        files.push(meta);
    }

    for rel in files {
        let url = format!("{base}/{tag}-{arch_str}/{rel}");
        let dst = stage_dir.join(rel);
        curl_download(&url, &dst)?;
    }

    Ok(())
}

/// Verify an archive's Ed25519 signature (when a verifying key is configured) and SHA-256 digest
/// **before** running `zstd`/`tar` extraction.
pub fn verify_archive_integrity(
    archive_path: &Path,
    sha256_sidecar: Option<&[u8]>,
    sig_sidecar: Option<&[u8]>,
    opts: &PullOptions,
) -> Result<(), StorageError> {
    let label = archive_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("bundle.tar.zst")
        .to_string();

    if let Some(pubkey_b64) = opts.effective_public_key() {
        let checksum_bytes = sha256_sidecar.ok_or_else(|| StorageError::SignatureInvalid {
            file: label.clone(),
            message: "missing required .sha256 sidecar file for signature verification".to_string(),
        })?;
        let sig_bytes = sig_sidecar.ok_or_else(|| StorageError::SignatureInvalid {
            file: label.clone(),
            message: "missing required .sha256.sig signature file".to_string(),
        })?;
        verify_ed25519_signature(&label, pubkey_b64, checksum_bytes, sig_bytes)?;
        info!(file = %label, "verified Ed25519 signature on archive checksum");
    } else {
        debug!(file = %label, "no Ed25519 release public key configured; skipping signature check");
    }

    let sidecar_hex = match sha256_sidecar {
        Some(bytes) => Some(parse_sha256_sidecar(&label, bytes)?),
        None => None,
    };

    let pinned_hex = match opts.expected_sha256.as_deref() {
        Some(pin) => Some(normalize_sha256_pin(&label, pin)?),
        None => None,
    };

    if sidecar_hex.is_some() || pinned_hex.is_some() {
        let actual = sha256_file(archive_path)?;
        if let Some(expected) = sidecar_hex {
            if !actual.eq_ignore_ascii_case(&expected) {
                return Err(StorageError::ChecksumMismatch {
                    file: label,
                    expected,
                    actual,
                });
            }
            info!(file = %label, sha256 = %actual, "verified archive SHA-256 against .sha256 sidecar");
        }
        if let Some(expected) = pinned_hex {
            if !actual.eq_ignore_ascii_case(&expected) {
                return Err(StorageError::ChecksumMismatch {
                    file: label,
                    expected,
                    actual,
                });
            }
            info!(file = %label, sha256 = %actual, "verified archive SHA-256 against --sha256 pin");
        }
    }

    Ok(())
}

fn verify_ed25519_signature(
    label: &str,
    pubkey_b64: &str,
    message: &[u8],
    sig_sidecar: &[u8],
) -> Result<(), StorageError> {
    let key_raw =
        BASE64
            .decode(pubkey_b64.trim())
            .map_err(|err| StorageError::SignatureInvalid {
                file: label.to_string(),
                message: format!("invalid base64 public key: {err}"),
            })?;
    let key_bytes: [u8; 32] = key_raw
        .try_into()
        .map_err(|_| StorageError::SignatureInvalid {
            file: label.to_string(),
            message: "Ed25519 public key must decode to 32 bytes".to_string(),
        })?;
    let verifying_key =
        VerifyingKey::from_bytes(&key_bytes).map_err(|err| StorageError::SignatureInvalid {
            file: label.to_string(),
            message: format!("invalid Ed25519 public key: {err}"),
        })?;

    let sig_text =
        std::str::from_utf8(sig_sidecar).map_err(|err| StorageError::SignatureInvalid {
            file: label.to_string(),
            message: format!("signature file is not valid UTF-8: {err}"),
        })?;
    let sig_raw = BASE64
        .decode(sig_text.trim())
        .map_err(|err| StorageError::SignatureInvalid {
            file: label.to_string(),
            message: format!("invalid base64 signature: {err}"),
        })?;
    let sig_bytes: [u8; 64] = sig_raw
        .try_into()
        .map_err(|_| StorageError::SignatureInvalid {
            file: label.to_string(),
            message: "Ed25519 signature must decode to 64 bytes".to_string(),
        })?;
    let signature = Signature::from_bytes(&sig_bytes);

    verifying_key
        .verify(message, &signature)
        .map_err(|err| StorageError::SignatureInvalid {
            file: label.to_string(),
            message: format!("signature verification failed: {err}"),
        })
}

fn parse_sha256_sidecar(label: &str, bytes: &[u8]) -> Result<String, StorageError> {
    let text = std::str::from_utf8(bytes).map_err(|err| StorageError::SignatureInvalid {
        file: label.to_string(),
        message: format!(".sha256 sidecar is not valid UTF-8: {err}"),
    })?;
    let first_token = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .and_then(|line| line.split_whitespace().next())
        .ok_or_else(|| StorageError::SignatureInvalid {
            file: label.to_string(),
            message: ".sha256 sidecar is empty".to_string(),
        })?;
    normalize_sha256_pin(label, first_token)
}

fn normalize_sha256_pin(label: &str, raw: &str) -> Result<String, StorageError> {
    let trimmed = raw.trim();
    let hex_part = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .unwrap_or(trimmed);
    if hex_part.len() != 64 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(StorageError::SignatureInvalid {
            file: label.to_string(),
            message: format!("expected 64-character hex SHA-256 digest, got '{raw}'"),
        });
    }
    Ok(hex_part.to_ascii_lowercase())
}

fn curl_download(url: &str, dst: &Path) -> Result<(), StorageError> {
    let out = Command::new("curl")
        .args(["-fsSL", "--retry", "3", "-o"])
        .arg(dst)
        .arg(url)
        .output()
        .map_err(|source| StorageError::Io {
            path: dst.to_path_buf(),
            source,
        })?;
    if !out.status.success() {
        let _ = fs::remove_file(dst);
        return Err(StorageError::CowFailed {
            method: "http-pull",
            message: format!(
                "failed to download {url}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        });
    }
    Ok(())
}

fn extract_archive(archive: &Path, stage_dir: &Path) -> Result<(), StorageError> {
    let name = archive.to_string_lossy();
    if name.ends_with(".tar.zst") {
        // Pipe `zstd -dc` into `tar` directly instead of `tar --use-compress-program=zstd`,
        // because macOS BSD `tar` invokes the compress program without `-d`.
        let mut zstd = Command::new("zstd")
            .args(["-dc"])
            .arg(archive)
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|source| StorageError::Io {
                path: archive.to_path_buf(),
                source,
            })?;
        let zstd_stdout = zstd.stdout.take().ok_or_else(|| StorageError::CowFailed {
            method: "extract",
            message: format!("failed to capture zstd stdout for {}", archive.display()),
        })?;
        let tar_status = Command::new("tar")
            .args(["--strip-components=1", "-xf", "-", "-C"])
            .arg(stage_dir)
            .stdin(Stdio::from(zstd_stdout))
            .status()
            .map_err(|source| StorageError::Io {
                path: archive.to_path_buf(),
                source,
            })?;
        let zstd_status = zstd.wait().map_err(|source| StorageError::Io {
            path: archive.to_path_buf(),
            source,
        })?;
        if !tar_status.success() || !zstd_status.success() {
            return Err(StorageError::CowFailed {
                method: "extract",
                message: format!("failed to extract archive {}", archive.display()),
            });
        }
        return Ok(());
    }

    let status = Command::new("tar")
        .args(["--strip-components=1", "-xzf"])
        .arg(archive)
        .arg("-C")
        .arg(stage_dir)
        .status()
        .map_err(|source| StorageError::Io {
            path: archive.to_path_buf(),
            source,
        })?;

    if !status.success() {
        return Err(StorageError::CowFailed {
            method: "extract",
            message: format!("failed to extract archive {}", archive.display()),
        });
    }
    Ok(())
}

fn copy_dir_flat(src: &Path, dst: &Path) -> Result<(), StorageError> {
    for entry in fs::read_dir(src).map_err(|source| StorageError::Io {
        path: src.to_path_buf(),
        source,
    })? {
        let entry = entry.map_err(|source| StorageError::Io {
            path: src.to_path_buf(),
            source,
        })?;
        let p = entry.path();
        if p.is_file() {
            let target = dst.join(entry.file_name());
            fs::copy(&p, &target).map_err(|source| StorageError::Io {
                path: target,
                source,
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::generate_manifest;
    use tempfile::tempdir;

    #[test]
    fn pull_list_and_remove_from_local_file_registry() {
        let tmp = tempdir().unwrap();
        let reg = tmp.path().join("registry");
        let bundle_src = reg.join("android-36-arm64");
        fs::create_dir_all(&bundle_src).unwrap();
        fs::write(bundle_src.join("Image"), b"arm64-kernel").unwrap();
        fs::write(bundle_src.join("super.img"), b"erofs-super").unwrap();
        fs::write(bundle_src.join("userdata-blank.img"), b"sparse-ud").unwrap();

        let manifest = generate_manifest(&bundle_src, "0.1.0", 36, Arch::Arm64).unwrap();
        fs::write(
            bundle_src.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let paths = StoragePaths {
            cache_dir: tmp.path().join("cache"),
            runtime_dir: tmp.path().join("run"),
        };

        let pulled = pull_image_bundle(
            &paths,
            "android-36",
            Arch::Arm64,
            &format!("file://{}", reg.display()),
        )
        .unwrap();
        assert_eq!(pulled.arch, Arch::Arm64);

        let listed = list_cached_images(&paths);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].tag, "android-36");

        remove_cached_image(&paths, "android-36").unwrap();
        assert!(list_cached_images(&paths).is_empty());
    }

    #[test]
    fn pull_tar_zst_archive_verifies_checksums() {
        // Skip only if `zstd` is unavailable on a minimal test host.
        if Command::new("zstd")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            return;
        }

        let tmp = tempdir().unwrap();
        let stage = tmp.path().join("stage");
        let bundle_src = stage.join("android-36-arm64");
        fs::create_dir_all(&bundle_src).unwrap();
        fs::write(bundle_src.join("Image"), b"arm64-kernel").unwrap();
        fs::write(bundle_src.join("super.img"), b"erofs-super").unwrap();
        fs::write(bundle_src.join("userdata-blank.img"), b"sparse-ud").unwrap();

        let manifest = generate_manifest(&bundle_src, "0.1.0", 36, Arch::Arm64).unwrap();
        fs::write(
            bundle_src.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let reg = tmp.path().join("registry");
        fs::create_dir_all(&reg).unwrap();
        let archive = reg.join("android-36-arm64.tar.zst");

        let mut tar = Command::new("tar")
            .args(["-C"])
            .arg(&stage)
            .args(["-cf", "-", "android-36-arm64"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let zstd_status = Command::new("zstd")
            .args(["-q", "-o"])
            .arg(&archive)
            .stdin(Stdio::from(tar.stdout.take().unwrap()))
            .status()
            .unwrap();
        assert!(zstd_status.success());
        assert!(tar.wait().unwrap().success());

        let paths = StoragePaths {
            cache_dir: tmp.path().join("cache"),
            runtime_dir: tmp.path().join("run"),
        };
        let pulled = pull_image_bundle(
            &paths,
            "android-36",
            Arch::Arm64,
            &format!("file://{}", reg.display()),
        )
        .unwrap();
        assert_eq!(pulled.arch, Arch::Arm64);
        assert!(pulled.manifest.is_some());
    }

    #[test]
    fn resolves_registry_sources_and_aliases() {
        assert_eq!(resolve_registry_url(None, None, None), R2_REGISTRY_BASE);
        assert_eq!(
            resolve_registry_url(Some(RegistrySource::GitHub), None, None),
            GITHUB_REGISTRY_BASE
        );
        assert_eq!(
            resolve_registry_url(Some(RegistrySource::R2), None, None),
            R2_REGISTRY_BASE
        );
        assert_eq!(
            resolve_registry_url(None, Some("github"), None),
            GITHUB_REGISTRY_BASE
        );
        assert_eq!(
            resolve_registry_url(None, Some("r2"), Some("https://ignored.example")),
            R2_REGISTRY_BASE
        );
        assert_eq!(
            resolve_registry_url(None, None, Some("github")),
            GITHUB_REGISTRY_BASE
        );
        assert_eq!(
            resolve_registry_url(
                Some(RegistrySource::GitHub),
                Some("https://mirror.internal/slimemu"),
                None
            ),
            "https://mirror.internal/slimemu"
        );
    }

    #[test]
    fn pull_signed_tar_zst_verifies_ed25519_and_sha256_and_rejects_tampering() {
        if Command::new("zstd")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            return;
        }

        let tmp = tempdir().unwrap();
        let stage = tmp.path().join("stage");
        let bundle_src = stage.join("android-36-arm64");
        fs::create_dir_all(&bundle_src).unwrap();
        fs::write(bundle_src.join("Image"), b"arm64-kernel").unwrap();
        fs::write(bundle_src.join("super.img"), b"erofs-super").unwrap();
        fs::write(bundle_src.join("userdata-blank.img"), b"sparse-ud").unwrap();

        let manifest = generate_manifest(&bundle_src, "0.1.0", 36, Arch::Arm64).unwrap();
        fs::write(
            bundle_src.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let reg = tmp.path().join("registry");
        fs::create_dir_all(&reg).unwrap();
        let archive = reg.join("android-36-arm64.tar.zst");

        let mut tar = Command::new("tar")
            .args(["-C"])
            .arg(&stage)
            .args(["-cf", "-", "android-36-arm64"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let zstd_status = Command::new("zstd")
            .args(["-q", "-o"])
            .arg(&archive)
            .stdin(Stdio::from(tar.stdout.take().unwrap()))
            .status()
            .unwrap();
        assert!(zstd_status.success());
        assert!(tar.wait().unwrap().success());

        // Generate keypair and sign archive (.sha256 + .sha256.sig).
        let key_path = tmp.path().join("release.key");
        let kp = generate_signing_keypair(&key_path).unwrap();
        let signed = sign_image_archive(&archive, &key_path).unwrap();
        assert_eq!(signed.public_key_base64, kp.public_key_base64);
        assert!(signed.sha256_path.is_file());
        assert!(signed.sig_path.is_file());

        let paths = StoragePaths {
            cache_dir: tmp.path().join("cache"),
            runtime_dir: tmp.path().join("run"),
        };

        // 1. Valid signature + pinned SHA-256 succeeds.
        let ok_opts = PullOptions {
            expected_sha256: Some(format!("sha256:{}", signed.sha256)),
            public_key_base64: Some(kp.public_key_base64.clone()),
            skip_signature_verify: false,
        };
        let pulled = pull_image_bundle_with_options(
            &paths,
            "android-36",
            Arch::Arm64,
            &format!("file://{}", reg.display()),
            &ok_opts,
        )
        .unwrap();
        assert_eq!(pulled.arch, Arch::Arm64);

        // 2. Wrong --sha256 pin fails before extraction.
        let bad_pin = PullOptions {
            expected_sha256: Some("0".repeat(64)),
            public_key_base64: Some(kp.public_key_base64.clone()),
            skip_signature_verify: false,
        };
        let pin_err = pull_image_bundle_with_options(
            &paths,
            "android-36",
            Arch::Arm64,
            &format!("file://{}", reg.display()),
            &bad_pin,
        )
        .unwrap_err();
        assert!(matches!(pin_err, StorageError::ChecksumMismatch { .. }));

        // 3. Wrong public key rejects signature before extraction.
        let other_kp = generate_signing_keypair(&tmp.path().join("other.key")).unwrap();
        let wrong_key = PullOptions {
            expected_sha256: None,
            public_key_base64: Some(other_kp.public_key_base64),
            skip_signature_verify: false,
        };
        let key_err = pull_image_bundle_with_options(
            &paths,
            "android-36",
            Arch::Arm64,
            &format!("file://{}", reg.display()),
            &wrong_key,
        )
        .unwrap_err();
        assert!(matches!(key_err, StorageError::SignatureInvalid { .. }));

        // 4. Tampering with .sha256 invalidates signature.
        fs::write(
            &signed.sha256_path,
            format!("{}  android-36-arm64.tar.zst\n", "a".repeat(64)),
        )
        .unwrap();
        let tamper_err = pull_image_bundle_with_options(
            &paths,
            "android-36",
            Arch::Arm64,
            &format!("file://{}", reg.display()),
            &ok_opts,
        )
        .unwrap_err();
        assert!(matches!(tamper_err, StorageError::SignatureInvalid { .. }));
    }

    #[test]
    fn default_image_public_key_decodes_to_valid_ed25519_key() {
        let b64 = DEFAULT_IMAGE_PUBLIC_KEY.expect("release public key should be embedded");
        let raw = BASE64.decode(b64).expect("valid base64");
        let bytes: [u8; 32] = raw.try_into().expect("32-byte Ed25519 verifying key");
        VerifyingKey::from_bytes(&bytes).expect("valid Ed25519 verifying key");
    }
}
