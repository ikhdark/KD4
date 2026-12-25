//! Runs one leased backfill pass.

mod claim_end;
pub(super) mod discovery;
pub(super) mod lease_heartbeat;
mod legacy_names;
pub(super) mod memo;
mod pass_metrics;
mod progress;
mod read_ahead;
pub(super) mod rollout_read;
mod rollout_settlement;

use codex_state::BackfillState;
use codex_state::BackfillStatus;
use codex_state::DB_METRIC_BACKFILL_DURATION_MS;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tracing::info;
use tracing::warn;

use super::BackfillDiscovery;
use super::BackfillHeartbeat;
use crate::metadata::backfill::memo::BackfillMemo;
use crate::state_integration::BACKFILL_STATE_UNREADABLE;
use super::BackfillReadScope;
use super::BackfillReadStop;
use crate::metadata::backfill::memo::PassRemainder;
use super::apply_backfill_memo_updates;
use claim_end::end_claim;
use legacy_names::refresh_legacy_names;
use pass_metrics::finish_backfill_timer;
use pass_metrics::report_pass;
use progress::PassProgress;
use read_ahead::OrderedReads;
use read_ahead::ReadsEnded;
use rollout_settlement::settle_read;

const CHECKPOINT_FAILED: &str = "failed to checkpoint backfill at";

const BACKFILL_BATCH_SIZE: usize = 200;
/// Concurrent rollout reads within one pass; capped so a cold corpus scan cannot
/// saturate storage or the blocking pool while foreground turns are running.
const MAX_CONCURRENT_BACKFILL_READS: usize = 8;

/// How much a killed worker can lose. Short processes must still add up to full coverage.
const BACKFILL_CHECKPOINT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// When a pass stops admitting work.
#[derive(Clone, Copy)]
struct PassLimit<'a> {
    read_stop: &'a BackfillReadStop,
    stop_at: tokio::time::Instant,
}

impl PassLimit<'_> {
    fn reached(&self) -> bool {
        self.read_stop.requested() || tokio::time::Instant::now() >= self.stop_at
    }
}

/// One claimed pass, as every step sees it.
#[derive(Clone, Copy)]
struct BackfillPass<'a> {
    runtime: &'a codex_state::StateRuntime,
    codex_home: &'a Path,
    claim: &'a codex_state::BackfillClaim,
    limit: PassLimit<'a>,
}

/// Backfill rollout metadata into SQLite under the shared worker lease.
///
/// At the soft deadline, stop admitting work and cancel speculative read-ahead.
/// Only the oldest in-flight rollout may overrun; it must finish to advance the
/// contiguous watermark without starving large rollouts. Shutdown still cancels
/// every cooperative read. The stopped pass checkpoints and releases its claim.
pub(crate) async fn backfill_sessions_until(
    runtime: &codex_state::StateRuntime,
    codex_home: &Path,
    backfill_lease_seconds: i64,
    memo: &mut BackfillMemo,
    stop_at: tokio::time::Instant,
) -> BackfillPassReport {
    let read_scope = BackfillReadScope(BackfillReadStop {
        runtime: Some(runtime.clone()),
        abandoned: Arc::new(AtomicBool::new(false)),
            speculative_cancel: None,
    });
    let limit = PassLimit { read_stop: &read_scope.0, stop_at };
    memo.last_pass = None;
    let metric_client = codex_otel::global();
    let timer = metric_client
        .as_ref()
        .and_then(|otel| otel.start_timer(DB_METRIC_BACKFILL_DURATION_MS, &[]).ok());
    let finish_early = |timer: Option<codex_otel::Timer>| async move {
        if let Some(timer) = timer {
            let _ = tokio::task::spawn_blocking(move || {
                finish_backfill_timer(timer, None);
            })
            .await;
        }
        BackfillPassReport::default()
    };
    let backfill_state = match runtime.get_backfill_state().await {
        Ok(state) => state,
        Err(err) => {
            warn!(target: super::LOG_TARGET,
                "{BACKFILL_STATE_UNREADABLE} {}: {err}",
                codex_home.display()
            );
            BackfillState::default()
        }
    };
    if backfill_state.status == BackfillStatus::Complete {
        return finish_early(timer).await;
    }
    let claim = match runtime.claim_backfill(backfill_lease_seconds).await {
        Ok(Some(claim)) => claim,
        Ok(None) => {
            info!(target: super::LOG_TARGET, "state db backfill already running at {}; skipping duplicate worker", codex_home.display());
            return finish_early(timer).await;
        }
        Err(err) => {
            warn!(target: super::LOG_TARGET,
                "failed to claim backfill worker at {}: {err}",
                codex_home.display()
            );
            return finish_early(timer).await;
        }
    };
    let heartbeat = BackfillHeartbeat::start(
        runtime.clone(),
        claim.clone(),
        backfill_lease_seconds,
        read_scope.0.clone(),
    );
    let backfill_state = BackfillState {
        status: BackfillStatus::Running,
        last_watermark: claim.last_watermark.clone(),
        ..Default::default()
    };
    let pass = BackfillPass { runtime, codex_home, claim: &claim, limit };

    let discovery = match &mut memo.discovery {
        Some(discovery) if discovery.home == codex_home => discovery,
        slot => slot.insert(BackfillDiscovery::new(codex_home)),
    };
    let completed = discovery.advance(&mut || limit.reached()).await;
    if discovery.failed {
        // Discovery could have missed paths before the old ordered checkpoint.
        // Drop the partial view and restart once the supported roots can be read.
        memo.discovery = None;
        memo.last_pass = Some(PassRemainder::Unresolved);
        if let Err(error) = runtime.invalidate_backfill_discovery(&claim).await {
            warn!(target: super::LOG_TARGET, %error, "failed to withdraw incomplete rollout discovery coverage");
        }
        drop(heartbeat);
        if let Err(error) = runtime.release_backfill_claim(&claim).await {
            warn!(target: super::LOG_TARGET, %error, "failed to release incomplete rollout discovery claim");
        }
        return finish_early(timer).await;
    }
    let Some(discovery) = memo.discovery.take_if(|_| completed) else {
        // A partial tree cannot certify a contiguous durable watermark. Retain
        // the in-memory traversal but release the cross-process claim promptly.
        memo.last_pass = Some(PassRemainder::DiscoveryPending);
        drop(heartbeat);
        if let Err(error) = runtime.release_backfill_claim(&claim).await {
            warn!(target: super::LOG_TARGET, %error, "failed to release paused rollout discovery claim");
        }
        return finish_early(timer).await;
    };
    let mut rollout_paths = discovery.paths.into_values().collect::<Vec<_>>();
    {
        // Rollouts that moved or disappeared are read again under their new paths.
        let discovered = rollout_paths
            .iter()
            .map(|rollout| rollout.path.as_path())
            .collect::<HashSet<_>>();
        memo.entries
            .retain(|path, _| discovered.contains(path.as_path()));
    }
    if let Some(last_watermark) = backfill_state.last_watermark.as_deref() {
        rollout_paths.retain(|entry| entry.watermark.as_str() > last_watermark);
    }

    let mut progress = PassProgress::resume_from(backfill_state.last_watermark.clone());
    let parallelism = std::thread::available_parallelism()
        .map_or(2, |threads| threads.get() / 2)
        .clamp(2, MAX_CONCURRENT_BACKFILL_READS);
    'batches: for batch in rollout_paths.chunks(BACKFILL_BATCH_SIZE) {
        let Some(legacy_names) = refresh_legacy_names(pass, batch).await else {
            progress.unresolved_failures = true;
            break 'batches;
        };
        {
            // Reading is independent per rollout and dominates a pass. Results
            // still apply strictly in watermark order below.
            let mut reads = OrderedReads::new(pass, batch, memo, parallelism);
            for (index, rollout) in batch.iter().enumerate() {
                if limit.reached() {
                    progress.stopped = true;
                    break 'batches;
                }
                if progress.last_checkpoint.elapsed() >= BACKFILL_CHECKPOINT_INTERVAL {
                    progress.last_checkpoint = std::time::Instant::now();
                    if let Err(err) = progress.checkpoint(pass).await {
                        progress.unresolved_failures = true;
                        warn!(target: super::LOG_TARGET,
                            "{CHECKPOINT_FAILED} {}: {err}",
                            codex_home.display()
                        );
                        break 'batches;
                    }
                }
                let read = match reads.next_in_order(index).await {
                    Ok(read) => read,
                    Err(ReadsEnded::Stopped) => {
                        progress.stopped = true;
                        break 'batches;
                    }
                    Err(ReadsEnded::Exhausted) => {
                        progress.unresolved_failures = true;
                        break 'batches;
                    }
                };
                if settle_read(pass, &mut progress, rollout, read, &legacy_names, metric_client.as_ref())
                    .await
                    .is_break()
                {
                    break 'batches;
                }
            }
        }
        apply_backfill_memo_updates(memo, &mut progress.memo_updates);

        if let Err(err) = progress.checkpoint(pass).await {
            progress.unresolved_failures = true;
            warn!(target: super::LOG_TARGET,
                "{CHECKPOINT_FAILED} {}: {err}",
                codex_home.display()
            );
            break;
        }
    }
    apply_backfill_memo_updates(memo, &mut progress.memo_updates);
    progress.stopped |= read_scope.0.requested();
    // A stopped run skipped its batch checkpoint; save the contiguous progress so the next
    // claim resumes after it instead of rescanning the batch.
    if progress.stopped
        && let Err(err) = progress.checkpoint(pass).await
    {
        warn!(target: super::LOG_TARGET,
            "failed to checkpoint stopped backfill at {}: {err}",
            codex_home.display()
        );
    }
    progress.stopped |= read_scope.0.requested();
    end_claim(pass, heartbeat, &mut progress).await;
    let PassProgress { stats, report, payload_gaps, unresolved_failures, stopped, .. } = progress;
    // Provisional rows are usable for listing, not proof of complete lineage.
    if !stopped && payload_gaps != memo.reported_payload_gaps {
        memo.reported_payload_gaps = payload_gaps;
        if payload_gaps > 0 {
            warn!(target: super::LOG_TARGET,
                "{payload_gaps} rollouts at {} have unreadable session metadata payloads; rows are provisional and thread index coverage remains uncertified",
                codex_home.display()
            );
        }
    }
    memo.last_pass = Some(if stopped {
        PassRemainder::Stopped
    } else if unresolved_failures {
        PassRemainder::Unresolved
    } else {
        PassRemainder::Settled
    });

    report_pass(metric_client, timer, stats, report, payload_gaps).await;
    report
}

/// The lease normally outlives a bounded pass. Keep it live while that pass owns
/// the claim, even when a slow operation has not yielded to the pass deadline.
pub(crate) const BACKFILL_LEASE_SECONDS: i64 = 30;

/// Work done by one backfill pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BackfillPassReport {
    /// Rollouts whose history this pass read.
    pub(crate) extracted: usize,
    /// Rollouts whose earlier outcome was kept because nothing it read changed.
    pub(crate) unchanged: usize,
}
