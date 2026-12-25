//! Owns the order of one spawned dispatch, from its reservation to its settled result.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

use codex_tools::ToolName;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::FunctionCallError;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolDispatchState;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::parallel::handler_admission::HandlerAdmission;
use crate::tools::parallel::timing::LifecycleCounter;
use crate::tools::parallel::timing::LifecycleCounterGuard;
use crate::tools::parallel::timing::ModelToolGateTimingGuard;
use crate::tools::parallel::workspace_baseline::WORKSPACE_BASELINE_READY;
use crate::tools::parallel::workspace_classification::WorkspaceAdmission;
use crate::tools::parallel::workspace_evidence::DirectWorkspaceClassifications;
use crate::tools::parallel::workspace_evidence::WorkspaceEvidenceBaselineSlot;
use crate::tools::parallel::workspace_gate::WorkspaceGateGuard;
use crate::tools::parallel::workspace_hooks::HOOK_WORKSPACE_LEASE;
use crate::tools::registry::AnyToolResult;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolRouter;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;
use crate::tools::tool_dispatch_trace::scope_tool_dispatch_timing;

/// What every step of one spawned dispatch shares.
pub(super) struct DispatchTask {
    pub(super) runtime: ToolCallRuntime,
    pub(super) router: Arc<ToolRouter>,
    pub(super) source: ToolCallSource,
    pub(super) timing: Arc<ToolDispatchTiming>,
    pub(super) dispatch_state: Arc<ToolDispatchState>,
    pub(super) dispatch_span: tracing::Span,
    /// Fires with the caller. Only the steps before the handler observe it.
    pub(super) admission_cancellation_token: CancellationToken,
    /// Fires after the abort owns the terminal outcome. The handler observes it.
    pub(super) invocation_cancellation_token: CancellationToken,
    pub(super) model_issued: bool,
    pub(super) direct_workspace_classifications: Option<DirectWorkspaceClassifications>,
    pub(super) workspace_evidence_baseline_slot: Option<WorkspaceEvidenceBaselineSlot>,
    pub(super) admitted_revision: Option<Arc<Mutex<Option<u64>>>>,
}

/// The accepted call, with what was fixed about it before the task started.
/// Each gate slot leaves the dispatch at the step that fills it: a lingering
/// reference would keep the lease after its other owner released it.
pub(super) struct AcceptedDispatch {
    pub(super) call: ToolCall,
    pub(super) deferred_name: Option<ToolName>,
    pub(super) workspace_admission_hint: Option<WorkspaceAdmission>,
    pub(super) native_additions: Option<Vec<PathBuf>>,
    pub(super) supports_parallel: bool,
    pub(super) workspace_capable: bool,
    pub(super) deadline_gate: Option<Arc<OnceLock<Arc<WorkspaceGateGuard>>>>,
    pub(super) history_gate_slot: Option<Arc<Mutex<Option<WorkspaceGateGuard>>>>,
}

impl DispatchTask {
    pub(super) async fn run(
        self,
        accepted: AcceptedDispatch,
    ) -> Result<AnyToolResult, FunctionCallError> {
        let Self { runtime: ToolCallRuntime { session, step_context, tracker, .. }, router, timing, .. } = &self;
        let turn = &step_context.turn;
        let dispatch_tool_name = accepted.call.tool_name.name.clone();
        // Reserve before hooks or any workspace gate; cancellation drops the permit.
        drop(session.services.elicitations.reserve_dispatch().await);
        let mut input = self
            .settle_dispatch_input(
                accepted.call,
                accepted.workspace_admission_hint,
                accepted.native_additions,
            )
            .await?;
        let projection_source_dependencies = input.workspace_admission_classification
            .observes_workspace
            .then(|| input.workspace_admission_classification.source_dependencies.clone());
        let claim = self
            .claim_workspace_lease(
                &mut input,
                accepted.supports_parallel,
                accepted.workspace_capable,
            )
            .await;
        let passive_poll = claim.passive_poll;
        self.publish_read_only_command(claim.command_access, &input.evidence_call.call_id).await;
        let mut gate_guard = match self
            .admit_to_handler(
                claim.admission,
                claim.hook_lease.as_ref(),
                claim.bypass_outer_gate,
                &mut input,
                accepted.deadline_gate,
            )
            .await?
        {
            HandlerAdmission::Admitted(gate_guard) => gate_guard,
            HandlerAdmission::LeaseTimedOut(result) => return Ok(*result),
            HandlerAdmission::CancellationOwns => return std::future::pending().await,
        };
        // Gate admission is distinct from authorization and actual
        // handler entry; keep each boundary independently observable.
        timing.mark_parallel_gate_admitted();
        turn.turn_timing_state
            .record_tool_gate_admitted(dispatch_tool_name.as_str());
        crate::session::turn::reconcile_turn_progress_event(
            &turn.turn_timing_state,
            1,
            "tool request admitted",
        );
        let _model_tool_gate_timing_guard =
            ModelToolGateTimingGuard::admitted(&turn.turn_timing_state, self.model_issued);
        let _active_tool_guard = LifecycleCounterGuard::increment(
            &turn.turn_timing_state,
            LifecycleCounter::ActiveTool,
        );

        let baseline_ready = CancellationToken::new();
        let overlap_baseline = router.prepares_during_workspace_baseline(&input.evidence_call);
        let baseline_capture = self.capture_workspace_baseline(
            input.workspace_admission_classification.observes_workspace,
            &baseline_ready,
        );

        // Keep the handler future out of every task-local/join wrapper's
        // inline state; large handler variants otherwise exhaust a worker stack.
        let Some(pending_dispatch) = input.pending_dispatch.take() else {
            unreachable!("dispatch reservation missing");
        };
        let dispatch = Box::pin(crate::elicitation::scope_pending_dispatch(
            pending_dispatch,
            router.dispatch_tool_call_with_terminal_outcome(
                Arc::clone(session),
                Arc::clone(step_context),
                self.invocation_cancellation_token.clone(),
                Arc::clone(tracker),
                input.evidence_call.clone(),
                input.hook_notice.take(),
                accepted.deferred_name,
                self.source.clone(),
                Arc::clone(&self.dispatch_state),
            ),
        ))
        .instrument(self.dispatch_span.clone());
        let dispatch = HOOK_WORKSPACE_LEASE.scope(claim.hook_lease, dispatch);
        let dispatch = WORKSPACE_BASELINE_READY.scope(
            baseline_ready.clone(),
            scope_tool_dispatch_timing(
                Arc::clone(timing),
                crate::tools::registry::with_precomputed_projection_source_dependencies(
                    projection_source_dependencies,
                    dispatch,
                ),
            ),
        );
        // Both futures stay owned by the supervised dispatch. The
        // repository lease still precedes capture, and opted-in handlers
        // wait at their read/effect boundary, not before pure preparation.
        let (prefetched_workspace_evidence, mut result) =
            if overlap_baseline && !passive_poll {
                tokio::join!(baseline_capture, dispatch)
            } else {
                let baseline = baseline_capture.await;
                if passive_poll {
                    // Retain admission ordering, not a claim that later process
                    // output observes this epoch. Its evidence stays unverified.
                    drop(gate_guard.take());
                }
                (baseline, dispatch.await)
            };
        let evidence_revision_before =
            prefetched_workspace_evidence.map(|(baseline, _)| baseline);
        timing.mark_output_collected();
        if self.dispatch_state.is_aborted() {
            return result;
        }
        let successful = result.as_ref().is_ok_and(|result| {
            result.outcome_for_logging() == codex_tools::ToolOutputOutcome::Success
        });
        turn.turn_timing_state
            .record_tool_completion(dispatch_tool_name.as_str(), successful);
        self.settle_workspace_evidence(
            &input,
            &mut result,
            evidence_revision_before,
            passive_poll,
            &mut gate_guard,
            accepted.history_gate_slot,
        )
        .await?;
        result
    }
}
