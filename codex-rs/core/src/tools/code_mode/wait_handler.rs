use futures::FutureExt;
use serde::Deserialize;
use sha2::Digest;
use sha2::Sha256;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tracing::warn;

use crate::FunctionCallError;
use crate::session::InputQueueActivity;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::hook_names::HookToolName;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::PreToolUsePayload;
use crate::tools::registry::ToolExecutor;
use codex_code_mode::WaitOutcome;
use codex_protocol::protocol::DeterministicContinuationClass;
use codex_protocol::protocol::DeterministicContinuationHostAction;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_tools::ToolName;
use codex_tools::ToolSpec;

use super::ExecContext;
use super::WAIT_TOOL_NAME;
use super::packet_observation::CellDispatchLease;
use super::response_adapter::runtime_response_cell_id;
use super::runtime_response::emit_failed_code_mode_cell_item;
use super::runtime_response::handle_runtime_response;
use super::wait_spec::create_wait_tool;

// The runtime may spend two seconds draining already-issued notifications.
// Give it time to commit the terminal response and retained output afterward;
// matching that inner deadline races cleanup and discards recoverable evidence.
const INTERRUPTED_CELL_TERMINATION_GRACE: Duration = Duration::from_secs(5);
// Bounds the detached termination observer for runtimes without their own
// deadline. The remote session keeps an accepted terminate in its own task
// until the host's stall-compensated deadline settles it (dropping it would
// fail the shared host connection closed for every thread), so this limit
// ends only the observation, never that request.
const DETACHED_TERMINATION_OBSERVATION_LIMIT: Duration = Duration::from_secs(60);
// Most cells preempted by already-queued mail finish well inside a second,
// which is far less than the model request needed to wait for them again.
const MAILBOX_PREEMPTION_GRACE: Duration = Duration::from_secs(1);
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
        crate::tools::handlers::argument_refusal(format!("failed to parse function arguments: {err}"), "wait_arguments")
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
                        args.max_tokens.map(|max_tokens| {
                            max_tokens
                                .min(
                                    exec.turn.config.tool_output_token_limit.unwrap_or(
                                        codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL,
                                    ),
                                )
                                .min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL)
                        }),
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
                    let turn_state = exec
                        .session
                        .input_queue
                        .turn_state_for_sub_id(&exec.session.active_turn, &exec.turn.sub_id)
                        .await;
                    let (activity_rx, _) = exec
                        .session
                        .input_queue
                        .subscribe_code_mode_activity(turn_state.as_deref(), false)
                        .await;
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
                    && super::runtime_response::runtime_response_is_terminal(response)
                {
                    // Only a live-cell wait can close a CodeCell. A missing
                    // cell is still an ordinary `wait` tool result, but there
                    // is no runtime object for the reducer to complete.
                    let runtime_cell_id = runtime_response_cell_id(response);
                    terminal_parent_call_id = exec
                        .session
                        .services
                        .code_mode_service
                        .cell_parent_call_id(runtime_cell_id);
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
                super::delivery::attach_delivery_decision(&exec, &call_id, &cell_id, &mut output, delivery);
                super::delivery::attach_sealed_receipt_handoff(&mut output, &exec.turn);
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

pub(super) async fn terminate_interrupted_cell(
    exec: &ExecContext,
    cell_id: &codex_code_mode::CellId,
) -> Result<codex_code_mode::WaitOutcome, String> {
    // A cancelled wait is not itself a user interrupt. The turn records its
    // abort reason before waking this handler; only that recorded origin can
    // request typed interruption of the cell.
    let interrupt_cause = exec
        .turn
        .cancellation_cause
        .get()
        .filter(|cause| {
            matches!(
                cause,
                codex_code_mode::CancellationCause::TurnAborted {
                    reason: TurnAbortReason::Interrupted,
                }
            )
        })
        .cloned();
    observe_cell_termination(exec, cell_id, interrupt_cause, None).await
}

async fn observe_cell_termination(
    exec: &ExecContext,
    cell_id: &codex_code_mode::CellId,
    interrupt_cause: Option<codex_code_mode::CancellationCause>,
    cancellation: Option<&tokio_util::sync::CancellationToken>,
) -> Result<codex_code_mode::WaitOutcome, String> {
    if cancellation.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
        return Err("termination cancelled before request admission; cell state is unknown".into());
    }
    // Bound the foreground observation, not the already-owned request.
    let session = Arc::clone(&exec.session);
    let detached_cell_id = cell_id.clone();
    let mut termination = tokio::spawn(async move {
        tokio::time::timeout(
            DETACHED_TERMINATION_OBSERVATION_LIMIT,
            session
                .services
                .code_mode_service
                .terminate_with_interrupt_cause(detached_cell_id, interrupt_cause),
        )
        .await
        .unwrap_or_else(|_| Err("code-mode cell termination observation expired".to_string()))
    });
    let observation_failure = |status: &str| {
        format!("code-mode cell {cell_id} termination observation {status}; effects and buffered output are unknown")
    };
    let observation = tokio::select! {
        biased;
        result = tokio::time::timeout(INTERRUPTED_CELL_TERMINATION_GRACE, &mut termination) => result,
        _ = async {
            match cancellation {
                Some(cancellation) => cancellation.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        } => return Err(observation_failure("cancelled; the termination owner continues")),
    };
    match observation {
        Ok(Ok(Ok(response))) => Ok(response),
        Ok(Ok(Err(error))) => {
            warn!(
                turn_id = %exec.turn.sub_id,
                runtime_cell_id = %cell_id,
                %error,
                "failed to terminate code mode cell"
            );
            Err(error)
        }
        Ok(Err(join_error)) => {
            warn!(
                turn_id = %exec.turn.sub_id,
                runtime_cell_id = %cell_id,
                error = %join_error,
                "code mode cell termination task failed"
            );
            Err(observation_failure("failed"))
        }
        Err(_) => {
            warn!(
                turn_id = %exec.turn.sub_id,
                runtime_cell_id = %cell_id,
                grace_ms = INTERRUPTED_CELL_TERMINATION_GRACE.as_millis(),
                "timed out terminating code mode cell"
            );
            Err(observation_failure("timed out"))
        }
    }
}

fn terminal_wait_owner_signal(
    outcome: &codex_code_mode::WaitOutcome,
    cell_id: &codex_code_mode::CellId,
) -> Option<serde_json::Value> {
    let response = match outcome {
        codex_code_mode::WaitOutcome::LiveCell(response) => response,
        // Missing lifecycle evidence reports uncertainty, not a terminal
        // owner state. Retained terminal receipts arrive as LiveCell.
        codex_code_mode::WaitOutcome::MissingCell(_) => return None,
    };
    let state = match response {
        codex_code_mode::RuntimeResponse::Terminated { .. } => "terminated",
        codex_code_mode::RuntimeResponse::Result { error_text, .. } => {
            if error_text.is_some() {
                "failed"
            } else {
                "completed"
            }
        }
        codex_code_mode::RuntimeResponse::Yielded { .. }
        | codex_code_mode::RuntimeResponse::ExplicitYield { .. } => return None,
    };
    Some(serde_json::json!({
        "authoritative_wait_owner_v1": {
            "adapter": "code_mode_cell",
            "disposition": "terminal",
            "owner": cell_id.as_str(),
            "state_revision": state,
        }
    }))
}

/// One decision wait for either entry point. The session, not this observer,
/// retains a submitted receive if steering drops the wait.
pub(super) async fn hold_until_state_change(
    exec: &ExecContext,
    cell_id: &codex_code_mode::CellId,
    turn_state: Option<&tokio::sync::Mutex<crate::state::TurnState>>,
    activity_rx: tokio::sync::watch::Receiver<InputQueueActivity>,
    cancellation_token: &tokio_util::sync::CancellationToken,
    cancellation_message: &'static str,
) -> Result<WaitOutcome, String> {
    let result = async {
        let cancelled = || Err(cancellation_message.to_string());
        if cancellation_token.is_cancelled() {
            return cancelled();
        }
        let input = queued_activity(exec, turn_state, activity_rx.clone(), false);
        let observation = exec.session.services.code_mode_service.wait_for_decision(cell_id.clone());
        tokio::pin!(input, observation);

        // Retained input wins before the first observation poll. Afterwards
        // a simultaneous decision wins; input stays queued for the next turn.
        let activity = match input.as_mut().now_or_never() {
            Some(activity) => activity,
            None => tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => return cancelled(),
                result = &mut observation => return result,
                activity = &mut input => activity,
            },
        };
        // Whether mail was already queued or just arrived, give an imminent
        // decision the same grace without restarting the observation.
        let activity = if activity == InputQueueActivity::Mailbox {
            tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => return cancelled(),
                result = &mut observation => return result,
                activity = queued_activity(exec, turn_state, activity_rx, true) => activity,
                _ = tokio::time::sleep(MAILBOX_PREEMPTION_GRACE) => activity,
            }
        } else {
            activity
        };
        Ok(WaitOutcome::LiveCell(input_activity_response(cell_id, activity)))
    }
    .await;
    // Release the observer before starting termination. A successful decision
    // still wins if the caller was cancelled as the host answered.
    match result {
        Err(_) if cancellation_token.is_cancelled() => terminate_interrupted_cell(exec, cell_id).await,
        result => result,
    }
}

async fn queued_activity(
    exec: &ExecContext,
    turn_state: Option<&tokio::sync::Mutex<crate::state::TurnState>>,
    mut activity_rx: tokio::sync::watch::Receiver<InputQueueActivity>,
    steering_only: bool,
) -> InputQueueActivity {
    loop {
        // Mark the wake seen before reading retained state: anything arriving
        // during the read is either in that state or leaves another wake.
        let internal_completion =
            *activity_rx.borrow_and_update() == InputQueueActivity::InternalCompletion;
        if let Some(activity) = exec
            .session
            .input_queue
            .pending_activity(turn_state, internal_completion)
            .await
            && (!steering_only || activity == InputQueueActivity::Steer)
        {
            return activity;
        }
        if activity_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}


fn unchanged_wait_receipt(
    cell_id: &codex_code_mode::CellId,
    suppressed_continuation_count: u32,
) -> TurnTimingDeterministicContinuationReceipt {
    let resource_identity_hash = hex::encode(Sha256::digest(
        format!("code-mode-cell\0{}", cell_id.as_str()).as_bytes(),
    ));
    TurnTimingDeterministicContinuationReceipt {
        class: DeterministicContinuationClass::UnchangedWait,
        wire_identity: String::new(),
        resource_identity_hash,
        // Cell ids are allocated from a never-reused lifecycle namespace by
        // the code-mode owner. Pair that lifecycle identity with its running
        // phase instead of reporting one constant revision for every cell.
        state_revision: hex::encode(Sha256::digest(format!(
            "code-mode-cell-lifecycle\0{}\0running",
            cell_id.as_str()
        ))),
        host_action: DeterministicContinuationHostAction::AwaitStateChange,
        action_bounds_hash: hex::encode(Sha256::digest(
            b"operation-lifetime:cell-terminal-or-turn-cancellation",
        )),
        suppressed_continuation_count,
    }
}

fn input_activity_response(
    cell_id: &codex_code_mode::CellId,
    activity: InputQueueActivity,
) -> codex_code_mode::RuntimeResponse {
    let text = match activity {
        InputQueueActivity::Mailbox => "Wait interrupted by mailbox activity.",
        InputQueueActivity::Steer => "Wait interrupted by new user input.",
        InputQueueActivity::InternalCompletion => {
            "A deferred MCP result is waiting in your next response. Read it instead of polling."
        }
    };
    codex_code_mode::RuntimeResponse::Yielded {
        cell_id: cell_id.clone(),
        content_items: vec![codex_code_mode::FunctionCallOutputContentItem::InputText {
            text: text.to_string(),
        }],
    }
}

pub(super) fn attach_drained_wait_evidence(
    exec: &ExecContext,
    mut output: FunctionToolOutput,
    cell_id: &codex_code_mode::CellId,
    drained_observations: u32,
) -> FunctionToolOutput {
    exec.turn
        .turn_timing_state
        .record_internally_drained_waits(drained_observations);
    if drained_observations > 0 {
        output = output.with_deterministic_continuation_receipt(unchanged_wait_receipt(
            cell_id,
            drained_observations,
        ));
    }
    output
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


