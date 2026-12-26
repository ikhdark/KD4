//! Owns when the background owner runs the next reconciliation pass.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use codex_protocol::ThreadId;
use tracing::warn;

use crate::metadata;
use super::StateDbHandle;
use crate::state_integration::move_recovery::recover_pending_indexed_rollout_moves;
use super::recovery::recover_pending_rollout_publications;

/// Reconciliation cadence once coverage is settled.
pub(super) const BACKFILL_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// Pause before a process's first pass, so it never competes with the first model
/// request, and before resuming a pass that had more work left. Also the first
/// retry after an unresolved pass while coverage is uncertified.
pub(super) const BACKFILL_RESUME_DELAY: Duration = Duration::from_secs(1);

/// One pass, after which it hands the claim back and resumes from its checkpoint.
const BACKFILL_PASS_BOUND: Duration = Duration::from_secs(20);

const _: () = assert!(
    metadata::BACKFILL_LEASE_SECONDS as u64 > BACKFILL_PASS_BOUND.as_secs(),
    "a backfill lease must outlive the bound that limits each pass"
);

fn next_uncertified_retry(retry: &mut Duration) -> Duration {
    let delay = *retry;
    *retry = delay.saturating_mul(2).min(BACKFILL_REFRESH_INTERVAL);
    delay
}

pub(super) fn spawn_backfill_refresh(
    runtime: &StateDbHandle,
    codex_home: PathBuf,
    mut backfill_memo: metadata::BackfillMemo,
    initial_delay: Duration,
) {
    let weak = std::sync::Arc::downgrade(runtime);
    let mut coverage_changes = runtime.thread_index_coverage_changes();
    tokio::spawn(async move {
        let mut delay = initial_delay;
        let mut uncertified_retry = BACKFILL_RESUME_DELAY;
        let mut move_recovery_after = None;
        loop {
            let next_pass = tokio::time::Instant::now() + delay;
            loop {
                tokio::select! {
                    _ = tokio::time::sleep_until(next_pass) => break,
                    update = coverage_changes.changed() => {
                        if update.is_err() {
                            return;
                        }
                        let Some(runtime) = weak.upgrade() else {
                            return;
                        };
                        if !runtime.thread_index_certified().await {
                            break;
                        }
                    }
                }
            }
            let Some(runtime) = weak.upgrade() else {
                break;
            };
            let refresh = refresh_backfill_once(
                &runtime,
                &codex_home,
                &mut backfill_memo,
                &mut move_recovery_after,
            )
            .await;
            coverage_changes.borrow_and_update();
            let Ok(remainder) = refresh else {
                // A failed refresh never entered the traversal. Keep its memo and
                // checkpoint, but don't schedule from the previous pass's result.
                delay = next_uncertified_retry(&mut uncertified_retry);
                continue;
            };
            // Archive and delete wait on certification (`await_thread_index`), and a
            // rollout that a live writer changed mid-extraction leaves the pass
            // unresolved. Retry an uncertified index soon, backing off to the refresh
            // interval so a persistent gap keeps the normal cadence. A pass with an
            // unresolved failure still never certifies coverage.
            let retry_uncertified = !matches!(
                remainder,
                Some(metadata::PassRemainder::DiscoveryPending | metadata::PassRemainder::Stopped)
            ) && !runtime.thread_index_certified().await;
            if retry_uncertified {
                delay = next_uncertified_retry(&mut uncertified_retry);
                continue;
            }
            uncertified_retry = BACKFILL_RESUME_DELAY;
            delay = match remainder {
                // A fairness slice is not a failed traversal; it released its lease already.
                Some(metadata::PassRemainder::DiscoveryPending) => Duration::ZERO,
                Some(metadata::PassRemainder::Stopped) => BACKFILL_RESUME_DELAY,
                Some(metadata::PassRemainder::Settled | metadata::PassRemainder::Unresolved) => {
                    BACKFILL_REFRESH_INTERVAL
                }
                // No claim: another worker holds it, or a killed one's lease is running out.
                None if matches!(
                    runtime.get_backfill_state().await,
                    Ok(state) if state.status == codex_state::BackfillStatus::Running
                ) =>
                {
                    BACKFILL_RESUME_DELAY
                }
                None => BACKFILL_REFRESH_INTERVAL,
            };
        }
    });
}

/// One periodic reconciliation pass: reopen coverage completed at least one
/// interval ago, then reconcile within a bound. `memo` holds this runtime's
/// earlier outcomes, so only rollouts whose inputs changed are read again.
/// Failure to start is distinct from an unclaimed pass or discovery continuation.
async fn refresh_backfill_once(
    runtime: &codex_state::StateRuntime,
    codex_home: &Path,
    memo: &mut metadata::BackfillMemo,
    move_recovery_after: &mut Option<ThreadId>,
) -> anyhow::Result<Option<metadata::PassRemainder>> {
    recover_pending_indexed_rollout_moves(runtime, codex_home, move_recovery_after).await?;
    recover_pending_rollout_publications(runtime, codex_home).await?;
    let minimum_age_seconds = i64::try_from(BACKFILL_REFRESH_INTERVAL.as_secs())?;
    if let Err(error) = runtime.request_backfill_refresh(minimum_age_seconds).await {
        warn!(target: super::LOG_TARGET, %error, "rollout metadata reconciliation remains pending");
        return Err(error);
    }
    let stop_at = tokio::time::Instant::now() + BACKFILL_PASS_BOUND;
    metadata::backfill_sessions_until(
        runtime,
        codex_home,
        metadata::BACKFILL_LEASE_SECONDS,
        memo,
        stop_at,
    )
    .await;
    Ok(memo.last_pass_remainder())
}
