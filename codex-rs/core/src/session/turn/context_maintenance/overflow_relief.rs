//! Owns relieving a request that was refused for its size.

use std::sync::Arc;

use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::client::ModelClientSession;
use crate::compact::ahead::AheadCompaction;
use crate::compact::inline::InlineCompaction;
use crate::context::world_state::WorldState;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn::LOG_TARGET;
use crate::session::turn::generation_budget;
use crate::session::turn::generation_budget::LogicalGenerationAdmission;
use crate::session::turn::generation_budget::LogicalGenerationBudget;
use crate::session::turn::generation_budget::admit_follow_up;
use crate::session::turn::generation_budget::observe_context_pressure_event;
use crate::session::turn::held_delivery::BlockedNativeDelivery;
use crate::session::turn::loop_state::TurnLoopState;
use crate::session::turn::prepared_prompt::AdmissionRefusedProjection;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::GenerationRequestDisposition;
use crate::turn_timing::ContinuationCause;

use super::ConsumedOutputRetirement;
use super::ContextPressureRelief;
use super::EarlyCheckpoint;
use super::run_auto_compact;

pub(in crate::session::turn) fn refused_request_can_be_relieved(
    state: &TurnLoopState,
    turn_context: &Arc<TurnContext>,
    admission_refusal: &Option<Arc<AdmissionRefusedProjection>>,
    generation_request: &GenerationRequestDisposition,
    logical_generation_budget: &LogicalGenerationBudget,
) -> bool {
    turn_context.post_tool_stop_reason.get().is_none()
        && !state.unsampled_overflow_relief
            .is_some_and(ContextPressureRelief::counts_as_context_pressure_event)
        // A dispatched terminal request has spent its one
        // allowance. Recovery must not turn a schema or answer
        // repair into a fresh tool-capable generation. Exhausted
        // turns still report their budget boundary below.
        && (admission_refusal.is_some()
            || (!state.provider_overflow_recovery_attempted
                && (!generation_request.terminal_completion_only
                    || logical_generation_budget.is_exhausted())))
}

pub(in crate::session::turn) enum RefusedRequestRelief {
    Retry,
    EndTurn,
}

#[allow(clippy::too_many_arguments)]
pub(in crate::session::turn) async fn relieve_refused_request(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    step_context: &Arc<StepContext>,
    world_state: &Arc<WorldState>,
    client_session: &mut ModelClientSession,
    logical_generation_budget: &mut LogicalGenerationBudget,
    compaction: &Option<Arc<InlineCompaction>>,
    ahead: &mut AheadCompaction,
    admission_refusal: &Option<Arc<AdmissionRefusedProjection>>,
    generation_budget_admission: LogicalGenerationAdmission,
    request_before_forced_terminal: Option<GenerationRequestDisposition>,
    generation_request: GenerationRequestDisposition,
    repair_revision: Option<String>,
    prior_delivery: Option<BlockedNativeDelivery>,
    cancellation_token: &CancellationToken,
) -> CodexResult<RefusedRequestRelief> {
    let retire_consumed_outputs = match admission_refusal.as_deref() {
        // Admission refused this projection before dispatch. Like a
        // limit found after sampling, it is relieved for each crossing,
        // first by exact retirement judged against that projection.
        Some(refusal)
            if !refusal.requires_compaction && state.unsampled_overflow_relief.is_none() =>
        {
            ConsumedOutputRetirement::Eligible {
                projected_pressure: Some(refusal.pressure),
            }
        }
        // A recovery-only offer cannot relieve a terminal request.
        // Otherwise retirement already failed to make room.
        Some(_) => ConsumedOutputRetirement::Unavailable,
        // The provider rejected the prompt, so the local estimate
        // already failed; only a real summary can be trusted here.
        None => {
            state.provider_overflow_recovery_attempted = true;
            ConsumedOutputRetirement::Unavailable
        }
    };
    // Refused before dispatch, the request produced no response, so a
    // terminal admission must not leave its replacement Exhausted.
    if admission_refusal.is_some() {
        logical_generation_budget.release_undispatched(generation_budget_admission);
    }
    if !admit_follow_up(
        sess.as_ref(),
        turn_context.as_ref(),
        logical_generation_budget,
        /*terminal_requested*/ false,
        &mut state.generation_budget_error_reported,
    )
    .await
    {
        return Ok(RefusedRequestRelief::EndTurn);
    }
    // After the provider's own refusal only a checkpoint of everything
    // is sure to fit, and a manual request asks for one of now.
    let early = if admission_refusal.is_none()
        || compaction.as_ref().is_some_and(|queue| queue.pending())
    {
        ahead.abandon();
        EarlyCheckpoint::None
    } else {
        EarlyCheckpoint::of(
            &mut *ahead, sess, turn_context, /*limit_reached*/ true,
        ).await
    };
    let relief = match run_auto_compact(
        sess,
        Arc::clone(step_context),
        client_session,
        Some(Arc::clone(world_state)),
        CompactionReason::ContextLimit,
        CompactionPhase::MidTurn,
        !state.subagent_context_budget_reached,
        retire_consumed_outputs,
        early,
        cancellation_token,
    )
    .await
    {
        Ok(ContextPressureRelief::BudgetExhausted) => {
            state.defer_pending_input = true;
            state.last_agent_message = Some(
                generation_budget::HANDOFF_DID_NOT_FIT.to_string(),
            );
            return Ok(RefusedRequestRelief::EndTurn);
        }
        Ok(relief) => relief,
        Err(err) => {
            if matches!(err, CodexErr::TurnAborted) {
                return Err(err);
            }
            sess.report_turn_codex_error(turn_context, &err).await;
            return Ok(RefusedRequestRelief::EndTurn);
        }
    };
    state.unsampled_overflow_relief = Some(relief);
    if admission_refusal.is_some() {
        // No request reached the provider. Preserve the intended
        // purpose and tool fence; let admission reapply any forced
        // terminal boundary whose allowance we just refunded.
        state.pending_generation_request =
            Some(request_before_forced_terminal.unwrap_or(generation_request));
        state.missing_answer_terminal_repair_revision = repair_revision;
        if relief == ContextPressureRelief::RoutineRetirement {
            // The refused projection did not use the proof's
            // single admitted sample. Recheck it at dispatch.
            state.blocked_delivery = prior_delivery;
        }
    } else {
        state.pending_generation_request = None;
    }
    // Turn timing restores the refused cause after exact retirement.
    // Only an applied summary creates a compaction continuation.
    if relief == ContextPressureRelief::Compaction {
        if let Some(id) = state.unsampled_checkpoint.take() {
            crate::session::workflow_checkpoint::rearm_lost_workflow_checkpoint(sess, id).await;
        }
        state.pending_continuation_cause = Some(ContinuationCause::Compaction);
    }
    if relief.counts_as_context_pressure_event() {
        state.subagent_context_budget_reached |= observe_context_pressure_event(
            turn_context,
            logical_generation_budget,
        );
    }
    Ok(RefusedRequestRelief::Retry)
}

/// The provider refused the history that an early checkpoint left, so the one before it is compacted.
#[allow(clippy::too_many_arguments)]
pub(in crate::session::turn) async fn relieve_refused_checkpoint(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    step_context: &Arc<StepContext>,
    world_state: &Arc<WorldState>,
    client_session: &mut ModelClientSession,
    logical_generation_budget: &mut LogicalGenerationBudget,
    generation_request: GenerationRequestDisposition,
    refusal: CodexErr,
    cancellation_token: &CancellationToken,
) -> CodexResult<RefusedRequestRelief> {
    if !admit_follow_up(
        sess.as_ref(),
        turn_context.as_ref(),
        logical_generation_budget,
        /*terminal_requested*/ false,
        &mut state.generation_budget_error_reported,
    )
    .await
    {
        return Ok(RefusedRequestRelief::EndTurn);
    }
    match run_auto_compact(
        sess,
        Arc::clone(step_context),
        client_session,
        Some(Arc::clone(world_state)),
        CompactionReason::ContextLimit,
        CompactionPhase::MidTurn,
        /*allow_remote*/ true,
        ConsumedOutputRetirement::Unavailable,
        EarlyCheckpoint::None,
        cancellation_token,
    )
    .await
    {
        Ok(_) => {}
        Err(err @ CodexErr::TurnAborted) => return Err(err),
        Err(err) => {
            info!(target: LOG_TARGET, "Compaction after a refused early checkpoint failed: {err:#}");
            sess.report_turn_codex_error(turn_context, &refusal).await;
            return Ok(RefusedRequestRelief::EndTurn);
        }
    }
    if let Some(id) = state.unsampled_checkpoint.take() {
        crate::session::workflow_checkpoint::rearm_lost_workflow_checkpoint(sess, id).await;
    }
    // A refused request for the final answer stays one.
    state.pending_generation_request = generation_request
        .terminal_completion_only
        .then_some(generation_request);
    state.pending_continuation_cause = Some(ContinuationCause::Compaction);
    Ok(RefusedRequestRelief::Retry)
}
