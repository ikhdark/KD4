//! Owns when a retention index is rescanned in the background.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::RetentionModeKind;
use crate::lock_retention_registry;
use crate::record_slow_artifact_commit_phase;
use crate::retention::index::RetentionIndex;
use crate::retention::index::RetentionRootMode;
use crate::retention::index::indexing_disabled;
use crate::retention::index::insert_dirty_root;
use crate::retention::index::next_index_generation;
use crate::retention::index::normalized_tool_output_root;
use crate::retention::index::transition_current_root_to_dirty;
use crate::retention::locks::record_retention_sweep_permit_failure;
use crate::retention::locks::retention_shared_lock_held;
use crate::retention::locks::retention_sweep_admission;
use crate::retention::locks::retention_sweep_permit;
use crate::retention::locks::without_shared_retention_lock;
use crate::retention::refresh::MAX_UNFINISHED_DEFERRED_REBUILDS;
use crate::retention::refresh::begin_retention_refresh_blocking;
use crate::retention::refresh::finish_retention_refresh_blocking;
use crate::retention::refresh::reconcile_retention_root_listing_transactions_blocking;
use crate::retention::refresh::recover_listed_logical_artifact_transactions_blocking;
use crate::retention::refresh::refresh_retention_directory_step_blocking;
use super::drain::schedule_normalized_retention_drains;

const RETENTION_RECONCILIATION_INTERVAL: u64 = 128;

const EXTERNAL_RETENTION_RECONCILIATION_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(5 * 60);

// A root that sits at its count limit asks for a near-limit rescan after almost
// every commit. Those rescans run in the background, at most this often.
const DEFERRED_RETENTION_RECONCILIATION_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(30);

pub(super) fn prepare_retention_mode_blocking(root: &Path, force_reconciliation: bool) -> Option<RetentionModeKind> {
    if indexing_disabled().load(Ordering::Acquire) {
        return Some(RetentionModeKind::Disabled);
    }
    let root = normalized_tool_output_root(root);
    let mode = {
        let mut registry = lock_retention_registry();
        if let Some(state) = registry.roots.get_mut(&root) {
            match &mut state.mode {
                RetentionRootMode::Indexed(index) => {
                    if force_reconciliation || index.near_limit_pending {
                        RetentionModeKind::Dirty
                    } else if index.logical_mutations_since_reconciliation
                        < RETENTION_RECONCILIATION_INTERVAL
                        || index.background_reconciliation_pending
                    {
                        RetentionModeKind::Indexed
                    } else if schedule_background_retention_reconciliation(&root) {
                        index.background_reconciliation_pending = true;
                        RetentionModeKind::Indexed
                    } else {
                        RetentionModeKind::Dirty
                    }
                }
                RetentionRootMode::Dirty | RetentionRootMode::Reconciling { .. } => {
                    RetentionModeKind::Dirty
                }
                RetentionRootMode::ScanOnly {
                    operations_since_probe,
                } => {
                    if force_reconciliation
                        || *operations_since_probe >= RETENTION_RECONCILIATION_INTERVAL - 1
                    {
                        RetentionModeKind::Dirty
                    } else {
                        *operations_since_probe = operations_since_probe.saturating_add(1);
                        RetentionModeKind::ScanOnly
                    }
                }
            }
        } else {
            RetentionModeKind::Dirty
        }
    };
    if mode != RetentionModeKind::Dirty {
        return Some(mode);
    }
    if defer_inline_retention_rebuild(&root) {
        return Some(RetentionModeKind::Indexed);
    }
    // A permit holder rebuilds without the shared lock, then recovers the
    // interrupted transactions the scan listed once the lock is back.
    let rebuild_started = std::time::Instant::now();
    let mut transactions = Vec::new();
    let reconciled = without_shared_retention_lock(&root, || {
        reconcile_retention_root_listing_transactions_blocking(&root, &mut transactions)
    });
    record_slow_artifact_commit_phase(&root, "inline_index_rebuild", rebuild_started);
    let Some(reconciled) = reconciled else {
        // The scan may already have published locally. Retire that view before
        // this permit holder can use it for eviction or admission.
        let mut registry = lock_retention_registry();
        transition_current_root_to_dirty(&mut registry, &root);
        return None;
    };
    if !transactions.is_empty() && retention_shared_lock_held(&root) {
        recover_listed_logical_artifact_transactions_blocking(&root, &transactions);
    }
    Some(reconciled)
}

/// Hands the full-root rescan that this commit would run inline to the
/// background refresh, and reports whether the commit can use the index now.
///
/// An inline rescan lists every thread directory under this process's
/// admission. On a root with a million files that held one commit, and every
/// other artifact write in the process, for over a minute in a fresh process
/// and about a second each time a root at its count limit asked for a
/// near-limit rescan. A tool result waits for its artifact, so the model
/// waited too.
///
/// A root with no usable index starts from an empty one that the refresh fills
/// one directory at a time; a usable index is kept and refreshed. Until the
/// refresh finishes the index undercounts evictable artifacts, exactly as it
/// already does for another process's writes: quota enforcement evicts less
/// than it should, never the wrong artifact, and catches up afterwards. It does
/// not decide whether an artifact exists or can be read.
///
/// Returns false, leaving the rebuild inline, without a runtime, for a
/// scan-only root, and once deferred rebuilds have repeatedly failed to finish.
fn defer_inline_retention_rebuild(root: &Path) -> bool {
    if tokio::runtime::Handle::try_current().is_err() {
        return false;
    }
    {
        let mut registry = lock_retention_registry();
        if !registry.roots.contains_key(root)
            && insert_dirty_root(&mut registry, root.to_path_buf()).is_none()
        {
            return false;
        }
        registry.access_clock = registry.access_clock.saturating_add(1);
        let access = registry.access_clock;
        let Some(state) = registry.roots.get_mut(root) else {
            return false;
        };
        state.last_access = access;
        match &mut state.mode {
            RetentionRootMode::Indexed(index) => {
                // A rescan is already under way, or one ran recently enough.
                if index.background_reconciliation_pending
                    || state.last_deferred_reconciliation.is_some_and(|scheduled| {
                        scheduled.elapsed() < DEFERRED_RETENTION_RECONCILIATION_INTERVAL
                    })
                {
                    return true;
                }
                index.background_reconciliation_pending = true;
            }
            RetentionRootMode::Dirty => {
                if state.unfinished_deferred_rebuilds >= MAX_UNFINISHED_DEFERRED_REBUILDS {
                    state.unfinished_deferred_rebuilds = 0;
                    return false;
                }
                let Some(generation) = next_index_generation() else {
                    return false;
                };
                state.generation = generation;
                state.mode = RetentionRootMode::Indexed(RetentionIndex {
                    background_reconciliation_pending: true,
                    ..Default::default()
                });
                state.unfinished_deferred_rebuilds += 1;
            }
            RetentionRootMode::Reconciling { .. } | RetentionRootMode::ScanOnly { .. } => {
                return false;
            }
        }
        // This rescan also picks up other processes' writes.
        let now = std::time::Instant::now();
        state.last_deferred_reconciliation = Some(now);
        state.last_external_reconciliation = Some(now);
    }
    if schedule_background_retention_reconciliation(root) {
        tracing::info!(target: "codex_retention_pressure",
            root = %root.display(),
            "artifact retention rescan deferred to the background; the commit continues"
        );
        return true;
    }
    // Nothing will fill or refresh the index; do not leave it marked pending.
    let mut registry = lock_retention_registry();
    transition_current_root_to_dirty(&mut registry, root);
    false
}

/// Periodic reconciliation only corrects drift in an index that deltas keep
/// current, so the triggering commit keeps that index and the rescan runs
/// afterwards. Returns false without a runtime.
fn schedule_background_retention_reconciliation(root: &Path) -> bool {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    runtime.spawn(refresh_indexed_retention_root(root.to_path_buf()));
    true
}

/// Rescans an indexed root one thread directory at a time while the index
/// stays in use. A whole-root rebuild held this process's admission for the
/// full scan, so the process's own artifact writes waited seconds behind it.
/// Each directory is now listed and applied under that admission alone, so a
/// write waits for at most one directory listing, and another process's write
/// not at all. Deltas keep applying between directories, and generation and
/// mode stay unchanged, so tokens captured before the rescan remain valid.
async fn refresh_indexed_retention_root(root: PathBuf) {
    let (root, semaphore) = match retention_sweep_admission(&root).await {
        Ok(admission) => admission,
        Err(error) => {
            record_retention_sweep_permit_failure(&root, &error);
            return;
        }
    };
    let Ok(admission) = Arc::clone(&semaphore).acquire_owned().await else {
        return;
    };
    let begin_root = root.clone();
    let Ok(Some((generation, capacity, directories))) = tokio::task::spawn_blocking(move || {
        let _admission = admission;
        begin_retention_refresh_blocking(&begin_root)
    })
    .await
    else {
        return;
    };
    let refresh_started = std::time::Instant::now();
    let directory_count = directories.len();
    let mut transactions = Vec::new();
    for directory in directories {
        let Ok(admission) = Arc::clone(&semaphore).acquire_owned().await else {
            return;
        };
        let step_root = root.clone();
        let transaction_budget = capacity.saturating_sub(transactions.len());
        let step = tokio::task::spawn_blocking(move || {
            let _admission = admission;
            refresh_retention_directory_step_blocking(
                &step_root,
                generation,
                &directory,
                capacity,
                transaction_budget,
            )
        })
        .await;
        let Ok(Some(listed_transactions)) = step else {
            return;
        };
        transactions.extend(listed_transactions);
    }
    let finish_root = root.clone();
    if let Ok(over_limit) = tokio::task::spawn_blocking(move || {
        finish_retention_refresh_blocking(&finish_root, generation)
    }).await {
        // Reuse the existing bounded enforcement owner. It rechecks current
        // quotas, writer locks and protection after taking its own permit.
        schedule_normalized_retention_drains(&root, over_limit);
    }
    // The cost a commit would have paid inline before rescans were deferred.
    tracing::info!(target: "codex_retention_pressure",
        root = %root.display(),
        directories = directory_count,
        elapsed_ms = %refresh_started.elapsed().as_millis(),
        "background artifact retention rescan finished"
    );
    if transactions.is_empty() {
        return;
    }
    let Some(permit) = retention_sweep_permit(&root).await else {
        return;
    };
    let _ = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        recover_listed_logical_artifact_transactions_blocking(&root, &transactions);
    })
    .await;
}

/// Another process's writes leave this process's index incomplete rather than
/// wrong: its own deltas still apply. Like periodic drift, the rescan that
/// picks those writes up runs after the triggering commit. Returns false when
/// the root has no usable index or is near a limit and must reconcile inline.
///
/// Every permit acquisition, in any process, marks the other processes'
/// indexes stale. Rescanning after each such change kept a full-root scan
/// running whenever several processes were active. These rescans therefore run
/// at most once per interval; until then the stale mark stays set and the index
/// only undercounts other processes' evictable bytes.
pub(super) fn defer_external_retention_reconciliation(root: &Path) -> bool {
    let mut registry = lock_retention_registry();
    let Some(state) = registry.roots.get_mut(root) else {
        return false;
    };
    let recently_rescanned = state
        .last_external_reconciliation
        .is_some_and(|scheduled| scheduled.elapsed() < EXTERNAL_RETENTION_RECONCILIATION_INTERVAL);
    let RetentionRootMode::Indexed(index) = &mut state.mode else {
        return false;
    };
    if index.near_limit_pending {
        return false;
    }
    if !index.background_reconciliation_pending && !recently_rescanned {
        if !schedule_background_retention_reconciliation(root) {
            return false;
        }
        index.background_reconciliation_pending = true;
        state.last_external_reconciliation = Some(std::time::Instant::now());
    }
    true
}
