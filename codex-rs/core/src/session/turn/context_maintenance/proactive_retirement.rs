//! Retire eligible tool outputs before reaching the limit or after changing models.

use std::collections::HashSet;

use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ResponseItem;
use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing::trace;
use tracing::warn;

use crate::session::context_window;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

use super::CONTEXT_PRESSURE_KEPT_GENERATIONS;
use super::RetirementAttemptObservation;

// Demand substantial absolute and relative savings before rewriting an old prefix.
// In particular, switching back may still find the old model's prefix warm.
const MODEL_SWITCH_MIN_CONTEXT_TOKENS: i64 = 65_536;
const MODEL_SWITCH_MIN_SAVED_TOKENS: i64 = 16_384;
const MODEL_SWITCH_MIN_SAVED_DIVISOR: i64 = 5;

/// After required model-transition compaction has had its chance, shorten a
/// large switch request without a summary or borrowed provider response state.
/// Keep the same working set, eligibility, and exact pins as routine retirement.
pub(super) async fn retire_consumed_tool_outputs_for_model_switch(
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

/// Price of a cached input token as a fraction of an uncached one. OpenAI's
/// published API pricing bills cached input for the GPT-5 family at a tenth of
/// the uncached rate; the harness has no pricing for the model in use.
///
/// A model with a higher ratio would justify retiring somewhat earlier than
/// this assumes; the automatic-compaction limit still retires regardless.
const CACHED_INPUT_COST_NUMERATOR: u128 = 1;
const CACHED_INPUT_COST_DENOMINATOR: u128 = 10;

/// Astra Standard weights cached input at 1/20 on Pro and Pro Max.
/// This is a rewrite-cost estimate, not a claim of observed account usage.
/// The published Codex credit rate card (read 2026-12-10) bills cached input
/// at a twentieth of the uncached rate for the GPT-6.1 and GPT-6.2 models and
/// at a tenth for the other text models it lists. A cheaper cached token makes
/// keeping outputs cheaper and the rewrite relatively dearer, so those models
/// retire later. Models the card does not name keep the tenth.
fn cached_input_cost_ratio(turn_context: &TurnContext) -> (u128, u128) {
    let model_slug = turn_context.model_info.slug.as_str();
    let astra = model_slug == "gpt-6.3-astra"
        && matches!(
            turn_context.auth_manager.as_ref()
                .and_then(|manager| manager.auth_cached())
                .and_then(|auth| auth.account_plan_type()),
            Some(codex_protocol::account::PlanType::Pro | codex_protocol::account::PlanType::ProMax)
        );
    if astra || model_slug.starts_with("gpt-6.1") || model_slug.starts_with("gpt-6.2") {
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
pub(in crate::session::turn) async fn retire_consumed_tool_outputs_before_limit(
    sess: &Session,
    turn_context: &TurnContext,
    delivered: Option<&[ResponseItem]>,
    cold_boundary: bool,
    cell_output_starved: bool,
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
    let target = super::retirement_target(limit);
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
    let mut carried = {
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
    let mut rewritten = u64::try_from(history_tokens)
        .unwrap_or(0)
        .saturating_sub(saved);
    let scope_headroom =
        u64::try_from(limit.saturating_sub(status.auto_compact_scope_tokens)).unwrap_or(0);
    let physical_headroom = status.full_context_window_limit
        .filter(|window| *window > 0)
        .map(|window| u64::try_from(window.saturating_sub(status.active_context_tokens)).unwrap_or(0));
    let headroom = physical_headroom.map_or(scope_headroom, |room| room.min(scope_headroom));
    // A truncated continuation with less room than a recovery notice
    // cannot pay down rent by repeatedly asking for its omitted output.
    // Only bypass the economic deferral for observed physical pressure,
    // not for an explicitly tiny configured cap or ordinary short replies.
    let notice = crate::tools::code_mode::CELL_RECOVERY_NOTICE_RESERVE_TOKENS;
    let recovery_pressure = cell_output_starved
        && physical_headroom.is_some_and(|room| room / 2 < notice as u64)
        && turn_context.config.tool_output_token_limit.is_none_or(|limit| limit >= notice);
    let (cached_cost_numerator, cached_cost_denominator) =
        cached_input_cost_ratio(turn_context);
    observation.supporting_state = serde_json::json!({
        "target_tokens":target, "excess_tokens":excess,
        "cold_boundary":cold_boundary,
        "headroom_tokens":headroom,
        "scope_headroom_tokens":scope_headroom, "physical_headroom_tokens":physical_headroom,
        "recovery_pressure":recovery_pressure,
        "carried_tokens":carried, "rewritten_tokens":rewritten,
        "charged_this_request_tokens":charged_this_request,
        "selection_saved_tokens_estimate":saved,
        "cached_cost_numerator":cached_cost_numerator,
        "cached_cost_denominator":cached_cost_denominator,
    });
    let rent_covers_rewrite = |rent: u64, suffix: u64| {
        // A long-idle continuation already requires rotation and likely
        // replay. Coalesce that boundary, not ordinary uncertain reconnects.
        recovery_pressure || cold_boundary || u128::from(rent) * cached_cost_numerator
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
    let first_call = call_ids[0].clone();
    let max_calls = call_ids.len();
    let mut call_ids = call_ids;
    let mut selected_estimate = saved;
    for latest_suffix in [false, true] {
        if cancellation_token.is_cancelled() {
            return false;
        }
        let (ids, estimate, decisions) = if latest_suffix {
            history.pressure_retirement_suffix(
                CONTEXT_PRESSURE_KEPT_GENERATIONS, selected_estimate.max(excess), &first_call, max_calls,
            )
        } else {
            history.pressure_retirement_later_cut(
                CONTEXT_PRESSURE_KEPT_GENERATIONS, excess, &first_call, max_calls,
            )
        };
        if ids.is_empty() || ids == call_ids || estimate < excess || ids.len() > max_calls {
            continue;
        }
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
            // Pressure checkpoints are removed from the sampling projection;
            // the winning suffix is priced from the actual retained pins.
            observation.supporting_state["baseline_selection_saved_tokens_estimate"] = selected_estimate.into();
            observation.supporting_state["baseline_carried_tokens"] = carried.into();
            observation.supporting_state["baseline_rewritten_tokens"] = rewritten.into();
            observation.supporting_state["selection_saved_tokens_estimate"] = estimate.into();
            carried = later_carried;
            rewritten = later_suffix;
            observation.supporting_state["carried_tokens"] = carried.into();
            observation.supporting_state["rewritten_tokens"] = rewritten.into();
            observation.supporting_state["later_cut"] = serde_json::json!({
                "baseline_shared_prefix_items":baseline_prefix,
                "shared_prefix_items":later_prefix,
                "baseline_prompt_tokens_estimate":baseline_tokens,
                "prompt_tokens_estimate":later_tokens,
                "carried_tokens":later_carried,
                "rewritten_tokens_estimate":later_suffix,
            });
            selected_estimate = estimate;
            call_ids = ids;
        }
    }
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
    // A proactive cache rewrite must not itself force immediate compaction.
    if super::rewritten_history_reclaim(turn_context, &status, after) > 0 {
        observation.outcome = "rewrite_exceeds_limit";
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
