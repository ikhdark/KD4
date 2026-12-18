//! Rebuild and incrementally reconcile retention indexes from directory listings.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use crate::{
    MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD, MAX_RETAINED_ARTIFACT_BYTES_TOTAL, RetentionModeKind,
    lock_retention_registry, max_retained_artifacts_per_thread,
};
use crate::logical_transaction::reconcile_logical_artifact_transaction;
use crate::retention::index::{
    ArtifactRetentionRecord, RetentionIndex, RetentionRootMode, capture_retention_token,
    indexing_disabled, insert_dirty_root, max_retained_artifacts_total, next_index_generation,
    normalized_tool_output_root, publish_known_record, publish_known_remove, reject_stale_delta,
    root_mode_kind, transition_current_root_to_dirty,
};
use crate::retention::listing::{
    RetentionScanCandidate, ThreadRetentionListing, artifact_retention_record_blocking,
    list_thread_retention_directory_blocking, scan_retention_root_blocking,
    visit_retention_thread_directories_blocking,
};
use crate::retention::locks::observe_retention_interprocess_generation;

// Artifacts referenced by durable thread history stay protected, so a root
// holds far more records than the unprotected retention limit. Only evictable
// records are indexed and counted here; protected records are validated by
// every listing but never indexed, so durable history growth cannot push the
// root past this cap. Past it every commit falls back to full-root scans (~0.3s
// each on Windows at 11K records, far longer at 260K), holding the per-root
// commit permit; memory tracks actual records (~0.8 KB each).
const MAX_RETENTION_INDEX_RECORDS: usize = 262_144;

pub(crate) const MAX_UNFINISHED_DEFERRED_REBUILDS: u8 = 3;

/// Rebuilds the root's index from a full scan, and reports the artifacts
/// whose transaction markers the scan listed.
pub(crate) fn reconcile_retention_root_listing_transactions_blocking(
    root: &Path,
    transactions: &mut Vec<PathBuf>,
) -> RetentionModeKind {
    if indexing_disabled().load(Ordering::Acquire) {
        return RetentionModeKind::Disabled;
    }
    let root = normalized_tool_output_root(root);
    let generation = {
        let mut registry = lock_retention_registry();
        if !registry.roots.contains_key(&root)
            && insert_dirty_root(&mut registry, root.clone()).is_none()
        {
            return RetentionModeKind::Disabled;
        }
        let Some(generation) = next_index_generation() else {
            return RetentionModeKind::Disabled;
        };
        registry.access_clock = registry.access_clock.saturating_add(1);
        let access = registry.access_clock;
        let Some(state) = registry.roots.get_mut(&root) else {
            return RetentionModeKind::Disabled;
        };
        state.generation = generation;
        state.mode = RetentionRootMode::Reconciling { invalidated: false };
        state.last_access = access;
        generation
    };

    let scan = scan_retention_root_blocking(&root, MAX_RETENTION_INDEX_RECORDS).map(
        |(candidate, listed)| {
            *transactions = listed;
            candidate
        },
    );
    let mut registry = lock_retention_registry();
    let Some(state) = registry.roots.get_mut(&root) else {
        let _ = insert_dirty_root(&mut registry, root);
        return RetentionModeKind::Dirty;
    };
    if state.generation != generation {
        return root_mode_kind(&state.mode);
    }
    let invalidated = matches!(
        state.mode,
        RetentionRootMode::Reconciling { invalidated: true }
    );
    if invalidated {
        if let Some(generation) = next_index_generation() {
            state.generation = generation;
        }
        state.mode = RetentionRootMode::Dirty;
        return RetentionModeKind::Dirty;
    }
    match scan {
        Ok(candidate) => {
            match candidate {
                RetentionScanCandidate::Indexed(index) => {
                    state.mode = RetentionRootMode::Indexed(index);
                    RetentionModeKind::Indexed
                }
                RetentionScanCandidate::Oversized => {
                    state.mode = RetentionRootMode::ScanOnly {
                        operations_since_probe: 0,
                    };
                    RetentionModeKind::ScanOnly
                }
            }
        }
        Err(_) => {
            state.mode = RetentionRootMode::Dirty;
            RetentionModeKind::Dirty
        }
    }
}

/// Starts a due refresh: observes the shared generation it starts from and
/// lists the root. Returns the generation, capacity, and directories to list,
/// including indexed directories that have since been removed.
pub(crate) fn begin_retention_refresh_blocking(root: &Path) -> Option<(u64, usize, BTreeSet<PathBuf>)> {
    let (generation, capacity) = {
        let registry = lock_retention_registry();
        let state = registry.roots.get(root)?;
        // A rebuild that replaced the index since scheduling also cleared this.
        let RetentionRootMode::Indexed(index) = &state.mode else {
            return None;
        };
        if !index.background_reconciliation_pending {
            return None;
        }
        (state.generation, MAX_RETENTION_INDEX_RECORDS)
    };
    if let Err(error) = observe_retention_interprocess_generation(root) {
        // The stale mark stays set, so a later pass rescans.
        tracing::debug!(target: "codex_core::tools::command_output_artifact", %error, "artifact retention generation is unavailable");
    }
    // Complete the root listing before any refresh step updates the index.
    // Store it directly in the ordered set that the async loop will consume.
    let mut directories = BTreeSet::new();
    let listed = visit_retention_thread_directories_blocking(root, |path| {
        directories.insert(path);
    });
    let mut registry = lock_retention_registry();
    let state = registry.roots.get_mut(root)?;
    if state.generation != generation {
        return None;
    }
    if listed.is_err() {
        // Like a failed rebuild, an unreadable root leaves no usable index.
        state.unfinished_deferred_rebuilds = MAX_UNFINISHED_DEFERRED_REBUILDS;
        transition_current_root_to_dirty(&mut registry, root);
        return None;
    }
    let RetentionRootMode::Indexed(index) = &state.mode else {
        return None;
    };
    directories.extend(index.threads.keys().cloned());
    Some((generation, capacity, directories))
}

/// Lists one directory and applies it to the live index, unless a rebuild has
/// replaced that index since the refresh began. Returns the listed transactions,
/// or `None` when the refresh must stop.
pub(crate) fn refresh_retention_directory_step_blocking(
    root: &Path,
    generation: u64,
    directory: &Path,
    capacity: usize,
    transaction_budget: usize,
) -> Option<Vec<PathBuf>> {
    let listing =
        list_thread_retention_directory_blocking(directory, Some(capacity), transaction_budget);
    let mut registry = lock_retention_registry();
    let state = registry.roots.get_mut(root)?;
    if state.generation != generation {
        return None;
    }
    let RetentionRootMode::Indexed(index) = &mut state.mode else {
        return None;
    };
    let listing = match listing {
        Ok(Some(listing)) if !listing.over_budget => Some(listing),
        Ok(None) => Some(ThreadRetentionListing {
            records: Vec::new(),
            transactions: Vec::new(),
            candidates: 0,
            over_budget: false,
        }),
        Ok(Some(_)) | Err(_) => None,
    };
    if let Some(listing) = listing
        && apply_thread_retention_listing(index, directory, listing.records)
        && index.records.len() <= capacity
    {
        return Some(listing.transactions);
    }
    // Like a failed or oversized rebuild, this leaves no usable index. Only
    // the inline scan can classify the root as scan-only, so it runs next.
    state.unfinished_deferred_rebuilds = MAX_UNFINISHED_DEFERRED_REBUILDS;
    transition_current_root_to_dirty(&mut registry, root);
    None
}

pub(crate) fn finish_retention_refresh_blocking(root: &Path, generation: u64) -> BTreeSet<PathBuf> {
    let mut registry = lock_retention_registry();
    let Some(state) = registry.roots.get_mut(root) else {
        return BTreeSet::new();
    };
    if state.generation != generation {
        return BTreeSet::new();
    }
    let RetentionRootMode::Indexed(index) = &mut state.mode else {
        return BTreeSet::new();
    };
    index.logical_mutations_since_reconciliation = 0;
    index.near_limit_reconciled = index.is_near_limit();
    index.near_limit_pending = false;
    index.background_reconciliation_pending = false;
    state.unfinished_deferred_rebuilds = 0;

    let mut over_limit = index.threads.iter()
        .filter(|(_, thread)| {
            thread.unprotected > max_retained_artifacts_per_thread()
                || thread.unprotected_bytes > MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD
        })
        .map(|(directory, _)| directory.clone())
        .collect::<BTreeSet<_>>();
    // Any indexed thread triggers the global pass. Choose the oldest eligible
    // family when a root-only overage would otherwise have no drain owner.
    if over_limit.is_empty()
        && (index.unprotected > max_retained_artifacts_total()
            || index.unprotected_bytes > MAX_RETAINED_ARTIFACT_BYTES_TOTAL)
        && let Some((_, path)) = index.global_order.first()
        && let Some(record) = index.records.get(path)
    {
        over_limit.insert(record.thread_directory.clone());
    }
    over_limit
}

/// Replaces one thread directory's records with its listing. A record that a
/// streaming write published after the listing was taken keeps that state.
fn apply_thread_retention_listing(
    index: &mut RetentionIndex,
    directory: &Path,
    records: Vec<ArtifactRetentionRecord>,
) -> bool {
    let listed = records
        .into_iter()
        .map(|record| (record.path.clone(), record))
        .collect::<BTreeMap<_, _>>();
    // Records that vanished or gained protection leave the index, without
    // scanning unrelated thread directories.
    let vanished = index
        .records
        .range(directory.to_path_buf()..)
        .take_while(|(path, _)| path.starts_with(directory))
        .filter(|(path, record)| {
            record.thread_directory.as_path() == directory && !listed.contains_key(*path)
        })
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    for path in vanished {
        index.remove(&path);
    }
    for (path, record) in listed {
        if index
            .records
            .get(&path)
            .is_some_and(|indexed| indexed.modified > record.modified)
        {
            continue;
        }
        if !index.insert(record) {
            return false;
        }
    }
    true
}

/// Corrects one thread directory's records after its protection markers
/// changed. Only an indexed root has records to correct.
pub(crate) fn refresh_retention_thread_directory_blocking(root: &Path, directory: &Path) -> RetentionModeKind {
    let (generation, capacity) = {
        let registry = lock_retention_registry();
        let Some(state) = registry.roots.get(root) else {
            return RetentionModeKind::Dirty;
        };
        if !matches!(state.mode, RetentionRootMode::Indexed(_)) {
            return root_mode_kind(&state.mode);
        }
        (state.generation, MAX_RETENTION_INDEX_RECORDS)
    };
    let listing = list_thread_retention_directory_blocking(directory, Some(capacity), 0);
    let mut registry = lock_retention_registry();
    let Some(state) = registry.roots.get_mut(root) else {
        return RetentionModeKind::Dirty;
    };
    let mode = root_mode_kind(&state.mode);
    if state.generation != generation {
        return mode;
    }
    let RetentionRootMode::Indexed(index) = &mut state.mode else {
        return mode;
    };
    let records = match listing {
        Ok(Some(listing)) if !listing.over_budget => Some(listing.records),
        Ok(None) => Some(Vec::new()),
        Ok(Some(_)) | Err(_) => None,
    };
    if let Some(records) = records
        && apply_thread_retention_listing(index, directory, records)
        && index.records.len() <= capacity
    {
        if !index.is_near_limit() {
            index.near_limit_reconciled = false;
        } else if !index.near_limit_reconciled {
            index.near_limit_pending = true;
        }
        return RetentionModeKind::Indexed;
    }
    transition_current_root_to_dirty(&mut registry, root);
    RetentionModeKind::Dirty
}

/// Recovers transactions that a scan without the shared lock listed. The caller
/// now holds that lock, so a marker still present belongs to no running commit.
/// The scan may have indexed such a family mid-commit or before recovery
/// changed it, so each family is observed again.
pub(crate) fn recover_listed_logical_artifact_transactions_blocking(root: &Path, artifacts: &[PathBuf]) {
    for path in artifacts {
        let token = capture_retention_token(path.parent().unwrap_or_else(|| Path::new(".")));
        if reconcile_logical_artifact_transaction(path).is_err() {
            let mut registry = lock_retention_registry();
            transition_current_root_to_dirty(&mut registry, root);
            return;
        }
        match artifact_retention_record_blocking(path) {
            Ok(Some(record)) => {
                publish_known_record(&token, record);
            }
            Ok(None) => {
                publish_known_remove(&token, path, false);
            }
            Err(_) => reject_stale_delta(&token),
        }
    }
}
