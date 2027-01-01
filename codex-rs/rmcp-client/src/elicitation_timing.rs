//! Active-time accounting shared by outbound requests, their progress and incoming elicitation.

use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time;
use tokio::time::Instant;
use tracing::warn;

#[derive(Clone)]
pub(crate) struct ElicitationPauseState {
    timing: watch::Sender<ElicitationTiming>,
}

// Without a parent request identity, human wait is excluded from the budgets
// of the outstanding cohort, but cannot keep unrelated work alive indefinitely.
const MAX_UNCORRELATED_ELICITATION_PAUSE: Duration = Duration::from_secs(300);

/// Progress restarts the limit of its request, but a server that only ever reports progress
/// still ends here, unless its configured limit is longer.
const MAX_ACTIVE_TIME_WITH_PROGRESS: Duration = Duration::from_secs(3600);

#[derive(Clone, Default)]
pub(crate) struct ElicitationPauseRegistry {
    operations: Arc<StdMutex<Vec<ElicitationPauseState>>>,
}

impl ElicitationPauseRegistry {
    pub(crate) fn register(&self, state: ElicitationPauseState) -> ElicitationOperationRegistration {
        self.operations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(state.clone());
        ElicitationOperationRegistration {
            registry: self.clone(),
            state,
        }
    }

    /// No request waits for an answer.
    pub(crate) fn is_idle(&self) -> bool {
        self.operations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    pub(crate) fn enter(&self) -> Vec<ElicitationPauseGuard> {
        let operations = self
            .operations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // RMCP supplies no parent-operation identity for elicitation. Its
        // progressToken identifies the incoming request, not our tools/call;
        // comparing the two directions' counters can pause the wrong call.
        // With no parent identity, pause only the operations already outstanding
        // when the dialog arrives. Each receives at most five minutes of this
        // ambiguous pause over its entire lifetime; later work is never paused.
        let bounded = operations.len() > 1;
        let paused = operations.iter().map(|state| state.enter(bounded)).collect();
        drop(operations);
        if bounded {
            warn!(
                target: "codex_rmcp_client::rmcp_client",
                max_pause_sec = MAX_UNCORRELATED_ELICITATION_PAUSE.as_secs(),
                "concurrent MCP elicitation has no parent identity; applying a bounded pause to outstanding request budgets"
            );
        }
        paused
    }
}

pub(crate) struct ElicitationOperationRegistration {
    registry: ElicitationPauseRegistry,
    state: ElicitationPauseState,
}

impl Drop for ElicitationOperationRegistration {
    fn drop(&mut self) {
        self.registry
            .operations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|state| !state.timing.same_channel(&self.state.timing));
    }
}

#[derive(Clone, Copy)]
struct ElicitationTiming {
    active_count: usize,
    bounded_count: usize,
    bounded_remaining: Duration,
    ambiguous_pause: bool,
    active_elapsed: Duration,
    active_since: Instant,
    /// Active time at the newest progress notification of this request.
    progress_at: Duration,
}

impl ElicitationTiming {
    fn active_time(&self) -> Duration {
        self.active_elapsed
            + if self.active_count == 0 {
                if self.bounded_count == 0 {
                    self.active_since.elapsed()
                } else {
                    self.active_since
                        .elapsed()
                        .saturating_sub(self.bounded_remaining)
                }
            } else {
                Duration::ZERO
            }
    }

    fn settle(&mut self) {
        let elapsed = self.active_since.elapsed();
        self.active_elapsed = self.active_time();
        if self.active_count == 0 && self.bounded_count > 0 {
            self.bounded_remaining = self.bounded_remaining.saturating_sub(elapsed);
        }
        self.active_since = Instant::now();
    }
}

impl ElicitationPauseState {
    pub(crate) fn new() -> Self {
        let (timing, _rx) = watch::channel(ElicitationTiming {
            active_count: 0,
            bounded_count: 0,
            bounded_remaining: MAX_UNCORRELATED_ELICITATION_PAUSE,
            ambiguous_pause: false,
            active_elapsed: Duration::ZERO,
            active_since: Instant::now(),
            progress_at: Duration::ZERO,
        });
        Self { timing }
    }

    fn enter(&self, bounded: bool) -> ElicitationPauseGuard {
        let mut bounded = bounded;
        self.timing.send_modify(|timing| {
            timing.settle();
            timing.ambiguous_pause |= bounded;
            bounded = timing.ambiguous_pause;
            if bounded {
                timing.bounded_count += 1;
            } else {
                timing.active_count += 1;
            }
        });
        ElicitationPauseGuard {
            pause_state: self.clone(),
            bounded,
        }
    }

    pub(crate) fn active_time(&self) -> Duration {
        self.timing.borrow().active_time()
    }

    /// The server still works on this request.
    pub(crate) fn note_progress(&self) {
        self.timing.send_modify(|timing| timing.progress_at = timing.active_time());
    }
}

pub(crate) struct ElicitationPauseGuard {
    pause_state: ElicitationPauseState,
    bounded: bool,
}

impl Drop for ElicitationPauseGuard {
    fn drop(&mut self) {
        self.pause_state.timing.send_modify(|timing| {
            timing.settle();
            if self.bounded {
                timing.bounded_count -= 1;
            } else {
                timing.active_count -= 1;
            }
        });
    }
}

pub(crate) async fn active_time_timeout<T, Fut>(
    duration: Duration,
    state: &ElicitationPauseState,
    operation: Fut,
) -> std::result::Result<T, ()>
where
    Fut: Future<Output = T>,
{
    let mut pause_state = state.timing.subscribe();
    let started = pause_state.borrow_and_update().active_time();
    tokio::pin!(operation);
    loop {
        let (active_count, active_time, progress_at, bounded_remaining) = {
            let timing = pause_state.borrow_and_update();
            let bounded_remaining = if timing.bounded_count > 0 {
                timing.bounded_remaining.saturating_sub(timing.active_since.elapsed())
            } else {
                Duration::ZERO
            };
            (timing.active_count, timing.active_time(), timing.progress_at, bounded_remaining)
        };
        let remaining = remaining_time(duration, started, progress_at, active_time);
        if remaining.is_zero() {
            return Err(());
        }
        tokio::select! {
            result = &mut operation => return Ok(result),
            _ = time::sleep(remaining.saturating_add(bounded_remaining)), if active_count == 0 => {},
            changed = pause_state.changed() => {
                if changed.is_err() {
                    let remaining = {
                        let timing = pause_state.borrow();
                        remaining_time(duration, started, timing.progress_at, timing.active_time())
                    };
                    return time::timeout(remaining, operation).await.map_err(|_| ());
                }
            }
        }
    }
}

fn remaining_time(
    duration: Duration,
    started: Duration,
    progress_at: Duration,
    active_time: Duration,
) -> Duration {
    let since_progress = active_time.saturating_sub(progress_at.max(started));
    let longest = duration.max(MAX_ACTIVE_TIME_WITH_PROGRESS);
    duration
        .saturating_sub(since_progress)
        .min(longest.saturating_sub(active_time.saturating_sub(started)))
}
