//! Bounded observations of patch and writable handoff claims at the admission decision.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_protocol::protocol::ToolLifecycleTimerWait;
use codex_protocol::protocol::ToolLifecycleWakeReason;
use serde::Serialize;
use tokio::time::Instant;

use super::Claim;
use super::WorkspaceGateCall;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;
use crate::tools::tool_dispatch_trace::active_tool_dispatch_timing;

const BLOCKER_LIMIT: usize = 4;
const WAIT_THRESHOLD: Duration = Duration::from_millis(100);
const NO_CONFLICT: &str =
    " No conflicting claim was observed. The deadline also includes footprint revalidation.";
const OTHER_SESSION: &str =
    " A conflicting call that is not one of yours belongs to another session or agent using the same gate.";
const WAIT_FOR_HOLDER: &str =
    " Trying again waits for it again, so do not poll for it first. Do not restart it or bypass the workspace lock.";

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OperationPhase {
    Discovery,
    Scoped,
    Revalidation,
    Exclusive,
    ExclusiveFallback,
    PatchVerification,
    PatchExecution,
    HandoffCapture,
    HandoffSeal,
}

#[derive(Debug, Serialize)]
struct Owner {
    call_id: String,
    tool_name: String,
    execution_id: Option<String>,
    #[serde(skip)]
    timing: Option<Arc<ToolDispatchTiming>>,
}

impl Owner {
    fn observe(&self, kind: &'static str, data: impl FnOnce() -> serde_json::Value) {
        if let Some(timing) = &self.timing
            && let Some(turn) = timing.turn_timing_state()
            && turn.runtime_async_observations_enabled()
        {
            turn.observe_runtime_queued(kind, &timing.execution_id().0, data());
        }
    }
}

#[derive(Debug)]
pub(super) struct TrackedClaim {
    owner: Arc<Owner>,
    queued_at: Instant,
    admission: OperationPhase,
    pub(super) phase: OperationPhase,
}

impl TrackedClaim {
    pub(super) fn released(self, admitted_at: Instant, released_at: Instant) {
        self.owner.observe("patch_gate_release", || serde_json::json!({
            "owner": self.owner.as_ref(),
            "admission": self.admission,
            "phase": self.phase,
            "queued_ms": admitted_at.saturating_duration_since(self.queued_at).as_millis(),
            "held_ms": released_at.saturating_duration_since(admitted_at).as_millis(),
        }));
    }
}

#[derive(Serialize)]
struct Blocker {
    position: usize,
    owner: Arc<Owner>,
    admission: OperationPhase,
    phase: OperationPhase,
    admitted: bool,
    age_ms: u128,
}

#[derive(Serialize)]
struct Conflict {
    phase: OperationPhase,
    position: usize,
    at_ms: u128,
    count: usize,
    blockers: Vec<Blocker>,
}

/// The waiting future owns this snapshot, not its lease. It survives withdrawal,
/// a racing grant, or an earlier holder's release before the timeout is rendered.
pub(crate) struct OperationWait {
    owner: Arc<Owner>,
    pub(crate) phase: OperationPhase,
    started: Instant,
    timeout: Duration,
    conflict: Option<Conflict>,
    /// Shared with the caller, which cannot read this record while the wait borrows it.
    behind_patches: Arc<AtomicBool>,
    wake_reason: ToolLifecycleWakeReason,
}

impl OperationWait {
    pub(crate) fn begin(mut call: WorkspaceGateCall, timeout: Duration) -> Self {
        let timing = active_tool_dispatch_timing();
        // Keep the journal handoff bounded even with a provider-defined call ID.
        for value in [&mut call.call_id, &mut call.tool_name] {
            if value.len() > 512 {
                value.truncate(value.floor_char_boundary(512));
                value.push('…');
            }
        }
        Self {
            owner: Arc::new(Owner {
                call_id: call.call_id,
                tool_name: call.tool_name,
                execution_id: timing.as_ref().map(|t| t.execution_id().0.clone()),
                timing,
            }),
            phase: OperationPhase::Discovery,
            started: Instant::now(),
            timeout,
            conflict: None,
            behind_patches: Default::default(),
            wake_reason: ToolLifecycleWakeReason::Cancelled,
        }
    }

    pub(crate) fn admission(&mut self, scoped: bool, deadline: Instant) {
        self.record(ToolLifecycleWakeReason::Completed);
        self.phase = if scoped { OperationPhase::Scoped } else { OperationPhase::Exclusive };
        self.started = Instant::now();
        self.timeout = deadline.saturating_duration_since(self.started);
    }

    pub(super) fn claim(&self) -> TrackedClaim {
        TrackedClaim {
            owner: Arc::clone(&self.owner),
            queued_at: Instant::now(),
            admission: self.phase,
            phase: self.phase,
        }
    }

    pub(super) fn blocked<'a>(
        &mut self,
        index: usize,
        conflicts: impl Iterator<Item = (usize, &'a Claim)>,
    ) {
        let now = Instant::now();
        let mut blockers = Vec::new();
        let mut count = 0;
        let mut patches_only = true;
        for (other_index, other) in conflicts {
            count += 1;
            patches_only &= other.tracked.is_some();
            if blockers.len() < BLOCKER_LIMIT && let Some(track) = &other.tracked {
                let since = other.holder.as_ref().map_or(track.queued_at, |h| h.admitted_at);
                blockers.push(Blocker {
                    position: other_index + 1,
                    owner: Arc::clone(&track.owner),
                    admission: track.admission,
                    phase: track.phase,
                    admitted: other.admitted,
                    age_ms: now.saturating_duration_since(since).as_millis(),
                });
            }
        }
        self.behind_patches.store(patches_only, Ordering::Relaxed);
        self.conflict = Some(Conflict {
            phase: self.phase,
            position: index + 1,
            at_ms: now.saturating_duration_since(self.started).as_millis(),
            count,
            blockers,
        });
    }

    /// Whether only patches and handoffs are ahead. Each of them ends by itself, unlike a command.
    pub(crate) fn behind_patches(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.behind_patches)
    }

    pub(crate) fn timeout_detail(&self) -> String {
        let mut text = format!(" Expired in {:?} after {} ms at the gate.", self.phase, self.started.elapsed().as_millis());
        let Some(conflict) = &self.conflict else {
            text.push_str(NO_CONFLICT);
            return text;
        };
        text.push_str(&format!(
            " Last observed conflict ({:?}, position {}, +{} ms):",
            conflict.phase, conflict.position, conflict.at_ms,
        ));
        for blocker in &conflict.blockers {
            let role = if blocker.admitted { "holder" } else { "earlier waiter" };
            let mode = if matches!(blocker.admission, OperationPhase::Scoped) {
                "scoped"
            } else {
                "exclusive"
            };
            text.push_str(&format!(
                " {role} `{}` (call {}), {mode}, {:?}, position {}, age {} ms.",
                blocker.owner.tool_name, blocker.owner.call_id, blocker.phase, blocker.position, blocker.age_ms,
            ));
        }
        if conflict.count > conflict.blockers.len() {
            text.push_str(&format!(" {} more conflicts omitted.", conflict.count - conflict.blockers.len()));
        }
        text.push_str(OTHER_SESSION);
        text.push_str(WAIT_FOR_HOLDER);
        text
    }

    pub(crate) fn finish(mut self, reason: ToolLifecycleWakeReason) {
        self.wake_reason = reason;
    }

    fn record(&self, reason: ToolLifecycleWakeReason) {
        let elapsed = self.started.elapsed();
        let Some(timing) = &self.owner.timing else { return };
        let timeout_ms = u64::try_from(self.timeout.as_millis()).ok();
        if elapsed >= WAIT_THRESHOLD || reason != ToolLifecycleWakeReason::Completed {
            let kind = match self.phase {
                OperationPhase::Discovery => "patch_workspace_discovery",
                _ => "patch_gate",
            };
            timing.record_timer_wait(ToolLifecycleTimerWait {
                wait_kind: kind.into(),
                requested_timeout_ms: timeout_ms,
                effective_timeout_ms: timeout_ms,
                wake_reason: reason,
                ..Default::default()
            });
        } else if self.conflict.is_none() {
            return;
        }
        self.owner.observe("patch_gate_wait", || serde_json::json!({
            "owner": self.owner.as_ref(),
            "phase": self.phase,
            "elapsed_ms": elapsed.as_millis(),
            "timeout_ms": timeout_ms,
            "wake_reason": reason,
            "last_conflict": self.conflict,
        }));
    }
}

impl Drop for OperationWait {
    fn drop(&mut self) {
        self.record(self.wake_reason);
    }
}
