//! run_auto_compact with its relief types: retire if that is worth it, else hand back, else compact.

use std::sync::Arc;

use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;
use tracing::instrument;

use crate::client::ModelClientSession;
use crate::compact::ahead::AheadCompaction;
use crate::compact::ahead::ReadyCheckpoint;
use crate::compact::remote::CheckpointSource;
use crate::compact::remote::InstalledCheckpoint;
use crate::compact::remote::run_inline_remote_compact_task;
use crate::context::world_state::WorldState;
use crate::session::context_window;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;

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
mod returned_share;
mod soft_limit_deferral;
mod trim_experience;

pub(super) use model_transition::run_history_pre_sampling_compact;
use pressure_retirement::PressureTrim;
use pressure_retirement::retire_consumed_tool_outputs_for_context_pressure;
pub(in crate::session) use pressure_retirement::summary_is_coming;
pub(super) use proactive_retirement::retire_consumed_tool_outputs_before_limit;
pub(super) use pending_input_relief::PendingInputMaintenance;
pub(super) use pending_input_relief::run_pending_input_pre_sampling_compact;
pub(super) use soft_limit_deferral::SoftLimitWaiver;
pub(super) use soft_limit_deferral::can_defer_compaction_once;
pub(crate) use relief_ledger::ReliefLedger;
pub(super) use relief_ledger::ReliefPrediction;
pub(crate) use returned_share::remember_returned_shares;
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

/// What the checkpoint prepared beside the turn can contribute to a relief.
pub(in crate::session) enum EarlyCheckpoint<'a> {
    None,
    /// Still being written, if there is one. A summary waits for what is left
    /// of it instead of starting over.
    Pending(&'a mut AheadCompaction),
    /// It goes in at once. If it cannot, relief is due only at the limit.
    Ready {
        checkpoint: ReadyCheckpoint,
        limit_reached: bool,
    },
}

impl<'a> EarlyCheckpoint<'a> {
    pub(super) async fn of(
        ahead: &'a mut AheadCompaction,
        sess: &Session,
        turn_context: &TurnContext,
        limit_reached: bool,
    ) -> Self {
        match ahead.take_ready(sess, turn_context).await {
            Some(checkpoint) => Self::Ready { checkpoint, limit_reached },
            None => Self::Pending(ahead),
        }
    }

    pub(super) fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

/// How `run_auto_compact` brought the context back under its limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ContextPressureRelief {
    /// An early checkpoint could not go in, and the limit was not reached.
    NotNeeded,
    /// Retired consumed results to exact recovery pins at the usual kept
    /// generations: the operation proactive retirement performs before the
    /// limit, which a spawned agent's compaction budget does not count.
    RoutineRetirement,
    /// The worker must hand back without opening a further context window.
    BudgetExhausted,
    /// Summarized or replaced history.
    Compaction,
}

impl ContextPressureRelief {
    pub(super) fn counts_as_context_pressure_event(self) -> bool {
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
    allow_remote: bool,
    retire_consumed_outputs: ConsumedOutputRetirement,
    early: EarlyCheckpoint<'a>,
    cancellation_token: &'a CancellationToken,
) -> BoxFuture<'a, CodexResult<ContextPressureRelief>> {
    // Bound the compaction future at the shared dispatch boundary. Otherwise
    // each pre-sampling/planning frame embeds the remote compaction future.
    Box::pin(async move {
        if cancellation_token.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }
        let turn_context = &step_context.turn;
        // A summary takes the checkpoints that trims are measured by.
        remember_returned_shares(sess, turn_context).await;
        // One diagnostic row per relief this boundary delivered, so a rollout
        // shows how often the window was relieved, by which means and how long
        // the turn waited for it. A failed or cancelled attempt writes none.
        let relief_started = std::time::Instant::now();
        let relief_row = |installed: Option<InstalledCheckpoint>| {
            let (relief, branch) = match installed {
                None => ("retirement", "routine_retirement"),
                Some(checkpoint) => ("compaction", checkpoint.branch()),
            };
            serde_json::json!({
                "turn_id": turn_context.sub_id,
                "relief": relief,
                "branch": branch,
                "soft_basis": turn_context.config.model_auto_compact_token_limit_scope,
                "completed_tool_history_projection": turn_context.config.completed_tool_history_projection,
                "reason": reason,
                "phase": phase,
                "elapsed_ms": u64::try_from(relief_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            })
        };
        let source = match early {
            EarlyCheckpoint::None => CheckpointSource::Provider,
            EarlyCheckpoint::Pending(ahead) => CheckpointSource::Ahead(ahead),
            EarlyCheckpoint::Ready { checkpoint, limit_reached } => {
                let world_state = match prefetched_world_state.as_ref() {
                    Some(world_state) => Arc::clone(world_state),
                    None => Arc::new(sess.build_world_state_for_step(step_context.as_ref()).await),
                };
                if let Some(installed) = compact_window(
                    sess,
                    &step_context,
                    client_session,
                    &world_state,
                    reason,
                    phase,
                    CheckpointSource::Ready(checkpoint),
                    cancellation_token,
                )
                .await?
                {
                    sess.record_diagnostic("context_pressure_relief", relief_row(Some(installed)))
                        .await;
                    return Ok(ContextPressureRelief::Compaction);
                }
                if !limit_reached {
                    return Ok(ContextPressureRelief::NotNeeded);
                }
                CheckpointSource::Provider
            }
        };
        // Consumed results already have exact recovery pins, so retiring them
        // needs no model request. Summarize when that cannot bring the window
        // under its limit or would cost more in the requests that follow.
        let mut fallback_trim = None;
        if let ConsumedOutputRetirement::Eligible { projected_pressure } = retire_consumed_outputs {
            let prospect = if allow_remote {
                SummaryProspect::Possible {
                    started: matches!(&source, CheckpointSource::Ahead(ahead) if ahead.is_running()),
                }
            } else {
                SummaryProspect::Impossible
            };
            match retire_consumed_tool_outputs_for_context_pressure(
                sess,
                turn_context,
                projected_pressure,
                prospect,
                cancellation_token,
            )
            .await
            {
                PressureTrim::Relieved => {
                    // A checkpoint of the pre-trim history must not supersede
                    // this successful rewrite at the next boundary.
                    if let CheckpointSource::Ahead(ahead) = source {
                        ahead.abandon();
                    }
                    return if cancellation_token.is_cancelled() {
                        Err(CodexErr::TurnAborted)
                    } else {
                        sess.record_diagnostic("context_pressure_relief", relief_row(None)).await;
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
        if !allow_remote {
            return Ok(ContextPressureRelief::BudgetExhausted);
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
        let installed = compact_window(
            sess,
            &step_context,
            client_session,
            &world_state,
            reason,
            phase,
            source,
            cancellation_token,
        )
        .await;
        let installed = match installed {
            Ok(installed) => installed,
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
                sess.record_diagnostic("context_pressure_relief", relief_row(None)).await;
                return Ok(ContextPressureRelief::RoutineRetirement);
            }
            Err(error) => return Err(error),
        };
        debug_assert!(installed.is_some(), "only a finished checkpoint can be left out");
        sess.record_diagnostic("context_pressure_relief", relief_row(installed)).await;
        Ok(ContextPressureRelief::Compaction)
    })
}

/// Replace the window with a checkpoint and check that the turn can continue.
#[allow(clippy::too_many_arguments)]
async fn compact_window(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    client_session: &mut ModelClientSession,
    world_state: &WorldState,
    reason: CompactionReason,
    phase: CompactionPhase,
    source: CheckpointSource<'_>,
    cancellation_token: &CancellationToken,
) -> CodexResult<Option<InstalledCheckpoint>> {
    let turn_context = &step_context.turn;
    let Some(installed) = run_inline_remote_compact_task(
        sess,
        step_context,
        client_session,
        world_state,
        reason,
        phase,
        source,
        cancellation_token,
    )
    .await?
    else {
        return Ok(None);
    };
    if matches!(reason, CompactionReason::ContextLimit) {
        let token_status = context_window::context_window_token_status(
            sess,
            turn_context.as_ref(),
        )
        .await;
        tracing::info!(target: "codex_core::compact",
            turn_id = %turn_context.sub_id,
            branch = installed.branch(),
            fit_after_save = !token_status.token_limit_reached,
            physical_limit_reached = token_status.full_context_window_limit_reached,
            soft_basis = ?turn_context.config.model_auto_compact_token_limit_scope,
            completed_tool_history_projection = turn_context.config.completed_tool_history_projection,
            "checked context fit after checkpoint"
        );
        if token_status.token_limit_reached {
            return Err(CodexErr::Fatal(
                "The remote checkpoint was saved, but continuation would exceed the configured token limit. Stopped to avoid repeated compaction; reduce context or start a new task.".to_string(),
            ));
        }
    }
    turn_context.interventions.compacted(matches!(reason, CompactionReason::ContextLimit));
    Ok(Some(installed))
}
