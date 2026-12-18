use crate::state_integration::normalize_cwd_for_state_db;
use codex_state::BackfillState;
use codex_state::BackfillStats;
use codex_state::BackfillStatus;
use codex_state::DB_ERROR_METRIC;
use codex_state::DB_METRIC_BACKFILL;
use codex_state::DB_METRIC_BACKFILL_DURATION_MS;
use futures::StreamExt;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::info;
use tracing::warn;

use super::BackfillDiscovery;
use super::BackfillHeartbeat;
use super::BackfillMemo;
use super::BackfillMemoEntry;
use super::BackfillMemoOutcome;
use super::BackfillMemoStatus;
use super::BackfillPassReport;
use super::BackfillRead;
use super::BackfillReadScope;
use super::BackfillReadStop;
use super::PassRemainder;
use super::apply_backfill_memo_updates;
use super::backfill_source_version;
use super::file_modified_time_utc;
use super::finish_backfill_read;
use super::prepare_reconciliation_source_fence;
use super::scan::is_repairable_payload_gap;
use super::scan::unsupported_rollout_dependencies;
use super::start_backfill_read;

const BACKFILL_BATCH_SIZE: usize = 200;
/// Concurrent rollout reads within one pass; capped so a cold corpus scan cannot
/// saturate storage or the blocking pool while foreground turns are running.
const MAX_CONCURRENT_BACKFILL_READS: usize = 8;

/// How much a killed worker can lose. Short processes must still add up to full coverage.
const BACKFILL_CHECKPOINT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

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
    let mut should_stop = || read_scope.0.requested() || tokio::time::Instant::now() >= stop_at;
    memo.last_pass = None;
    let metric_client = codex_otel::global();
    let timer = metric_client
        .as_ref()
        .and_then(|otel| otel.start_timer(DB_METRIC_BACKFILL_DURATION_MS, &[]).ok());
    let finish_early = |timer: Option<codex_otel::Timer>| async move {
        if let Some(timer) = timer {
            let _ = tokio::task::spawn_blocking(move || {
                if let Err(error) = timer.finish(&[]) {
                    tracing::error!(target: super::LOG_TARGET, %error, "backfill duration metric failed");
                }
            })
            .await;
        }
        BackfillPassReport::default()
    };
    let backfill_state = match runtime.get_backfill_state().await {
        Ok(state) => state,
        Err(err) => {
            warn!(target: super::LOG_TARGET,
                "failed to read backfill state at {}: {err}",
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

    let discovery = match &mut memo.discovery {
        Some(discovery) if discovery.home == codex_home => discovery,
        slot => slot.insert(BackfillDiscovery::new(codex_home)),
    };
    let completed = discovery.advance(&mut should_stop).await;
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
    let mut unresolved_failures = false;
    let mut rollout_paths = discovery.paths.into_values().collect::<Vec<_>>();
    if !unresolved_failures {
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

    let mut stats = BackfillStats {
        scanned: 0,
        upserted: 0,
        failed: 0,
    };
    let mut contiguous_watermark = backfill_state.last_watermark.clone();
    let mut checkpointed_watermark = backfill_state.last_watermark.clone();
    let mut last_checkpoint = std::time::Instant::now();
    let mut stopped = false;
    let mut report = BackfillPassReport::default();
    let mut payload_gaps = 0usize;
    let mut coverage_revoked = false;
    let mut memo_updates: Vec<(PathBuf, Option<BackfillMemoEntry>)> = Vec::new();
    let parallelism = std::thread::available_parallelism()
        .map_or(2, |threads| threads.get() / 2)
        .clamp(2, MAX_CONCURRENT_BACKFILL_READS);
    'batches: for batch in rollout_paths.chunks(BACKFILL_BATCH_SIZE) {
        // The legacy names file is an input to the existing background pass,
        // never to list/search. Refresh fallback names for known IDs even when
        // their rollout bytes are unchanged.
        let ids = batch.iter().filter_map(|rollout| rollout.filename_id).collect::<HashSet<_>>();
        let mut names = match crate::session_index::find_thread_names_by_ids(codex_home, &ids).await {
            Ok(names) => names,
            Err(error) => {
                warn!(target: super::LOG_TARGET, %error, "thread index compatibility names remain unreadable");
                if let Err(invalidation) = runtime.invalidate_backfill_coverage(&claim).await {
                    warn!(target: super::LOG_TARGET, %invalidation, "failed to withdraw invalid thread index name coverage");
                }
                unresolved_failures = true;
                break 'batches;
            }
        };
        let legacy_names = ids
            .into_iter()
            .map(|id| (id, names.remove(&id)))
            .collect::<HashMap<_, _>>();
        if let Err(error) = runtime.update_backfill_legacy_names(&claim, &legacy_names).await {
            warn!(target: super::LOG_TARGET, %error, "failed to settle thread index compatibility names");
            if let Err(invalidation) = runtime.invalidate_backfill_coverage(&claim).await {
                warn!(target: super::LOG_TARGET, %invalidation, "failed to withdraw invalid thread index name coverage");
            }
            unresolved_failures = true;
            break 'batches;
        }
        {
            // Reading is independent per rollout and dominates a pass. Results
            // still apply strictly in watermark order below.
            let memo_view = &*memo;
            let mut unread = batch.iter().enumerate();
            let mut attempts = futures::stream::FuturesUnordered::new();
            let mut ready = HashMap::new();
            let mut attempt_cancels = HashMap::<usize, Arc<AtomicBool>>::new();
            let deadline = tokio::time::sleep_until(stop_at);
            tokio::pin!(deadline);
            let mut soft_overrun = false;
            // Refill from out-of-order completions while the earliest read runs,
            // but cap the combined in-flight/completed window independently of
            // history size. Only the read stage owns concurrent futures.
            let read_ahead = parallelism * 2;
            for (index, rollout) in batch.iter().enumerate() {
                if should_stop() {
                    stopped = true;
                    break 'batches;
                }
                if last_checkpoint.elapsed() >= BACKFILL_CHECKPOINT_INTERVAL {
                    last_checkpoint = std::time::Instant::now();
                    if contiguous_watermark != checkpointed_watermark
                        && let Some(watermark) = contiguous_watermark.as_deref()
                    {
                        if let Err(err) = runtime.checkpoint_backfill_claim(&claim, watermark).await {
                            unresolved_failures = true;
                            warn!(target: super::LOG_TARGET,
                                "failed to checkpoint backfill at {}: {err}",
                                codex_home.display()
                            );
                            break 'batches;
                        }
                        checkpointed_watermark = contiguous_watermark.clone();
                    }
                }
                let (attempt, buffered) = loop {
                    while attempts.len() < parallelism
                        && attempts.len() + ready.len() < read_ahead
                        && ((attempts.is_empty() && ready.is_empty()) || !should_stop())
                        && let Some((next_index, next)) = unread.next()
                    {
                        let start =
                            start_backfill_read(runtime, next, memo_view, &read_scope.0).await;
                        if read_scope.0.requested() {
                            stopped = true;
                            break 'batches;
                        }
                        let mut stop = read_scope.0.clone();
                        let cancel = Arc::new(AtomicBool::new(false));
                        stop.speculative_cancel = Some(cancel.clone());
                        attempt_cancels.insert(next_index, cancel);
                        attempts.push(async move {
                            let attempt = finish_backfill_read(start, next, stop).await;
                            (next_index, attempt)
                        });
                    }
                    if let Some(attempt) = ready.remove(&index) {
                        break (attempt, true);
                    }
                    let completed = tokio::select! {
                        biased;
                        () = &mut deadline, if !soft_overrun => {
                            soft_overrun = true;
                            for (&pending_index, cancel) in &attempt_cancels {
                                if pending_index != index {
                                    cancel.store(true, Ordering::Relaxed);
                                }
                            }
                            tracing::debug!(target: super::LOG_TARGET,
                                "rollout backfill soft budget elapsed; settling only its ordered head"
                            );
                            continue;
                        }
                        completed = attempts.next() => completed,
                    };
                    // A cancelled scan did not observe the whole rollout: do not
                    // count it as a failure or advance the watermark past it.
                    if read_scope.0.requested() {
                        stopped = true;
                        break 'batches;
                    }
                    let Some((finished_index, attempt)) = completed else {
                        unresolved_failures = true;
                        warn!(target: super::LOG_TARGET, "backfill read queue exhausted before its next ordered result");
                        break 'batches;
                    };
                    attempt_cancels.remove(&finished_index);
                    if finished_index == index {
                        break (attempt, false);
                    }
                    if !soft_overrun {
                        ready.insert(finished_index, attempt);
                    }
                };
                // Read-ahead can leave a completed result waiting behind other
                // paths. Recheck identity at application, not in the read task.
                let recheck_source = match &attempt {
                    BackfillRead::Read { start, .. } => Some(&start.source_version),
                    BackfillRead::Unchanged { source_version, .. } if buffered => {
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
                if read_scope.0.requested() {
                    stopped = true;
                    break 'batches;
                }
                stats.scanned = stats.scanned.saturating_add(1);
                let metadata_gap = match &attempt {
                    BackfillRead::Unchanged { status, .. } => {
                        matches!(
                            status,
                            BackfillMemoStatus::PayloadGap
                                | BackfillMemoStatus::MissingCanonicalMetadata
                                | BackfillMemoStatus::Unsupported
                        )
                    }
                    BackfillRead::Read { extraction: Ok(outcome), .. } => {
                        outcome.unresolved_payloads != 0 || !outcome.has_canonical_session_meta
                    }
                    BackfillRead::Read { extraction: Err(err), .. } => {
                        is_repairable_payload_gap(err)
                            || unsupported_rollout_dependencies(err).is_some()
                            || err.downcast_ref::<std::io::Error>()
                                .is_none_or(|err| err.kind() == std::io::ErrorKind::InvalidData)
                    }
                    _ => false,
                };
                // Revoke before publishing a provisional row, not at the end of a
                // potentially long pass. Readers may otherwise trust incomplete lineage.
                if metadata_gap && !coverage_revoked {
                    if let Err(err) = runtime.invalidate_backfill_coverage(&claim).await {
                        stats.failed = stats.failed.saturating_add(1);
                        unresolved_failures = true;
                        warn!(target: super::LOG_TARGET, "failed to invalidate incomplete thread index coverage: {err}");
                        break 'batches;
                    }
                    coverage_revoked = true;
                }
                let (source_version, gap_dependencies, expected, extraction) = match attempt {
                    BackfillRead::SourceUnavailable | BackfillRead::AuthorityUnavailable => {
                        memo_updates.push((rollout.path.clone(), None));
                        stats.failed = stats.failed.saturating_add(1);
                        unresolved_failures = true;
                        continue;
                    }
                    // Re-reading unchanged inputs reproduces the same outcome, so keep it.
                    BackfillRead::Unchanged { status, .. } => {
                        report.unchanged = report.unchanged.saturating_add(1);
                        if status != BackfillMemoStatus::Settled {
                            if status == BackfillMemoStatus::PayloadGap {
                                payload_gaps = payload_gaps.saturating_add(1);
                            }
                            stats.failed = stats.failed.saturating_add(1);
                            unresolved_failures = true;
                        }
                        if !unresolved_failures {
                            contiguous_watermark = Some(rollout.watermark.clone());
                        }
                        continue;
                    }
                    BackfillRead::Read { start, extraction } => (
                        start.source_version, start.gap_dependencies, start.expected, extraction,
                    ),
                };
                report.extracted = report.extracted.saturating_add(1);
                let (settled, remembered) = match extraction {
                    Ok(outcome) => {
                        if outcome.parse_errors > 0
                            && let Some(ref metric_client) = metric_client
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
                        let recoverable_gap = outcome.unresolved_payloads != 0;
                        let has_canonical_session_meta = outcome.has_canonical_session_meta;
                        let parent_thread_id = outcome.parent_thread_id;
                        let mut metadata = outcome.metadata;
                        metadata.legacy_name = legacy_names.get(&metadata.id).cloned().flatten();
                        metadata.cwd = normalize_cwd_for_state_db(&metadata.cwd);
                        if let Ok(Some(existing_metadata)) = runtime.get_thread(metadata.id).await {
                            metadata.prefer_existing_git_info(&existing_metadata);
                            metadata.prefer_existing_explicit_title(&existing_metadata);
                        }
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
                                &claim,
                                &metadata,
                                expected.as_ref(),
                                source_fence,
                                parent_thread_id,
                            )
                            .await,
                            Err(error) => Err(error),
                        };
                        if let Err(err) = reconciled {
                            warn!(target: super::LOG_TARGET, "failed to reconcile rollout {}: {err}", rollout.path.display());
                            (false, None)
                        } else {
                            stats.upserted = stats.upserted.saturating_add(1);
                            // A provisional row keeps the rollout listed, but missing session
                            // metadata may hide a parent edge. It cannot certify coverage.
                            if recoverable_gap {
                                (false, Some(BackfillMemoOutcome::PayloadGap(gap_dependencies)))
                            } else if !has_canonical_session_meta {
                                (false, Some(BackfillMemoOutcome::MissingCanonicalMetadata))
                            } else {
                                (true, Some(BackfillMemoOutcome::Settled))
                            }
                        }
                    }
                    Err(err) => {
                        warn!(target: super::LOG_TARGET,
                            "failed to extract rollout {}: {err}",
                            rollout.path.display()
                        );
                        // Even a permanent decode failure is not evidence of
                        // complete lineage. Retain a memo for stable invalid
                        // input, without advancing the contiguous checkpoint.
                        let retryable_io = err
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|err| err.kind() != std::io::ErrorKind::InvalidData);
                        if !retryable_io {
                            (false, Some(BackfillMemoOutcome::MissingCanonicalMetadata))
                        } else if is_repairable_payload_gap(&err) {
                            (false, Some(BackfillMemoOutcome::PayloadGap(gap_dependencies)))
                        } else if let Some(dependencies) = unsupported_rollout_dependencies(&err) {
                            (false, Some(BackfillMemoOutcome::Unsupported(dependencies.to_vec())))
                        } else {
                            (false, None)
                        }
                    }
                };
                if matches!(remembered, Some(BackfillMemoOutcome::PayloadGap(_))) {
                    payload_gaps = payload_gaps.saturating_add(1);
                }
                memo_updates.push((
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
                    if !unresolved_failures {
                        contiguous_watermark = Some(rollout.watermark.clone());
                    }
                } else {
                    stats.failed = stats.failed.saturating_add(1);
                    unresolved_failures = true;
                }
            }
        }
        apply_backfill_memo_updates(memo, &mut memo_updates);

        if contiguous_watermark != checkpointed_watermark
            && let Some(watermark) = contiguous_watermark.as_deref()
        {
            if let Err(err) = runtime.checkpoint_backfill_claim(&claim, watermark).await {
                unresolved_failures = true;
                warn!(target: super::LOG_TARGET,
                    "failed to checkpoint backfill at {}: {err}",
                    codex_home.display()
                );
                break;
            } else {
                checkpointed_watermark = contiguous_watermark.clone();
            }
        }
    }
    apply_backfill_memo_updates(memo, &mut memo_updates);
    stopped |= read_scope.0.requested();
    // A stopped run skipped its batch checkpoint; save the contiguous progress so the next
    // claim resumes after it instead of rescanning the batch.
    if stopped
        && contiguous_watermark != checkpointed_watermark
        && let Some(watermark) = contiguous_watermark.as_deref()
        && let Err(err) = runtime.checkpoint_backfill_claim(&claim, watermark).await
    {
        warn!(target: super::LOG_TARGET,
            "failed to checkpoint stopped backfill at {}: {err}",
            codex_home.display()
        );
    }
    stopped |= read_scope.0.requested();
    // Dropped queue entries may still own a blocking scan. Stop those before
    // handing back the claim or awaiting final metric emission.
    read_scope.0.abandon();
    drop(heartbeat);
    if unresolved_failures || stopped {
        // Source version/fence races need retry, but aren't evidence that the
        // earlier certificate became invalid. Verified gaps withdrew it above.
        if stopped {
            info!(target: super::LOG_TARGET,
                "state db backfill paused at {}; a later worker resumes from its checkpoint",
                codex_home.display()
            );
        }
        if let Err(err) = runtime.release_backfill_claim(&claim).await {
            warn!(target: super::LOG_TARGET,
                "failed to release incomplete backfill at {}: {err}",
                codex_home.display()
            );
        }
    } else if let Err(err) = runtime
        .complete_backfill_claim(&claim, contiguous_watermark.as_deref())
        .await
    {
        unresolved_failures = true;
        warn!(target: super::LOG_TARGET,
            "failed to mark backfill complete at {}: {err}",
            codex_home.display()
        );
        if let Err(pending_err) = runtime.release_backfill_claim(&claim).await {
            warn!(target: super::LOG_TARGET,
                "failed to release backfill after completion error at {}: {pending_err}",
                codex_home.display()
            );
        }
    }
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

    info!(target: super::LOG_TARGET,
        "state db backfill scanned={}, extracted={}, unchanged={}, upserted={}, failed={}, payload_gaps={}",
        stats.scanned, report.extracted, report.unchanged, stats.upserted, stats.failed, payload_gaps
    );
    if metric_client.is_some() || timer.is_some() {
        // SDK instrument creation and measurement may take shared SDK locks or
        // invoke configured tracing subscribers. Keep these synchronous operations
        // off the executor that drives embedded archive/startup backfill.
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(metric_client) = metric_client {
                let _ = metric_client.counter(
                    DB_METRIC_BACKFILL,
                    stats.upserted as i64,
                    &[("status", "upserted")],
                );
                let _ = metric_client.counter(
                    DB_METRIC_BACKFILL,
                    stats.failed as i64,
                    &[("status", "failed")],
                );
            }
            if let Some(timer) = timer {
                let status = if stats.failed == 0 {
                    "success"
                } else if stats.upserted == 0 {
                    "failed"
                } else {
                    "partial_failure"
                };
                if let Err(error) = timer.finish(&[("status", status)]) {
                    tracing::error!(target: super::LOG_TARGET, %error, "backfill duration metric failed");
                }
            }
        })
        .await;
    }
    report
}
