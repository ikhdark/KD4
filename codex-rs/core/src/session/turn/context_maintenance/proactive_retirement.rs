//! Retire eligible tool outputs before reaching the limit or after changing models.

use std::collections::HashSet;

use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing::trace;

use crate::client::ModelClientSession;
use crate::session::context_window;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

use super::CONTEXT_PRESSURE_KEPT_GENERATIONS;
use super::RetirementAttemptObservation;
use super::RetirementOutcome;
use super::formatted_estimate::FormattedEstimate;
use super::formatted_estimate::calibrated_savings;
use super::cached_input_price::cached_input_price;
use super::relief_economics::EarlyTrim;
use super::relief_ledger::ReliefPrediction;
use super::retirement_pricing::project_retirement_checkpoint;
use super::retirement_pricing::rewritten_history_reclaim;
use super::retirement_pricing::saves_enough;
use super::returned_share::expected_returned_share;

/// Retires consumed tool results once re-sending them has cost more than
/// retiring them will, instead of waiting for the automatic-compaction limit.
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
/// Some of the retired text is read again as well, and the recorded trims say
/// how much. Keeping the outputs instead costs `c` per retirable token on every
/// request that re-sends them. Each check charges the request that just
/// completed for what it re-sent, and retirement runs once those charges pay
/// for it: the break-even rule for a rent-or-buy decision.
///
/// A rewrite retires every eligible output, so every eligible output pays rent.
/// Charging only those above a steady-state ceiling, as this once did, let one
/// of 5,051 recorded checks retire anything.
///
/// Returns true when retirement ran, so the caller can refresh the token
/// status it based later decisions on.
pub(in crate::session::turn) async fn retire_consumed_tool_outputs_before_limit(
    sess: &Session,
    turn_context: &TurnContext,
    client_session: &ModelClientSession,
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
        crate::tool_history::PressureRetirementTrigger::Proactive,
        false,
    );
    let status = context_window::context_window_token_status(sess, turn_context).await;
    observation.observe_status(&status, status.active_context_tokens);
    // Without an automatic-compaction limit the limit-triggered path remains
    // the only owner of retirement.
    let Some(limit) = status.auto_compact_scope_limit.filter(|limit| *limit > 0) else {
        observation.outcome = RetirementOutcome::NoLimit;
        return false;
    };
    let history = sess.clone_history().await;
    let (call_ids, saved) =
        history.pressure_retirement_selection(CONTEXT_PRESSURE_KEPT_GENERATIONS, u64::MAX);
    if call_ids.is_empty() || saved == 0 {
        // No request is re-sending retirable outputs, so no charge accrues.
        sess.state.lock().await.proactive_retirement_rent_by_call.clear();
        observation.outcome = RetirementOutcome::NoEligibleOutputs;
        return false;
    }
    let Some(charged) = client_session.effective_retirement_rent(
        history.tool_history_state_ref(), &call_ids, history.raw_items(),
    ) else {
        observation.outcome = RetirementOutcome::LogicalPromptUnavailable;
        return false;
    };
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
    let physical_headroom = status.full_context_window_limit
        .filter(|window| *window > 0)
        .map(|window| u64::try_from(window.saturating_sub(status.active_context_tokens)).unwrap_or(0));
    // A truncated continuation with less room than a recovery notice
    // cannot pay down rent by repeatedly asking for its omitted output.
    // Only bypass the economic deferral for observed physical pressure,
    // not for ordinary short replies.
    let notice = crate::tools::code_mode::CELL_RECOVERY_NOTICE_RESERVE_TOKENS;
    let recovery_pressure = cell_output_starved
        && physical_headroom.is_some_and(|room| room / 2 < notice as u64);
    let saved_estimate = i64::try_from(saved).unwrap_or(i64::MAX);
    let cached_price = cached_input_price(turn_context);
    let rent = carried as f64 * cached_price;
    observation.supporting_state = serde_json::json!({
        "cold_boundary":cold_boundary,
        "scope_headroom_tokens":limit.saturating_sub(status.auto_compact_scope_tokens).max(0),
        "physical_headroom_tokens":physical_headroom,
        "recovery_pressure":recovery_pressure,
        "carried_tokens":carried,
        "charged_this_request_tokens":charged_this_request,
        "selection_saved_tokens_estimate":saved,
        "cached_price":cached_price, "rent":rent,
    });
    if !recovery_pressure {
        if !saves_enough(saved_estimate, status.active_context_tokens) {
            observation.outcome = RetirementOutcome::InsufficientReclaim;
            return false;
        }
        // A long-idle continuation already requires rotation and likely
        // replay. Coalesce that boundary, not ordinary uncertain reconnects.
        if !cold_boundary {
            // Instructions and tool schemas stay cached. A surviving duplicate
            // may need to carry the literal again.
            let rewritten = {
                let checkpoint = history.pressure_retirement_checkpoint(
                    &call_ids, observation.trigger, serde_json::Value::Null,
                );
                let projected = project_retirement_checkpoint(&history, turn_context, &checkpoint);
                FormattedEstimate::new(&projected, turn_context).history_tokens
            };
            let trim = EarlyTrim {
                saved_tokens: saved as f64,
                rewritten_tokens: rewritten as f64,
                prompt_tokens: status.active_context_tokens.saturating_sub(saved_estimate).max(0) as f64,
                returned_share: expected_returned_share(sess, turn_context, &history).await,
                cached_price,
            };
            let cost = trim.cost();
            observation.supporting_state["rewritten_tokens"] = rewritten.into();
            observation.supporting_state["returned_share"] = trim.returned_share.into();
            observation.supporting_state["trim_cost"] = cost.into();
            if rent < cost {
                trace!(target: "codex_core::session::turn",
                    carried_tokens = carried,
                    estimated_saved_tokens = saved,
                    rewritten_tokens = rewritten,
                    "deferring proactive context retirement until re-sending the outputs costs more than retiring them"
                );
                observation.outcome = RetirementOutcome::NotCostEffective;
                return false;
            }
        }
    }

    // The same selection, with the evidence that its checkpoint keeps.
    let (call_ids, _, decisions) =
        history.pressure_retirement_decision(CONTEXT_PRESSURE_KEPT_GENERATIONS, u64::MAX);
    observation.output_decisions = decisions;
    let checkpoint = history.pressure_retirement_checkpoint(
        &call_ids,
        observation.trigger,
        history.reasoning_retirement_evidence(observation.checkpoint_evidence()),
    );
    // Selection prices individual outputs. Accounting must price the actual
    // sampling rewrite, including the exact checkpoint we are about to publish.
    let before = FormattedEstimate::new(&history, turn_context).tokens;
    let projected = project_retirement_checkpoint(&history, turn_context, &checkpoint);
    let after = FormattedEstimate::new(&projected, turn_context);
    let Some(limit_tokens) = after.limit_tokens else {
        observation.outcome = RetirementOutcome::EstimateUnavailable;
        return false;
    };
    let saved_tokens = calibrated_savings(sess, turn_context, before, after.tokens).await;
    observation.estimate_available = true;
    observation.estimated_saved_tokens = saved_tokens;
    if saved_tokens <= 0 {
        observation.outcome = RetirementOutcome::InsufficientReclaim;
        return false;
    }
    // A proactive cache rewrite must not itself force immediate compaction.
    if rewritten_history_reclaim(turn_context, &status, limit_tokens) > 0 {
        observation.outcome = RetirementOutcome::RewriteExceedsLimit;
        return false;
    }
    drop(after);
    drop(projected);
    observation.prediction = Some(ReliefPrediction {
        event_id: None,
        relief: observation.trigger.as_str(),
        fixed_prefix_tokens: sess.auto_compact_window_snapshot().await.fixed_prefix_tokens.unwrap_or(0),
        shared_tokens: 0,
        prefix_credit: 0.0,
    });
    let publication = sess
        .record_retirement_checkpoint(turn_context, checkpoint, history, saved_tokens, cancellation_token)
        .await;
    if !observation.publication_succeeded(publication) {
        return false;
    }
    observation.published = true;
    sess.send_token_count_event(turn_context).await;
    info!(target: "codex_core::session::turn",
        retired_outputs = call_ids.len(),
        estimated_saved_tokens = saved_tokens,
        carried_tokens = carried,
        auto_compact_scope_tokens = status.auto_compact_scope_tokens,
        "retired consumed tool outputs before reaching the compaction limit"
    );
    observation.outcome = RetirementOutcome::Retired;
    true
}
