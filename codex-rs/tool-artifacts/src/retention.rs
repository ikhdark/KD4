//! Admission, reconciliation scheduling and bounded retention drains.
mod drain;
pub(super) mod eviction;
pub(super) mod index;
pub(super) mod listing;
pub(super) mod locks;
pub(super) mod refresh;
pub(crate) mod registry;
mod rescan;
pub(crate) mod slow_commit;

use std::path::Path;

use crate::{RetentionModeKind, lock_retention_registry};
use crate::logical_transaction::reconcile_logical_artifact_transaction;
use crate::retention::eviction::{
    EvictionBudget, RetentionUsage, enforce_indexed_global_retention_blocking,
    enforce_indexed_thread_retention_blocking, retention_usage_locked_blocking,
    run_scan_only_retention_blocking,
};
use crate::retention::index::{
    RetentionIndexToken, capture_retention_token_async, publish_known_path, publish_observed_record, reject_stale_delta,
    tool_output_root_for_directory, transition_current_root_to_dirty,
};
use crate::retention::listing::artifact_retention_record_blocking;
use crate::retention::locks::{
    RetentionSweepPermit, mark_retention_interprocess_index_stale, retention_shared_lock_held,
    retention_sweep_permit, retention_sweep_permit_for_directory,
    take_retention_interprocess_index_stale,
};
use drain::schedule_retention_drain;
use rescan::defer_external_retention_reconciliation;
use rescan::prepare_retention_mode_blocking;

pub(super) async fn enforce_retention(directory: &Path, keep_path: &Path) {
    let token = match capture_retention_token_async(directory).await {
        Ok(token) => token,
        Err(error) => {
            tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "artifact retention preparation failed");
            return;
        }
    };
    let permit = retention_sweep_permit_for_directory(directory).await;
    enforce_with_permit(directory, keep_path, &token, permit, publish_observed_path_blocking).await;
}

pub(super) async fn enforce_retention_after_observation(
    directory: &Path,
    path: &Path,
    token: &RetentionIndexToken,
) {
    let permit = retention_sweep_permit(&token.root).await;
    enforce_with_permit(directory, path, token, permit, publish_observed_path_blocking).await;
}

pub(super) async fn enforce_retention_after_upsert(
    directory: &Path,
    path: &Path,
    token: &RetentionIndexToken,
) {
    let permit = retention_sweep_permit(&token.root).await;
    enforce_with_permit(directory, path, token, permit, |token, path| {
        publish_known_path(token, path, artifact_retention_record_blocking(path));
    })
    .await;
}

async fn enforce_with_permit(
    directory: &Path,
    path: &Path,
    token: &RetentionIndexToken,
    permit: Option<RetentionSweepPermit>,
    publish: fn(&RetentionIndexToken, &Path),
) {
    let Some(permit) = permit else {
        reject_stale_delta(token);
        return;
    };
    let directory = directory.to_path_buf();
    let path = path.to_path_buf();
    let worker_token = token.clone();
    if let Err(error) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        publish(&worker_token, &path);
        let _ = enforce_retention_locked_blocking(&directory, &path, 0, 0);
    })
    .await
    {
        reject_stale_delta(token);
        tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "artifact retention worker failed");
    }
}

fn publish_observed_path_blocking(token: &RetentionIndexToken, path: &Path) {
    match artifact_retention_record_blocking(path) {
        Ok(Some(record)) => publish_observed_record(token, record),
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
