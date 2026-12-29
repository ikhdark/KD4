//! Owns turning one finished read into an index row with a memo entry.

use std::ops::ControlFlow;

use codex_state::DB_ERROR_METRIC;
use tracing::warn;

use super::BackfillPass;
use super::discovery::BackfillRolloutPath;
use super::memo::BackfillMemoEntry;
use super::memo::BackfillMemoOutcome;
use super::progress::PassProgress;
use super::rollout_read::BackfillRead;
use crate::metadata::scan::UnreadableCause;
use crate::metadata::scan::unreadable_cause;
use crate::metadata::source_fence::RolloutSourceVersion;
use crate::metadata::source_fence::backfill_source_version;
use crate::metadata::source_fence::prepare_reconciliation_source_fence;
use crate::state_integration::apply_archive_hint;
use crate::state_integration::normalize_cwd_for_state_db;

/// A writer creates its file just before the first record. A file that stays empty for
/// longer has lost its writer.
const FIRST_RECORD_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Break ends the pass; `progress` then holds why.
pub(super) async fn settle_read(
    pass: BackfillPass<'_>,
    progress: &mut PassProgress,
    rollout: &BackfillRolloutPath,
    (attempt, buffered): (BackfillRead, bool),
    metric_client: Option<&codex_otel::MetricsClient>,
) -> ControlFlow<()> {
    let BackfillPass { runtime, claim, limit, .. } = pass;
    // Read-ahead can leave a completed result waiting behind other
    // paths. Recheck identity at application, not in the read task.
    let recheck_source = match &attempt {
        BackfillRead::Read { start, .. } => Some(&start.source_version),
        BackfillRead::Unchanged { source_version } if buffered => {
            Some(source_version)
        }
        _ => None,
    };
    let attempt = if let Some(source_version) = recheck_source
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
    let (source_version, expected, extraction) = match attempt {
        BackfillRead::SourceUnavailable | BackfillRead::AuthorityUnavailable => {
            progress.memo_updates.push((rollout.path.clone(), None));
            progress.record_failure();
            return ControlFlow::Continue(());
        }
        // Re-reading the same file reproduces the same outcome, so keep it.
        BackfillRead::Unchanged { .. } => {
            progress.report.unchanged = progress.report.unchanged.saturating_add(1);
            progress.settle_through(rollout);
            return ControlFlow::Continue(());
        }
        BackfillRead::Unopenable(cause) => {
            settle_unreadable(progress, rollout, None, cause);
            return ControlFlow::Continue(());
        }
        BackfillRead::Read { start, extraction } => (
            start.source_version, start.expected, extraction,
        ),
    };
    progress.report.extracted = progress.report.extracted.saturating_add(1);
    if let Some(cause) = unreadable_cause(extraction.as_deref()) {
        if awaits_first_record(&source_version) {
            progress.memo_updates.push((rollout.path.clone(), None));
            progress.record_failure();
        } else {
            settle_unreadable(progress, rollout, Some(source_version), cause);
        }
        return ControlFlow::Continue(());
    }
    let settled = match extraction {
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
            metadata.cwd = normalize_cwd_for_state_db(&metadata.cwd);
            apply_archive_hint(
                &mut metadata.archived_at,
                rollout.archived.then_some(true),
                metadata.updated_at,
            );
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
                false
            } else {
                progress.stats.upserted = progress.stats.upserted.saturating_add(1);
                true
            }
        }
        Err(err) => {
            warn!(target: crate::metadata::LOG_TARGET,
                "failed to extract rollout {}: {err}",
                rollout.path.display()
            );
            false
        }
    };
    progress.memo_updates.push((
        rollout.path.clone(),
        settled.then(|| BackfillMemoEntry {
            source: identified(source_version),
            outcome: BackfillMemoOutcome::Settled,
        }),
    ));
    if settled {
        progress.settle_through(rollout);
    } else {
        progress.record_failure();
    }
    ControlFlow::Continue(())
}

/// Leave the rollout out of the index and go on: repeating the read cannot help, so it
/// must not hold back the rollouts behind it. A row from an earlier read stays.
fn settle_unreadable(
    progress: &mut PassProgress,
    rollout: &BackfillRolloutPath,
    source: Option<RolloutSourceVersion>,
    cause: UnreadableCause,
) {
    progress.memo_updates.push((
        rollout.path.clone(),
        Some(BackfillMemoEntry {
            source: source.filter(|_| !cause.may_recover).and_then(identified),
            outcome: BackfillMemoOutcome::Unreadable(cause.text),
        }),
    ));
    progress.settle_through(rollout);
}

fn awaits_first_record(source: &RolloutSourceVersion) -> bool {
    let (_, len, modified) = &source.state_version;
    *len == 0
        && modified.is_some_and(|modified| {
            modified.elapsed().is_ok_and(|age| age < FIRST_RECORD_GRACE)
        })
}

/// Only a file with a physical identity can prove that it did not change.
fn identified(source: RolloutSourceVersion) -> Option<RolloutSourceVersion> {
    source.stamp.is_some().then_some(source)
}
