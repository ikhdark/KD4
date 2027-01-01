//! Owns process lifetime deadlines and the separate bounds on observer calls.

use std::sync::Arc;

use super::cleanup::settle_termination;
use crate::unified_exec::UnifiedExecProcess;

use codex_code_mode::command_outcome::NESTED_POLL_MARGIN;
use codex_code_mode::command_outcome::OUTPUT_FINALIZATION_RESERVE;
use tokio::time::Duration;
use tokio::time::Instant;

use crate::unified_exec::UnifiedExecProcessManager;

// Failure confirmation can take longer than a foreground tool can wait. The
// session terminal tracker keeps that work owned after a structured handback.
const FAILURE_HANDBACK_GRACE: Duration = Duration::from_secs(2);

/// Latest instant this call may still be observing output, given the runtime
/// wrapper's hard deadline. `None` when no wrapper bounds the call.
///
/// Never earlier than `now`: an already-exhausted budget yields immediately
/// rather than producing a deadline in the past that reads as an error.
pub(crate) fn nested_poll_bound(nested_deadline: Option<std::time::Instant>) -> Option<Instant> {
    let nested_deadline = Instant::from_std(nested_deadline?);
    let now = Instant::now();
    Some(
        nested_deadline
            .checked_sub(NESTED_POLL_MARGIN)
            .unwrap_or(now)
            .max(now),
    )
}

/// When a wait of its own length must end, and which limit ended it.
pub(crate) struct BoundedWait {
    pub(crate) deadline: Instant,
    /// The nested caller's bound comes before the requested timeout.
    pub(crate) cut_by_caller: bool,
}

pub(crate) fn bounded_wait(
    requested: Instant,
    nested_deadline: Option<std::time::Instant>,
) -> BoundedWait {
    let deadline = nested_poll_bound(nested_deadline).map_or(requested, |bound| bound.min(requested));
    BoundedWait { deadline, cut_by_caller: deadline < requested }
}

pub(super) fn output_observation_bound(finalization_bound: Option<Instant>) -> Option<Instant> {
    finalization_bound.map(|bound| {
        let now = Instant::now();
        bound.checked_sub(OUTPUT_FINALIZATION_RESERVE).unwrap_or(now).max(now)
    })
}

pub(super) fn failure_handback_bound(nested_deadline: Option<std::time::Instant>) -> Instant {
    let local = Instant::now() + FAILURE_HANDBACK_GRACE;
    nested_poll_bound(nested_deadline).map_or(local, |bound| bound.min(local))
}

impl UnifiedExecProcessManager {
    /// Arm on native handoff, before startup reporting can wait. A yielding,
    /// cancelled or resumed observer neither owns nor resets this timer.
    pub(super) fn start_runtime_deadline(
        &self,
        process_id: u32,
        process: &Arc<UnifiedExecProcess>,
        timeout_ms: std::num::NonZeroU32,
    ) {
        let deadline = Instant::from_std(process.launch_observed_at)
            + Duration::from_millis(u64::from(timeout_ms.get()));
        let exited = process.cancellation_token();
        let process = Arc::downgrade(process);
        let owners = Arc::clone(&self.pending_cleanup_owners);
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = exited.cancelled() => return,
                _ = tokio::time::sleep_until(deadline) => {}
            }
            let Some(process) = process.upgrade() else { return };
            if !process.request_runtime_timeout(timeout_ms) {
                return;
            }
            // Keep the poll cursor and the ordinary exit/drain publisher.
            // An uncertain shutdown may not produce an exit wakeup at all.
            if let Err(error) = settle_termination(
                &owners, process_id, &process, process.terminate_confirmed(),
            ).await {
                tracing::warn!(process_id, %error, "runtime deadline shutdown unconfirmed");
                process.interaction_requested().notify_waiters();
            }
        });
    }

    /// A passive wait must not re-enter during the finalization reserve:
    /// the next observation would already be out of time.
    pub(crate) fn nested_output_wait_exhausted(deadline: Option<std::time::Instant>) -> bool {
        output_observation_bound(nested_poll_bound(deadline))
            .is_some_and(|bound| Instant::now() >= bound)
    }
}
