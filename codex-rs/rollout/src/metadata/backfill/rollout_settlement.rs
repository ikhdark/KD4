//! Owns turning one finished read into an index row with a memo entry.

use std::collections::HashMap;
use std::ops::ControlFlow;

use codex_protocol::ThreadId;
use codex_state::DB_ERROR_METRIC;
use tracing::warn;

use super::BackfillPass;
use super::discovery::BackfillRolloutPath;
use super::memo::BackfillMemoEntry;
use super::memo::BackfillMemoOutcome;
use super::memo::BackfillMemoStatus;
use super::memo::observed_outcome;
use super::progress::PassProgress;
use super::rollout_read::BackfillRead;
use crate::metadata::projection::file_modified_time_utc;
use crate::metadata::source_fence::backfill_source_version;
use crate::metadata::source_fence::prepare_reconciliation_source_fence;
use crate::state_integration::normalize_cwd_for_state_db;

/// Break ends the pass; `progress` then holds why.
pub(super) async fn settle_read(
    pass: BackfillPass<'_>,
    progress: &mut PassProgress,
    rollout: &BackfillRolloutPath,
    (attempt, buffered): (BackfillRead, bool),
    legacy_names: &HashMap<ThreadId, Option<String>>,
    metric_client: Option<&codex_otel::MetricsClient>,
) -> ControlFlow<()> {
    let BackfillPass { runtime, claim, limit, .. } = pass;
    // Read-ahead can leave a completed result waiting behind other
    // paths. Recheck identity at application, not in the read task.
    let recheck_source = match &attempt {
        BackfillRead::Read { start, .. } => Some(&start.source_version),
        BackfillRead::Unchanged { source_version, .. } if buffered => {
            Some(source_version)
        }
        _ => None,
    };
    let mut attempt = if let Some(source_version) = recheck_source
        && source_version.stamp.is_some()
        && !backfill_source_version(&rollout.path)
            .await
            .is_ok_and(|current| current == *source_version)
    {
        BackfillRead::SourceUnavailable
    } else {
        attempt
    };
    if limit.read_stop.requested() {
        progress.stopped = true;
        return ControlFlow::Break(());
    }
    progress.stats.scanned = progress.stats.scanned.saturating_add(1);
    let mut remembered = None;
    let metadata_gap = match &mut attempt {
        BackfillRead::Unchanged { status, .. } => *status != BackfillMemoStatus::Settled,
        BackfillRead::Read { start, extraction } => {
            remembered = observed_outcome(
                extraction.as_deref(),
                start.gap_dependencies.take(),
            );
            remembered.as_ref().is_some_and(|outcome| {
                !matches!(outcome, BackfillMemoOutcome::Settled)
            })
        }
        BackfillRead::SourceUnavailable | BackfillRead::AuthorityUnavailable => false,
    };
    // Revoke before publishing a provisional row, not at the end of a
    // potentially long pass. Readers may otherwise trust incomplete lineage.
    if metadata_gap && !progress.coverage_revoked {
        if let Err(err) = runtime.invalidate_backfill_coverage(claim).await {
            progress.record_failure();
            warn!(target: crate::metadata::LOG_TARGET, "failed to invalidate incomplete thread index coverage: {err}");
            return ControlFlow::Break(());
        }
        progress.coverage_revoked = true;
    }
    let (source_version, expected, extraction) = match attempt {
        BackfillRead::SourceUnavailable | BackfillRead::AuthorityUnavailable => {
            progress.memo_updates.push((rollout.path.clone(), None));
            progress.record_failure();
            return ControlFlow::Continue(());
        }
        // Re-reading unchanged inputs reproduces the same outcome, so keep it.
        BackfillRead::Unchanged { status, .. } => {
            progress.report.unchanged = progress.report.unchanged.saturating_add(1);
            if status != BackfillMemoStatus::Settled {
                if status == BackfillMemoStatus::PayloadGap {
                    progress.payload_gaps = progress.payload_gaps.saturating_add(1);
                }
                progress.record_failure();
            }
            progress.settle_through(rollout);
            return ControlFlow::Continue(());
        }
        BackfillRead::Read { start, extraction } => (
            start.source_version, start.expected, extraction,
        ),
    };
    progress.report.extracted = progress.report.extracted.saturating_add(1);
    match extraction {
        Ok(outcome) => {
            if outcome.parse_errors > 0
                && let Some(metric_client) = metric_client
            {
                let metric_client = metric_client.clone();
                let parse_errors = outcome.parse_errors as i64;
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = metric_client.counter(
                        DB_ERROR_METRIC,
                        parse_errors,
                        &[("stage", "backfill_sessions")],
                    );
                })
                .await;
            }
            let parent_thread_id = outcome.parent_thread_id;
            let mut metadata = outcome.metadata;
            metadata.legacy_name = legacy_names.get(&metadata.id).cloned().flatten();
            metadata.cwd = normalize_cwd_for_state_db(&metadata.cwd);
            if rollout.archived && metadata.archived_at.is_none() {
                let fallback_archived_at = metadata.updated_at;
                metadata.archived_at = file_modified_time_utc(&rollout.path)
                    .await
                    .or(Some(fallback_archived_at));
            }
            let reconciled = match prepare_reconciliation_source_fence(
                source_version.state_version.clone(),
                source_version.stamp.clone(),
            )
            .await
            {
                Ok(source_fence) => runtime.reconcile_backfill_thread_metadata(
                    claim,
                    &metadata,
                    expected.as_ref(),
                    source_fence,
                    parent_thread_id,
                )
                .await,
                Err(error) => Err(error),
            };
            if let Err(err) = reconciled {
                warn!(target: crate::metadata::LOG_TARGET, "failed to reconcile rollout {}: {err}", rollout.path.display());
                // A failed write cannot settle even a complete extraction.
                remembered = None;
            } else {
                progress.stats.upserted = progress.stats.upserted.saturating_add(1);
            }
        }
        Err(err) => {
            warn!(target: crate::metadata::LOG_TARGET,
                "failed to extract rollout {}: {err}",
                rollout.path.display()
            );
        }
    }
    let settled = matches!(remembered, Some(BackfillMemoOutcome::Settled));
    if matches!(remembered, Some(BackfillMemoOutcome::PayloadGap(_))) {
        progress.payload_gaps = progress.payload_gaps.saturating_add(1);
    }
    progress.memo_updates.push((
        rollout.path.clone(),
        remembered.filter(|_| source_version.stamp.is_some()).map(|outcome| {
            BackfillMemoEntry {
                source: source_version,
                outcome,
                observed_at: std::time::Instant::now(),
            }
        }),
    ));
    if settled {
        progress.settle_through(rollout);
    } else {
        progress.record_failure();
    }
    ControlFlow::Continue(())
}
