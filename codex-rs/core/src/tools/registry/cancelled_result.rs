//! Owns the registry side of a result synthesized by the cancellation path.

use std::time::Instant;

use codex_tools::ToolOutputOutcome;
use serde_json::Value;

use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::handlers::ParsedFunctionArguments;
use crate::tools::registry::output_projection::prepare_model_projection;
use crate::tools::registry::output_projection::project_model_output;
use crate::tools::registry::projection_is_provider_visible;
use crate::tools::registry::record_lifecycle_phase;
use crate::tools::registry::result::AnyToolResult;

const SEE_RESULT_TEXT: &str = "result text: outcome.result for this call_id";
const SEE_RESULT_TEXT_WITH_HISTORY: &str =
    "result text: outcome.result for this call_id plus operation_history here";

impl AnyToolResult {
    pub(crate) fn cancellation_result(&self, inline: &mut Value) -> Value {
        let result = self.result.code_mode_result(&self.payload);
        let children = inline.get_mut("cancelled_nested_calls").map(Value::take);
        match children {
            Some(mut children) => {
                // The cell text can already hold a nested result whole. Keep
                // every row and disposition, but not a second exact copy.
                if let Some(text) = result.as_str()
                    && let Some(calls) = children.get_mut("calls").and_then(Value::as_array_mut)
                {
                    for call in calls {
                        let command = call["tool_name"].as_str().is_some_and(codex_code_mode::is_command_name)
                            && call["call_id"].is_string()
                            && call["call_id"] == call["outcome"]["result"]["operation_history"]["instance"]["call_id"];
                        let Some(settled) = call.pointer_mut("/outcome/result") else { continue };
                        let exact = settled.to_string();
                        if exact.len() < 512 {
                            continue;
                        }
                        if text.contains(&exact) {
                            *settled = serde_json::json!({
                                "see": SEE_RESULT_TEXT
                            });
                        } else if command {
                            // Match only the directory's known first-attempt projection.
                            // Retain the exact field needed to restore the native result.
                            let mut projected = settled.clone();
                            if projected.as_object_mut().is_some_and(codex_code_mode::omit_first_attempt_history)
                                && text.contains(&projected.to_string())
                            {
                                *settled = serde_json::json!({
                                    "see": SEE_RESULT_TEXT_WITH_HISTORY,
                                    "operation_history": settled["operation_history"],
                                });
                            }
                        }
                    }
                }
                let mut value = serde_json::json!({"result":result,"cancelled_nested_calls":children});
                if let Some(recovery) = inline.get("cell_failure_recovery")
                    && recovery.get("inspect").is_some()
                    && !result.as_str().is_some_and(|text| text.contains(&recovery.to_string()))
                {
                    // A clipped diagnostic cannot be the sole inspection route.
                    value["cell_failure_recovery"] = recovery.clone();
                }
                value
            }
            None => result,
        }
    }
}

/// Materialize the model-visible representation for a terminal result owned by
/// the cancellation path. That path deliberately bypasses post-tool hooks and
/// the ordinary registry finish notification, but it still owes the same
/// projection attribution as every other accepted tool call.
pub(crate) async fn record_synthetic_terminal_attempt(
    invocation: &ToolInvocation,
    result: &mut AnyToolResult,
    dispatch_state: &ToolDispatchState,
) {
    use codex_protocol::tool_failure::ToolFailureCode;

    let Some(mut failure) = result.result.tool_failure().filter(|failure|
        matches!(failure.code, ToolFailureCode::Cancelled | ToolFailureCode::TimedOut))
    else {
        return;
    };
    let cause = invocation.source.cancellation_cause();
    if let Some(started) = dispatch_state.cancelled_nested_attempt(cause.clone()) {
        if let Some(history) = dispatch_state.settled_history(&result.call_id) {
            // The existing registry path already recorded a known settlement.
            result.operation_history = Some(history.clone());
        } else {
            let mut attempt = started.clone();
            // Carry the real cleanup facts and handles without implying that
            // reaching the handler boundary established any external effects.
            let outcome = if cause == Some(codex_code_mode::CancellationCause::NestedDeadline) {
                failure.code = ToolFailureCode::TimedOut;
                ToolOutputOutcome::TimedOut
            } else {
                result.outcome_for_logging()
            };
            attempt.settle_outcome(outcome, Some(failure));
            result.operation_history = Some(invocation.session.record_operation_attempt(attempt).await);
        }
    } else {
        let mut attempt = crate::tools::operation_history::capture(invocation, None, None).await;
        // Cancellation may have interrupted a rewriting hook. Preserve the
        // requested parameters, but never certify them as the executed input.
        attempt.mark_requested_input();
        crate::tools::operation_history::settle_output(&mut attempt, result);
        result.operation_history = Some(invocation.session.record_operation_attempt(attempt).await);
    }
}

pub(crate) async fn install_synthetic_terminal_projection(
    invocation: &ToolInvocation,
    result: &mut AnyToolResult,
) {
    let parsed_function_arguments = ParsedFunctionArguments::from_payload(&invocation.payload);
    let provider_visible = projection_is_provider_visible(&invocation.source);
    let phase_started = Instant::now();
    let model_projection = match prepare_model_projection(
        invocation,
        result,
        parsed_function_arguments.as_ref(),
        /*force_inline_carrier*/ false,
        /*track_for_admission*/ false,
    )
    .await
    {
        Some(input) => project_model_output(input).await,
        None => None,
    };
    record_lifecycle_phase(invocation, crate::tools::registry::LifecyclePhase::Projection, phase_started);
    if let Some(projection) = &model_projection {
        projection.record_facts(invocation, provider_visible).await;
    }
    result.install_model_projection(model_projection);
}
