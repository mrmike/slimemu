use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("missing required image file '{name}' in bundle {dir}")]
    MissingBundleFile { name: &'static str, dir: PathBuf },
    #[error("invalid image manifest at {path}: {source}")]
    InvalidManifest {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("SHA-256 mismatch for {file}: expected {expected}, got {actual}")]
    ChecksumMismatch {
        file: String,
        expected: String,
        actual: String,
    },
    #[error("invalid signature for {file}: {message}")]
    SignatureInvalid { file: String, message: String },
    #[error("unsupported registry source '{0}' (expected r2 or github)")]
    InvalidRegistrySource(String),
    #[error("CoW disk cloning failed ({method}): {message}")]
    CowFailed {
        method: &'static str,
        message: String,
    },
    #[error("unsupported CoW strategy '{0}' (expected auto, clonefile, reflink, qcow2, or copy)")]
    InvalidCowStrategy(String),
}
