//! Reclaim consumed outputs under measured or projected context pressure.

use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::models::ResponseItem;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::compact::ahead::START_HEADROOM_TOKENS;
use crate::session::context_window;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

use super::CONTEXT_PRESSURE_KEPT_GENERATIONS;
use super::ProjectedPromptPressure;
use super::RetirementAttemptObservation;
use super::RetirementOutcome;
use super::RetirementRewriteCost;
use super::project_retirement_checkpoint;

/// Routine soft-limit retirement must reclaim at least this share of the band
/// between the automatic-compaction limit and its two-thirds target (a
/// twenty-fourth of the limit). In recorded sessions every smaller relief was
/// back at the limit within sixteen requests, usually two, each re-read up to
/// the whole history uncached, and the summary followed regardless.
const ROUTINE_SOFT_RETIREMENT_MIN_RECLAIM_DIVISOR: i64 = 8;

/// What a routine soft-limit retirement must reclaim at least.
fn minimum_routine_reclaim(limit: i64) -> i64 {
    limit.saturating_sub(super::retirement_target(limit)) / ROUTINE_SOFT_RETIREMENT_MIN_RECLAIM_DIVISOR
}

/// Whether this window will soon need a summary: little room is left, and all
/// that retirement could free is under one and a half times what it must
/// reclaim. The margin covers results that become retirable on the way there.
pub(in crate::session::turn) async fn summary_is_coming(
    sess: &Session,
    status: &context_window::ContextWindowTokenStatus,
) -> bool {
    let Some(limit) = status.auto_compact_scope_limit.filter(|limit| *limit > 0) else {
        return false;
    };
    let scope_room = limit.saturating_sub(status.auto_compact_scope_tokens);
    let room = status.full_context_window_limit.map_or(scope_room, |full| {
        scope_room.min(full.saturating_sub(status.active_context_tokens))
    });
    if room > START_HEADROOM_TOKENS {
        return false;
    }
    let (_, retirable) = sess
        .clone_history()
        .await
        .pressure_retirement_selection(CONTEXT_PRESSURE_KEPT_GENERATIONS, u64::MAX);
    i64::try_from(retirable).unwrap_or(i64::MAX).saturating_mul(2)
        < minimum_routine_reclaim(limit).saturating_mul(3)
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
pub(super) async fn retire_consumed_tool_outputs_for_context_pressure(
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
        crate::tool_history::PressureRetirementTrigger::ContextLimit,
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
        observation.outcome = RetirementOutcome::NoLimit;
        return false;
    };
    // Aim well below the soft limit, but also select enough to put the same
    // live or projected total strictly below the physical window.
    let target = super::retirement_target(limit);
    let soft_reclaim = u64::try_from(status.auto_compact_scope_tokens.saturating_sub(target))
        .unwrap_or(0);
    let hard_reclaim = status
        .full_context_window_limit
        .filter(|full| pressure_tokens >= *full)
        .map_or(0, |full| pressure_tokens.abs_diff(full).saturating_add(1));
    let mut excess = soft_reclaim.max(hard_reclaim);
    if excess == 0 {
        observation.outcome = RetirementOutcome::BelowTarget;
        return false;
    }
    // Pins rewrite the prompt behind the provider's cached prefix, so the next
    // request re-reads the remaining history uncached. Routine soft relief
    // that only dips under the limit returns to it within a few requests and
    // repeats that rewrite until the summary runs anyway. Physical-window
    // relief and recovery after a failed summary keep any fitting reclaim.
    let minimum_reclaim = if hard_reclaim == 0 && kept_generations == CONTEXT_PRESSURE_KEPT_GENERATIONS {
        minimum_routine_reclaim(limit)
    } else {
        0
    };
    let scope_has_baseline = match turn_context.config.model_auto_compact_token_limit_scope {
        AutoCompactTokenLimitScope::Total => true,
        AutoCompactTokenLimitScope::BodyAfterPrefix => {
            status.auto_compact_window_prefill_tokens.is_some()
        }
    };
    // Without a prefill, the pending body is measured relative to the
    // current history. Shrinking that history shrinks its baseline equally.
    if !scope_has_baseline && status.auto_compact_scope_tokens >= limit {
        observation.outcome = RetirementOutcome::InsufficientReclaim;
        return false;
    }
    let candidate = sess.clone_history().await;
    let modalities = &turn_context.model_info.input_modalities;
    let instructions = turn_context.base_instructions.as_ref();
    let Some(before) = candidate.estimate_token_count(modalities, instructions) else {
        observation.outcome = RetirementOutcome::EstimateUnavailable;
        return false;
    };
    let rewrite_reclaim = |tokens| super::rewritten_history_reclaim(turn_context, &status, tokens);
    let checkpoint_for = |ids: &[String], obs: &RetirementAttemptObservation<'_>| {
        crate::tool_history::pressure_retirement_checkpoint(
            ids,
            obs.trigger,
            candidate.reasoning_retirement_evidence(obs.checkpoint_evidence()),
        )
    };
    let prepare = |checkpoint: &ResponseItem| {
        let rewritten = project_retirement_checkpoint(&candidate, turn_context, checkpoint);
        let tokens = rewritten.estimate_token_count(modalities, instructions)?;
        Some((rewritten, tokens))
    };
    // Keep a fitting initial cut: the checkpoint may also retire reasoning,
    // which the pair estimates cannot price. If the local rewrite still
    // overflows, allow one larger selection against its actual shortfall.
    let mut expanded = false;
    let (mut call_ids, selection_saved, mut checkpoint, baseline_rewrite, after) = loop {
        let (call_ids, selection_saved, decisions) =
            candidate.pressure_retirement_decision(kept_generations, excess);
        observation.output_decisions = decisions;
        observation.selected_outputs = call_ids.len();
        if call_ids.is_empty() {
            observation.outcome = RetirementOutcome::NoEligibleOutputs;
            return false;
        }
        observation.supporting_state = serde_json::json!({"target_tokens":target, "excess_tokens":excess});
        let checkpoint = checkpoint_for(&call_ids, &observation);
        let Some((baseline_rewrite, after)) = prepare(&checkpoint) else {
            observation.outcome = RetirementOutcome::EstimateUnavailable;
            return false;
        };
        let shortfall = rewrite_reclaim(after);
        if expanded || shortfall == 0 || selection_saved < excess {
            break (call_ids, selection_saved, checkpoint, baseline_rewrite, after);
        }
        if cancellation_token.is_cancelled() {
            return false;
        }
        excess = selection_saved.saturating_add(shortfall);
        expanded = true;
    };
    // Score the actual pin-and-checkpoint projection with the existing
    // calibrated estimator and both of the triggering pressure limits.
    let calibrated_before = sess.calibrated_prompt_tokens(turn_context, before).await;
    let mut saved = calibrated_before
        .saturating_sub(sess.calibrated_prompt_tokens(turn_context, after).await);
    observation.estimate_available = true;
    observation.estimated_saved_tokens = saved;
    let fits = |saved: i64, rewritten: i64| {
        saved > 0 && saved >= minimum_reclaim
            && rewrite_reclaim(rewritten) == 0
            && status.auto_compact_scope_tokens.saturating_sub(saved) < limit
            && status.full_context_window_limit
                .is_none_or(|full| pressure_tokens.saturating_sub(saved) < full)
    };
    if !fits(saved, after) {
        // Published checkpoints keep their existing evidence; only a refused
        // attempt records the floor it was measured against.
        if minimum_reclaim > 0 {
            observation.supporting_state["minimum_reclaim_tokens"] = minimum_reclaim.into();
        }
        observation.outcome = RetirementOutcome::InsufficientReclaim;
        return false;
    }
    // A fitting physical-window batch may also have a later cut. Preserve
    // its full reclaim, including overshoot, before comparing the prefix.
    // Pending inputs are replanned after relief; never relax their admission.
    let hard_limit = hard_reclaim > 0;
    let mut trial_target = if hard_limit { excess.max(selection_saved) } else { excess };
    let required_saving = if hard_limit { saved } else { saved.min(soft_reclaim as i64) };
    if (projected_pressure.is_none() || hard_limit)
        && kept_generations == CONTEXT_PRESSURE_KEPT_GENERATIONS
        && scope_has_baseline
        && !cancellation_token.is_cancelled()
    {
        let mut best_cost = RetirementRewriteCost::measure(&candidate, &baseline_rewrite, turn_context);
        let first_call = call_ids[0].clone();
        let max_calls = call_ids.len();
        for latest_suffix in [false, true] {
            if cancellation_token.is_cancelled() {
                return false;
            }
            let (ids, estimate, decisions) = if latest_suffix {
                candidate.pressure_retirement_suffix(
                    kept_generations, trial_target, &first_call, max_calls,
                )
            } else {
                candidate.pressure_retirement_later_cut(
                    kept_generations, trial_target, &first_call, max_calls,
                )
            };
            if ids.is_empty() || ids == call_ids || ids.len() > max_calls || estimate < trial_target {
                continue;
            }
            let previous_cut = observation.supporting_state.as_object_mut()
                .and_then(|state| state.remove("later_cut"));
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
                if fits(trial_saved, after_trial) && trial_saved >= required_saving {
                    let trial_cost = RetirementRewriteCost::measure(&candidate, &rewritten, turn_context);
                    if trial_cost.improves_prefix_and_suffix(&best_cost) {
                        observation.supporting_state["later_cut"] = serde_json::json!({
                            "baseline_shared_prefix_items": best_cost.shared_prefix_items,
                            "shared_prefix_items": trial_cost.shared_prefix_items,
                            "baseline_rewritten_tokens_estimate": best_cost.suffix_tokens,
                            "rewritten_tokens_estimate": trial_cost.suffix_tokens,
                        });
                        // The persisted evidence adds to the prompt too. Qualify
                        // the exact checkpoint or leave the already-fitting baseline.
                        let final_checkpoint = checkpoint_for(&ids, &observation);
                        if let Some((final_rewrite, final_after)) = prepare(&final_checkpoint) {
                            let final_saved = calibrated_before.saturating_sub(
                                sess.calibrated_prompt_tokens(turn_context, final_after).await,
                            );
                            let final_cost = RetirementRewriteCost::measure(&candidate, &final_rewrite, turn_context);
                            if fits(final_saved, final_after) && final_saved >= required_saving
                                && (!hard_limit || final_saved >= saved)
                                && final_cost.improves_prefix_and_suffix(&best_cost)
                            {
                                best_cost = final_cost;
                                if hard_limit {
                                    trial_target = trial_target.max(estimate);
                                }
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
                if let Some(cut) = previous_cut {
                    observation.supporting_state["later_cut"] = cut;
                }
                observation.output_decisions = baseline_decisions;
                observation.selected_outputs = call_ids.len();
            }
        }
    }
    drop(baseline_rewrite);
    let publication = sess.record_retirement_checkpoint(
        turn_context, checkpoint, candidate, saved, cancellation_token,
    ).await;
    if !observation.publication_succeeded(publication) {
        return false;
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
        observation.outcome = RetirementOutcome::CommittedEstimateUnavailable;
        return false;
    };
    let committed_saved = sess
        .calibrated_prompt_tokens(turn_context, before)
        .await
        .saturating_sub(sess.calibrated_prompt_tokens(turn_context, committed).await);
    if rewrite_reclaim(committed) > 0
        || status.auto_compact_scope_tokens.saturating_sub(committed_saved) >= limit
        || status
            .full_context_window_limit
            .is_some_and(|full| pressure_tokens.saturating_sub(committed_saved) >= full)
    {
        observation.outcome = RetirementOutcome::CommittedPressureExceeded;
        return false;
    }
    info!(target: "codex_core::session::turn",
        retired_outputs = call_ids.len(),
        estimated_saved_tokens = saved,
        "retired consumed tool outputs instead of compacting"
    );
    observation.outcome = RetirementOutcome::Retired;
    true
}
