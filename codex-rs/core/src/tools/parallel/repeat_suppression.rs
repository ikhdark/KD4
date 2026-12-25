//! Owns the answer given instead of repeating a call already proved redundant.

use codex_protocol::models::ResponseInputItem;
use codex_tools::ToolOutputOutcome;

use crate::session::turn_execution::AuthoritativeWaitDisposition;
use crate::session::turn_execution::SamplingToolCallRegistration;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::parallel::completion::ToolCallCompletion;
use crate::tools::registry::AnyToolResult;
use crate::tools::router::ToolCall;

fn reused_failure_diagnosis(
    tool_name: &codex_tools::ToolName,
    failure_fingerprint: &str,
) -> String {
    serde_json::json!({
        "kind": "reused_failure_diagnosis",
        "tool_name": tool_name.to_string(),
        "failure_fingerprint": failure_fingerprint,
        "executed": false,
        "outcome": ToolOutputOutcome::Skipped,
        "retry_condition": "changed_action_or_relevant_state",
        "required_action": "change_route_or_state",
        "reason": "Execution was suppressed because this action previously produced the same failure fingerprint against the observed unchanged state. This is reused failure evidence, not a new execution or a determination that the underlying failure is permanent.",
        "next_action": "Do not repeat this call with unchanged arguments; change the action or relevant state before the next call.",
    })
    .to_string()
}

impl ToolCallRuntime {
    /// `None` when the call must be dispatched.
    pub(in crate::tools::parallel) async fn answer_redundant_call(
        &self,
        call: &ToolCall,
        timing: &crate::tools::parallel::ToolDispatchTiming,
        registration: &SamplingToolCallRegistration,
    ) -> Option<ToolCallCompletion> {
        let signal_collector = &self.sampling_request_signals;
        if let Some(guard) = registration.suppressed_failure.as_ref()
        {
            let message = reused_failure_diagnosis(&call.tool_name, &guard.failure_fingerprint);
            let response = self.suppressed_function_response(call.clone(), timing, message, None);
            if let Some(signal_collector) = signal_collector.as_ref() {
                signal_collector.record_suppressed_failure(
                    registration.ordinal,
                    &guard.failure_fingerprint,
                );
            }
            return Some(ToolCallCompletion::nonterminal(response));
        }

        if let Some(guard) = registration.blocked_wait_guard.as_ref()
            && let Some(snapshot) = crate::tools::handlers::multi_agents_v2::wait::inspect_authoritative_wait_snapshot(
                    self.session.as_ref(),
                    self.step_context.turn.as_ref(),
                    &guard.assignment_ids,
                )
                .await
        {
            if snapshot.owner == guard.owner
                && snapshot.state_revision == guard.state_revision
            {
                let response = self.suppressed_function_response(
                    call.clone(),
                    timing,
                    serde_json::json!({
                        "kind": "authoritative_wait_suppression",
                        "disposition": AuthoritativeWaitDisposition::Blocked.as_str(),
                        "owner": guard.owner,
                        "state_revision": guard.state_revision,
                        "reason": "the exact authoritative wait remains blocked at the same owner revision; act on the blocker or report it",
                    })
                    .to_string(),
                    Some(false),
                );
                if let Some(signal_collector) = signal_collector.as_ref() {
                    signal_collector
                        .record_suppressed_result(registration.ordinal, &response);
                }
                // The owner revision proves this retry is redundant;
                // it cannot terminate the caller or its other work.
                return Some(ToolCallCompletion::nonterminal(response));
            }
            if let Some(signal_collector) = signal_collector.as_ref() {
                signal_collector
                    .clear_blocked_wait_guard(&guard.owner, &guard.state_revision);
            }
        }
        None
    }

    fn suppressed_function_response(
        &self,
        call: ToolCall,
        timing: &crate::tools::parallel::ToolDispatchTiming,
        message: String,
        success: Option<bool>,
    ) -> ResponseInputItem {
        let output = crate::tools::context::FunctionToolOutput::from_text(message, success);
        let result = AnyToolResult::new(call.call_id.clone(), call.payload, Box::new(output));
        let response = result.response();
        self.measure_undispatched_result(&call.call_id, timing, &Ok(result));
        timing.record_outcome(codex_turn_timing::ToolDispatchOutcome::Skipped.as_str());
        timing.mark_output_collected();
        response
    }
}
