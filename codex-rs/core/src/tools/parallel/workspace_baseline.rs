//! Owns the workspace baseline of a dispatch: its capture, and the signal a handler waits for.

use codex_protocol::protocol::ToolLifecycleBoundary;
use tokio_util::sync::CancellationToken;

use crate::tools::parallel::dispatch_task::DispatchTask;

tokio::task_local! {
    pub(super) static WORKSPACE_BASELINE_READY: CancellationToken;
}

pub(crate) async fn wait_for_workspace_baseline() {
    if let Ok(ready) = WORKSPACE_BASELINE_READY.try_with(Clone::clone) {
        ready.cancelled().await;
    }
}

impl DispatchTask {
    /// Returns whether a baseline was admitted.
    pub(super) async fn capture_workspace_baseline(
        &self,
        observes_workspace: bool,
        baseline_ready: &CancellationToken,
    ) -> bool {
        let Self { timing, model_issued, workspace_evidence_baseline_slot, .. } = self;
        let evidence_tracker = &self.runtime.tracker;
        let capture_workspace_baseline = observes_workspace
            && (!model_issued || workspace_evidence_baseline_slot.is_some());
        if capture_workspace_baseline {
            // Read the revision only after admission, never while queued.
            let immediate = evidence_tracker.try_lock();
            let waits = immediate.is_err();
            timing.record_boundary_with_live_gate(ToolLifecycleBoundary::EvidenceTrackerWaitStart, waits);
            let admitted_mutation_revision =
                if let Ok(guard) = immediate {
                    guard.current_mutation_revision()
                } else {
                    crate::tools::tool_dispatch_trace::observe_resource_wait(
                        "resource:evidence_tracker", evidence_tracker.lock(),
                    ).await.current_mutation_revision()
                };
            timing.record_boundary_with_live_gate(ToolLifecycleBoundary::EvidenceTrackerWaitEnd, waits);
            if let Some(slot) = workspace_evidence_baseline_slot.as_ref() {
                *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(admitted_mutation_revision);
            }
        }
        baseline_ready.cancel();
        capture_workspace_baseline
    }
}
