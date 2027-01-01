//! Runs the spawn hooks for each worker of a batch, as for a call that starts only that one.

use std::sync::Arc;

use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use serde::Serialize;
use serde_json::Value;

use crate::FunctionCallError;
use crate::hook_runtime::PreToolUseHookResult;
use crate::hook_runtime::record_additional_contexts;
use crate::hook_runtime::run_post_tool_use_hooks;
use crate::hook_runtime::run_pre_tool_use_hooks;
use crate::tools::context::ToolInvocation;
use crate::tools::hook_names::HookToolName;
use crate::tools::parallel::run_workspace_hook;

use super::dispatch_id;

const REJECTED_WITHOUT_REASON: &str = "A PostToolUse hook rejected this spawn without giving a reason.";

/// The arguments for one worker, as the hooks leave them.
pub(super) async fn before(
    invocation: &ToolInvocation,
    index: usize,
    input: &Value,
) -> Result<Value, FunctionCallError> {
    let name = HookToolName::spawn_agent();
    if !invocation.session.hooks().has_pre_tool_use_handler_for(name.name(), name.matcher_aliases()) {
        return Ok(input.clone());
    }
    let (hooked, asked) = (invocation.clone(), input.clone());
    let result = run_workspace_hook(
        Arc::clone(&invocation.session),
        Arc::clone(&invocation.step_context.turn),
        Arc::clone(&invocation.tracker),
        invocation.cancellation_token.clone(),
        async move {
            run_pre_tool_use_hooks(
                &hooked.session, &hooked.step_context.turn, dispatch_id(&hooked.call_id, Some(index)),
                &name, &asked, None,
            ).await
        },
    ).await?;
    match result {
        PreToolUseHookResult::Continue { updated_input } => Ok(updated_input.unwrap_or_else(|| input.clone())),
        PreToolUseHookResult::Blocked(message) => Err(FunctionCallError::permission_denied_before_execution(
            message, "pre_tool_use_hook", "tool_call",
        )),
        PreToolUseHookResult::ContextRecordingFailed(message) => {
            Err(FunctionCallError::structured(ToolFailure::new(ToolFailureCode::UncertainEffects, message)))
        }
    }
}

/// What the hooks say about a worker that started or was queued. It cannot undo the spawn.
pub(super) async fn after(
    invocation: &ToolInvocation,
    index: usize,
    input: &Value,
    outcome: &impl Serialize,
) -> Option<String> {
    let name = HookToolName::spawn_agent();
    let plan = invocation.session.hooks().plan_post_tool_use(name.name(), name.matcher_aliases());
    if plan.is_empty() {
        return None;
    }
    let (hooked, asked) = (invocation.clone(), input.clone());
    let response = serde_json::to_value(outcome).unwrap_or_default();
    let result = run_workspace_hook(
        Arc::clone(&invocation.session),
        Arc::clone(&invocation.step_context.turn),
        Arc::clone(&invocation.tracker),
        invocation.cancellation_token.clone(),
        async move {
            run_post_tool_use_hooks(
                &hooked.session, &hooked.step_context.turn, plan, dispatch_id(&hooked.call_id, Some(index)),
                name, asked, response, None,
            ).await
        },
    ).await;
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error) => return Some(format!("PostToolUse could not finish: {error}")),
    };
    if outcome.should_block {
        return Some(outcome.feedback_message.unwrap_or_else(|| REJECTED_WITHOUT_REASON.to_string()));
    }
    if let Err(error) = record_additional_contexts(
        &invocation.session, &invocation.step_context.turn, outcome.additional_contexts,
    ).await {
        return Some(format!("Could not record hook context: {error}"));
    }
    outcome.feedback_message
}
