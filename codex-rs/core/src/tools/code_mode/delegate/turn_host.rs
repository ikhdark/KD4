//! Owns how a turn serves a cell's requests.

use codex_code_mode::CodeModeNestedToolCall;
use codex_code_mode::NestedCancellation;
use serde_json::Value as JsonValue;

use crate::agents_md::NestedObservation;
use crate::tools::code_mode::ExecContext;
use crate::tools::code_mode::call_nested_tool;
use crate::tools::parallel::ToolCallRuntime;

pub(super) struct CoreTurnHost {
    pub(super) exec: ExecContext,
    pub(super) tool_runtime: ToolCallRuntime,
}

impl CoreTurnHost {
    pub(super) async fn invoke_tool(
        &self,
        invocation: CodeModeNestedToolCall,
        cancellation: NestedCancellation,
        authoring_epoch: u64,
        authoring_plan: Option<crate::plan_store::PlanSamplingRevision>,
        nested_guidance: NestedObservation,
        release_on_handoff: &mut bool,
    ) -> Result<JsonValue, String> {
        let tool_runtime = self
            .tool_runtime
            .clone()
            .with_code_mode_user_intent(invocation.cell_id.as_str(), authoring_epoch)
            .with_code_mode_plan_sampling(authoring_plan.as_ref())
            .with_code_mode_nested_guidance(nested_guidance);
        let mut paused = self.exec.session.subscribe_elicitation_pause_state();
        let timeout_cancellation = cancellation.clone();
        let cell = invocation.cell_id.clone();
        let runtime_call = invocation.runtime_tool_call_id.clone();
        let call = call_nested_tool(self.exec.clone(), tool_runtime, invocation, cancellation);
        tokio::pin!(call);
        let result = loop {
            timeout_cancellation.set_timeout_paused(*paused.borrow_and_update());
            tokio::select! {
                biased;
                changed = paused.changed() => {
                    if changed.is_err() {
                        break call.await;
                    }
                }
                result = &mut call => break result,
            }
        };
        if timeout_cancellation.is_cancelled()
            && timeout_cancellation.cause().is_some_and(|cause| cause.is_user_interrupt())
        {
            // An interrupted adapter can finish solely to settle owned work.
            // Only the broker knows if that response was actually handed off.
            *release_on_handoff = true;
        } else {
            // Preserve the adapter endpoint for other settlements, including
            // runtime deadlines whose own response does not use this channel.
            self.exec.turn.turn_timing_state.record_nested_result_release(
                cell.as_str(),
                &runtime_call,
            );
        }
        result.map_err(|error| error.model_message())
    }
}
