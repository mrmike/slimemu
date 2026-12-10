//! Persistent per-run log & telemetry archiving (`<cache_dir>/logs/<timestamp>-<id>/`).
//!
//! Captures `console.log`, `vz-stderr.log` / `crosvm-stderr.log`, guest `logcat.log`, and a
//! structured `run.json` summary before ephemeral VM workspaces are torn down, with bounded
//! retention (`DEFAULT_MAX_LOG_ARCHIVES`, overridable via `SLIM_EMU_MAX_LOG_ARCHIVES`).

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::error::StorageError;
use crate::store::{cleanup_dir, StoragePaths};

/// Default maximum number of archived run log directories retained on disk.
pub const DEFAULT_MAX_LOG_ARCHIVES: usize = 50;

/// Structured metadata persisted in `<archive_dir>/run.json` for post-run evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSummary {
    pub id: String,
    pub mode: String,
    pub image: String,
    pub backend: String,
    pub ram_mb: u32,
    pub cpus: u32,
    pub offline: bool,
    pub restored_from_snapshot: bool,
    pub started_at_unix: u64,
    pub ended_at_unix: u64,
    pub duration_ms: u64,
    pub boot_ready_ms: u64,
    pub teardown_reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub checkpoints: Vec<String>,
    #[serde(default)]
    pub archived_files: Vec<String>,
}

/// Entry returned by [`list_run_logs`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchivedRun {
    pub archive_dir: PathBuf,
    pub summary: RunSummary,
}

/// Resolve the configured maximum number of retained log archives (`0` disables pruning).
pub fn max_log_archives() -> usize {
    std::env::var("SLIM_EMU_MAX_LOG_ARCHIVES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_LOG_ARCHIVES)
}

/// Archive VM logs (`console.log`, `vz-stderr.log`, `crosvm-stderr.log`), optional guest `logcat`
/// lines, and `run.json` into `<cache_dir>/logs/<started_at_unix>-<id>/`, then prune older runs.
pub fn archive_run_logs(
    paths: &StoragePaths,
    work_dir: &Path,
    summary: &mut RunSummary,
    logcat_lines: Option<&[String]>,
    max_retained: usize,
) -> Result<PathBuf, StorageError> {
    let logs_root = paths.logs_dir();
    fs::create_dir_all(&logs_root).map_err(|source| StorageError::Io {
        path: logs_root.clone(),
        source,
    })?;

    let safe_id = sanitize_id(&summary.id);
    let archive_name = format!("{}-{safe_id}", summary.started_at_unix);
    let archive_dir = logs_root.join(archive_name);
    fs::create_dir_all(&archive_dir).map_err(|source| StorageError::Io {
        path: archive_dir.clone(),
        source,
    })?;

    let mut archived_files = Vec::new();

    for filename in ["console.log", "vz-stderr.log", "crosvm-stderr.log"] {
        let src = work_dir.join(filename);
        if let Ok(meta) = fs::metadata(&src) {
            if meta.is_file() && meta.len() > 0 {
                let dst = archive_dir.join(filename);
                if fs::copy(&src, &dst).is_ok() {
                    archived_files.push(filename.to_string());
                }
            }
        }
    }

    if let Some(lines) = logcat_lines {
        if !lines.is_empty() {
            let logcat_path = archive_dir.join("logcat.log");
            let mut body = lines.join("\n");
            body.push('\n');
            fs::write(&logcat_path, body).map_err(|source| StorageError::Io {
                path: logcat_path,
                source,
            })?;
            archived_files.push("logcat.log".to_string());
        }
    }

    archived_files.push("run.json".to_string());
    summary.archived_files = archived_files;

    let summary_path = archive_dir.join("run.json");
    let serialized = format!(
        "{}\n",
        serde_json::to_string_pretty(summary).unwrap_or_default()
    );
    fs::write(&summary_path, serialized).map_err(|source| StorageError::Io {
        path: summary_path,
        source,
    })?;

    debug!(
        id = %summary.id,
        dir = %archive_dir.display(),
        files = ?summary.archived_files,
        "archived run logs"
    );

    if max_retained > 0 {
        let _ = prune_run_logs(paths, max_retained);
    }

    Ok(archive_dir)
}

/// List archived runs sorted newest-first (by `started_at_unix` descending, then directory name).
pub fn list_run_logs(paths: &StoragePaths) -> Vec<ArchivedRun> {
    let logs_root = paths.logs_dir();
    let Ok(rd) = fs::read_dir(&logs_root) else {
        return Vec::new();
    };

    let mut runs = Vec::new();
    for entry in rd.flatten() {
        let dir = entry.path();
        let meta_path = dir.join("run.json");
        if !meta_path.is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&meta_path) else {
            continue;
        };
        if let Ok(summary) = serde_json::from_str::<RunSummary>(&raw) {
            runs.push(ArchivedRun {
                archive_dir: dir,
                summary,
            });
        }
    }

    runs.sort_by(|a, b| {
        b.summary
            .started_at_unix
            .cmp(&a.summary.started_at_unix)
            .then_with(|| b.archive_dir.cmp(&a.archive_dir))
    });
    runs
}

/// Resolve an archived run by `"latest"`, exact `id`, directory name, or suffix/prefix match.
pub fn find_run_log(paths: &StoragePaths, selector: &str) -> Option<ArchivedRun> {
    let runs = list_run_logs(paths);
    if selector.is_empty() || selector.eq_ignore_ascii_case("latest") {
        return runs.into_iter().next();
    }

    runs.into_iter().find(|r| {
        r.summary.id == selector
            || r.archive_dir
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n == selector || n.ends_with(selector))
                .unwrap_or(false)
    })
}

/// Prune oldest archived run directories, keeping the newest `keep` entries. Returns count deleted.
pub fn prune_run_logs(paths: &StoragePaths, keep: usize) -> Result<usize, StorageError> {
    let runs = list_run_logs(paths);
    if runs.len() <= keep {
        return Ok(0);
    }
    let mut removed = 0usize;
    for old in runs.into_iter().skip(keep) {
        cleanup_dir(&old.archive_dir)?;
        removed += 1;
    }
    Ok(removed)
}

fn sanitize_id(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "run".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_summary(id: &str, started: u64) -> RunSummary {
        RunSummary {
            id: id.to_string(),
            mode: "daemon_lease".to_string(),
            image: "android-36".to_string(),
            backend: "vz".to_string(),
            ram_mb: 768,
            cpus: 2,
            offline: false,
            restored_from_snapshot: true,
            started_at_unix: started,
            ended_at_unix: started + 5,
            duration_ms: 5000,
            boot_ready_ms: 720,
            teardown_reason: "released".to_string(),
            exit_code: None,
            checkpoints: vec!["cp-1".to_string()],
            archived_files: Vec::new(),
        }
    }

    #[test]
    fn archives_lists_resolves_and_prunes_run_logs() {
        let tmp = tempdir().unwrap();
        let paths = StoragePaths {
            cache_dir: tmp.path().join("cache"),
            runtime_dir: tmp.path().join("run"),
        };

        for (i, id) in ["lease-1", "lease-2", "lease-3"].iter().enumerate() {
            let work = paths.instances_dir().join(id);
            fs::create_dir_all(&work).unwrap();
            fs::write(work.join("console.log"), format!("boot log for {id}\n")).unwrap();
            fs::write(work.join("vz-stderr.log"), "vz helper ok\n").unwrap();

            let mut summary = sample_summary(id, 1_700_000_000 + (i as u64) * 10);
            let logcat = vec![format!("I/Test: line from {id}")];
            let dir = archive_run_logs(&paths, &work, &mut summary, Some(&logcat), 2).unwrap();
            assert!(dir.join("console.log").is_file());
            assert!(dir.join("vz-stderr.log").is_file());
            assert!(dir.join("logcat.log").is_file());
            assert!(dir.join("run.json").is_file());
        }

        // Retention max_retained=2 keeps only lease-3 (newest) and lease-2.
        let runs = list_run_logs(&paths);
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].summary.id, "lease-3");
        assert_eq!(runs[1].summary.id, "lease-2");

        let latest = find_run_log(&paths, "latest").unwrap();
        assert_eq!(latest.summary.id, "lease-3");
        let by_id = find_run_log(&paths, "lease-2").unwrap();
        assert_eq!(by_id.summary.id, "lease-2");
        assert!(find_run_log(&paths, "lease-1").is_none());

        let pruned = prune_run_logs(&paths, 1).unwrap();
        assert_eq!(pruned, 1);
        assert_eq!(list_run_logs(&paths).len(), 1);
    }
}
