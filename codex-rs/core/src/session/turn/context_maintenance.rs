use std::sync::Arc;

use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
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
use crate::context_manager::ContextManager;
use crate::session::context_window;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::tool_history::PressureRetirementTrigger;
use codex_conversation::tool_history::PressureRetirementReason;

use super::planning_failure_with_timing;

mod model_transition;
mod pressure_retirement;
mod proactive_retirement;

// Both retirement paths aim for the same two-thirds steady state.
// Multiply before dividing without saturating valid large model windows.
fn retirement_target(limit: i64) -> i64 {
    (i128::from(limit) * 2 / 3) as i64
}

fn project_retirement_checkpoint(
    history: &ContextManager,
    turn: &TurnContext,
    checkpoint: &ResponseItem,
) -> ContextManager {
    let mut projected = history.clone();
    projected.record_items(
        std::iter::once(checkpoint),
        turn.model_info.truncation_policy.into(),
    );
    projected
}

struct RetirementRewriteCost {
    shared_prefix_items: usize,
    total_tokens: u64,
    suffix_tokens: u64,
}

impl RetirementRewriteCost {
    fn measure(history: &ContextManager, projected: &ContextManager, turn: &TurnContext) -> Self {
        let (shared_prefix_items, total_tokens, suffix_tokens) =
            history.retirement_sampling_rewrite(projected, &turn.model_info.input_modalities);
        Self {
            shared_prefix_items,
            total_tokens,
            suffix_tokens,
        }
    }

    // Admission, total cost and reclaim thresholds belong to each trigger.
    fn improves_prefix_and_suffix(&self, baseline: &Self) -> bool {
        self.shared_prefix_items > baseline.shared_prefix_items
            && self.suffix_tokens < baseline.suffix_tokens
    }
}

/// Discounting a retirement marks context usage as estimated. The next active
/// check then prices the whole rewritten history, not the provider's previous
/// total minus local savings. Keep that check in addition to the trigger.
fn rewritten_history_reclaim(
    turn: &TurnContext,
    status: &context_window::ContextWindowTokenStatus,
    tokens: i64,
) -> u64 {
    let scope_tokens = match turn.config.model_auto_compact_token_limit_scope {
        AutoCompactTokenLimitScope::Total => tokens,
        AutoCompactTokenLimitScope::BodyAfterPrefix => {
            tokens.saturating_sub(status.auto_compact_window_prefill_tokens.unwrap_or(tokens))
        }
    };
    let required = |used: i64, limit: Option<i64>| {
        limit
            .filter(|limit| used >= *limit)
            .map_or(0, |limit| used.abs_diff(limit).saturating_add(1))
    };
    required(tokens, status.full_context_window_limit)
        .max(required(scope_tokens, status.auto_compact_scope_limit))
}

pub(super) use model_transition::run_history_pre_sampling_compact;
use pressure_retirement::retire_consumed_tool_outputs_for_context_pressure;
pub(super) use pressure_retirement::summary_is_coming;
pub(super) use proactive_retirement::retire_consumed_tool_outputs_before_limit;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ProjectedPromptPressure {
    pub(super) total_tokens: i64,
    pub(super) auto_compact_scope_tokens: i64,
}

/// Recorded final-answer requests used at most ~1.5K output and reasoning tokens.
const FINAL_ANSWER_TOKEN_RESERVE: i64 = 8_192;

/// Defer once for terminal synthesis or a qualified warm prefix while the
/// next request has physical headroom. Continued pressure compacts on the
/// next check, and a provider overflow still compacts and retries.
/// `active_context_tokens` is server usage plus the unsent tail, not the
/// local whole-prompt estimate.
pub(super) fn can_defer_compaction_once(
    eligible: bool,
    active_context_tokens: i64,
    context_window: Option<i64>,
) -> bool {
    eligible
        && context_window.is_some_and(|window| {
            active_context_tokens.saturating_add(FINAL_ANSWER_TOKEN_RESERVE) <= window
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PreSamplingCompactionReason {
    ModelTransition,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PendingInputMaintenance {
    None,
    Replan,
    DeferSoftLimit,
}

#[instrument(target = "codex_core::session::turn", level = "trace", skip_all)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_pending_input_pre_sampling_compact(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    client_session: &mut ModelClientSession,
    step_context: Arc<StepContext>,
    projected_prompt_pressure: ProjectedPromptPressure,
    pending_body_floor_tokens: i64,
    pending_body_growth_tokens: i64,
    allow_pending_input_compaction: bool,
    cancellation_token: &CancellationToken,
) -> CodexResult<PendingInputMaintenance> {
    // Compare one absolute projection of the next prompt against the limits. Adding the pure
    // plan's full tool schema estimate to the previous server usage double-counts the stable tool
    // prefix and causes premature compaction churn.
    let token_status = context_window::projected_context_window_token_status(
        sess.as_ref(),
        turn_context.as_ref(),
        projected_prompt_pressure.total_tokens,
        projected_prompt_pressure.auto_compact_scope_tokens,
    )
    .await;
    if !token_status.token_limit_reached {
        return Ok(PendingInputMaintenance::None);
    }
    // Previous-model maintenance already ran. A restored remote checkpoint with
    // little new history is a poor candidate for another summary. Count the entire
    // new tail (even retained items); do not assume tool results are disposable.
    // Changes in current instructions, tools and limits still contribute to the
    // projected and immutable prepared-request checks, not the old checkpoint.
    if !token_status.full_context_window_limit_reached
        && can_defer_compaction_once(
            true,
            projected_prompt_pressure.total_tokens,
            token_status.full_context_window_limit,
        )
        && let Some(tail_tokens) = remote_checkpoint_tail_below_reserve(sess, pending_body_growth_tokens).await
    {
        tracing::debug!(target: "codex_core::session::turn",
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "pending_low_yield_compaction_deferred",
            branch = "deferred",
            soft_basis = ?turn_context.config.model_auto_compact_token_limit_scope,
            completed_tool_history_projection = turn_context.config.completed_tool_history_projection,
            projected_tokens = projected_prompt_pressure.total_tokens,
            tail_tokens,
            "pending-turn maintenance observation"
        );
        return Ok(PendingInputMaintenance::DeferSoftLimit);
    }
    // This total floor contains only incoming items. For BodyAfterPrefix,
    // retirement may reduce active history below the existing prefill baseline
    // without resetting that baseline. Preserve that possible credit rather
    // than claiming the raw input is an unconditional scoped floor.
    let pending_scope_floor_tokens = match turn_context.config.model_auto_compact_token_limit_scope {
        AutoCompactTokenLimitScope::Total => pending_body_floor_tokens,
        AutoCompactTokenLimitScope::BodyAfterPrefix => pending_body_floor_tokens
            .saturating_sub(
                token_status
                    .auto_compact_window_prefill_tokens
                    .unwrap_or(token_status.active_context_tokens)
                    .max(0),
            )
            .max(0),
    };
    // The reduced budget belongs to the old prefix. A fresh checkpoint
    // may free that space; only the unadjusted limit proves input alone fails.
    let input_limit = turn_context.model_info.auto_compact_token_limit();
    if input_limit
        .is_some_and(|limit| pending_scope_floor_tokens >= limit)
        || token_status
            .full_context_window_limit
            .is_some_and(|limit| pending_body_floor_tokens >= limit)
    {
        tracing::debug!(target: "codex_core::session::turn",
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "incoming_floor_refused",
            incoming_tokens = pending_body_floor_tokens,
            scoped_floor_tokens = pending_scope_floor_tokens,
            scope = ?turn_context.config.model_auto_compact_token_limit_scope,
            soft_limit = ?input_limit,
            full_limit = ?token_status.full_context_window_limit,
            "pending-turn maintenance observation"
        );
        return Err(planning_failure_with_timing(
            turn_context,
            "the incoming input alone exceeds its configured token limit; compacting prior history cannot make it fit. Reduce the input or start a new task",
        ));
    }
    if !allow_pending_input_compaction {
        return Err(planning_failure_with_timing(
            turn_context,
            "the prompt still exceeds its configured token limit after compaction; stopping before another model request. Reduce attached context or start a new task",
        ));
    }

    // Pending input and the planned prefix are not in history yet. With no prior
    // items, neither compactor can free space for this projected request.
    if token_status.full_context_window_limit_reached
        && sess.state.lock().await.history.raw_items().is_empty()
    {
        return Err(planning_failure_with_timing(
            turn_context,
            "the projected prompt exceeds the model context window and there is no prior history to compact. Reduce the input or attached context",
        ));
    }

    // Reuse the step context the pending-turn plan was built from. Capturing another one
    // would re-run AGENTS.md discovery and MCP runtime resolution for the same step, and any
    // compaction invalidates this plan and restarts the loop with a fresh capture anyway.
    tracing::debug!(target: "codex_core::session::turn",
        turn_id = %turn_context.sub_id,
        thread_id = %sess.thread_id,
        maintenance_event = "pending_pressure_relief_started",
        incoming_tokens = pending_body_floor_tokens,
        scoped_floor_tokens = pending_scope_floor_tokens,
        projected_tokens = projected_prompt_pressure.total_tokens,
        projected_scoped_tokens = projected_prompt_pressure.auto_compact_scope_tokens,
        "pending-turn maintenance observation"
    );
    run_auto_compact(
        sess,
        step_context,
        client_session,
        /*prefetched_world_state*/ None,
        CompactionReason::ContextLimit,
        CompactionPhase::PreTurn,
        /*allow_remote*/ true,
        // This trigger is the local projection of the next prompt, not a
        // provider rejection, so free retirement of consumed results is tried
        // first against that same projection.
        ConsumedOutputRetirement::Eligible {
            projected_pressure: Some(projected_prompt_pressure),
        },
        // An early checkpoint only runs inside a turn.
        EarlyCheckpoint::None,
        cancellation_token,
    )
    .await?;
    Ok(PendingInputMaintenance::Replan)
}

async fn remote_checkpoint_tail_below_reserve(sess: &Session, pending_tokens: i64) -> Option<i64> {
    if pending_tokens >= FINAL_ANSWER_TOKEN_RESERVE {
        return None;
    }
    let history = sess.state.lock().await.history.clone();
    let mut tokens = pending_tokens;
    for item in history.raw_items().iter().rev() {
        if matches!(item, ResponseItem::Compaction { .. }) {
            return Some(tokens);
        }
        tokens = tokens.saturating_add(history.estimate_history_item_tokens(item));
        if tokens >= FINAL_ANSWER_TOKEN_RESERVE {
            return None;
        }
    }
    None
}

/// Outputs first consumed by the newest generations stay inline as the active
/// working set when consumed results are retired under context pressure.
pub(crate) const CONTEXT_PRESSURE_KEPT_GENERATIONS: usize = 3;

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
pub(super) enum EarlyCheckpoint<'a> {
    None,
    /// Still being written, if there is one. Retirement goes first, and a
    /// summary waits for what is left of it instead of starting over.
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

#[derive(Clone, Copy)]
enum RetirementOutcome {
    CancelledOrAbandoned,
    CancelledOrStale,
    PublicationFailed,
    NoLimit,
    BelowTarget,
    InsufficientReclaim,
    EstimateUnavailable,
    NoEligibleOutputs,
    LogicalPromptUnavailable,
    NotCostEffective,
    RewriteExceedsLimit,
    CommittedEstimateUnavailable,
    CommittedPressureExceeded,
    Retired,
}

impl RetirementOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::CancelledOrAbandoned => "cancelled_or_abandoned",
            Self::CancelledOrStale => "cancelled_or_stale",
            Self::PublicationFailed => "publication_failed",
            Self::NoLimit => "no_limit",
            Self::BelowTarget => "below_target",
            Self::InsufficientReclaim => "insufficient_reclaim",
            Self::EstimateUnavailable => "estimate_unavailable",
            Self::NoEligibleOutputs => "no_eligible_outputs",
            Self::LogicalPromptUnavailable => "logical_prompt_unavailable",
            Self::NotCostEffective => "not_cost_effective",
            Self::RewriteExceedsLimit => "rewrite_exceeds_limit",
            Self::CommittedEstimateUnavailable => "committed_estimate_unavailable",
            Self::CommittedPressureExceeded => "committed_pressure_exceeded",
            Self::Retired => "retired",
        }
    }
}

/// Content-free observations attached to existing turn timing; no new queues or policy.
/// Drop also records cancellation without calling an abandoned attempt a success.
struct RetirementAttemptObservation<'a> {
    timing: &'a codex_turn_timing::turn_timing::TurnTimingState,
    event_id: String,
    output_decisions: serde_json::Value,
    supporting_state: serde_json::Value,
    published: bool,
    thread_id: &'a codex_protocol::ThreadId,
    turn_id: &'a str,
    started: std::time::Instant,
    trigger: PressureRetirementTrigger,
    outcome: RetirementOutcome,
    projected: bool,
    kept_generations: usize,
    limits_observed: bool,
    pressure_tokens: i64,
    scope_tokens: i64,
    scope_limit: Option<i64>,
    full_limit: Option<i64>,
    selected_outputs: usize,
    estimate_available: bool,
    estimated_saved_tokens: i64,
}

impl<'a> RetirementAttemptObservation<'a> {
    fn new(
        sess: &'a Session,
        turn: &'a TurnContext,
        trigger: PressureRetirementTrigger,
        projected: bool,
        kept_generations: usize,
    ) -> Self {
        Self {
            timing: &turn.turn_timing_state,
            event_id: format!("retirement:{}:{}", turn.sub_id, uuid::Uuid::new_v4()),
            output_decisions: serde_json::Value::Null,
            supporting_state: serde_json::Value::Null,
            published: false,
            thread_id: &sess.thread_id,
            turn_id: &turn.sub_id,
            started: std::time::Instant::now(),
            trigger,
            outcome: RetirementOutcome::CancelledOrAbandoned,
            projected,
            kept_generations,
            limits_observed: false,
            pressure_tokens: 0,
            scope_tokens: 0,
            scope_limit: None,
            full_limit: None,
            selected_outputs: 0,
            estimate_available: false,
            estimated_saved_tokens: 0,
        }
    }

    fn observe_status(
        &mut self,
        status: &context_window::ContextWindowTokenStatus,
        pressure: i64,
    ) {
        self.limits_observed = true;
        self.pressure_tokens = pressure;
        self.scope_tokens = status.auto_compact_scope_tokens;
        self.scope_limit = status.auto_compact_scope_limit;
        self.full_limit = status.full_context_window_limit;
    }

    fn publication_succeeded(&mut self, result: std::io::Result<bool>) -> bool {
        match result {
            Ok(true) => return true,
            Ok(false) => self.outcome = RetirementOutcome::CancelledOrStale,
            Err(error) => {
                let message = match self.trigger {
                    PressureRetirementTrigger::ModelSwitch =>
                        "model-switch retirement was not recorded; leaving history unchanged",
                    PressureRetirementTrigger::Proactive =>
                        "proactive context retirement was not recorded; leaving history unchanged",
                    PressureRetirementTrigger::ContextLimit =>
                        "context-pressure retirement was not recorded; compacting instead",
                };
                tracing::warn!(target: "codex_core::session::turn", %error, "{message}");
                self.outcome = RetirementOutcome::PublicationFailed;
            }
        }
        false
    }

    fn checkpoint_evidence(&self) -> serde_json::Value {
        let outputs = self.output_decisions["rows"].as_array().into_iter().flatten()
            .filter(|row| PressureRetirementReason::Selected.matches(&row["reason"])).collect::<Vec<_>>();
        serde_json::json!({
            "version":1, "event_id":self.event_id,
            "trigger":self.trigger.as_str(), "kept_generations":self.kept_generations,
            "pressure_tokens":self.limits_observed.then_some(self.pressure_tokens),
            "scope_tokens":self.limits_observed.then_some(self.scope_tokens),
            "scope_limit":self.scope_limit, "full_limit":self.full_limit,
            "supporting_state":self.supporting_state,
            "selected_outputs_complete":outputs.len() == self.selected_outputs,
            "outputs":outputs,
            "semantic_necessity":"unknown; retirement is recoverability, not task completion",
        })
    }
}

impl Drop for RetirementAttemptObservation<'_> {
    fn drop(&mut self) {
        self.timing.record_context_retirement(&self.event_id, self.started, serde_json::json!({
            "thread_id":self.thread_id, "turn_id":self.turn_id,
            "trigger":self.trigger.as_str(), "outcome":self.outcome.as_str(), "published":self.published,
            "projected":self.projected, "kept_generations":self.kept_generations,
            "limits_observed":self.limits_observed, "pressure_tokens":self.pressure_tokens,
            "scope_tokens":self.scope_tokens, "scope_limit":self.scope_limit,
            "full_limit":self.full_limit, "selected_outputs":self.selected_outputs,
            "estimated_saved_tokens":self.estimate_available.then_some(self.estimated_saved_tokens),
            "outputs":self.output_decisions,
            "supporting_state":self.supporting_state,
        }));
        tracing::debug!(
            target: "codex_core::session::turn",
            {
                event.name = "codex.context_retirement.attempt_finished",
                retirement_event_id = self.event_id.as_str(),
                thread_id = %self.thread_id,
                turn_id = self.turn_id,
                trigger = self.trigger.as_str(),
                outcome = self.outcome.as_str(),
                projected = self.projected,
                kept_generations = self.kept_generations,
                limits_observed = self.limits_observed,
                pressure_tokens = self.pressure_tokens,
                scope_tokens = self.scope_tokens,
                scope_limit_known = self.scope_limit.is_some(),
                scope_limit = self.scope_limit.unwrap_or(0),
                full_limit_known = self.full_limit.is_some(),
                full_limit = self.full_limit.unwrap_or(0),
                selected_outputs = self.selected_outputs,
                estimate_available = self.estimate_available,
                estimated_saved_tokens = self.estimated_saved_tokens,
                elapsed_us = u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX)
            },
            "context retirement attempt settled; token savings are estimates, not latency savings"
        );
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
        // Consumed results already have exact recovery pins. Retiring them
        // costs no model request; summarize only when that cannot bring the
        // window under its limit.
        if let ConsumedOutputRetirement::Eligible { projected_pressure } = retire_consumed_outputs
            && retire_consumed_tool_outputs_for_context_pressure(
                sess,
                turn_context,
                CONTEXT_PRESSURE_KEPT_GENERATIONS,
                projected_pressure,
                cancellation_token,
            )
            .await
        {
            return if cancellation_token.is_cancelled() {
                Err(CodexErr::TurnAborted)
            } else {
                sess.record_diagnostic("context_pressure_relief", relief_row(None)).await;
                Ok(ContextPressureRelief::RoutineRetirement)
            };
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
            "retirement did not clear pressure or was unavailable; invoking compaction"
        );
        // Automatic compaction restores initial context. Reuse a snapshot already
        // captured by the caller, or capture one before dispatching compaction.
        let world_state = match prefetched_world_state {
            Some(world_state) => world_state,
            None => Arc::new(sess.build_world_state_for_step(step_context.as_ref()).await),
        };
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
        .await?;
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
