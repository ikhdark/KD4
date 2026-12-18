//! Admission, reconciliation scheduling and bounded retention drains.
pub(super) mod eviction;
pub(super) mod index;
pub(super) mod listing;
pub(super) mod locks;
pub(super) mod refresh;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::Ordering;

use crate::{RetentionModeKind, lock_retention_registry, record_slow_artifact_commit_phase};
use crate::logical_transaction::reconcile_logical_artifact_transaction;
use crate::retention::eviction::{
    EvictionBudget, RetentionUsage, enforce_indexed_global_retention_blocking,
    enforce_indexed_thread_retention_blocking, retention_usage_locked_blocking,
    run_scan_only_retention_blocking,
};
use crate::retention::index::{
    RetentionDeltaDisposition, RetentionIndex, RetentionIndexToken, RetentionRootMode,
    capture_retention_token_async, indexing_disabled, insert_dirty_root, next_index_generation,
    normalized_retention_path, normalized_tool_output_root, publish_known_record,
    publish_known_remove, reject_stale_delta, retention_delta_disposition,
    tool_output_root_for_directory, transition_current_root_to_dirty,
};
use crate::retention::listing::artifact_retention_record_blocking;
use crate::retention::locks::{
    mark_retention_interprocess_index_stale, record_retention_sweep_permit_failure,
    retention_shared_lock_held, retention_sweep_admission, retention_sweep_permit,
    retention_sweep_permit_for_directory, take_retention_interprocess_index_stale,
    without_shared_retention_lock,
};
use crate::retention::refresh::{
    MAX_UNFINISHED_DEFERRED_REBUILDS, begin_retention_refresh_blocking,
    finish_retention_refresh_blocking, reconcile_retention_root_listing_transactions_blocking,
    recover_listed_logical_artifact_transactions_blocking,
    refresh_retention_directory_step_blocking,
};

const RETENTION_RECONCILIATION_INTERVAL: u64 = 128;
const EXTERNAL_RETENTION_RECONCILIATION_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(5 * 60);
// A root that sits at its count limit asks for a near-limit rescan after almost
// every commit. Those rescans run in the background, at most this often.
const DEFERRED_RETENTION_RECONCILIATION_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(30);

const RETENTION_EVICTION_DRAIN_REST: std::time::Duration = std::time::Duration::from_millis(75);

fn prepare_retention_mode_blocking(root: &Path, force_reconciliation: bool) -> Option<RetentionModeKind> {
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
fn defer_external_retention_reconciliation(root: &Path) -> bool {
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

/// Thread directories whose root's backlog is being drained, by root. A root
/// has at most one drain task in this process; later passes add to its set.
static RETENTION_DRAINS: StdMutex<BTreeMap<PathBuf, BTreeSet<PathBuf>>> =
    StdMutex::new(BTreeMap::new());

fn lock_retention_drains() -> std::sync::MutexGuard<'static, BTreeMap<PathBuf, BTreeSet<PathBuf>>> {
    RETENTION_DRAINS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Hands the eviction that a bounded pass left over to a background drain.
/// Returns false without a runtime, where the caller keeps evicting itself.
fn schedule_retention_drain(root: &Path, directory: &Path) -> bool {
    schedule_normalized_retention_drains(root, BTreeSet::from([normalized_retention_path(directory)]))
}

fn schedule_normalized_retention_drains(root: &Path, directories: BTreeSet<PathBuf>) -> bool {
    if directories.is_empty() {
        return true;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    let mut drains = lock_retention_drains();
    if let Some(pending) = drains.get_mut(root) {
        pending.extend(directories);
        return true;
    }
    drains.insert(root.to_path_buf(), directories);
    drop(drains);
    runtime.spawn(drain_retention_backlog(root.to_path_buf()));
    true
}

fn next_retention_drain_directory(root: &Path) -> Option<PathBuf> {
    let mut drains = lock_retention_drains();
    let directory = drains.get_mut(root)?.pop_first();
    if directory.is_none() {
        drains.remove(root);
    }
    directory
}

/// Releases the root for a later drain if the task ends before its work does.
struct RetentionDrainGuard {
    root: PathBuf,
    finished: bool,
}

impl Drop for RetentionDrainGuard {
    fn drop(&mut self) {
        if !self.finished {
            lock_retention_drains().remove(&self.root);
        }
    }
}

/// Evicts what bounded passes left over, one batch per hold of the shared lock.
/// Each batch takes this process's admission and the shared lock like any
/// commit, then rests, so a commit in this or another process waits for at most
/// one batch, never for the whole backlog. Eviction rechecks protection and
/// writer locks for every artifact exactly as an inline pass does.
async fn drain_retention_backlog(root: PathBuf) {
    let mut guard = RetentionDrainGuard { root: root.clone(), finished: false };
    let started = std::time::Instant::now();
    let (mut batches, mut evicted) = (0_usize, 0_usize);
    loop {
        tokio::time::sleep(RETENTION_EVICTION_DRAIN_REST).await;
        let Some(directory) = next_retention_drain_directory(&root) else {
            guard.finished = true;
            break;
        };
        let Some(permit) = retention_sweep_permit(&root).await else {
            break;
        };
        let batch_directory = directory.clone();
        let Ok(Ok(budget)) = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut budget = EvictionBudget::new();
            enforce_retention_pass_blocking(
                &batch_directory,
                &batch_directory.join(".drain"),
                0,
                0,
                &mut budget,
            )
            .map(|_| budget)
        })
        .await
        else {
            break;
        };
        batches += 1;
        evicted += budget.removed;
        // A batch that evicted nothing met only active artifacts; a later pass retries.
        if budget.backlog()
            && budget.removed > 0
            && let Some(pending) = lock_retention_drains().get_mut(&root)
        {
            pending.insert(directory);
        }
    }
    tracing::info!(target: "codex_retention_pressure",
        root = %root.display(),
        batches,
        evicted,
        elapsed_ms = %started.elapsed().as_millis(),
        "background artifact retention drain finished"
    );
}

pub(super) async fn enforce_retention(directory: &Path, keep_path: &Path) {
    let token = match capture_retention_token_async(directory).await {
        Ok(token) => token,
        Err(error) => {
            tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "artifact retention preparation failed");
            return;
        }
    };
    let Some(permit) = retention_sweep_permit_for_directory(directory).await else {
        reject_stale_delta(&token);
        return;
    };
    let directory = directory.to_path_buf();
    let keep_path = keep_path.to_path_buf();
    let failure_token = token.clone();
    if let Err(error) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        publish_observed_path_blocking(&token, &keep_path);
        let _ = enforce_retention_locked_blocking(&directory, &keep_path, 0, 0);
    })
    .await
    {
        reject_stale_delta(&failure_token);
        tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "artifact retention worker failed");
    }
}

pub(super) async fn enforce_retention_after_observation(
    directory: &Path,
    path: &Path,
    token: &RetentionIndexToken,
) {
    let Some(permit) = retention_sweep_permit(&token.root).await else {
        reject_stale_delta(token);
        return;
    };
    let directory = directory.to_path_buf();
    let path = path.to_path_buf();
    let token = token.clone();
    let failure_token = token.clone();
    if let Err(error) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        publish_observed_path_blocking(&token, &path);
        let _ = enforce_retention_locked_blocking(&directory, &path, 0, 0);
    })
    .await
    {
        reject_stale_delta(&failure_token);
        tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "artifact retention worker failed");
    }
}

pub(super) async fn enforce_retention_after_upsert(
    directory: &Path,
    path: &Path,
    token: &RetentionIndexToken,
) {
    let Some(permit) = retention_sweep_permit(&token.root).await else {
        reject_stale_delta(token);
        return;
    };
    let directory = directory.to_path_buf();
    let path = path.to_path_buf();
    let token = token.clone();
    let failure_token = token.clone();
    if let Err(error) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        match artifact_retention_record_blocking(&path) {
            Ok(Some(record)) => publish_known_record(&token, record),
            Ok(None) => publish_known_remove(&token, &path, false),
            Err(_) => reject_stale_delta(&token),
        }
        let _ = enforce_retention_locked_blocking(&directory, &path, 0, 0);
    })
    .await
    {
        reject_stale_delta(&failure_token);
        tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "artifact retention worker failed");
    }
}

fn publish_observed_path_blocking(token: &RetentionIndexToken, path: &Path) {
    match artifact_retention_record_blocking(path) {
        Ok(Some(record)) => {
            let Some(generation) = token.generation else {
                return;
            };
            let mut registry = lock_retention_registry();
            let Some(state) = registry.roots.get_mut(&token.root) else {
                transition_current_root_to_dirty(&mut registry, &token.root);
                return;
            };
            debug_assert_eq!(token.generation, Some(generation));
            match retention_delta_disposition(token, state) {
                RetentionDeltaDisposition::ApplyIndexed => {}
                RetentionDeltaDisposition::IgnoreScanOnly => return,
                RetentionDeltaDisposition::RejectCurrent => {
                    transition_current_root_to_dirty(&mut registry, &token.root);
                    return;
                }
                RetentionDeltaDisposition::RejectStale => {
                    transition_current_root_to_dirty(&mut registry, &token.root);
                    return;
                }
            }
            let invariant_failed = if let RetentionRootMode::Indexed(index) = &mut state.mode {
                !index.insert(record)
            } else {
                false
            };
            if invariant_failed {
                transition_current_root_to_dirty(&mut registry, &token.root);
            }
        }
        Ok(None) => {}
        Err(_) => reject_stale_delta(token),
    }
}

/// Evicts for one bounded hold of the shared lock. A root far over its limits is
/// not brought under them here: a commit needs room for its own artifact, not a
/// root that is fully within its limits, and tool results wait for the commit.
/// The remainder is evicted by a background drain, oldest first, one batch per
/// lock hold, so quotas are still enforced, just not in the commit's time. While
/// that backlog stands, the commit is not charged for it: it is the oldest
/// artifacts that go, never the one being committed.
pub(super) fn enforce_retention_locked_blocking(
    directory: &Path,
    keep_path: &Path,
    reserved_bytes: u64,
    reserved_artifacts: usize,
) -> Result<Option<RetentionUsage>, &'static str> {
    let started = std::time::Instant::now();
    let root = tool_output_root_for_directory(directory);
    let mut budget = EvictionBudget::new();
    let mut usage = enforce_retention_pass_blocking(
        directory, keep_path, reserved_bytes, reserved_artifacts, &mut budget,
    )?;
    let mut removed = budget.removed;
    let mut draining = false;
    while budget.backlog() {
        if schedule_retention_drain(&root, directory) {
            draining = true;
            break;
        }
        // Without a runtime nothing can drain: keep evicting here, as before.
        if budget.removed == 0 {
            break;
        }
        budget = EvictionBudget::new();
        usage = enforce_retention_pass_blocking(
            directory, keep_path, reserved_bytes, reserved_artifacts, &mut budget,
        )?;
        removed += budget.removed;
    }
    if !draining {
        return Ok(usage);
    }
    tracing::info!(target: "codex_retention_pressure",
        root = %root.display(),
        evicted = removed,
        elapsed_ms = %started.elapsed().as_millis(),
        thread_backlog = budget.thread_backlog,
        global_backlog = budget.global_backlog,
        "artifact retention is over its limits; this pass evicted one batch and the rest drains in the background"
    );
    let mut usage = usage.unwrap_or_else(|| retention_usage_locked_blocking(directory));
    if budget.thread_backlog {
        usage.thread_bytes = 0;
    }
    if budget.global_backlog {
        usage.global_bytes = 0;
    }
    Ok(Some(usage))
}

fn enforce_retention_pass_blocking(
    directory: &Path,
    keep_path: &Path,
    reserved_bytes: u64,
    reserved_artifacts: usize,
    budget: &mut EvictionBudget,
) -> Result<Option<RetentionUsage>, &'static str> {
    let root = tool_output_root_for_directory(directory);
    let shared_lock_held = retention_shared_lock_held(&root);
    if reconcile_logical_artifact_transaction(keep_path).is_err() {
        let mut registry = lock_retention_registry();
        transition_current_root_to_dirty(&mut registry, &root);
        return Ok(None);
    }
    let mut external_generation_changed = take_retention_interprocess_index_stale(&root);
    if external_generation_changed && defer_external_retention_reconciliation(&root) {
        // The scheduled pass consumes the flag.
        mark_retention_interprocess_index_stale(&root);
        external_generation_changed = false;
    }
    // A forced rebuild also recovers other threads' interrupted transactions.
    let Some(mode) = prepare_retention_mode_blocking(&root, external_generation_changed) else {
        // Do not let byte headroom substitute for the skipped count check.
        return Err("artifact retention changed during the quota scan");
    };
    if shared_lock_held && !retention_shared_lock_held(&root) {
        return Ok(None);
    }
    match mode {
        RetentionModeKind::Indexed => {
            if !enforce_indexed_thread_retention_blocking(
                &root,
                directory,
                keep_path,
                reserved_bytes,
                reserved_artifacts,
                budget,
            ) {
                return Ok(None);
            }
            let _ = enforce_indexed_global_retention_blocking(
                &root,
                keep_path,
                reserved_bytes,
                reserved_artifacts,
                budget,
            );
        }
        RetentionModeKind::ScanOnly | RetentionModeKind::Disabled => {
            return Ok(run_scan_only_retention_blocking(
                &root,
                directory,
                keep_path,
                reserved_bytes,
                reserved_artifacts,
                budget,
            ));
        }
        RetentionModeKind::Dirty | RetentionModeKind::Reconciling => {}
    }
    Ok(None)
}
