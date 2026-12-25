//! Owns which leftover compression temporaries may be deleted.

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::time::Duration;
use std::time::SystemTime;

use tracing::warn;

use super::SchedulingWindow;
use super::compress_file::TEMP_PREFIX;
use super::run_marker::RUN_MARKER_STALE_AFTER;
use super::super::TEMP_SUFFIX;
use super::super::metrics::TempCleanup;
use super::super::metrics;

const TEMP_FILE_STALE_AFTER: Duration = RUN_MARKER_STALE_AFTER;

fn is_rollout_temp_file_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(TEMP_SUFFIX) else {
        return false;
    };
    if let Some(random) = stem.strip_prefix(TEMP_PREFIX) {
        return !random.is_empty() && random.bytes().all(|byte| byte.is_ascii_alphanumeric());
    }
    if !stem.starts_with("rollout-") {
        return false;
    }
    // Retain cleanup of the legacy compression temporary name.
    if stem.ends_with(".jsonl.zst") {
        return true;
    }
    let Some((_, process_and_counter)) = stem.rsplit_once(".jsonl.decompress.") else {
        return false;
    };
    let Some((process, counter)) = process_and_counter.split_once('.') else {
        return false;
    };
    [process, counter]
        .into_iter()
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

pub(super) async fn cleanup_stale_temp(entry: &tokio::fs::DirEntry, window: &SchedulingWindow<'_>) {
    if !is_rollout_temp_file_name(entry.file_name().to_str().unwrap_or_default()) {
        return;
    }
    let path = entry.path();
    let cleanup_path = path.clone();
    // The worker owns physical exclusion through unlink, including when its
    // async observer is cancelled while storage is blocked.
    let Some(task) = window.admit(|| {
        tokio::task::spawn_blocking(move || cleanup_stale_temp_blocking(&cleanup_path))
    }) else {
        return;
    };
    match task.await {
        Ok(Ok(true)) => metrics::temp_cleanup(TempCleanup::Removed),
        Ok(Ok(false)) => {}
        result => {
            metrics::temp_cleanup(TempCleanup::Failed);
            warn!(target: super::LOG_TARGET, ?result, path = %path.display(), "stale rollout temporary cleanup deferred");
        }
    }
}

pub(in crate::compression) fn cleanup_stale_temp_blocking(path: &Path) -> io::Result<bool> {
    let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    if !is_rollout_temp_file_name(name) {
        return Ok(false);
    }
    // Materializers inherit the cold source's mtime before publication.
    // Age cannot establish that the corresponding producer has finished.
    let rollout = name
        .rsplit_once(".decompress.")
        .map(|(rollout, _)| rollout)
        .or_else(|| {
            name.strip_suffix(TEMP_SUFFIX)
                .filter(|name| name.ends_with(".jsonl.zst"))
        });
    let _owner = if let Some(rollout) = rollout {
        match super::super::try_lock_rollout_for_maintenance(&path.with_file_name(rollout)) {
            Ok(owner) => Some(owner),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) => return Err(error),
        }
    } else {
        None
    }; // Random compression stages are covered by the run marker.
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if !metadata.is_file()
        || !SystemTime::now()
            .duration_since(metadata.modified()?)
            .is_ok_and(|age| age >= TEMP_FILE_STALE_AFTER)
    {
        return Ok(false);
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}
