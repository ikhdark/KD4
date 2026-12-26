//! Owns bringing one thread's index row back in line with its rollout file.

use std::path::Path;
use std::path::PathBuf;

use chrono::DateTime;
use chrono::Utc;
use codex_protocol::ThreadId;
use codex_utils_absolute_path::normalize_for_path_comparison;
use tracing::warn;

use crate::metadata;

pub fn normalize_cwd_for_state_db(cwd: &Path) -> PathBuf {
    normalize_for_path_comparison(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

/// Extract a complete canonical metadata baseline without installing a SQLite row.
pub async fn extract_rollout_metadata(path: &Path) -> anyhow::Result<codex_state::ThreadMetadata> {
    let outcome = metadata::extract_metadata_from_rollout(path).await?;
    Ok(outcome.metadata)
}

/// What an archive date becomes once the collection holding the rollout is known:
/// `Some(true)` keeps an existing date, `Some(false)` clears it, `None` knows nothing.
pub fn apply_archive_hint(
    archived_at: &mut Option<DateTime<Utc>>,
    archived_only: Option<bool>,
    fallback: DateTime<Utc>,
) {
    match archived_only {
        Some(true) if archived_at.is_none() => *archived_at = Some(fallback),
        Some(false) => *archived_at = None,
        Some(true) | None => {}
    }
}

/// Rebuild an index row from the committed rollout under the existing source fence.
/// This repair can install a provisional row; it does not certify coverage.
pub async fn reconcile_rollout(
    ctx: &codex_state::StateRuntime,
    rollout_path: &Path,
    archived_only: Option<bool>,
) -> bool {
    reconcile_rollout_inner(ctx, rollout_path, archived_only, CoverageRequirement::ProvisionalAllowed)
        .await
}

/// Only authoritative metadata may retire a durable coverage witness. In
/// particular, do not publish a provisional row at a move's new location:
/// a later move recovery would mistake the matching path for settlement.
pub(super) async fn reconcile_rollout_for_coverage(
    ctx: &codex_state::StateRuntime,
    rollout_path: &Path,
    archived_only: bool,
) -> bool {
    reconcile_rollout_inner(ctx, rollout_path, Some(archived_only), CoverageRequirement::Required)
        .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CoverageRequirement {
    Required,
    ProvisionalAllowed,
}

async fn reconcile_rollout_inner(
    ctx: &codex_state::StateRuntime,
    rollout_path: &Path,
    archived_only: Option<bool>,
    coverage: CoverageRequirement,
) -> bool {
    let (Ok(expected), Ok(source_version)) = (
        metadata::expected_thread_metadata_for_rollout(ctx, rollout_path).await,
        metadata::rollout_source_version(rollout_path).await,
    ) else {
        return false;
    };
    let outcome = match metadata::extract_metadata_from_rollout(rollout_path).await {
        Ok(outcome) => outcome,
        Err(err) => {
            warn!(
                target: super::LOG_TARGET, "state db reconcile_rollout extraction failed {}: {err}",
                rollout_path.display()
            );
            return false;
        }
    };
    if coverage == CoverageRequirement::Required {
        match metadata::metadata_source_coverage(&outcome) {
            metadata::MetadataSourceCoverage::Complete => {}
            metadata::MetadataSourceCoverage::MissingCanonicalMetadata => {
                warn!(target: super::LOG_TARGET, path = %rollout_path.display(), "cannot certify rollout coverage without canonical session metadata");
                return false;
            }
            metadata::MetadataSourceCoverage::PayloadGap => {
                warn!(target: super::LOG_TARGET, path = %rollout_path.display(), "cannot certify rollout coverage with unresolved session metadata payloads");
                return false;
            }
        }
    }
    let parent_thread_id = outcome.parent_thread_id;
    let mut metadata = outcome.metadata;
    metadata.cwd = normalize_cwd_for_state_db(&metadata.cwd);
    // Only the SQLite writer merges Git and title authority, after checking
    // the pre-extraction row. A separate unlocked observation can be stale.
    apply_archive_hint(&mut metadata.archived_at, archived_only, metadata.updated_at);
    let reconciled = match metadata::prepare_request_source_fence(source_version).await {
        Ok(source_fence) => ctx
            .reconcile_thread_metadata(&metadata, expected.as_ref(), source_fence)
            .await,
        Err(error) => Err(error),
    };
    if let Err(err) = reconciled {
        warn!(
            target: super::LOG_TARGET, "state db reconcile_rollout upsert failed {}: {err}",
            rollout_path.display()
        );
        return false;
    }
    if let Err(error) = ctx
        .patch_existing_thread_metadata(metadata.id, |current| {
            let Some(physical_path) = crate::compression::existing_rollout_path_blocking(rollout_path) else {
                return;
            };
            current.rollout_path = physical_path;
            apply_archive_hint(&mut current.archived_at, archived_only, metadata.updated_at);
        })
        .await
    {
        warn!(target: super::LOG_TARGET, %error, "rollout location reconciliation remains pending");
        return false;
    }
    if let Some(parent_thread_id) = parent_thread_id
        && let Err(err) = ctx
            .infer_thread_spawn_edge_if_absent(parent_thread_id, metadata.id)
            .await
    {
        warn!(
            target: super::LOG_TARGET, "state db reconcile_rollout parent edge update failed {}: {err}",
            rollout_path.display()
        );
        return false;
    }
    true
}

/// Repair a thread's rollout path after filesystem fallback succeeds.
pub async fn read_repair_rollout_path(
    context: Option<&codex_state::StateRuntime>,
    thread_id: Option<ThreadId>,
    archived_only: Option<bool>,
    rollout_path: &Path,
) {
    let Some(ctx) = context else {
        return;
    };

    // Fast path: update an existing metadata row in place, but avoid writes when
    // read-repair computes no effective change.
    let mut saw_existing_metadata = false;
    if let Some(thread_id) = thread_id
        && let Ok(Some(metadata)) = ctx.get_thread(thread_id).await
    {
        saw_existing_metadata = true;
        let mut repaired = metadata.clone();
        repaired.rollout_path = crate::compression::existing_rollout_path(rollout_path)
            .await
            .unwrap_or_else(|| rollout_path.to_path_buf());
        repaired.cwd = normalize_cwd_for_state_db(&repaired.cwd);
        apply_archive_hint(&mut repaired.archived_at, archived_only, repaired.updated_at);
        if repaired == metadata {
            return;
        }
        warn!(target: super::LOG_TARGET, "state db discrepancy during read_repair_rollout_path: upsert_needed (fast path)");
        if let Err(err) = ctx
            .patch_existing_thread_metadata(thread_id, |current| {
                let Some(physical_path) = crate::compression::existing_rollout_path_blocking(rollout_path) else {
                    return;
                };
                current.rollout_path = physical_path;
                current.cwd = normalize_cwd_for_state_db(&current.cwd);
                apply_archive_hint(&mut current.archived_at, archived_only, current.updated_at);
            })
            .await
        {
            warn!(
                target: super::LOG_TARGET, "state db read-repair upsert failed for {}: {err}",
                rollout_path.display()
            );
        } else {
            return;
        }
    }

    // Slow path: when the row is missing/unreadable (or direct upsert failed),
    // rebuild metadata from rollout contents and reconcile it into SQLite.
    if !saw_existing_metadata {
        warn!(target: super::LOG_TARGET, "state db discrepancy during read_repair_rollout_path: upsert_needed (slow path)");
    }
    reconcile_rollout(ctx, rollout_path, archived_only).await;
}
