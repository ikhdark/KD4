//! Ends the turn when a required tool fixed its outcome.

use std::sync::Arc;

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use tokio_util::sync::CancellationToken;

use crate::session::step_context::StepContext;
use crate::session::turn_execution::SamplingRequestSettledState;
use crate::session::turn_execution::TurnExecutionControl;
use crate::tasks::TurnTaskResult;
use crate::tools::parallel::required_terminal::RequiredToolTerminal;
use crate::tools::parallel::required_terminal::RequiredToolTerminalCause;
use crate::turn_timing::ContinuationCause;

use super::super::Session;
use super::super::turn_context::TurnContext;
use super::generation_budget::LogicalGenerationBudget;
use super::loop_state::TurnLoopState;

const OBLIGATIONS_STAY_OPEN: &str = "The plan's open obligations stay open.";

#[allow(clippy::large_enum_variant)]
pub(super) enum RequiredToolStop {
    Resume,
    Finish(TurnTaskResult),
    Continue,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn stop_on_required_tool(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    step_context: &Arc<StepContext>,
    required_tool_terminal: Option<RequiredToolTerminal>,
    allows_ordinary_final_reconciliation: impl Fn() -> bool,
    gate_plan_final: bool,
    turn_execution: &TurnExecutionControl,
    logical_generation_budget: &LogicalGenerationBudget,
    settled_state: &SamplingRequestSettledState,
    cancellation_token: &CancellationToken,
) -> CodexResult<RequiredToolStop> {
    // All owner outcomes have drained. Settle them even when a
    // required sibling stops this generation; Drop can retain
    // only settled failures and live validation questions.
    let Some(mut required_tool_terminal) = required_tool_terminal else {
        return Ok(RequiredToolStop::Continue);
    };
    let blocked = required_tool_terminal.cause == RequiredToolTerminalCause::Blocked;
    if blocked
        && allows_ordinary_final_reconciliation()
        && turn_context.post_tool_stop_reason.get().is_none()
        && turn_execution.unresolved_plan().is_some()
        && logical_generation_budget.has_regular_generation_capacity()
    {
        if cancellation_token.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }
        // The user can lift the block, so newer input goes on instead of stopping.
        if !sess.input_queue.is_current_user_intent(step_context.user_intent_epoch) {
            state.output_state.discard_held_answer(turn_context, &mut state.last_agent_message);
            state.pending_generation_request = None;
            state.pending_continuation_cause = Some(ContinuationCause::PendingInput);
            return Ok(RequiredToolStop::Resume);
        }
        required_tool_terminal.message.push('\n');
        required_tool_terminal.message.push_str(OBLIGATIONS_STAY_OPEN);
        sess.send_event(turn_context, EventMsg::Warning(WarningEvent {
            message: required_tool_terminal.message.clone(),
        })).await;
    }
    let obligation_assessment = if gate_plan_final && turn_execution.unresolved_plan().is_some() {
        Some(turn_execution.obligation_stop_assessment(
            &turn_context.config.cwd, settled_state.mutation_revision, &required_tool_terminal,
        ).await)
    } else {
        None
    };
    if !blocked {
        sess.publish_turn_error(
            turn_context, CodexErrorInfo::Other, required_tool_terminal.message.clone(),
        ).await;
    }
    Ok(RequiredToolStop::Finish(TurnTaskResult {
        stop_cause: None,
        last_agent_message: if obligation_assessment.is_some() { None } else { state.last_agent_message.take() },
        accepted_final_message: None,
        surfaced_result: if obligation_assessment.is_some() { None } else { state.surfaced_result.take() },
        reconciled_final_epoch: None,
        completion_assessment: obligation_assessment,
        required_tool_terminal: Some(required_tool_terminal),
        defer_pending_input: false,
    }))
}
