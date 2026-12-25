//! Owns temporary clone directories, including removal of abandoned ones.

use std::path::Path;
use std::time::Duration;

use tempfile::TempDir;
use tracing::warn;

use super::Deadline;

const CURATED_PLUGINS_STALE_SCAN_LIMIT: usize = 256;

const CURATED_PLUGINS_STALE_DELETE_LIMIT: usize = 2;

// Keep this comfortably above a normal sync attempt so we do not race another Codex process.
const CURATED_PLUGINS_STALE_TEMP_DIR_MAX_AGE: Duration = Duration::from_secs(10 * 60);

pub(super) fn prepare_curated_repo_parent_and_temp_dir(repo_path: &Path) -> Result<TempDir, String> {
    let Some(parent) = repo_path.parent() else {
        return Err(format!(
            "failed to determine curated plugins parent directory for {}",
            repo_path.display()
        ));
    };
    std::fs::create_dir_all(parent).map_err(|err| {
        format!(
            "failed to create curated plugins parent directory {}: {err}",
            parent.display()
        )
    })?;
    let clone_dir = tempfile::Builder::new()
        .prefix("plugins-clone-")
        .tempdir_in(parent)
        .map_err(|err| {
            format!(
                "failed to create temporary curated plugins directory in {}: {err}",
                parent.display()
            )
        })?;
    Ok(clone_dir)
}

pub(super) fn remove_stale_curated_repo_temp_dirs(parent: &Path, deadline: Deadline) {
    if !deadline.has_time() {
        return;
    }
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(err) => {
            warn!(
                target: super::LOG_TARGET, error = %err,
                parent = %parent.display(),
                "failed to list curated plugins temp directory parent for stale cleanup"
            );
            return;
        }
    };

    let mut entry_error_logged = false;
    let mut removals = 0;
    for entry in entries.take(CURATED_PLUGINS_STALE_SCAN_LIMIT) {
        if !deadline.has_time() || removals == CURATED_PLUGINS_STALE_DELETE_LIMIT {
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                if !entry_error_logged {
                    warn!(
                        target: super::LOG_TARGET, error = %err,
                        parent = %parent.display(),
                        "curated plugins stale cleanup skipped unreadable directory entries"
                    );
                    entry_error_logged = true;
                }
                continue;
            }
        };
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(err) => {
                warn!(
                    target: super::LOG_TARGET, error = %err,
                    path = %entry.path().display(),
                    "failed to inspect curated plugins temp directory entry"
                );
                continue;
            }
        };
        if !file_type.is_dir() {
            continue;
        }

        let path = entry.path();
        let is_plugins_clone_dir = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("plugins-clone-"));
        if !is_plugins_clone_dir {
            continue;
        }

        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(err) => {
                warn!(
                    target: super::LOG_TARGET, error = %err,
                    path = %path.display(),
                    "failed to read curated plugins temp directory metadata"
                );
                continue;
            }
        };
        let modified = match metadata.modified() {
            Ok(modified) => modified,
            Err(err) => {
                warn!(
                    target: super::LOG_TARGET, error = %err,
                    path = %path.display(),
                    "failed to read curated plugins temp directory modification time"
                );
                continue;
            }
        };
        let age = match modified.elapsed() {
            Ok(age) => age,
            Err(err) => {
                warn!(
                    target: super::LOG_TARGET, error = %err,
                    path = %path.display(),
                    "failed to compute curated plugins temp directory age"
                );
                continue;
            }
        };
        if age < CURATED_PLUGINS_STALE_TEMP_DIR_MAX_AGE {
            continue;
        }

        if !deadline.has_time() {
            break;
        }
        // An individual recursive deletion is synchronous and can overrun.
        removals += 1;
        if let Err(err) = std::fs::remove_dir_all(&path) {
            warn!(
                target: super::LOG_TARGET, error = %err,
                path = %path.display(),
                "failed to remove stale curated plugins temp directory"
            );
        }
    }
}
