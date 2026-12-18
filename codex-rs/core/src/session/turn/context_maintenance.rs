use std::collections::HashSet;
use std::sync::Arc;

use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_analytics::SkillInvocation;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ResponseItem;
use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing::instrument;
use tracing::trace;
use tracing::warn;

use crate::client::ModelClientSession;
use crate::compact::remote::run_inline_remote_auto_compact_task;
use crate::context::world_state::WorldState;
use crate::session::PreviousTurnSettings;
use crate::session::context_window;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::tasks::emit_compact_metric;

use super::pending_plan::planning_failure_with_timing;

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
pub(super) async fn run_history_pre_sampling_compact(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    client_session: &mut ModelClientSession,
    check_previous_model: bool,
    completed_model_transition: &mut Option<(PreviousTurnSettings, PreviousTurnSettings)>,
    cancellation_token: &CancellationToken,
) -> CodexResult<Option<PreSamplingCompactionReason>> {
    if check_previous_model
        && maybe_run_model_transition_compact(
            sess,
            turn_context,
            client_session,
            completed_model_transition,
            cancellation_token,
        )
        .await?
    {
        return Ok(Some(PreSamplingCompactionReason::ModelTransition));
    }
    if check_previous_model && turn_context.config.completed_tool_history_projection {
        retire_consumed_tool_outputs_for_model_switch(sess, turn_context, cancellation_token).await;
    }
    Ok(None)
}

#[instrument(target = "codex_core::session::turn", level = "trace", skip_all)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_pending_input_pre_sampling_compact(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    client_session: &mut ModelClientSession,
    step_context: Arc<StepContext>,
    selected_skill_invocations: &[SkillInvocation],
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
    if token_status
        .auto_compact_scope_limit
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
            soft_limit = ?token_status.auto_compact_scope_limit,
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
        selected_skill_invocations,
        client_session,
        /*prefetched_world_state*/ None,
        CompactionReason::ContextLimit,
        CompactionPhase::PreTurn,
        // This trigger is the local projection of the next prompt, not a
        // provider rejection, so free retirement of consumed results is tried
        // first against that same projection.
        ConsumedOutputRetirement::Eligible {
            projected_pressure: Some(projected_prompt_pressure),
        },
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
        tokens = tokens.saturating_add(crate::context_manager::estimate_item_token_count(item));
        if tokens >= FINAL_ANSWER_TOKEN_RESERVE {
            return None;
        }
    }
    None
}

/// Returns true only when both turns declare compaction compatibility hashes and they differ.
/// A missing hash does not provide enough information to trigger compaction.
fn comp_hash_changed(previous: Option<&str>, current: Option<&str>) -> bool {
    previous
        .zip(current)
        .is_some_and(|(previous, current)| previous != current)
}

/// Compacts on the current model when changing compaction compatibility or switching
/// to a smaller context window under pressure.
///
/// Returns an error if required model metadata or compaction is unavailable.
async fn maybe_run_model_transition_compact(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    client_session: &mut ModelClientSession,
    completed_model_transition: &mut Option<(PreviousTurnSettings, PreviousTurnSettings)>,
    cancellation_token: &CancellationToken,
) -> CodexResult<bool> {
    let Some(previous_turn_settings) = sess.previous_turn_settings().await else {
        return Ok(false);
    };
    let transition = (
        previous_turn_settings.clone(),
        PreviousTurnSettings {
            model: turn_context.model_info.slug.clone(),
            comp_hash: turn_context.model_info.comp_hash.clone(),
        },
    );
    // The publication owner retries stale plans without publishing new previous
    // turn settings. Remember only successful maintenance for this exact model /
    // hash transition across both inner and outer planning retries.
    if completed_model_transition.as_ref() == Some(&transition) {
        tracing::debug!(target: "codex_core::session::turn",
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "model_transition_reused",
            planning_generation = sess.services.planning_generation(),
            "pending-turn maintenance observation"
        );
        return Ok(false);
    }
    let should_compact_for_comp_hash_change = comp_hash_changed(
        previous_turn_settings.comp_hash.as_deref(),
        turn_context.model_info.comp_hash.as_deref(),
    );
    let previous_model = previous_turn_settings.model;
    if !should_compact_for_comp_hash_change && previous_model == turn_context.model_info.slug {
        return Ok(false);
    }
    let downshift_window = if previous_model != turn_context.model_info.slug {
        let config = &turn_context.config;
        let previous = sess.services.models_manager
            .get_model_info(
                &previous_model,
                &config.to_models_manager_config(),
                config.http_client_factory(),
            )
            .await?;
        turn_context.model_context_window().filter(|new_window| {
            previous.effective_context_window()
                .is_some_and(|old_window| old_window > *new_window)
        })
    } else {
        None
    };
    if should_compact_for_comp_hash_change {
        let step_context = sess
            .capture_step_context(Arc::clone(turn_context))
            .await?;
        let diagnostic_started = tracing::enabled!(tracing::Level::DEBUG)
            .then(std::time::Instant::now);
        tracing::debug!(target: "codex_core::session::turn",
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "model_transition_started",
            reason = "comp_hash_changed",
            "pending-turn maintenance observation"
        );
        run_auto_compact(
            sess,
            step_context,
            /*selected_skill_invocations*/ &[],
            client_session,
            /*prefetched_world_state*/ None,
            CompactionReason::CompHashChanged,
            CompactionPhase::PreTurn,
            // Compaction here re-establishes compatibility with a changed
            // prompt, not window headroom; retiring outputs cannot do that.
            ConsumedOutputRetirement::Unavailable,
            cancellation_token,
        )
        .await?;
        // Compatibility and a smaller window can require maintenance together.
        // The compatibility reason takes precedence, not its fit contract.
        if downshift_window.is_some() {
            validate_downshift_compaction_budget(sess, turn_context, cancellation_token).await?;
        }
        *completed_model_transition = Some(transition);
        tracing::debug!(target: "codex_core::session::turn",
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "model_transition_completed",
            reason = "comp_hash_changed",
            elapsed_us = diagnostic_started.map(|started| started.elapsed().as_micros() as u64),
            "pending-turn maintenance observation"
        );
        return Ok(true);
    }

    let Some(new_context_window) = downshift_window else {
        return Ok(false);
    };
    let active_context_tokens = sess.get_total_token_usage().await;
    let downshift_limit_reached = match turn_context
        .config
        .model_auto_compact_token_limit_scope
    {
        AutoCompactTokenLimitScope::Total => {
            let new_auto_compact_limit = turn_context
                .model_info
                .auto_compact_token_limit()
                .unwrap_or(i64::MAX);
            active_context_tokens > new_auto_compact_limit
                || active_context_tokens >= new_context_window
        }
        AutoCompactTokenLimitScope::BodyAfterPrefix => active_context_tokens >= new_context_window,
    };
    if downshift_limit_reached {
        let step_context = sess
            .capture_step_context(Arc::clone(turn_context))
            .await?;
        let diagnostic_started = tracing::enabled!(tracing::Level::DEBUG)
            .then(std::time::Instant::now);
        tracing::debug!(target: "codex_core::session::turn",
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "model_transition_started",
            reason = "model_downshift",
            "pending-turn maintenance observation"
        );
        run_auto_compact(
            sess,
            step_context,
            /*selected_skill_invocations*/ &[],
            client_session,
            /*prefetched_world_state*/ None,
            CompactionReason::ModelDownshift,
            CompactionPhase::PreTurn,
            // The smaller model needs a summary sized for its own window, which
            // retiring consumed results to pins does not establish.
            ConsumedOutputRetirement::Unavailable,
            cancellation_token,
        )
        .await?;
        validate_downshift_compaction_budget(sess, turn_context, cancellation_token).await?;
        *completed_model_transition = Some(transition);
        tracing::debug!(target: "codex_core::session::turn",
            turn_id = %turn_context.sub_id,
            thread_id = %sess.thread_id,
            maintenance_event = "model_transition_completed",
            reason = "model_downshift",
            elapsed_us = diagnostic_started.map(|started| started.elapsed().as_micros() as u64),
            "pending-turn maintenance observation"
        );
        return Ok(true);
    }
    Ok(false)
}

/// Check the next request after the checkpoint commits. Pending planning and
/// prepared admission still own the limits of the complete next request.
async fn validate_downshift_compaction_budget(
    sess: &Session,
    turn_context: &TurnContext,
    cancellation_token: &CancellationToken,
) -> CodexResult<()> {
    if cancellation_token.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    let status = context_window::context_window_token_status(sess, turn_context).await;
    if cancellation_token.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    if status.token_limit_reached {
        return Err(CodexErr::Fatal(format!(
            "The remote checkpoint was saved, but continuation would exceed the token limit for {}. Reduce context or start a new task.",
            turn_context.model_info.slug,
        )));
    }
    Ok(())
}

/// Outputs first consumed by the newest generations stay inline as the active
/// working set when consumed results are retired under context pressure.
const CONTEXT_PRESSURE_KEPT_GENERATIONS: usize = 3;
/// Routine soft-limit retirement must reclaim at least this share of the band
/// between the automatic-compaction limit and its two-thirds target (a
/// twenty-fourth of the limit). In recorded sessions every smaller relief was
/// back at the limit within sixteen requests, usually two, each re-read up to
/// the whole history uncached, and the summary followed regardless.
const ROUTINE_SOFT_RETIREMENT_MIN_RECLAIM_DIVISOR: i64 = 8;

// Demand substantial absolute and relative savings before rewriting an old prefix.
// In particular, switching back may still find the old model's prefix warm.
const MODEL_SWITCH_MIN_CONTEXT_TOKENS: i64 = 65_536;
const MODEL_SWITCH_MIN_SAVED_TOKENS: i64 = 16_384;
const MODEL_SWITCH_MIN_SAVED_DIVISOR: i64 = 5;

/// After required model-transition compaction has had its chance, shorten a
/// large switch request without a summary or borrowed provider response state.
/// Keep the same working set, eligibility, and exact pins as routine retirement.
async fn retire_consumed_tool_outputs_for_model_switch(
    sess: &Session,
    turn_context: &TurnContext,
    cancellation_token: &CancellationToken,
) {
    if cancellation_token.is_cancelled()
        || sess
            .previous_turn_settings()
            .await
            .is_none_or(|previous| previous.model == turn_context.model_info.slug)
    {
        return;
    }
    let history = sess.clone_history().await;
    let modalities = &turn_context.model_info.input_modalities;
    let instructions = turn_context.base_instructions.as_ref();
    let Some(before) = history.estimate_token_count(modalities, instructions) else {
        return;
    };
    if before < MODEL_SWITCH_MIN_CONTEXT_TOKENS {
        return;
    }
    let (call_ids, _, decisions) = history.pressure_retirement_decision(
        CONTEXT_PRESSURE_KEPT_GENERATIONS,
        /*target_tokens*/ u64::MAX,
    );
    if call_ids.is_empty() {
        return;
    }
    let mut observation = RetirementAttemptObservation::new(
        sess,
        turn_context,
        "model_switch",
        /*projected*/ false,
        CONTEXT_PRESSURE_KEPT_GENERATIONS,
    );
    observation.output_decisions = decisions;
    observation.selected_outputs = call_ids.len();
    observation.supporting_state = serde_json::json!({ "estimated_context_before": before });
    let checkpoint = crate::tool_history::pressure_retirement_checkpoint(
        &call_ids,
        crate::tool_history::PressureRetirementTrigger::ModelSwitch,
        observation.checkpoint_evidence(),
    );
    let mut projected = history.clone();
    projected.record_items(
        std::iter::once(&checkpoint),
        turn_context.model_info.truncation_policy.into(),
    );
    let Some(after) = projected.estimate_token_count(modalities, instructions) else {
        observation.outcome = "estimate_unavailable";
        return;
    };
    let saved = before.saturating_sub(after);
    observation.estimate_available = true;
    observation.estimated_saved_tokens = saved;
    if saved < MODEL_SWITCH_MIN_SAVED_TOKENS
        || saved.saturating_mul(MODEL_SWITCH_MIN_SAVED_DIVISOR) < before
    {
        observation.outcome = "insufficient_reclaim";
        return;
    }
    let calibrated_saved = sess
        .calibrated_prompt_tokens(turn_context, before)
        .await
        .saturating_sub(sess.calibrated_prompt_tokens(turn_context, after).await);
    drop(projected);
    match sess
        .record_retirement_checkpoint(turn_context, checkpoint, history, calibrated_saved, cancellation_token)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            observation.outcome = "cancelled_or_stale";
            return;
        }
        Err(error) => {
            warn!(target: "codex_core::session::turn", %error, "model-switch retirement was not recorded; leaving history unchanged");
            observation.outcome = "publication_failed";
            return;
        }
    }
    sess.send_token_count_event(turn_context).await;
    observation.published = true;
    observation.outcome = "retired";
}

/// Steady-state ceiling for proactive retirement, as a fraction of the
/// automatic-compaction limit.
///
/// `retire_consumed_tool_outputs_for_context_pressure` already retires down to
/// `limit * 2 / 3` once the limit is reached, so reusing that same fraction
/// here changes only *when* retirement runs, never which outputs qualify.
const PROACTIVE_RETIREMENT_TARGET_NUMERATOR: i64 = 2;
const PROACTIVE_RETIREMENT_TARGET_DENOMINATOR: i64 = 3;

/// Price of a cached input token as a fraction of an uncached one. OpenAI's
/// published API pricing bills cached input for the GPT-5 family at a tenth of
/// the uncached rate; the harness has no pricing for the model in use.
///
/// A model with a higher ratio would justify retiring somewhat earlier than
/// this assumes; the automatic-compaction limit still retires regardless.
const CACHED_INPUT_COST_NUMERATOR: u128 = 1;
const CACHED_INPUT_COST_DENOMINATOR: u128 = 10;

/// The Pro Max weekly calibration for Astra weights cached input at
/// 1 / 21.84 = 25 / 546. Do not extrapolate it to other plans or models.
/// The published Codex credit rate card (read 2026-12-10) bills cached input
/// at a twentieth of the uncached rate for the GPT-6.1 and GPT-6.2 models and
/// at a tenth for the other text models it lists. A cheaper cached token makes
/// keeping outputs cheaper and the rewrite relatively dearer, so those models
/// retire later. Models the card does not name keep the tenth.
fn cached_input_cost_ratio(turn_context: &TurnContext) -> (u128, u128) {
    let model_slug = turn_context.model_info.slug.as_str();
    if model_slug == "gpt-6.3-astra"
        && turn_context.auth_manager.as_ref()
            .and_then(|manager| manager.auth_cached())
            .and_then(|auth| auth.account_plan_type())
            == Some(codex_protocol::account::PlanType::ProMax)
    {
        (25, 546)
    } else if model_slug.starts_with("gpt-6.1") || model_slug.starts_with("gpt-6.2") {
        (1, 20)
    } else {
        (CACHED_INPUT_COST_NUMERATOR, CACHED_INPUT_COST_DENOMINATOR)
    }
}

/// Retires consumed tool results above the steady-state ceiling once
/// re-sending them has cost more than the cache miss retiring them causes,
/// instead of waiting for the automatic-compaction limit.
///
/// This is the same exact, recoverable retirement the compaction path already
/// performs: `read_tool_output` still returns the original bytes for every
/// retired output, and no output is retired here that the limit-triggered
/// path would have kept. Only the trigger point differs.
///
/// Retirement replaces the oldest consumed outputs with pins, so the next
/// prompt diverges from every earlier one near the start of history. Recorded
/// sessions show the provider then reuses only the fixed prompt prefix: the
/// whole remaining history is re-read uncached, which costs `(1 - c)` per
/// token more than reading it from cache, where `c` is the cached price ratio.
/// Keeping the outputs instead costs `c` per retirable token on every request
/// that re-sends them. Each check charges the request that just completed for
/// what it re-sent, and retirement runs once those charges pay for the re-read:
/// the break-even rule for a rent-or-buy decision. With steady growth it
/// retires batches of about `sqrt(2 * (1 - c) * rewritten * growth / c)`
/// tokens, so a session that would otherwise rewrite its whole history for a
/// small saving every few requests leaves retirement to the limit instead.
///
/// Returns true when retirement ran, so the caller can refresh the token
/// status it based later decisions on.
pub(super) async fn retire_consumed_tool_outputs_before_limit(
    sess: &Session,
    turn_context: &TurnContext,
    delivered: Option<&[ResponseItem]>,
    cold_boundary: bool,
    cancellation_token: &CancellationToken,
) -> bool {
    if cancellation_token.is_cancelled() {
        return false;
    }
    let mut observation = RetirementAttemptObservation::new(
        sess,
        turn_context,
        "proactive",
        false,
        CONTEXT_PRESSURE_KEPT_GENERATIONS,
    );
    let status = context_window::context_window_token_status(sess, turn_context).await;
    observation.observe_status(&status, status.active_context_tokens);
    // Only the soft automatic-compaction scope defines a steady state. Without
    // it there is no limit to stay below, and the limit-triggered path remains
    // the only owner of retirement.
    let Some(limit) = status.auto_compact_scope_limit.filter(|limit| *limit > 0) else {
        observation.outcome = "no_limit";
        return false;
    };
    let target = limit.saturating_mul(PROACTIVE_RETIREMENT_TARGET_NUMERATOR)
        / PROACTIVE_RETIREMENT_TARGET_DENOMINATOR;
    let excess =
        u64::try_from(status.auto_compact_scope_tokens.saturating_sub(target)).unwrap_or(0);
    let (call_ids, saved, history) = {
        let mut state = sess.state.lock().await;
        let (call_ids, saved, decisions) = if excess == 0 {
            (Vec::new(), 0, serde_json::Value::Null)
        } else {
            state
                .history
                .pressure_retirement_decision(CONTEXT_PRESSURE_KEPT_GENERATIONS, excess)
        };
        observation.output_decisions = decisions;
        if call_ids.is_empty() || saved == 0 {
            // No request is re-sending retirable outputs, so no charge accrues.
            state.proactive_retirement_rent_by_call.clear();
            observation.outcome = if excess == 0 {
                "below_target"
            } else {
                "no_eligible_outputs"
            };
            return false;
        }
        (call_ids, saved, state.history.clone())
    };
    let Some(delivered) = delivered else {
        observation.outcome = "logical_prompt_unavailable";
        return false;
    };
    let charged = history
        .tool_history_state_ref()
        .pressure_retirement_rent(&call_ids, history.raw_items(), delivered);
    let charged_this_request = charged.values().copied().fold(0_u64, u64::saturating_add);
    let carried = {
        let mut state = sess.state.lock().await;
        let rent = &mut state.proactive_retirement_rent_by_call;
        let selected: HashSet<&str> = call_ids.iter().map(String::as_str).collect();
        // A changed selection cannot spend rent accrued by outputs it keeps.
        rent.retain(|id, _| selected.contains(id.as_str()));
        for (id, amount) in charged {
            let existing = rent.entry(id.to_owned()).or_default();
            *existing = existing.saturating_add(amount);
        }
        rent.values().copied().fold(0_u64, u64::saturating_add)
    };
    observation.selected_outputs = call_ids.len();
    // Instructions and tool schemas stay cached across the rewrite; the clone
    // shares item storage, so estimating outside the lock copies nothing.
    let Some(history_tokens) = history.estimate_prepared_token_count_with_base_instructions(
        &turn_context.model_info.input_modalities,
        &BaseInstructions {
            text: String::new(),
        },
    ) else {
        observation.outcome = "estimate_unavailable";
        return false;
    };
    let rewritten = u64::try_from(history_tokens)
        .unwrap_or(0)
        .saturating_sub(saved);
    let headroom =
        u64::try_from(limit.saturating_sub(status.auto_compact_scope_tokens)).unwrap_or(0);
    let (cached_cost_numerator, cached_cost_denominator) =
        cached_input_cost_ratio(turn_context);
    observation.supporting_state = serde_json::json!({
        "target_tokens":target, "excess_tokens":excess,
        "cold_boundary":cold_boundary,
        "headroom_tokens":headroom,
        "carried_tokens":carried, "rewritten_tokens":rewritten,
        "charged_this_request_tokens":charged_this_request,
        "selection_saved_tokens_estimate":saved,
        "cached_cost_numerator":cached_cost_numerator,
        "cached_cost_denominator":cached_cost_denominator,
    });
    let rent_covers_rewrite = |rent: u64, suffix: u64| {
        // A long-idle continuation already requires rotation and likely
        // replay. Coalesce that boundary, not ordinary uncertain reconnects.
        cold_boundary || u128::from(rent) * cached_cost_numerator
            >= u128::from(suffix) * (cached_cost_denominator - cached_cost_numerator)
    };
    if !rent_covers_rewrite(carried, rewritten) {
        trace!(target: "codex_core::session::turn",
            carried_tokens = carried,
            estimated_saved_tokens = saved,
            rewritten_tokens = rewritten,
            "deferring proactive context retirement until re-sending the outputs costs more than the cache miss"
        );
        observation.outcome = "not_cost_effective";
        return false;
    }
    // Only try a later cut once the default batch is ready to publish.
    // Compare the pin projections: evicted arguments and reasoning retirement
    // can move the first divergent item earlier than the first replaced result.
    let (ids, estimate, decisions) = history.pressure_retirement_later_cut(
        CONTEXT_PRESSURE_KEPT_GENERATIONS, excess, &call_ids[0], call_ids.len(),
    );
    let call_ids = if !ids.is_empty() && estimate >= excess && ids.len() <= call_ids.len() {
        let project = |ids: &[String]| {
            let mut projected = history.clone();
            let checkpoint = crate::tool_history::pressure_retirement_checkpoint(
                ids,
                crate::tool_history::PressureRetirementTrigger::Proactive,
                history.reasoning_retirement_evidence(serde_json::Value::Null),
            );
            projected.record_items(
                std::iter::once(&checkpoint),
                turn_context.model_info.truncation_policy.into(),
            );
            projected
        };
        let modalities = &turn_context.model_info.input_modalities;
        let (baseline_prefix, baseline_tokens, baseline_suffix) =
            history.retirement_sampling_rewrite(&project(&call_ids), modalities);
        let (later_prefix, later_tokens, later_suffix) =
            history.retirement_sampling_rewrite(&project(&ids), modalities);
        // A later cut cannot spend rent paid by the output it leaves inline.
        let later_carried = {
            let state = sess.state.lock().await;
            ids.iter()
                .filter_map(|id| state.proactive_retirement_rent_by_call.get(id))
                .copied()
                .fold(0_u64, u64::saturating_add)
        };
        if later_prefix > baseline_prefix
            && later_tokens <= baseline_tokens
            && later_suffix < baseline_suffix
            && rent_covers_rewrite(later_carried, later_suffix)
        {
            observation.output_decisions = decisions;
            observation.selected_outputs = ids.len();
            observation.supporting_state["selection_saved_tokens_estimate"] = saved.min(estimate).into();
            observation.supporting_state["later_cut"] = serde_json::json!({
                "baseline_shared_prefix_items":baseline_prefix,
                "shared_prefix_items":later_prefix,
                "baseline_prompt_tokens_estimate":baseline_tokens,
                "prompt_tokens_estimate":later_tokens,
                "carried_tokens":later_carried,
                "rewritten_tokens_estimate":later_suffix,
            });
            ids
        } else {
            call_ids
        }
    } else {
        call_ids
    };
    let checkpoint = crate::tool_history::pressure_retirement_checkpoint(
        &call_ids,
        crate::tool_history::PressureRetirementTrigger::Proactive,
        history.reasoning_retirement_evidence(observation.checkpoint_evidence()),
    );
    // Selection prices individual outputs. Accounting must price the actual
    // sampling rewrite, including the exact checkpoint we are about to publish.
    let modalities = &turn_context.model_info.input_modalities;
    let instructions = turn_context.base_instructions.as_ref();
    let Some(before) = history.estimate_token_count(modalities, instructions) else {
        observation.outcome = "estimate_unavailable";
        return false;
    };
    let mut projected = history.clone();
    projected.record_items(
        std::iter::once(&checkpoint),
        turn_context.model_info.truncation_policy.into(),
    );
    let Some(after) = projected.estimate_token_count(modalities, instructions) else {
        observation.outcome = "estimate_unavailable";
        return false;
    };
    let saved_tokens = {
        let state = sess.state.lock().await;
        let calibrate = |local| state.prompt_token_calibration.estimate(
            &turn_context.model_info.slug,
            local,
        );
        calibrate(before).saturating_sub(calibrate(after))
    };
    observation.estimate_available = true;
    observation.estimated_saved_tokens = saved_tokens;
    if saved_tokens <= 0 {
        observation.outcome = "insufficient_reclaim";
        return false;
    }
    drop(projected);
    match sess
        .record_retirement_checkpoint(turn_context, checkpoint, history, saved_tokens, cancellation_token)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            observation.outcome = "cancelled_or_stale";
            return false;
        }
        Err(error) => {
            // The limit-triggered path still owns this history later.
            warn!(target: "codex_core::session::turn", %error, "proactive context retirement was not recorded; leaving history unchanged");
            observation.outcome = "publication_failed";
            return false;
        }
    }
    observation.published = true;
    sess.send_token_count_event(turn_context).await;
    info!(target: "codex_core::session::turn",
        retired_outputs = call_ids.len(),
        estimated_saved_tokens = saved_tokens,
        carried_tokens = carried,
        rewritten_tokens = rewritten,
        auto_compact_scope_tokens = status.auto_compact_scope_tokens,
        target,
        "retired consumed tool outputs before reaching the compaction limit"
    );
    observation.outcome = "retired";
    true
}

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
    /// limit, which a spawned agent's compaction budget does not count.
    RoutineRetirement,
    /// Retired past the kept generations after a summary failed. This spends
    /// the worker's context budget but does not apply a summary or replacement.
    /// Summarized or replaced history.
    Compaction,
}

impl ContextPressureRelief {
    pub(super) fn counts_as_context_pressure_event(self) -> bool {
        self != Self::RoutineRetirement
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
    trigger: &'static str,
    outcome: &'static str,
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
        trigger: &'static str,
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
            outcome: "cancelled_or_abandoned",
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

    fn checkpoint_evidence(&self) -> serde_json::Value {
        let outputs = self.output_decisions["rows"].as_array().into_iter().flatten()
            .filter(|row| row["reason"] == "selected").collect::<Vec<_>>();
        serde_json::json!({
            "version":1, "event_id":self.event_id,
            "trigger":self.trigger, "kept_generations":self.kept_generations,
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
            "trigger":self.trigger, "outcome":self.outcome, "published":self.published,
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
                trigger = self.trigger,
                outcome = self.outcome,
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

/// Retires consumed tool results to their recovery pins; read_tool_output
/// still recovers their exact bytes. Returns true when that alone brings the
/// context under both its automatic-compaction and physical window limits,
/// so the LLM summary is unnecessary. An insufficient candidate, including
/// routine soft relief below `ROUTINE_SOFT_RETIREMENT_MIN_RECLAIM_DIVISOR`'s
/// floor, is left for remote compaction; if new history arrives during
/// publication, valid pins remain and compaction follows.
///
/// `projected_pressure` is the next prompt's absolute projection when the
/// caller triggered on it instead of on live usage. Retirement must clear the
/// same pressure its caller measured: a pre-turn caller that triggered on the
/// projected prompt would otherwise discount only live usage, report that the
/// prompt fits, and send an overflowing request whose retry is a hard planning
/// failure.
async fn retire_consumed_tool_outputs_for_context_pressure(
    sess: &Session,
    turn_context: &TurnContext,
    kept_generations: usize,
    projected_pressure: Option<ProjectedPromptPressure>,
    cancellation_token: &CancellationToken,
) -> bool {
    if cancellation_token.is_cancelled() {
        return false;
    }
    let mut observation = RetirementAttemptObservation::new(
        sess,
        turn_context,
        "context_limit",
        projected_pressure.is_some(),
        kept_generations,
    );
    let status = match projected_pressure {
        Some(pressure) => {
            context_window::projected_context_window_token_status(
                sess,
                turn_context,
                pressure.total_tokens,
                pressure.auto_compact_scope_tokens,
            )
            .await
        }
        None => context_window::context_window_token_status(sess, turn_context).await,
    };
    let pressure_tokens = projected_pressure.map_or(status.active_context_tokens, |pressure| {
        pressure.total_tokens
    });
    observation.observe_status(&status, pressure_tokens);
    let Some(limit) = status.auto_compact_scope_limit.filter(|limit| *limit > 0) else {
        observation.outcome = "no_limit";
        return false;
    };
    // Aim well below the soft limit, but also select enough to put the same
    // live or projected total strictly below the physical window.
    let target = limit.saturating_mul(2) / 3;
    let soft_reclaim = u64::try_from(status.auto_compact_scope_tokens.saturating_sub(target))
        .unwrap_or(0);
    let hard_reclaim = status
        .full_context_window_limit
        .filter(|full| pressure_tokens >= *full)
        .map_or(0, |full| pressure_tokens.abs_diff(full).saturating_add(1));
    let excess = soft_reclaim.max(hard_reclaim);
    if excess == 0 {
        observation.outcome = "below_target";
        return false;
    }
    // Pins rewrite the prompt behind the provider's cached prefix, so the next
    // request re-reads the remaining history uncached. Routine soft relief
    // that only dips under the limit returns to it within a few requests and
    // repeats that rewrite until the summary runs anyway. Physical-window
    // relief and recovery after a failed summary keep any fitting reclaim.
    let minimum_reclaim = if hard_reclaim == 0 && kept_generations == CONTEXT_PRESSURE_KEPT_GENERATIONS {
        limit.saturating_sub(target) / ROUTINE_SOFT_RETIREMENT_MIN_RECLAIM_DIVISOR
    } else {
        0
    };
    let candidate = sess.clone_history().await;
    let (mut call_ids, selection_saved, decisions) =
        candidate.pressure_retirement_decision(kept_generations, excess);
    observation.output_decisions = decisions;
    observation.selected_outputs = call_ids.len();
    if call_ids.is_empty() {
        observation.outcome = "no_eligible_outputs";
        return false;
    }
    observation.supporting_state = serde_json::json!({"target_tokens":target, "excess_tokens":excess});
    let checkpoint_for = |ids: &[String], obs: &RetirementAttemptObservation<'_>| {
        crate::tool_history::pressure_retirement_checkpoint(
            ids,
            crate::tool_history::PressureRetirementTrigger::ContextLimit,
            candidate.reasoning_retirement_evidence(obs.checkpoint_evidence()),
        )
    };
    let mut checkpoint = checkpoint_for(&call_ids, &observation);
    let modalities = &turn_context.model_info.input_modalities;
    let instructions = turn_context.base_instructions.as_ref();
    let Some(before) = candidate.estimate_token_count(modalities, instructions) else {
        observation.outcome = "estimate_unavailable";
        return false;
    };
    let prepare = |checkpoint: &ResponseItem| {
        let mut rewritten = candidate.clone();
        rewritten.record_items(
            std::iter::once(checkpoint),
            turn_context.model_info.truncation_policy.into(),
        );
        let tokens = rewritten.estimate_token_count(modalities, instructions)?;
        Some((rewritten, tokens))
    };
    let Some((baseline_rewrite, after)) = prepare(&checkpoint) else {
        observation.outcome = "estimate_unavailable";
        return false;
    };
    // Score the actual pin-and-checkpoint projection with the existing
    // calibrated estimator and both of the triggering pressure limits.
    let calibrated_before = sess.calibrated_prompt_tokens(turn_context, before).await;
    let mut saved = calibrated_before
        .saturating_sub(sess.calibrated_prompt_tokens(turn_context, after).await);
    observation.estimate_available = true;
    observation.estimated_saved_tokens = saved;
    let fits = |saved: i64| {
        saved > 0 && saved >= minimum_reclaim
            && status.auto_compact_scope_tokens.saturating_sub(saved) < limit
            && status.full_context_window_limit
                .is_none_or(|full| pressure_tokens.saturating_sub(saved) < full)
    };
    if !fits(saved) {
        // Published checkpoints keep their existing evidence; only a refused
        // attempt records the floor it was measured against.
        if minimum_reclaim > 0 {
            observation.supporting_state["minimum_reclaim_tokens"] = minimum_reclaim.into();
        }
        observation.outcome = "insufficient_reclaim";
        return false;
    }
    // A fitting physical-window batch may also have a later cut. Preserve
    // its full reclaim, including overshoot, before comparing the prefix.
    // Pending inputs are replanned after relief; never relax their admission.
    let hard_limit = hard_reclaim > 0;
    let trial_target = if hard_limit { excess.max(selection_saved) } else { excess };
    let required_saving = if hard_limit { saved } else { saved.min(soft_reclaim as i64) };
    let scope_has_baseline = match turn_context.config.model_auto_compact_token_limit_scope {
        AutoCompactTokenLimitScope::Total => true,
        AutoCompactTokenLimitScope::BodyAfterPrefix => {
            status.auto_compact_window_prefill_tokens.is_some()
        }
    };
    if (projected_pressure.is_none() || hard_limit)
        && kept_generations == CONTEXT_PRESSURE_KEPT_GENERATIONS
        && scope_has_baseline
        && !cancellation_token.is_cancelled()
    {
        let (ids, estimate, decisions) = candidate.pressure_retirement_later_cut(
            kept_generations, trial_target, &call_ids[0], call_ids.len(),
        );
        if !ids.is_empty() && ids.len() <= call_ids.len() && estimate >= trial_target {
            let baseline_decisions = std::mem::replace(&mut observation.output_decisions, decisions);
            observation.selected_outputs = ids.len();
            let trial = checkpoint_for(&ids, &observation);
            let mut preferred = false;
            if let Some((rewritten, after_trial)) = prepare(&trial) {
                let trial_saved = calibrated_before.saturating_sub(
                    sess.calibrated_prompt_tokens(turn_context, after_trial).await,
                );
                // A later item boundary alone says nothing about the cost of
                // the remaining suffix. Keep the target headroom (or the
                // baseline's reclaim if already below target) as well.
                if fits(trial_saved) && trial_saved >= required_saving {
                    let (baseline_prefix, _, baseline_suffix) =
                        candidate.retirement_sampling_rewrite(&baseline_rewrite, modalities);
                    let (trial_prefix, _, trial_suffix) =
                        candidate.retirement_sampling_rewrite(&rewritten, modalities);
                    if trial_prefix > baseline_prefix && trial_suffix < baseline_suffix {
                        observation.supporting_state["later_cut"] = serde_json::json!({
                            "baseline_shared_prefix_items": baseline_prefix,
                            "shared_prefix_items": trial_prefix,
                            "baseline_rewritten_tokens_estimate": baseline_suffix,
                            "rewritten_tokens_estimate": trial_suffix,
                        });
                        // The persisted evidence adds to the prompt too. Qualify
                        // the exact checkpoint or leave the already-fitting baseline.
                        let final_checkpoint = checkpoint_for(&ids, &observation);
                        if let Some((_, final_after)) = prepare(&final_checkpoint) {
                            let final_saved = calibrated_before.saturating_sub(
                                sess.calibrated_prompt_tokens(turn_context, final_after).await,
                            );
                            if fits(final_saved) && final_saved >= required_saving {
                                call_ids = ids;
                                saved = final_saved;
                                observation.estimated_saved_tokens = saved;
                                checkpoint = final_checkpoint;
                                preferred = true;
                            }
                        }
                        if !preferred {
                            observation.supporting_state.as_object_mut()
                                .unwrap_or_else(|| unreachable!("retirement supporting state is an object"))
                                .remove("later_cut");
                        }
                    }
                }
            }
            if !preferred {
                observation.output_decisions = baseline_decisions;
                observation.selected_outputs = call_ids.len();
            }
        }
    }
    drop(baseline_rewrite);
    match sess.record_retirement_checkpoint(
        turn_context, checkpoint, candidate, saved, cancellation_token,
    ).await {
        Ok(true) => {}
        Ok(false) => {
            observation.outcome = "cancelled_or_stale";
            return false;
        }
        Err(error) => {
            warn!(target: "codex_core::session::turn", %error, "context-pressure retirement was not recorded; compacting instead");
            observation.outcome = "publication_failed";
            return false;
        }
    }
    observation.published = true;
    sess.send_token_count_event(turn_context).await;
    // Publication can admit new history while persistence is awaited. Do not
    // spend the caller's one relief opportunity on an overflowing committed
    // projection. The existing compactor can use these exact pins as-is.
    let Some(committed) = sess
        .clone_history()
        .await
        .estimate_token_count(&turn_context.model_info.input_modalities, turn_context.base_instructions.as_ref())
    else {
        observation.outcome = "committed_estimate_unavailable";
        return false;
    };
    let committed_saved = sess
        .calibrated_prompt_tokens(turn_context, before)
        .await
        .saturating_sub(sess.calibrated_prompt_tokens(turn_context, committed).await);
    if status
        .auto_compact_scope_tokens
        .saturating_sub(committed_saved)
        >= limit
        || status
            .full_context_window_limit
            .is_some_and(|full| pressure_tokens.saturating_sub(committed_saved) >= full)
    {
        observation.outcome = "committed_pressure_exceeded";
        return false;
    }
    info!(target: "codex_core::session::turn",
        retired_outputs = call_ids.len(),
        estimated_saved_tokens = saved,
        "retired consumed tool outputs instead of compacting"
    );
    observation.outcome = "retired";
    true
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
    selected_skill_invocations: &'a [SkillInvocation],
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
        let relief_row = |relief: &'static str| {
            serde_json::json!({
                "turn_id": turn_context.sub_id,
                "relief": relief,
                "branch": if relief == "retirement" { "routine_retirement" } else { "inline_remote" },
                "soft_basis": turn_context.config.model_auto_compact_token_limit_scope,
                "completed_tool_history_projection": turn_context.config.completed_tool_history_projection,
                "reason": reason,
                "phase": phase,
                "elapsed_ms": u64::try_from(relief_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            })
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
                sess.record_diagnostic("context_pressure_relief", relief_row("retirement"))
                    .await;
                Ok(ContextPressureRelief::RoutineRetirement)
            };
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
            "retirement did not clear pressure or was unavailable; invoking compaction"
        );
        // Automatic compaction restores initial context. Reuse a snapshot already
        // captured by the caller, or capture one before dispatching compaction.
        let world_state = match prefetched_world_state {
            Some(world_state) => world_state,
            None => Arc::new(sess.build_world_state_for_step(step_context.as_ref()).await),
        };
        emit_compact_metric(&sess.services.session_telemetry, /*manual*/ false);
        run_inline_remote_auto_compact_task(
            sess,
            &step_context,
            selected_skill_invocations,
            client_session,
            &world_state,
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
                branch = "inline_remote",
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
        sess.record_diagnostic("context_pressure_relief", relief_row("compaction"))
            .await;
        Ok(ContextPressureRelief::Compaction)
    })
}
