//! Owns the workspace baseline of a dispatch: its capture, and the signal a handler waits for.

use std::time::Instant;

use codex_protocol::protocol::ToolLifecycleBoundary;
use tokio_util::sync::CancellationToken;

use crate::tools::parallel::dispatch_task::DispatchTask;
use crate::tools::parallel::workspace_evidence::WorkspaceEvidenceBaseline;

tokio::task_local! {
    pub(super) static WORKSPACE_BASELINE_READY: CancellationToken;
}

pub(crate) async fn wait_for_workspace_baseline() {
    if let Ok(ready) = WORKSPACE_BASELINE_READY.try_with(Clone::clone) {
        ready.cancelled().await;
    }
}

impl DispatchTask {
    pub(super) async fn capture_workspace_baseline(
        &self,
        observes_workspace: bool,
        baseline_ready: &CancellationToken,
    ) -> Option<(WorkspaceEvidenceBaseline, u64)> {
        let Self { timing, model_issued, workspace_evidence_baseline_slot, admitted_revision, .. } = self;
        let evidence_tracker = &self.runtime.tracker;
        let capture_workspace_baseline = observes_workspace
            && (!model_issued || workspace_evidence_baseline_slot.is_some());
        let prefetched_workspace_evidence =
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
                if let Some(slot) = admitted_revision.as_ref() {
                    *slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(admitted_mutation_revision);
                }
                timing.record_boundary_with_live_gate(ToolLifecycleBoundary::EvidenceTrackerWaitEnd, waits);
                let evidence_capture_started = Instant::now();
                let baseline = WorkspaceEvidenceBaseline;
                let capture_duration = evidence_capture_started.elapsed();
                timing.record_workspace_evidence_before(capture_duration);
                timing.record_workspace_evidence_before_attribution(false, Vec::new());
                if let Some(slot) = workspace_evidence_baseline_slot.as_ref() {
                    // Nested dispatch still owns history evidence. Exporting
                    // replay proof must not consume its pre-read baseline.
                    let nested_baseline = (!model_issued)
                        .then(|| (baseline.clone(), admitted_mutation_revision));
                    *slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some((baseline, admitted_mutation_revision));
                    nested_baseline
                } else {
                    Some((baseline, admitted_mutation_revision))
                }
            } else {
                None
            };
        baseline_ready.cancel();
        prefetched_workspace_evidence
    }
}
