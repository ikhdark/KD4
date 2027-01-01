//! Owns relieving context pressure between a completed request and the continuation it owes.

use std::sync::Arc;

use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use tokio_util::sync::CancellationToken;
use tracing::trace;

use crate::client::ModelClientSession;
use crate::compact::ahead::AheadCompaction;
use crate::compact::inline::InlineCompaction;
use crate::context::world_state::WorldState;
use crate::session::context_window::ContextWindowTokenStatus;
use crate::session::context_window::context_window_token_status;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn::LOG_TARGET;
use crate::session::turn::continuation::record_convergence_decision;
use crate::session::turn::generation_budget;
use crate::session::turn::generation_budget::LogicalGenerationBudget;
use crate::session::turn::generation_budget::observe_context_pressure_event;
use crate::session::turn::held_delivery::BlockedNativeDelivery;
use crate::session::turn::loop_state::TurnLoopState;
use crate::session::turn::prepared_prompt::ProviderReadOffers;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::SamplingConvergenceDecision;
use crate::session::turn_execution::SamplingRequestSignalCollector;
use crate::session::turn_execution::TurnExecutionControl;
use crate::tools::context::SharedTurnDiffTracker;
use crate::turn_timing::ContinuationCause;

use super::ConsumedOutputRetirement;
use super::ContextPressureRelief;
use super::EarlyCheckpoint;
use super::can_defer_compaction_once;
use super::retire_consumed_tool_outputs_before_limit;
use super::run_auto_compact;

const POST_SAMPLING_TOKEN_ESTIMATE_TARGET: &str = "codex_core::post_sampling_token_estimate";

pub(in crate::session::turn) enum PostSamplingRelief {
    /// The continuation stands. The rest is what decided it, for whoever prepares ahead of the next one.
    Proceed {
        token_status: Option<ContextWindowTokenStatus>,
        next_request_is_tool_free: bool,
        final_answer_next: bool,
    },
    /// A summary replaced the history the settled continuation was built on.
    NextRequest,
    EndTurn,
}

#[allow(clippy::too_many_arguments)]
pub(in crate::session::turn) async fn relieve_before_continuation(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    step_context: &Arc<StepContext>,
    world_state: &Arc<WorldState>,
    client_session: &mut ModelClientSession,
    turn_execution: &mut TurnExecutionControl,
    turn_diff_tracker: &SharedTurnDiffTracker,
    logical_generation_budget: &mut LogicalGenerationBudget,
    provider_read_offers: &ProviderReadOffers,
    request_signals: &SamplingRequestSignalCollector,
    authored_receipt_sealed: impl Fn() -> bool,
    compaction: &Option<Arc<InlineCompaction>>,
    ahead: &mut AheadCompaction,
    next_delivery_proof: &Option<BlockedNativeDelivery>,
    convergence_decision: &mut Option<SamplingConvergenceDecision>,
    mut token_status: Option<ContextWindowTokenStatus>,
    sampling_request_last_agent_message: Option<String>,
    generation_cache_warm: bool,
    model_needs_follow_up: bool,
    needs_follow_up: bool,
    has_pending_input: bool,
    cancellation_token: &CancellationToken,
) -> CodexResult<PostSamplingRelief> {
    // Retire consumed, exactly recoverable evidence once re-sending
    // it has cost more than retiring it will, rather than only at the
    // compaction limit. A tool-free terminal continuation has no
    // further tool loop to amortize a proactive prefix rewrite.
    // Mandatory pressure relief and prepared-prompt admission
    // below still apply, including to the terminal request.
    // Admission also fences tools after a typed receipt is sealed
    // or when the regular-generation budget is exhausted. These
    // continuations need not already carry the terminal flag.
    let terminal_request_next = state.pending_generation_request
        .as_ref()
        .is_some_and(|request| request.terminal_completion_only)
        // Admission will force the next request to report the
        // budget boundary, even without a completed checklist.
        || (!has_pending_input
            && !logical_generation_budget.has_regular_generation_capacity());
    let next_request_is_tool_free = terminal_request_next || authored_receipt_sealed();
    if token_status.is_none() && (needs_follow_up || tracing::enabled!(target: LOG_TARGET, tracing::Level::TRACE)) {
        token_status = Some(context_window_token_status(
            sess.as_ref(),
            turn_context.as_ref(),
        ).await);
    }
    let cache_warm = if needs_follow_up {
        client_session.cache_warmth()
    } else {
        None
    };
    // The next request probably writes the final answer, which
    // should still see all that the window holds.
    let final_answer_next =
        !has_pending_input && (turn_execution.plan_completed() || terminal_request_next);
    if needs_follow_up
        && !next_request_is_tool_free
        // Neither has the further requests that would pay for a rewrite.
        && !final_answer_next
        && next_delivery_proof.is_none()
        // A prepared summary gets the first opportunity below. Don't
        // proactively rewrite its snapshot while waiting for it.
        && !ahead.is_running()
        && token_status.as_ref().is_some_and(|status| !status.token_limit_reached)
        && retire_consumed_tool_outputs_before_limit(
            sess.as_ref(),
            turn_context.as_ref(),
            client_session,
            cache_warm == Some(false),
            request_signals.cell_output_starved(),
            cancellation_token,
        )
        .await
    {
        // Later decisions in this iteration compare against the
        // limit, so they must see the post-retirement usage.
        token_status = Some(context_window_token_status(
            sess.as_ref(),
            turn_context.as_ref(),
        ).await);
    }
    // Canonical history includes settled native bytes, not necessarily
    // the next provider view. Let prepared-prompt admission own the
    // compaction decision for this continuation; it sees all siblings,
    // notices, and fallback representations before dispatch.
    let pressure = token_status.as_ref().is_some_and(|status| status.token_limit_reached);
    let check_prepared_delivery = pressure
        && needs_follow_up
        && !has_pending_input
        && provider_read_offers.has_entries()
        && provider_read_offers.applies_to(sess.clone_history().await.raw_items());
    let token_limit_reached = pressure && !check_prepared_delivery;

    if let Some(token_status) = token_status.as_ref() {
        trace!(
            target: LOG_TARGET,
            turn_id = %turn_context.sub_id,
            total_usage_tokens = token_status.active_context_tokens,
            auto_compact_scope_tokens = token_status.auto_compact_scope_tokens,
            auto_compact_scope_limit = ?token_status.auto_compact_scope_limit,
            auto_compact_limit_scope = ?turn_context.config.model_auto_compact_token_limit_scope,
            auto_compact_window_prefill_tokens = ?token_status.auto_compact_window_prefill_tokens,
            full_context_window_limit = ?token_status.full_context_window_limit,
            full_context_window_limit_reached = token_status.full_context_window_limit_reached,
            token_limit_reached,
            check_prepared_delivery,
            model_needs_follow_up,
            has_pending_input,
            needs_follow_up,
            "post sampling token usage"
        );
    }
    if tracing::event_enabled!(
        target: POST_SAMPLING_TOKEN_ESTIMATE_TARGET,
        tracing::Level::TRACE,
        turn_id,
        estimated_token_count,
        message
    ) {
        let estimated_token_count =
            sess.get_estimated_token_count(turn_context.as_ref()).await;
        trace!(
            target: POST_SAMPLING_TOKEN_ESTIMATE_TARGET,
            turn_id = %turn_context.sub_id,
            estimated_token_count = ?estimated_token_count,
            "post sampling token estimate"
        );
    }

    let defer_compaction = needs_follow_up
        && !has_pending_input
        && token_limit_reached
        && !state.soft_limit_waiver.deferral_spent()
        && token_status.as_ref().is_some_and(|token_status| can_defer_compaction_once(
            final_answer_next
                // Recheck after tool waits. Unknown and replay retain
                // the receipt heuristic, never waive physical pressure.
                || (cache_warm.unwrap_or(generation_cache_warm)
                    && !token_status.full_context_window_limit_reached),
            token_status.active_context_tokens,
            turn_context.model_context_window(),
        ));
    if defer_compaction {
        let tracker = turn_diff_tracker.lock().await;
        state.soft_limit_waiver.grant(
            sess.input_queue.incorporated_user_intent_epoch(),
            turn_execution.baselines_with_tool_exposure_revision(
                tracker.current_mutation_revision(),
                turn_context.deferred_tool_activation_revision(),
            ).relevant_state_fingerprint(),
        );
    }
    // Automatic compaction verifies that the replacement fits before continuing.
    // A checkpoint that was prepared beside the turn goes in at the first
    // boundary after it arrived, before the limit is reached.
    let compact_now = !defer_compaction && needs_follow_up && token_limit_reached;
    if compaction.as_ref().is_some_and(|queue| queue.pending()) {
        ahead.abandon();
    }
    // It never costs a held answer its delivery, or the final answer its
    // context: a later boundary does as well.
    let early = if needs_follow_up
        && (compact_now || (next_delivery_proof.is_none() && !final_answer_next))
    {
        EarlyCheckpoint::of(&mut *ahead, sess, turn_context, compact_now).await
    } else {
        EarlyCheckpoint::None
    };
    if compact_now || early.is_ready() {
        record_convergence_decision(
            sess.as_ref(),
            turn_context.as_ref(),
            turn_execution,
            convergence_decision.take().as_mut(),
        )
        .await?;
        let relief = match run_auto_compact(
            sess,
            Arc::clone(step_context),
            client_session,
            Some(Arc::clone(world_state)),
            CompactionReason::ContextLimit,
            CompactionPhase::MidTurn,
            !state.subagent_context_budget_reached,
            ConsumedOutputRetirement::Eligible {
                projected_pressure: None,
            },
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
                return Ok(PostSamplingRelief::EndTurn);
            }
            Ok(relief) => relief,
            Err(err) => {
                if matches!(err, CodexErr::TurnAborted) {
                    return Err(err);
                }
                // `run_auto_compact` reports no failure itself; this
                // boundary owns the turn's single terminal error.
                sess.report_turn_codex_error(turn_context, &err).await;
                state.last_agent_message =
                    sampling_request_last_agent_message.or(state.last_agent_message.take());
                state.defer_pending_input |= has_pending_input;
                state.defer_input_after(&err);
                return Ok(PostSamplingRelief::EndTurn);
            }
        };
        // Only a summary invalidates a held delivery. Routine
        // exact retirement falls through to ordinary handoff,
        // with all plan, scope and epoch checks still required.
        if relief.counts_as_context_pressure_event() {
            state.pending_continuation_cause = Some(ContinuationCause::Compaction);
            state.subagent_context_budget_reached |= observe_context_pressure_event(
                turn_context,
                logical_generation_budget,
            );
            return Ok(PostSamplingRelief::NextRequest);
        }
        if relief == ContextPressureRelief::RoutineRetirement {
            // Measured before the rewrite, so no longer the window's size.
            token_status = None;
        }
    }
    Ok(PostSamplingRelief::Proceed {
        token_status,
        next_request_is_tool_free,
        final_answer_next,
    })
}
