//! Capture and settlement adapters for the conversation-owned attempt journal.
use crate::FunctionCallError;
use crate::tools::context::{ToolCallSource, ToolInvocation};
use crate::tools::registry::AnyToolResult;
pub(crate) use codex_conversation::operation_history::{
    OperationAttempt, OperationAttemptAdvisory, annotate_failure, retry_advice_for_delivery,
};
use codex_conversation::operation_history::{OperationAttemptInput, digest};

pub(crate) async fn capture(
        invocation: &ToolInvocation,
        contract_revision: Option<&str>,
        provider_authority: Option<&str>,
) -> OperationAttempt {
        let turn = &invocation.step_context.turn;
        // Release the tracker before taking session/history/persistence locks.
        let mutation = invocation.tracker.lock().await.current_mutation_revision();
        let source = match &invocation.source {
            ToolCallSource::Direct => serde_json::json!({"kind": "direct"}),
            ToolCallSource::CodeMode {
                cell_id,
                parent_call_id,
                runtime_tool_call_id,
                ..
            } => serde_json::json!({"kind": "code_mode", "cell_id": cell_id,
                    "parent_call_id": parent_call_id, "runtime_tool_call_id": runtime_tool_call_id}),
        };
        let backend = serde_json::json!({
            "provider_authority": provider_authority,
            "configured_environments": invocation.step_context.environments.turn_environments
                .iter().map(|environment| serde_json::json!({
                    "id": environment.environment_id,
                    "remote": environment.environment.is_remote(),
                })).collect::<Vec<_>>(),
            // The requested route is in the exact input identity. This layer
            // cannot certify which physical server handled an external call.
            "physical_backend": "unknown",
        });
        let parameters =
            crate::tools::registry::canonical_tool_invocation_value(&invocation.payload, None);
        let input_revision = parameters.as_ref().map(|value| digest(value.clone()));
        OperationAttempt::new(OperationAttemptInput {
            thread_id: invocation.session.thread_id.to_string(),
            turn_id: turn.sub_id.clone(),
            call_id: invocation.call_id.clone(),
            source,
            strategy: invocation.tool_name.clone(),
            operation: digest(
                serde_json::json!({"tool": invocation.tool_name, "backend": backend}),
            ),
            input_revision,
            effective_input_known: true,
            parameters,
            backend,
            configuration_revision: digest(serde_json::json!({
                "contract": contract_revision, "cwd": path_json(turn.cwd().as_path()),
                "permissions": turn.permission_profile(),
                "approval": turn.approval_policy.get(),
                "windows_sandbox": turn.windows_sandbox_level,
            })),
            // Counters are turn-local. Including their scope prevents false
            // equivalence after resume/fork or the next turn resets them.
            observed_state_revision: digest(serde_json::json!({
                "thread": invocation.session.thread_id.to_string(), "turn": turn.sub_id,
                "input": invocation.step_context.user_intent_epoch, "mutation": mutation,
            })),
        })
    }

/// `json!` serializes a `Path` through serde and unwraps the result, so a
/// non-UTF-8 cwd would panic every tool call. A UTF-8 path keeps its exact
/// string form (existing configuration digests are unchanged); any other path
/// becomes a distinct escaped-debug identity.
fn path_json(path: &std::path::Path) -> serde_json::Value {
    match path.to_str() {
        Some(text) => serde_json::Value::String(text.to_owned()),
        None => serde_json::json!({ "non_utf8_path": format!("{path:?}") }),
    }
}

/// The native process collector validates the incarnation before returning
/// a terminal receipt. A waiter subscription, live poll, stdin write, or
/// retired handle on its own is not that proof.
pub(crate) fn record_process_collection(attempt: &mut OperationAttempt, output: &AnyToolResult) {
    let crate::tools::context::ToolPayload::Function { arguments } = &output.payload else {
        return;
    };
    let Ok(arguments) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return;
    };
    if !arguments["chars"].as_str().unwrap_or_default().is_empty()
        || ["terminate", "close_stdin", "status_only", "__codex_record_build_wait_timeout"]
            .iter().any(|key| arguments[*key].as_bool() == Some(true))
        || !arguments["event_filter"].is_null()
    {
        return;
    }
    let (Some(session_id), Some(incarnation)) = (
        arguments["session_id"].as_u64().and_then(|id| u32::try_from(id).ok()),
        arguments["incarnation"].as_str().and_then(|id| uuid::Uuid::parse_str(id).ok()),
    ) else {
        return;
    };
    if !matches!(output.outcome_for_logging(),
        codex_tools::ToolOutputOutcome::Success | codex_tools::ToolOutputOutcome::Failure)
    {
        return;
    }
    let receipt = output.result.code_mode_result_with_budget(&output.payload, 0);
    if receipt["process_exited"] == true && receipt["session_id"].is_null()
        && receipt["output_drained"] == true && receipt["error"].is_null()
        && receipt["tool_failure"].is_null()
        && let Some(exit_code) = receipt["exit_code"].as_i64().and_then(|code| i32::try_from(code).ok())
    {
        attempt.record_process_collection(digest(serde_json::json!({
            "session_id": session_id, "incarnation": incarnation, "chars": "",
        })), exit_code);
    }
}

pub(crate) fn settle(attempt: &mut OperationAttempt, result: &Result<AnyToolResult, FunctionCallError>) {
    match result {
        Ok(result) => settle_output(attempt, result),
        Err(error) => attempt.settle_outcome(codex_tools::ToolOutputOutcome::Failure, Some(error.failure())),
    }
}

pub(crate) fn settle_output(attempt: &mut OperationAttempt, result: &AnyToolResult) {
    attempt.settle_outcome(result.outcome_for_logging(), result.result.tool_failure());
}
