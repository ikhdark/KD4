//! Owns the answer given instead of repeating a call already proved redundant.

use codex_protocol::models::ResponseInputItem;
use codex_tools::ToolOutputOutcome;

use crate::session::turn_execution::AuthoritativeWaitDisposition;
use crate::session::turn_execution::SamplingToolCallRegistration;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::parallel::completion::ToolCallCompletion;
use crate::tools::registry::AnyToolResult;
use crate::tools::router::ToolCall;

const WAIT_STILL_BLOCKED: &str =
    "the exact authoritative wait remains blocked at the same owner revision; act on the blocker or report it";

const NOT_REPEATED: &str = "Not executed: this exact call failed before and nothing changed since. Correct the arguments that the earlier error names, or do what it asks for, and call again.";

fn reused_failure_diagnosis(
    tool_name: &codex_tools::ToolName,
    failure_fingerprint: &str,
    earlier_failure: Option<&serde_json::Value>,
) -> String {
    serde_json::json!({
        "kind": "reused_failure_diagnosis",
        "tool_name": tool_name.to_string(),
        "failure_fingerprint": failure_fingerprint,
        "executed": false,
        "outcome": ToolOutputOutcome::Skipped,
        "retry_condition": "changed_action_or_relevant_state",
        "reason": NOT_REPEATED,
        "earlier_failure": earlier_failure,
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
            let message = reused_failure_diagnosis(
                &call.tool_name, &guard.failure_fingerprint, guard.earlier_failure.as_ref(),
            );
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
                        "reason": WAIT_STILL_BLOCKED,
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
