//! Shared backend-stall evidence for host requests and cleanup deadlines.

use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio::time::Interval;
use tokio::time::Timeout;

// Host-responsiveness budgets count time this backend could observe the host.
// Scheduler lateness and the blocking pool (which Windows child pipes share)
// reveal backend stalls; that much stall within a window re-arms it, a bounded
// number of times, instead of retiring a host that may already have answered.
const BACKEND_STALL_TICK: Duration = Duration::from_millis(250);
const BACKEND_STALL_EVIDENCE: Duration = Duration::from_secs(1);
const MAX_BACKEND_STALL_EXTENSIONS: u32 = 5;

pub(super) fn ticks() -> Interval {
    let mut ticks = tokio::time::interval(BACKEND_STALL_TICK);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticks
}

/// For gaps longer than two ticks, count all but one expected tick as stall.
pub(super) fn note_gap(observed: &mut Instant, stalled: &mut Duration) {
    let now = Instant::now();
    let gap = now.saturating_duration_since(*observed);
    if gap > 2 * BACKEND_STALL_TICK {
        *stalled += gap - BACKEND_STALL_TICK;
    }
    *observed = now;
}

/// Start a no-op on the blocking pool shared by Windows child pipes. Bound
/// the wait by `BACKEND_STALL_EVIDENCE` and let a host response race the probe.
pub(super) fn start_probe() -> (Instant, Timeout<JoinHandle<()>>) {
    let started = Instant::now();
    let probe = tokio::time::timeout(BACKEND_STALL_EVIDENCE, tokio::task::spawn_blocking(|| ()));
    (started, probe)
}

pub(super) fn probe_stall(waited: Duration) -> Duration {
    if waited > BACKEND_STALL_TICK {
        waited
    } else {
        Duration::ZERO
    }
}

pub(super) fn can_extend(stalled: Duration, extensions: u32) -> bool {
    stalled >= BACKEND_STALL_EVIDENCE && extensions < MAX_BACKEND_STALL_EXTENSIONS
}
