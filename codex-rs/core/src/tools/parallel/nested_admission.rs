//! Nested calls keep the cell's authoring context and register acceptance
//! before first poll. Dispatch owns the admitted revision and terminal result.

use std::sync::Arc;
use std::sync::Mutex;

use codex_protocol::protocol::TurnTimingToolCallSource;
use tokio::time::Instant as TokioInstant;
use tokio_util::sync::CancellationToken;

use crate::FunctionCallError;
use crate::agent::task_capabilities::TypedToolClass;
use crate::tools::context::ToolDispatchState;
use crate::tools::registry::AnyToolResult;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolCallSource;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;

use super::ToolCallRuntime;
use super::ToolCallWorkspaceEvidenceContext;
use super::WorkspaceEvidenceBaselineSlot;
use super::timing::ToolCallTimingGuard;
use super::timing::tool_dispatch_outcome_label;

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

    pub(crate) fn command_semantic_name(
        &self,
        tool_name: &codex_tools::ToolName,
    ) -> Option<codex_tools::ToolName> {
        let router = self.step_context.tool_router()?;
        let semantic = router.semantic_tool_name(tool_name);
        (router.semantic_capabilities(tool_name).native_command
            || semantic == codex_tools::ToolName::plain("write_stdin"))
        .then_some(semantic)
    }

    pub(in crate::tools) fn is_native_file_read(&self, name: &codex_tools::ToolName) -> bool {
        name.namespace.is_none()
            && matches!(name.name.as_str(), "read_file" | "read_tool_output")
            && self.step_context.tool_router().is_some_and(|router| {
                router.classify_tool_name(&self.step_context.turn, name) == TypedToolClass::ReadSearch
            })
    }

    pub(crate) fn resolve_tool_call(&self, call: ToolCall) -> Result<ToolCall, FunctionCallError> {
        match self.step_context.tool_router() {
            Some(router) => router.resolve_tool_call(call).map(|resolved| resolved.into_parts().0),
            None => Ok(call),
        }
    }

    pub(crate) fn handle_tool_call_with_admitted_revision(
        self,
        call: ToolCall,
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
            let resolved = self.step_context.tool_router().ok_or_else(|| {
                FunctionCallError::Fatal("step tool router was not finalized before tool execution".into())
            }).and_then(|router| router.resolve_tool_call(call));
            let result = self
                .handle_tool_call_with_source_and_timing(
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
            timing.record_outcome(tool_dispatch_outcome_label(&result));
            // Own the returned-result boundary here. Inner dispatch marks the
            // ordinary handler path, but cancellation and future early-return
            // paths must record collection before this lifecycle guard drops.
            timing.mark_output_collected();
            result
        }
    }
}
