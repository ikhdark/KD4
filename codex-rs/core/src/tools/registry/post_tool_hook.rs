//! Owns running the PostToolUse hook of a completed call.

use std::sync::Arc;
use std::time::Instant;

use codex_hooks::PostToolUseOutcome;

use crate::FunctionCallError;
use crate::hook_runtime::run_post_tool_use_hooks;
use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::ParsedFunctionArguments;
use crate::tools::handlers::with_parsed_function_arguments;
use crate::tools::registry::output_projection::call_sources;
use crate::tools::registry::phase_timing::LifecyclePhase;
use crate::tools::registry::phase_timing::record_lifecycle_phase;
use crate::tools::registry::result::AnyToolResult;
use crate::tools::registry::runtime::CoreToolRuntime;

/// Returns the hook's verdict, if one ran, and whether it may have changed what the call had read.
pub(super) async fn run_post_tool_hook(
    tool: &dyn CoreToolRuntime,
    invocation: &ToolInvocation,
    parsed_function_arguments: &Option<ParsedFunctionArguments>,
    result: &mut Result<AnyToolResult, FunctionCallError>,
    dispatch_state: &ToolDispatchState,
) -> (Option<PostToolUseOutcome>, bool) {
    let success = match &*result {
        Ok(result) => result.success_for_logging(),
        Err(_) => false,
    };
    let post_tool_use_plan = success
        .then(|| tool.post_tool_use_hook_name(invocation))
        .flatten()
        .and_then(|tool_name| {
            let plan = invocation
                .session
                .hooks()
                .plan_post_tool_use(tool_name.name(), tool_name.matcher_aliases());
            (!plan.is_empty()).then_some((tool_name, plan))
        });
    let post_tool_use_payload = if let Some((tool_name, plan)) = post_tool_use_plan {
        dispatch_state.note_post_tool_hook();
        let payload =
            with_parsed_function_arguments(parsed_function_arguments.clone(), async {
                result.as_mut().ok().and_then(|result| {
                    CoreToolRuntime::post_tool_use_payload(
                        tool,
                        invocation,
                        result.result.as_ref(),
                    )
                })
            })
            .await;
        // The output owns the originating command cwd, so a result collected
        // after the turn cwd changed still reports where the command ran.
        // Synchronous tools without an output-owned cwd resolve it from this
        // same invocation, as PreToolUse did.
        let tool_cwd = result
            .as_ref()
            .ok()
            .and_then(|result| result.result.post_tool_use_cwd())
            .or_else(|| tool.pre_tool_use_cwd(invocation));
        payload.map(|payload| {
            debug_assert_eq!(payload.tool_name, tool_name);
            (plan, payload, tool_cwd)
        })
    } else {
        None
    };
    let (post_tool_use_outcome, post_tool_workspace_mutated) =
        if let Some((plan, post_tool_use_payload, tool_cwd)) = post_tool_use_payload {
            let phase_started = Instant::now();
            let hook_invocation = invocation.clone();
            let own_sources = call_sources(invocation, parsed_function_arguments.as_ref());
            let (outcome, workspace_mutated) = crate::tools::parallel::run_workspace_hook_with_receipt(
                Arc::clone(&invocation.session),
                Arc::clone(&invocation.step_context.turn),
                Arc::clone(&invocation.tracker),
                invocation.cancellation_token.clone(),
                own_sources,
                async move {
                    run_post_tool_use_hooks(
                        &hook_invocation.session,
                        &hook_invocation.step_context.turn,
                        plan,
                        post_tool_use_payload.tool_use_id,
                        post_tool_use_payload.tool_name,
                        post_tool_use_payload.tool_input,
                        post_tool_use_payload.tool_response,
                        tool_cwd,
                    )
                    .await
                },
            )
            .await
            .map(|(outcome, receipt)| (outcome, receipt.is_some_and(|receipt| receipt.own_sources_changed)))
            .unwrap_or_else(|error| (PostToolUseOutcome {
                hook_events: Vec::new(),
                should_block: true,
                stop_reason: None,
                additional_contexts: Vec::new(),
                feedback_message: Some(format!("PostToolUse could not finish: {error}")),
            }, true));
            record_lifecycle_phase(invocation, LifecyclePhase::PostHooks, phase_started);
            (Some(outcome), workspace_mutated)
        } else {
            (None, false)
        };
    (post_tool_use_outcome, post_tool_workspace_mutated)
}
