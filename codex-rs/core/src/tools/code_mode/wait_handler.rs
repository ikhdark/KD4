//! The wait tool.

use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::hook_names::HookToolName;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::PreToolUsePayload;
use crate::tools::registry::ToolExecutor;
use codex_tools::ToolName;
use codex_tools::ToolSpec;

use super::ExecContext;
use super::WAIT_TOOL_NAME;
use crate::tools::code_mode::cell_lease::CellDispatchLease;
use super::runtime_response::emit_failed_code_mode_cell_item;
use super::runtime_response::handle_runtime_response;
use super::wait_spec::create_wait_tool;
use crate::tools::code_mode::decision_wait::hold_until_state_change;
use crate::tools::code_mode::cell_termination::observe_cell_termination;
use crate::tools::code_mode::wait_evidence::terminal_wait_owner_signal;

// Child modules log under this module's path, so existing log filters keep matching.
pub(super) const LOG_TARGET: &str = module_path!();

/// Default for bounded polls. Passive wait_for_output owns
/// continuation internally; cell waits wake on decisions, input, or the actor's idle bound.
pub(crate) const NESTED_DEFAULT_POLL: Duration = Duration::from_secs(285);

pub struct CodeModeWaitHandler;

#[derive(Debug, Deserialize)]
struct ExecWaitArgs {
    cell_id: String,
    #[serde(default)]
    max_tokens: Option<usize>,
    #[serde(default)]
    terminate: bool,
}

fn parse_arguments<T>(arguments: &str) -> Result<T, FunctionCallError>
where
    T: for<'de> Deserialize<'de>,
{
    serde_json::from_str(arguments).map_err(|err| {
        crate::tools::handlers::argument_refusal(crate::tools::handlers::unparsed_function_arguments(err), "wait_arguments")
    })
}

impl ToolExecutor<ToolInvocation> for CodeModeWaitHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(WAIT_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        create_wait_tool()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl CodeModeWaitHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            cancellation_token,
            call_id,
            tool_name,
            payload,
            ..
        } = invocation;
        let turn = Arc::clone(&step_context.turn);

        match payload {
            ToolPayload::Function { arguments }
                if tool_name.namespace.is_none() && tool_name.name.as_str() == WAIT_TOOL_NAME =>
            {
                let args: ExecWaitArgs = parse_arguments(&arguments)?;
                let context_token_limit = step_context.model_output_token_limit(
                    &session,
                    codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL,
                ).await;
                let exec = ExecContext { session, turn };
                let started_at = Instant::now();
                let cell_id = codex_code_mode::CellId::new(args.cell_id);
                // An explicit request re-budgets the cell; a plain wait keeps
                // the budget the cell was started with (e.g. a raised exec
                // pragma) instead of resetting it to the default.
                exec.session
                    .services
                    .code_mode_service
                    .record_output_budget(
                        &cell_id,
                        args.max_tokens.map(|tokens| tokens.min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL)),
                        args.max_tokens.is_some(),
                    );
                let effective_max_tokens = exec
                    .session
                    .services
                    .code_mode_service
                    .output_budget(cell_id.as_str());
                let observation = if args.terminate {
                    observe_cell_termination(&exec, &cell_id, None, Some(&cancellation_token)).await
                } else {
                    let (turn_state, activity_rx, _) = exec.subscribe_cell_activity().await;
                    // Buffered output is not a new model decision. The script
                    // owns its awaited continuation until explicit yield or
                    // completion; input and the idle bound remain steerable.
                    hold_until_state_change(
                        &exec,
                        &cell_id,
                        turn_state.as_deref(),
                        activity_rx,
                        &cancellation_token,
                        "wait cancelled",
                    )
                    .await
                };
                let dispatch_lease =
                    CellDispatchLease::new(Arc::clone(&exec.session), cell_id.clone());
                let (wait_response, observation_failed) = dispatch_lease.observe(observation);
                if observation_failed {
                    exec.report_observation_failure(&call_id, &wait_response);
                }
                let authoritative_wait_signal = (!observation_failed)
                    .then(|| terminal_wait_owner_signal(&wait_response, &cell_id)).flatten();
                let mut terminal_parent_call_id = None;
                if let codex_code_mode::WaitOutcome::LiveCell(response) = &wait_response
                    && !observation_failed
                    && response.is_terminal()
                {
                    // Only a live-cell wait can close a CodeCell. A missing
                    // cell is still an ordinary `wait` tool result, but there
                    // is no runtime object for the reducer to complete.
                    terminal_parent_call_id = exec
                        .session
                        .services
                        .code_mode_service
                        .cell_parent_call_id(response.cell_id());
                }
                // An already captured response does not need session-wide dialog
                // clearance. Pending approvals remain owned by their operations.
                if let codex_code_mode::WaitOutcome::LiveCell(response) = &wait_response {
                    let owner = exec
                        .session
                        .services
                        .code_mode_service
                        .cell_parent_call_id(&cell_id);
                    let parent_call_id = failed_cell_owner_call_id(
                        owner.as_deref().or(terminal_parent_call_id.as_deref()),
                        &call_id,
                    );
                    emit_failed_code_mode_cell_item(&exec, parent_call_id, response, observation_failed, started_at)
                        .await;
                }
                let response = wait_response.into();
                let retention_settled = exec
                    .session
                    .services
                    .code_mode_service
                    .observe_packet_retention(&cell_id, args.terminate || observation_failed, &cancellation_token)
                    .await;
                let (mut output, delivered_call_ids, delivery) =
                    handle_runtime_response(
                        &exec, response, observation_failed, effective_max_tokens, context_token_limit,
                        started_at, ("wait", args.max_tokens),
                    )
                        .await
                        .map_err(FunctionCallError::RespondToModel)?;
                if !retention_settled {
                    super::runtime_response::attach_pending_retention(&mut output, &cell_id, &call_id);
                }
                if let Some(signal) = authoritative_wait_signal {
                    output = super::response_projection::merge_code_mode_signal(output, signal);
                }
                super::delivery::attach_delivery(&exec, &call_id, &cell_id, &mut output, delivery).await;
                exec.turn
                    .turn_timing_state
                    .record_code_mode_projection_delivery(&call_id, &delivered_call_ids);
                Ok(boxed_tool_output(output))
            }
            _ => Err(FunctionCallError::RespondToModel(format!(
                "{WAIT_TOOL_NAME} expects JSON arguments"
            ))),
        }
    }
}

fn failed_cell_owner_call_id<'a>(
    original_exec_call_id: Option<&'a str>,
    wait_call_id: &'a str,
) -> &'a str {
    original_exec_call_id.unwrap_or(wait_call_id)
}

impl CoreToolRuntime for CodeModeWaitHandler {
    fn tool_execution_timing(&self) -> crate::tools::registry::ToolExecutionTiming {
        // Like exec, this wrapper includes idle cell orchestration. Only the
        // nested tools own tool-active intervals.
        crate::tools::registry::ToolExecutionTiming::NestedRuntime
    }

    fn delegates_workspace_admission(&self) -> bool {
        true
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        // Cancellation must keep polling the handler through bounded cell
        // termination so the V8/runtime owner cannot be orphaned.
        true
    }

    fn pre_tool_use_hook_name(
        &self,
        _tool_name: &codex_tools::ToolName,
        _payload: &crate::tools::context::ToolPayload,
    ) -> Option<HookToolName> {
        None
    }

    fn pre_tool_use_payload(&self, _invocation: &ToolInvocation) -> Option<PreToolUsePayload> {
        // Code-mode `wait` is runtime control for an existing code cell, not a
        // standalone user action. Tool calls made from code mode still flow
        // through normal dispatch, but hooks should not block or rewrite the
        // wait loop itself.
        None
    }

    fn post_tool_use_hook_name(&self, _invocation: &ToolInvocation) -> Option<HookToolName> {
        None
    }

    fn post_tool_use_payload(
        &self,
        _invocation: &ToolInvocation,
        _result: &dyn ToolOutput,
    ) -> Option<PostToolUsePayload> {
        // The wait result feeds code-mode control flow, so do not let
        // PostToolUse replace it with model-facing hook feedback.
        None
    }
}
