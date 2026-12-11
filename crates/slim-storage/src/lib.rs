//! Storage engine for Slim Android Emulator:
//! - Zero-copy CoW disk cloning (`clonefile(2)` on macOS APFS, `FICLONE` reflink on Linux
//!   btrfs/xfs, `qcow2` backing-file overlays on Linux ext4, and sparse copy fallback)
//! - Local VM image bundle discovery (SlimEmu `manifest.json` + Cuttlefish/VirtIO layouts)
//! - Per-instance workspace lifecycle and deterministic golden snapshot keys

pub mod bundle;
pub mod cow;
pub mod error;
pub mod logs;
pub mod registry;
pub mod snapshot;
pub mod store;

pub use bundle::{generate_manifest, sha256_file, ChecksumReport, ImageBundle};
pub use cow::{
    clone_disk, is_qcow2_file, materialize_standalone_disk, probe_cow_support, ClonedDisk,
    CowCapabilities, CowMethod, CowStrategy,
};
pub use error::StorageError;
pub use logs::{
    archive_run_logs, find_run_log, list_run_logs, max_log_archives, prune_run_logs, ArchivedRun,
    RunSummary, DEFAULT_MAX_LOG_ARCHIVES,
};
pub use registry::{
    generate_signing_keypair, list_cached_images, pull_image_bundle,
    pull_image_bundle_with_options, remove_cached_image, resolve_registry_url, sign_image_archive,
    verify_archive_integrity, CachedImageSummary, PullOptions, RegistrySource, SignedArchiveReport,
    SigningKeypair, DEFAULT_IMAGE_PUBLIC_KEY, DEFAULT_REGISTRY_BASE, GITHUB_REGISTRY_BASE,
    R2_REGISTRY_BASE,
};
pub use snapshot::{
    host_os_version, now_unix_secs, CheckpointEntry, CheckpointStore, GoldenSnapshotEntry,
    GoldenSnapshotMeta, GoldenSnapshotStore,
};
pub use store::{InstanceWorkspace, SnapshotKey, StoragePaths};
