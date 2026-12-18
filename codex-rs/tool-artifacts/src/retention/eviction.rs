//! Apply thread and global retention budgets using indexed or scan-only eviction.
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use crate::{
    ARTIFACT_RECLAIM_QUARANTINE, MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD,
    MAX_RETAINED_ARTIFACT_BYTES_TOTAL, RetentionModeKind, lock_retention_registry,
    max_retained_artifacts_per_thread, pressure,
};
use crate::artifact_family::{
    EvictionFamilyInventory, artifact_is_protected_blocking, logical_artifact_sizes_in_directory,
    remove_listed_logical_artifact_files,
};
use crate::retention::index::{
    RetentionIndexToken, RetentionRootMode, invalidate_root_after_ambiguous_failure,
    max_retained_artifacts_total, normalized_retention_path, publish_known_remove,
    tool_output_root_for_directory,
};
use crate::retention::listing::retention_thread_directories_blocking;
use crate::retention::locks::without_shared_retention_lock;
#[cfg(windows)]
use crate::immutable_snapshot_cache;

// One hold of the shared retention lock evicts for about this long, and always
// at least one artifact. A root far over its limits (protections released in
// bulk, another process's writes) is brought under them by a background drain
// that takes the lock once per batch and rests in between; a commit, in any
// process, polls for the lock every 50 ms, so the rest must be longer than that.
const RETENTION_EVICTION_BATCH_TIME: std::time::Duration = std::time::Duration::from_millis(50);

#[derive(Debug)]
enum InactiveRemovalOutcome {
    RemovedOrAbsent,
    Active,
    Ambiguous(std::io::Error),
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RetentionUsage {
    pub(crate) thread_bytes: u64,
    pub(crate) global_bytes: u64,
}

/// Bounds one hold of the shared retention lock by an eviction pass. The first
/// eviction is always allowed, so every pass makes progress. When a pass stops
/// with a limit still exceeded it records which one; the remainder belongs to
/// the background drain, never to the commit that happened to find it.
pub(crate) struct EvictionBudget {
    started: std::time::Instant,
    limit: std::time::Duration,
    attempted: usize,
    pub(crate) removed: usize,
    pub(crate) thread_backlog: bool,
    pub(crate) global_backlog: bool,
    family_inventory: EvictionFamilyInventory,
}

impl EvictionBudget {
    pub(crate) fn new() -> Self {
        Self {
            started: std::time::Instant::now(),
            limit: RETENTION_EVICTION_BATCH_TIME,
            attempted: 0,
            removed: 0,
            thread_backlog: false,
            global_backlog: false,
            family_inventory: EvictionFamilyInventory::default(),
        }
    }

    /// A scan lists the root before it can evict, so the listing's cost buys an
    /// equally long eviction. Otherwise a root of N candidates would be scanned
    /// N times to evict N artifacts.
    fn listed(&mut self) {
        self.limit = self.limit.max(self.started.elapsed());
        self.started = std::time::Instant::now();
    }

    fn spent(&self) -> bool {
        self.attempted > 0 && self.started.elapsed() >= self.limit
    }

    pub(crate) fn backlog(&self) -> bool {
        self.thread_backlog || self.global_backlog
    }
}

pub(crate) fn enforce_indexed_thread_retention_blocking(
    root: &Path,
    directory: &Path,
    keep_path: &Path,
    reserved_bytes: u64,
    reserved_artifacts: usize,
    budget: &mut EvictionBudget,
) -> bool {
    let directory = normalized_retention_path(directory);
    let keep_path = normalized_retention_path(keep_path);
    let mut cursor: Option<PathBuf> = None;
    loop {
        let candidate = {
            let registry = lock_retention_registry();
            let Some(state) = registry.roots.get(root) else {
                return false;
            };
            let RetentionRootMode::Indexed(index) = &state.mode else {
                return false;
            };
            let (thread_bytes, thread_unprotected) = index.thread_cache_totals(&directory);
            if thread_unprotected.saturating_add(reserved_artifacts)
                <= max_retained_artifacts_per_thread()
                && thread_bytes.saturating_add(reserved_bytes)
                    <= MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD
            {
                return true;
            }
            let reason = pressure::EvictionReason {
                scope: "thread",
                artifact_count_limit: thread_unprotected.saturating_add(reserved_artifacts) > max_retained_artifacts_per_thread(),
                logical_storage_byte_limit: thread_bytes.saturating_add(reserved_bytes) > MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD,
            };
            index.threads.get(&directory).and_then(|thread| {
                use std::ops::Bound::{Excluded, Unbounded};
                let lower = cursor.as_deref().map_or(Unbounded, Excluded);
                thread.unprotected_paths.range::<Path, _>((lower, Unbounded)).find_map(|path| {
                    let record = index.records.get(path)?;
                    (!record.protected && path != &keep_path).then(
                        || {
                            (
                                path.clone(),
                                reason,
                                RetentionIndexToken {
                                    root: root.to_path_buf(),
                                    generation: Some(state.generation),
                                    starting_mode: RetentionModeKind::Indexed,
                                },
                            )
                        },
                    )
                })
            })
        };
        let Some((path, reason, token)) = candidate else {
            return true;
        };
        if budget.spent() {
            budget.thread_backlog = true;
            return true;
        }
        budget.attempted += 1;
        cursor = Some(path.clone());
        match remove_inactive_output_path_blocking(path.clone(), reason, &mut budget.family_inventory) {
            InactiveRemovalOutcome::RemovedOrAbsent => {
                budget.removed += 1;
                publish_known_remove(&token, &path, true);
            }
            InactiveRemovalOutcome::Active => {}
            InactiveRemovalOutcome::Ambiguous(error) => {
                tracing::debug!(target: "codex_core::tools::command_output_artifact", %error, "artifact removal remained ambiguous");
                invalidate_root_after_ambiguous_failure(root);
                return false;
            }
        }
    }
}

pub(crate) fn enforce_indexed_global_retention_blocking(
    root: &Path,
    keep_path: &Path,
    reserved_bytes: u64,
    reserved_artifacts: usize,
    budget: &mut EvictionBudget,
) -> bool {
    let keep_path = normalized_retention_path(keep_path);
    let mut cursor: Option<(SystemTime, PathBuf)> = None;
    loop {
        let candidate = {
            let registry = lock_retention_registry();
            let Some(state) = registry.roots.get(root) else {
                return false;
            };
            let RetentionRootMode::Indexed(index) = &state.mode else {
                return false;
            };
            if index.unprotected.saturating_add(reserved_artifacts)
                <= max_retained_artifacts_total()
                && index.unprotected_bytes.saturating_add(reserved_bytes)
                    <= MAX_RETAINED_ARTIFACT_BYTES_TOTAL
            {
                return true;
            }
            let reason = pressure::EvictionReason {
                scope: "global",
                artifact_count_limit: index.unprotected.saturating_add(reserved_artifacts) > max_retained_artifacts_total(),
                logical_storage_byte_limit: index.unprotected_bytes.saturating_add(reserved_bytes) > MAX_RETAINED_ARTIFACT_BYTES_TOTAL,
            };
            use std::ops::Bound::{Excluded, Unbounded};
            let lower = cursor.as_ref().map_or(Unbounded, Excluded);
            index.global_order.range::<(SystemTime, PathBuf), _>((lower, Unbounded)).find_map(|(modified, path)| {
                let record = index.records.get(path)?;
                (!record.protected && path != &keep_path).then(|| {
                    (
                        (*modified, path.clone()),
                        reason,
                        RetentionIndexToken {
                            root: root.to_path_buf(),
                            generation: Some(state.generation),
                            starting_mode: RetentionModeKind::Indexed,
                        },
                    )
                })
            })
        };
        let Some((key, reason, token)) = candidate else {
            return true;
        };
        if budget.spent() {
            budget.global_backlog = true;
            return true;
        }
        budget.attempted += 1;
        let path = key.1.clone();
        cursor = Some(key);
        match remove_inactive_output_path_blocking(path.clone(), reason, &mut budget.family_inventory) {
            InactiveRemovalOutcome::RemovedOrAbsent => {
                budget.removed += 1;
                publish_known_remove(&token, &path, true);
            }
            InactiveRemovalOutcome::Active => {}
            InactiveRemovalOutcome::Ambiguous(error) => {
                tracing::debug!(target: "codex_core::tools::command_output_artifact", %error, "artifact removal remained ambiguous");
                invalidate_root_after_ambiguous_failure(root);
                return false;
            }
        }
    }
}

pub(crate) fn run_scan_only_retention_blocking(
    root: &Path,
    directory: &Path,
    keep_path: &Path,
    reserved_bytes: u64,
    reserved_artifacts: usize,
    budget: &mut EvictionBudget,
) -> Option<RetentionUsage> {
    let thread_scan = enforce_retention_scan_locked_blocking(
        directory,
        keep_path,
        reserved_bytes,
        reserved_artifacts,
        budget,
    );
    if !thread_scan {
        return None;
    }
    enforce_global_retention_scan_locked_blocking(
        root,
        &normalized_retention_path(directory),
        &normalized_retention_path(keep_path),
        reserved_bytes,
        reserved_artifacts,
        budget,
    )
}

fn enforce_retention_scan_locked_blocking(
    directory: &Path,
    keep_path: &Path,
    reserved_bytes: u64,
    reserved_artifacts: usize,
    budget: &mut EvictionBudget,
) -> bool {
    let Ok(family_sizes) = logical_artifact_sizes_in_directory(directory) else {
        return false;
    };
    let Ok(mut entries) = std::fs::read_dir(directory) else {
        return false;
    };
    let mut paths = Vec::new();
    let mut total_bytes = 0_u64;
    loop {
        let entry = match entries.next().transpose() {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(_) => return false,
        };
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) == Some("log") {
            let Some(bytes) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| family_sizes.get(stem))
                .copied()
            else {
                return false;
            };
            let Ok(protected) = artifact_is_protected_blocking(&path) else {
                return false;
            };
            if !protected {
                let Some(updated_total) = total_bytes.checked_add(bytes) else {
                    return false;
                };
                total_bytes = updated_total;
            }
            paths.push((path.clone(), bytes, protected));
        }
    }
    paths.sort_unstable_by(|(left, ..), (right, ..)| left.cmp(right));
    budget.listed();

    let mut remove_count = paths
        .iter()
        .filter(|(_, _, protected)| !protected)
        .count()
        .saturating_add(reserved_artifacts)
        .saturating_sub(max_retained_artifacts_per_thread());
    for (path, bytes, protected) in paths {
        if remove_count == 0
            && total_bytes.saturating_add(reserved_bytes) <= MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD
        {
            break;
        }
        if path == keep_path || protected {
            continue;
        }
        if budget.spent() {
            budget.thread_backlog = true;
            break;
        }
        budget.attempted += 1;
        let reason = pressure::EvictionReason {
            scope: "thread",
            artifact_count_limit: remove_count > 0,
            logical_storage_byte_limit: total_bytes.saturating_add(reserved_bytes) > MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD,
        };
        match remove_inactive_output_path_blocking(path, reason, &mut budget.family_inventory) {
            InactiveRemovalOutcome::RemovedOrAbsent => {
                budget.removed += 1;
                remove_count = remove_count.saturating_sub(1);
                total_bytes = total_bytes.saturating_sub(bytes);
            }
            InactiveRemovalOutcome::Active => {}
            InactiveRemovalOutcome::Ambiguous(error) => {
                tracing::debug!(target: "codex_core::tools::command_output_artifact", %error, "artifact removal remained ambiguous");
                return false;
            }
        }
    }
    true
}


fn enforce_global_retention_scan_locked_blocking(
    tool_output_root: &Path,
    directory: &Path,
    keep_path: &Path,
    reserved_bytes: u64,
    reserved_artifacts: usize,
    budget: &mut EvictionBudget,
) -> Option<RetentionUsage> {
    let Ok(thread_directories) = retention_thread_directories_blocking(tool_output_root) else {
        return None;
    };
    let mut paths = Vec::new();
    let mut usage = RetentionUsage::default();
    let mut observed_thread = false;
    for thread_directory in thread_directories {
        observed_thread |= thread_directory == directory;
        let Ok(family_sizes) = logical_artifact_sizes_in_directory(&thread_directory) else {
            return None;
        };
        let Ok(mut entries) = std::fs::read_dir(&thread_directory) else {
            return None;
        };
        loop {
            let entry = match entries.next().transpose() {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(_) => return None,
            };
            let path = entry.path();
            if path.extension().and_then(|extension| extension.to_str()) == Some("log") {
                let Ok(metadata) = entry.metadata() else {
                    return None;
                };
                let bytes = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .and_then(|stem| family_sizes.get(stem))
                    .copied()?;
                let Ok(modified) = metadata.modified() else {
                    return None;
                };
                let Ok(protected) = artifact_is_protected_blocking(&path) else {
                    return None;
                };
                if !protected {
                    usage.global_bytes = usage.global_bytes.checked_add(bytes)?;
                    if thread_directory == directory {
                        usage.thread_bytes = usage.thread_bytes.checked_add(bytes)?;
                    }
                }
                paths.push((modified, path.clone(), bytes, protected));
            }
        }
    }
    paths.sort_unstable_by(|(left_time, left_path, ..), (right_time, right_path, ..)| {
        left_time
            .cmp(right_time)
            .then_with(|| left_path.cmp(right_path))
    });
    budget.listed();
    let mut remove_count = paths
        .iter()
        .filter(|(_, _, _, protected)| !protected)
        .count()
        .saturating_add(reserved_artifacts)
        .saturating_sub(max_retained_artifacts_total());
    for (_, path, bytes, protected) in paths {
        if remove_count == 0
            && usage.global_bytes.saturating_add(reserved_bytes) <= MAX_RETAINED_ARTIFACT_BYTES_TOTAL
        {
            break;
        }
        if !protected && path != keep_path {
            if budget.spent() {
                budget.global_backlog = true;
                break;
            }
            budget.attempted += 1;
            let reason = pressure::EvictionReason {
                scope: "global",
                artifact_count_limit: remove_count > 0,
                logical_storage_byte_limit: usage.global_bytes.saturating_add(reserved_bytes) > MAX_RETAINED_ARTIFACT_BYTES_TOTAL,
            };
            let same_thread = path.parent() == Some(directory);
            match remove_inactive_output_path_blocking(path, reason, &mut budget.family_inventory) {
                InactiveRemovalOutcome::RemovedOrAbsent => {
                    budget.removed += 1;
                    remove_count = remove_count.saturating_sub(1);
                    usage.global_bytes = usage.global_bytes.saturating_sub(bytes);
                    if same_thread {
                        usage.thread_bytes = usage.thread_bytes.saturating_sub(bytes);
                    }
                }
                InactiveRemovalOutcome::Active => {}
                InactiveRemovalOutcome::Ambiguous(error) => {
                    tracing::debug!(target: "codex_core::tools::command_output_artifact", %error, "artifact removal remained ambiguous");
                    return None;
                }
            }
        }
    }
    // An alias outside the traversed root or a directory which vanished
    // cannot be priced as empty. Leave those cases to the independent lookup.
    observed_thread.then_some(usage)
}

pub(crate) fn retention_usage_locked_blocking(directory: &Path) -> RetentionUsage {
    let root = tool_output_root_for_directory(directory);
    let directory = normalized_retention_path(directory);
    let indexed_usage = {
        let registry = lock_retention_registry();
        registry
            .roots
            .get(&root)
            .and_then(|state| match &state.mode {
                RetentionRootMode::Indexed(index) => Some(RetentionUsage {
                    thread_bytes: index.thread_cache_totals(&directory).0,
                    global_bytes: index.unprotected_bytes,
                }),
                // An unavailable index is not evidence of an exhausted quota.
                // The caller holds the retention permit; scan outside the
                // registry mutex and the shared lock, just as for scan-only
                // roots. Real scan errors still fail closed below.
                RetentionRootMode::Dirty
                | RetentionRootMode::Reconciling { .. }
                | RetentionRootMode::ScanOnly { .. } => None,
            })
    };
    if let Some(usage) = indexed_usage {
        return usage;
    }
    RetentionUsage {
        thread_bytes: log_bytes_in_directory_blocking(&directory, false).unwrap_or(u64::MAX),
        global_bytes: without_shared_retention_lock(&root, || {
            log_bytes_in_tool_output_root_blocking(&root)
        })
        .and_then(Result::ok)
        .unwrap_or(u64::MAX),
    }
}

fn log_bytes_in_directory_blocking(
    directory: &Path,
    include_protected: bool,
) -> std::io::Result<u64> {
    let family_sizes = logical_artifact_sizes_in_directory(directory)?;
    let mut entries = std::fs::read_dir(directory)?;
    let mut bytes = 0_u64;
    while let Some(entry) = entries.next().transpose()? {
        if entry.path().extension().and_then(|value| value.to_str()) == Some("log") {
            if !include_protected && artifact_is_protected_blocking(&entry.path())? {
                continue;
            }
            let path = entry.path();
            let family_bytes = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| family_sizes.get(stem))
                .copied()
                .ok_or_else(|| {
                    std::io::Error::other("artifact family changed during retention scan")
                })?;
            bytes = bytes.checked_add(family_bytes).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "thread artifact byte total overflowed",
                )
            })?;
        }
    }
    Ok(bytes)
}

fn log_bytes_in_tool_output_root_blocking(root: &Path) -> std::io::Result<u64> {
    let mut entries = std::fs::read_dir(root)?;
    let mut bytes = 0_u64;
    while let Some(entry) = entries.next().transpose()? {
        if entry.file_name() != ARTIFACT_RECLAIM_QUARANTINE && entry.metadata()?.is_dir() {
            bytes = bytes
                .checked_add(log_bytes_in_directory_blocking(&entry.path(), false)?)
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "global artifact byte total overflowed",
                    )
                })?;
        }
    }
    Ok(bytes)
}

fn remove_inactive_output_path_blocking(
    path: PathBuf,
    reason: pressure::EvictionReason,
    inventory: &mut EvictionFamilyInventory,
) -> InactiveRemovalOutcome {
    // Release completed recovery residency before the existing writer/retention
    // admission probes; otherwise a cache lease would look like active work.
    #[cfg(windows)]
    let _cache_mutation = immutable_snapshot_cache::shared().mutating(&path);
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return InactiveRemovalOutcome::RemovedOrAbsent;
        }
        Err(err) => return InactiveRemovalOutcome::Ambiguous(err),
    };
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return InactiveRemovalOutcome::Active;
        }
        Err(err) => return InactiveRemovalOutcome::Ambiguous(err.into()),
    }
    // A cached retention index can predate another process's protection marker.
    // Recheck under the existing retention and writer locks before deleting any
    // family member. Treat a stale index as ambiguous so its obsolete byte/count
    // totals cannot drive eviction of unrelated artifacts either.
    match artifact_is_protected_blocking(&path) {
        Ok(false) => {}
        Ok(true) => {
            return InactiveRemovalOutcome::Ambiguous(std::io::Error::other(
                "artifact acquired tool-history protection after retention indexing",
            ));
        }
        Err(err) => return InactiveRemovalOutcome::Ambiguous(err),
    }
    let members = match inventory.take(&path) {
        Ok(members) => members,
        Err(error) => {
            pressure::record_eviction(&path, reason, serde_json::json!({
                "status":"unknown", "error":error.to_string()
            }), false);
            return InactiveRemovalOutcome::Ambiguous(error);
        }
    };
    let before = pressure::before_eviction(&path, &members);
    let removal = remove_listed_logical_artifact_files(&path, &members);
    let removed = removal.is_ok()
        || removal.as_ref().is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
    pressure::record_eviction(&path, reason, before, removed);
    match removal {
        Ok(()) => InactiveRemovalOutcome::RemovedOrAbsent,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            InactiveRemovalOutcome::RemovedOrAbsent
        }
        Err(err) => InactiveRemovalOutcome::Ambiguous(err),
    }
}
