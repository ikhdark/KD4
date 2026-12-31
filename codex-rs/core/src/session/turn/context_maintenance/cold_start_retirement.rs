//! Owns shortening history before a turn whose first request is likely cold.

use tokio_util::sync::CancellationToken;

use super::formatted_estimate::FormattedEstimate;
use super::formatted_estimate::calibrated_savings;
use crate::session::session::Session;
use crate::session::turn::context_maintenance::CONTEXT_PRESSURE_KEPT_GENERATIONS;
use crate::session::turn::context_maintenance::RetirementAttemptObservation;
use crate::session::turn::context_maintenance::RetirementOutcome;
use crate::session::turn::context_maintenance::relief_ledger::ReliefLedger;
use crate::session::turn::context_maintenance::relief_ledger::ReliefPrediction;
use crate::session::turn::context_maintenance::retirement_pricing::project_retirement_checkpoint;
use crate::session::turn_context::TurnContext;
use crate::tool_history::PressureRetirementTrigger;

// Demand substantial absolute and relative savings before rewriting an old prefix.
// Switching back may still find the old model's prefix warm, and idle time
// alone cannot establish eviction.
const COLD_START_MIN_CONTEXT_TOKENS: i64 = 65_536;

const COLD_START_MIN_SAVED_TOKENS: i64 = 16_384;

const COLD_START_MIN_SAVED_DIVISOR: i64 = 5;

/// After required model-transition compaction has had its chance, shorten a
/// large first request without a summary or borrowed provider response state.
/// Estimate a cold request after a model switch or prolonged idle time.
/// Waiting for a miss before trimming could bill the history twice.
/// Keep the same working set, eligibility, and exact pins as routine retirement.
pub(in crate::session::turn::context_maintenance) async fn retire_consumed_tool_outputs_before_cold_start(
    sess: &Session,
    turn_context: &TurnContext,
    cancellation_token: &CancellationToken,
) {
    if cancellation_token.is_cancelled() {
        return;
    }
    let model_switched = sess
        .previous_turn_settings()
        .await
        .is_some_and(|previous| previous.model != turn_context.model_info.slug);
    let trigger = if model_switched {
        PressureRetirementTrigger::ModelSwitch
    } else if ReliefLedger::of(sess).cache_expired() {
        PressureRetirementTrigger::ExpiredCache
    } else {
        return;
    };
    let history = sess.clone_history().await;
    let before = FormattedEstimate::new(&history, turn_context).tokens;
    if before < COLD_START_MIN_CONTEXT_TOKENS {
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
        trigger,
        /*projected*/ false,
    );
    observation.output_decisions = decisions;
    observation.selected_outputs = call_ids.len();
    observation.supporting_state = serde_json::json!({ "estimated_context_before": before });
    let evidence = observation.checkpoint_evidence();
    let checkpoint = history.pressure_retirement_checkpoint(
        &call_ids,
        trigger,
        // A model switch retires only tool output, not older reasoning.
        if model_switched { evidence } else { history.reasoning_retirement_evidence(evidence) },
    );
    let projected = project_retirement_checkpoint(&history, turn_context, &checkpoint);
    let after = FormattedEstimate::new(&projected, turn_context);
    if after.limit_tokens.is_none() {
        observation.outcome = RetirementOutcome::EstimateUnavailable;
        return;
    }
    let after = after.tokens;
    let saved = before.saturating_sub(after);
    observation.estimate_available = true;
    observation.estimated_saved_tokens = saved;
    if saved < COLD_START_MIN_SAVED_TOKENS
        || saved.saturating_mul(COLD_START_MIN_SAVED_DIVISOR) < before
    {
        observation.outcome = RetirementOutcome::InsufficientReclaim;
        return;
    }
    let calibrated_saved = calibrated_savings(sess, turn_context, before, after).await;
    drop(projected);
    observation.prediction = Some(ReliefPrediction {
        event_id: None,
        relief: trigger.as_str(),
        shared_tokens: 0,
        fixed_prefix_tokens: 0,
        prefix_credit: 0.0,
    });
    let publication = sess
        .record_retirement_checkpoint(turn_context, checkpoint, history, calibrated_saved, cancellation_token)
        .await;
    if !observation.publication_succeeded(publication) {
        return;
    }
    sess.send_token_count_event(turn_context).await;
    observation.published = true;
    observation.outcome = RetirementOutcome::Retired;
}
