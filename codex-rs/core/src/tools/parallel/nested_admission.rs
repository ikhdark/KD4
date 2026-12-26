//! Nested calls keep the cell's authoring context and register acceptance
//! before first poll. Dispatch owns the admitted revision and terminal result.

use std::sync::Arc;
use std::sync::Mutex;

use codex_protocol::protocol::TurnTimingToolCallSource;
use tokio::time::Instant as TokioInstant;
use tokio_util::sync::CancellationToken;

use crate::FunctionCallError;
use crate::tools::context::ToolDispatchState;
use crate::tools::registry::AnyToolResult;
use crate::tools::router::ResolvedToolCall;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolCallSource;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;

use super::ToolCallRuntime;
use super::ToolCallWorkspaceEvidenceContext;
use super::WorkspaceEvidenceBaselineSlot;
use super::timing::ToolCallTimingGuard;
use super::timing::tool_dispatch_outcome;

impl ToolCallRuntime {
    pub(crate) fn with_code_mode_user_intent(mut self, cell_id: &str, epoch: u64) -> Self {
        self.code_mode_user_intent = Some((cell_id.to_string(), epoch));
        self
    }

    /// A cell that outlives its authoring step keeps this step's plan
    /// observation but not its identity, so it cannot inherit the allowance
    /// this step earns from its own status updates.
    pub(crate) fn with_code_mode_plan_sampling(
        mut self,
        authoring: Option<&crate::plan_store::PlanSamplingRevision>,
    ) -> Self {
        if let Some(current) = self.step_context.plan_sampling_revision.as_ref()
            && !authoring.is_some_and(|authoring| authoring.same_step(current))
        {
            let detached = current.without_step();
            Arc::make_mut(&mut self.step_context).plan_sampling_revision = Some(detached);
        }
        self
    }

    /// A replacement worker cannot upgrade the cell's authoring coverage.
    pub(crate) fn with_code_mode_nested_guidance(
        mut self,
        authoring: crate::agents_md::NestedObservation,
    ) -> Self {
        if !self.step_context.nested_agents_md.shares_coverage(&authoring) {
            Arc::make_mut(&mut self.step_context).nested_agents_md = authoring;
        }
        self
    }

    pub(in crate::tools) fn native_name(&self, name: &codex_tools::ToolName) -> Option<&str> {
        self.step_context.tool_router()?.native_name(name)
    }

    pub(crate) fn resolve_tool_call(&self, call: ToolCall) -> Result<ResolvedToolCall, FunctionCallError> {
        self.step_context.tool_router().ok_or_else(|| {
            FunctionCallError::Fatal(super::ROUTER_NOT_FINALIZED.into())
        })?.resolve_tool_call(call)
    }

    pub(crate) fn handle_tool_call_with_admitted_revision(
        self,
        call: ToolCall,
        resolved: Result<ResolvedToolCall, FunctionCallError>,
        source: ToolCallSource,
        cancellation_token: CancellationToken,
        admitted_revision: Option<Arc<Mutex<Option<u64>>>>,
        workspace_evidence_baseline_slot: Option<WorkspaceEvidenceBaselineSlot>,
        dispatch_state: Arc<ToolDispatchState>,
    ) -> impl std::future::Future<Output = Result<AnyToolResult, FunctionCallError>> {
        let timing = Arc::new(ToolDispatchTiming::new_with_turn_clock(
            Arc::clone(&self.step_context.turn.turn_timing_state),
            TokioInstant::now(),
            /*eager*/ false,
        ));
        let accepted = if let ToolCallSource::CodeMode { parent_call_id, .. } = &source {
            self.step_context.turn.tool_call_acceptance.try_accept(|| {
                self.step_context
                    .turn
                    .turn_timing_state
                    .try_record_accepted_tool_call(
                        &call.call_id,
                        timing.execution_id(),
                        TurnTimingToolCallSource::CodeMode,
                        parent_call_id.as_deref(),
                        call.tool_name.name.as_str(),
                    )
            })
        } else {
            self.step_context.turn.tool_call_acceptance.try_accept(|| {
                self.step_context
                    .turn
                    .turn_timing_state
                    .try_record_accepted_tool_call(
                        &call.call_id,
                        timing.execution_id(),
                        TurnTimingToolCallSource::Direct,
                        None,
                        call.tool_name.name.as_str(),
                    )
            })
        };
        async move {
            if !accepted {
                return Err(FunctionCallError::Fatal(format!(
                    "refusing nested tool call `{}` after terminal acceptance was sealed or tool-call capacity was exhausted",
                    call.call_id
                )));
            }
            let tool_call_timing_guard = ToolCallTimingGuard::capture_for_turn(
                Arc::clone(&timing),
                Arc::clone(&self.step_context.turn.turn_timing_state),
                &self.session.thread_id,
                &self.step_context.turn.sub_id,
                &call,
                &source,
            );
            timing.mark_first_poll();
            let _tool_call_timing_guard = tool_call_timing_guard;
            let result = self
                .handle_tool_call_with_source_and_timing(
                    &call.call_id,
                    resolved,
                    source,
                    cancellation_token,
                    Arc::clone(&timing),
                    ToolCallWorkspaceEvidenceContext {
                        admitted_revision,
                        baseline_slot: workspace_evidence_baseline_slot,
                        dispatch_state: Some(dispatch_state),
                        ..Default::default()
                    },
                )
                .await;
            timing.record_outcome(tool_dispatch_outcome(&result).as_str());
            // Own the returned-result boundary here. Inner dispatch marks the
            // ordinary handler path, but cancellation and future early-return
            // paths must record collection before this lifecycle guard drops.
            timing.mark_output_collected();
            result
        }
    }
}
