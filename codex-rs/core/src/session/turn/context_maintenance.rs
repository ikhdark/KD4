//! run_auto_compact with its relief types: retire if that is worth it, else compact.

use std::sync::Arc;

use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;
use tracing::instrument;

use crate::client::ModelClientSession;
use crate::compact::remote::INLINE_REMOTE;
use crate::compact::remote::run_inline_remote_compact_task;
use crate::context::world_state::WorldState;
use crate::session::context_window;
use crate::session::session::Session;
use crate::session::step_context::StepContext;

mod cached_input_price;
mod cold_start_retirement;
mod formatted_estimate;
mod model_transition;
pub(super) mod overflow_relief;
mod pending_input_relief;
pub(super) mod post_sampling_relief;
mod pressure_retirement;
mod proactive_retirement;
mod relief_economics;
mod relief_ledger;
mod retirement_observation;
mod retirement_pricing;
mod soft_limit_deferral;

pub(super) use model_transition::run_history_pre_sampling_compact;
use pressure_retirement::PressureTrim;
use pressure_retirement::retire_consumed_tool_outputs_for_context_pressure;
pub(super) use proactive_retirement::retire_consumed_tool_outputs_before_limit;
pub(super) use pending_input_relief::PendingInputMaintenance;
pub(super) use pending_input_relief::run_pending_input_pre_sampling_compact;
pub(super) use soft_limit_deferral::SoftLimitWaiver;
pub(super) use soft_limit_deferral::can_defer_compaction_once;
pub(crate) use relief_ledger::ReliefLedger;
pub(super) use relief_ledger::ReliefPrediction;
use relief_economics::SummaryProspect;
use retirement_observation::RetirementAttemptObservation;
use retirement_observation::RetirementOutcome;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ProjectedPromptPressure {
    pub(super) total_tokens: i64,
    pub(super) auto_compact_scope_tokens: i64,
}

pub(crate) use codex_conversation::context_manager::CONTEXT_PRESSURE_KEPT_GENERATIONS;

/// Whether a compaction may first retire consumed tool results to their
/// recovery pins, which costs no model request.
#[derive(Clone, Copy, Debug)]
pub(super) enum ConsumedOutputRetirement {
    /// Retirement cannot establish that the next prompt fits. After a provider
    /// overflow the local estimate already failed, so only a real summary can
    /// be trusted to shrink the prompt.
    Unavailable,
    /// The caller triggered on a local estimate, so retirement is evaluated
    /// against that same estimate. `projected_pressure` carries the next
    /// prompt's absolute projection when the trigger used one; `None` means the
    /// caller triggered on live usage.
    Eligible {
        projected_pressure: Option<ProjectedPromptPressure>,
    },
}

/// How `run_auto_compact` brought the context back under its limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ContextPressureRelief {
    /// Retired consumed results to exact recovery pins at the usual kept
    /// generations: the operation proactive retirement performs before the
    /// limit.
    RoutineRetirement,
    /// Summarized or replaced history.
    Compaction,
}

impl ContextPressureRelief {
    pub(super) fn is_summary(self) -> bool {
        self == Self::Compaction
    }
}

#[instrument(target = "codex_core::session::turn", 
    level = "trace",
    skip_all,
    fields(reason = ?reason, phase = ?phase)
)]
#[allow(clippy::too_many_arguments)]
pub(super) fn run_auto_compact<'a>(
    sess: &'a Arc<Session>,
    step_context: Arc<StepContext>,
    client_session: &'a mut ModelClientSession,
    prefetched_world_state: Option<Arc<WorldState>>,
    reason: CompactionReason,
    phase: CompactionPhase,
    retire_consumed_outputs: ConsumedOutputRetirement,
    cancellation_token: &'a CancellationToken,
) -> BoxFuture<'a, CodexResult<ContextPressureRelief>> {
    // Bound the compaction future at the shared dispatch boundary. Otherwise
    // each pre-sampling/planning frame embeds the remote compaction future.
    Box::pin(async move {
        if cancellation_token.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }
        let turn_context = &step_context.turn;
        // One diagnostic row per relief this boundary delivered, so a rollout
        // shows how often the window was relieved, by which means and how long
        // the turn waited for it. A failed or cancelled attempt writes none.
        let relief_started = std::time::Instant::now();
        let relief_row = |kind: ContextPressureRelief| {
            let (relief, branch) = match kind {
                ContextPressureRelief::RoutineRetirement => ("retirement", "routine_retirement"),
                ContextPressureRelief::Compaction => ("compaction", INLINE_REMOTE),
            };
            serde_json::json!({
                "turn_id": turn_context.sub_id,
                "relief": relief,
                "branch": branch,
                "reason": reason,
                "phase": phase,
                "elapsed_ms": u64::try_from(relief_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            })
        };
        // Consumed results already have exact recovery pins, so retiring them
        // needs no model request. Summarize when that cannot bring the window
        // under its limit or would cost more in the requests that follow.
        let mut fallback_trim = None;
        if let ConsumedOutputRetirement::Eligible { projected_pressure } = retire_consumed_outputs {
            match retire_consumed_tool_outputs_for_context_pressure(
                sess,
                turn_context,
                projected_pressure,
                SummaryProspect::Possible,
                cancellation_token,
            )
            .await
            {
                PressureTrim::Relieved => {
                    return if cancellation_token.is_cancelled() {
                        Err(CodexErr::TurnAborted)
                    } else {
                        sess.record_diagnostic("context_pressure_relief", relief_row(ContextPressureRelief::RoutineRetirement)).await;
                        Ok(ContextPressureRelief::RoutineRetirement)
                    };
                }
                PressureTrim::DearerThanSummary => fallback_trim = Some(projected_pressure),
                PressureTrim::NotEnough => {}
            }
        }
        if cancellation_token.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }
        tracing::debug!(
            target: "codex_core::session::turn",
            {
                event.name = "codex.context_retirement.compaction_fallback",
                thread_id = %sess.thread_id,
                turn_id = %turn_context.sub_id,
                reason = ?reason,
                phase = ?phase,
                retirement_eligible = matches!(retire_consumed_outputs, ConsumedOutputRetirement::Eligible { .. })
            },
            "retirement did not clear pressure, was unavailable or costs more; invoking compaction"
        );
        // Automatic compaction restores initial context. Reuse a snapshot already
        // captured by the caller, or capture one before dispatching compaction.
        let world_state = match prefetched_world_state {
            Some(world_state) => world_state,
            None => Arc::new(sess.build_world_state_for_step(step_context.as_ref()).await),
        };
        let window_id = sess.current_window_id().await;
        match compact_window(
            sess,
            &step_context,
            client_session,
            &world_state,
            reason,
            phase,
            cancellation_token,
        )
        .await
        {
            Ok(()) => {}
            // The turn could have gone on with the trim that a summary was
            // preferred to. A failed one must not end it.
            Err(error)
                if fallback_trim.is_some()
                    && !matches!(error, CodexErr::TurnAborted | CodexErr::Interrupted)
                    && sess.current_window_id().await == window_id =>
            {
                let trim = retire_consumed_tool_outputs_for_context_pressure(
                    sess,
                    turn_context,
                    fallback_trim.flatten(),
                    SummaryProspect::Impossible,
                    cancellation_token,
                )
                .await;
                if cancellation_token.is_cancelled() {
                    return Err(CodexErr::TurnAborted);
                }
                if trim != PressureTrim::Relieved {
                    return Err(error);
                }
                tracing::warn!(target: "codex_core::session::turn", %error,
                    "the summary failed; retired consumed tool outputs instead");
                sess.record_diagnostic("context_pressure_relief", relief_row(ContextPressureRelief::RoutineRetirement)).await;
                return Ok(ContextPressureRelief::RoutineRetirement);
            }
            Err(error) => return Err(error),
        }
        sess.record_diagnostic("context_pressure_relief", relief_row(ContextPressureRelief::Compaction)).await;
        Ok(ContextPressureRelief::Compaction)
    })
}

/// Replace the window with a checkpoint and check that the turn can continue.
async fn compact_window(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    client_session: &mut ModelClientSession,
    world_state: &WorldState,
    reason: CompactionReason,
    phase: CompactionPhase,
    cancellation_token: &CancellationToken,
) -> CodexResult<()> {
    let turn_context = &step_context.turn;
    run_inline_remote_compact_task(
        sess,
        step_context,
        client_session,
        world_state,
        reason,
        phase,
        cancellation_token,
    )
    .await?;
    if matches!(reason, CompactionReason::ContextLimit) {
        let token_status = context_window::context_window_token_status(
            sess,
            turn_context.as_ref(),
        )
        .await;
        tracing::info!(target: "codex_core::compact",
            turn_id = %turn_context.sub_id,
            branch = INLINE_REMOTE,
            fit_after_save = !token_status.token_limit_reached,
            physical_limit_reached = token_status.full_context_window_limit_reached,
            "checked context fit after checkpoint"
        );
        if token_status.token_limit_reached {
            return Err(CodexErr::Fatal(
                "The remote checkpoint was saved, but continuation would exceed the configured token limit. Stopped to avoid repeated compaction; reduce context or start a new task.".to_string(),
            ));
        }
    }
    turn_context.interventions.compacted(matches!(reason, CompactionReason::ContextLimit));
    Ok(())
}
