//! Reclaim consumed outputs under measured or projected context pressure.

use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::models::ResponseItem;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::compact::ahead::START_HEADROOM_TOKENS;
use crate::context_manager::ContextManager;
use crate::session::context_window;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tool_history::PressureRetirementTrigger;

use super::CONTEXT_PRESSURE_KEPT_GENERATIONS;
use super::ProjectedPromptPressure;
use super::RetirementAttemptObservation;
use super::RetirementOutcome;
use super::cached_input_price::cached_input_price;
use super::relief_economics::FullWindow;
use super::relief_economics::SummaryProspect;
use super::relief_economics::TrimForecast;
use super::relief_ledger::ReliefLedger;
use super::relief_ledger::ReliefPrediction;
use super::retirement_pricing::RetirementRewriteCost;
use super::retirement_pricing::project_retirement_checkpoint;
use super::retirement_pricing::retirement_target;
use super::retirement_pricing::rewritten_history_reclaim;

/// Whether this window will soon need a summary: little room is left, and the
/// trim that this history allows would lose to one at the limit as well.
pub(in crate::session) async fn summary_is_coming(
    sess: &Session,
    turn_context: &TurnContext,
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
    let history = sess.clone_history().await;
    let (call_ids, _) = history.pressure_retirement_selection(CONTEXT_PRESSURE_KEPT_GENERATIONS, u64::MAX);
    if call_ids.is_empty() {
        return true;
    }
    let ledger = ReliefLedger::of(sess);
    let window = full_window(sess, turn_context, status, limit, status.active_context_tokens).await;
    let planner = TrimPlanner {
        sess,
        turn_context,
        returned_share: history.returned_output_share(),
        history: &history,
        prefix_credit: ledger.prefix_credit(),
        window,
    };
    let checkpoint = planner.checkpoint(&call_ids, serde_json::Value::Null);
    let Some(plan) = planner.plan(call_ids, checkpoint).await else {
        return false;
    };
    let prospect = SummaryProspect::Possible { started: false };
    !window.compare(&plan.forecast, prospect).trim_is_worth_it
}

pub(super) async fn full_window(
    sess: &Session,
    turn_context: &TurnContext,
    status: &context_window::ContextWindowTokenStatus,
    scope_limit: i64,
    total_tokens: i64,
) -> FullWindow {
    let measured = sess.auto_compact_window_snapshot().await;
    FullWindow {
        total_tokens,
        scope_tokens: status.auto_compact_scope_tokens,
        scope_limit,
        fixed_tokens: measured.fixed_prefix_tokens.unwrap_or(0),
        after_summary_tokens: measured.after_summary_tokens,
        growth_per_request: ReliefLedger::of(sess).growth_per_request(),
        cached_price: cached_input_price(turn_context),
    }
}

/// Prepares and prices trims of one immutable history.
struct TrimPlanner<'a> {
    sess: &'a Session,
    turn_context: &'a TurnContext,
    history: &'a ContextManager,
    window: FullWindow,
    prefix_credit: f64,
    returned_share: Option<f64>,
}

struct TrimPlan {
    call_ids: Vec<String>,
    checkpoint: ResponseItem,
    /// Local estimate of the whole prompt after the trim.
    rewritten_tokens: i64,
    forecast: TrimForecast,
    shared_tokens: i64,
}

impl TrimPlanner<'_> {
    fn checkpoint(&self, call_ids: &[String], evidence: serde_json::Value) -> ResponseItem {
        self.history.pressure_retirement_checkpoint(
            call_ids,
            PressureRetirementTrigger::ContextLimit,
            self.history.reasoning_retirement_evidence(evidence),
        )
    }

    /// `None` if the prompt cannot be estimated.
    async fn plan(&self, call_ids: Vec<String>, checkpoint: ResponseItem) -> Option<TrimPlan> {
        let modalities = &self.turn_context.model_info.input_modalities;
        let instructions = self.turn_context.base_instructions.as_ref();
        let before = self.history.estimate_token_count(modalities, instructions)?;
        let rewritten = project_retirement_checkpoint(self.history, self.turn_context, &checkpoint);
        let rewritten_tokens = rewritten.estimate_token_count(modalities, instructions)?;
        let saved_tokens = self.sess.calibrated_prompt_tokens(self.turn_context, before).await
            .saturating_sub(self.sess.calibrated_prompt_tokens(self.turn_context, rewritten_tokens).await);
        // A rewritten prompt is billed in full behind the fixed prefix, less
        // the chance that the history before the cut is still cached.
        let cost = RetirementRewriteCost::measure(self.history, &rewritten, self.turn_context);
        let prompt = self.window.total_tokens.saturating_sub(saved_tokens);
        let body = self.window.rewritten_tokens(prompt) as f64;
        let shared = body * cost.shared_fraction();
        Some(TrimPlan {
            call_ids,
            checkpoint,
            rewritten_tokens,
            forecast: TrimForecast {
                saved_tokens,
                uncached_tokens: (body - shared * self.prefix_credit) as i64,
                returned_share: self.returned_share,
            },
            shared_tokens: shared as i64,
        })
    }
}

/// How a trim at the limit ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PressureTrim {
    /// The context is under both limits.
    Relieved,
    /// It would have been, but a summary costs less.
    DearerThanSummary,
    /// It cannot bring the context under its limits.
    NotEnough,
}

/// Retires consumed tool results to their recovery pins; read_tool_output
/// still recovers their exact bytes. Relieves only when that alone brings the
/// context under both its automatic-compaction and physical window limits and
/// is worth it against `prospect`. If new history arrives during publication,
/// valid pins remain and compaction follows.
///
/// The rewrite is billed in full whatever its size, so a trim takes every
/// output that is eligible. Only a history sent uncached moments ago can keep
/// part of its cache, and then a later cut competes on price.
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
    projected_pressure: Option<ProjectedPromptPressure>,
    prospect: SummaryProspect,
    cancellation_token: &CancellationToken,
) -> PressureTrim {
    if cancellation_token.is_cancelled() {
        return PressureTrim::NotEnough;
    }
    let mut observation = RetirementAttemptObservation::new(
        sess,
        turn_context,
        PressureRetirementTrigger::ContextLimit,
        projected_pressure.is_some(),
        CONTEXT_PRESSURE_KEPT_GENERATIONS,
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
        return PressureTrim::NotEnough;
    };
    let target = retirement_target(limit);
    let over_target = status.auto_compact_scope_tokens.saturating_sub(target);
    let physical_pressure = status
        .full_context_window_limit
        .is_some_and(|full| pressure_tokens >= full);
    if over_target <= 0 && !physical_pressure {
        observation.outcome = RetirementOutcome::BelowTarget;
        return PressureTrim::NotEnough;
    }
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
        return PressureTrim::NotEnough;
    }
    let history = sess.clone_history().await;
    let ledger = ReliefLedger::of(sess);
    let window = full_window(sess, turn_context, &status, limit, pressure_tokens).await;
    let planner = TrimPlanner {
        sess,
        turn_context,
        returned_share: history.returned_output_share(),
        history: &history,
        prefix_credit: ledger.prefix_credit(),
        window,
    };
    let (call_ids, _, decisions) =
        history.pressure_retirement_decision(CONTEXT_PRESSURE_KEPT_GENERATIONS, u64::MAX);
    observation.output_decisions = decisions;
    observation.selected_outputs = call_ids.len();
    if call_ids.is_empty() {
        observation.outcome = RetirementOutcome::NoEligibleOutputs;
        return PressureTrim::NotEnough;
    }
    observation.supporting_state = serde_json::json!({
        "target_tokens": target, "excess_tokens": over_target.max(0),
        "growth_per_request": window.growth_per_request,
        "returned_share": planner.returned_share,
        "prefix_credit": planner.prefix_credit,
    });
    let checkpoint = planner.checkpoint(&call_ids, observation.checkpoint_evidence());
    let Some(mut plan) = planner.plan(call_ids, checkpoint).await else {
        observation.outcome = RetirementOutcome::EstimateUnavailable;
        return PressureTrim::NotEnough;
    };
    observation.estimate_available = true;
    observation.estimated_saved_tokens = plan.forecast.saved_tokens;
    // Score the actual pin-and-checkpoint projection with the existing
    // calibrated estimator and both of the triggering pressure limits.
    let fits = |saved: i64, rewritten: i64| {
        saved > 0
            && rewritten_history_reclaim(turn_context, &status, rewritten) == 0
            && status.auto_compact_scope_tokens.saturating_sub(saved) < limit
            && status.full_context_window_limit
                .is_none_or(|full| pressure_tokens.saturating_sub(saved) < full)
    };
    if !fits(plan.forecast.saved_tokens, plan.rewritten_tokens) {
        observation.outcome = RetirementOutcome::InsufficientReclaim;
        return PressureTrim::NotEnough;
    }
    if cancellation_token.is_cancelled() {
        return PressureTrim::NotEnough;
    }
    // A pending input is replanned after relief and a physical limit leaves no
    // slack, so both take the whole reclaim.
    if planner.prefix_credit > 0.0 && projected_pressure.is_none() && !physical_pressure && scope_has_baseline {
        let (call_ids, _, decisions) = history.pressure_retirement_suffix(
            CONTEXT_PRESSURE_KEPT_GENERATIONS, over_target.unsigned_abs(),
        );
        if !call_ids.is_empty() && call_ids != plan.call_ids {
            let all_decisions = std::mem::replace(&mut observation.output_decisions, decisions);
            observation.selected_outputs = call_ids.len();
            let checkpoint = planner.checkpoint(&call_ids, observation.checkpoint_evidence());
            let price = |plan: &TrimPlan| window.trim_price(&plan.forecast).per_request;
            match planner.plan(call_ids, checkpoint).await {
                Some(later)
                    if fits(later.forecast.saved_tokens, later.rewritten_tokens)
                        && price(&later) < price(&plan) =>
                {
                    plan = later;
                    observation.estimated_saved_tokens = plan.forecast.saved_tokens;
                }
                _ => {
                    observation.output_decisions = all_decisions;
                    observation.selected_outputs = plan.call_ids.len();
                }
            }
        }
    }
    let prices = window.compare(&plan.forecast, prospect);
    observation.supporting_state["relief_prices"] = serde_json::json!(prices);
    // At the physical limit any trim that fits beats waiting for a summary.
    if !prices.trim_is_worth_it && !physical_pressure {
        observation.outcome = RetirementOutcome::NotCostEffective;
        return PressureTrim::DearerThanSummary;
    }
    let TrimPlan { call_ids, checkpoint, forecast, shared_tokens, .. } = plan;
    observation.prediction = Some(ReliefPrediction {
        event_id: None,
        relief: observation.trigger.as_str(),
        prompt_tokens: pressure_tokens.saturating_sub(forecast.saved_tokens),
        uncached_tokens: forecast.uncached_tokens,
        shared_tokens,
        prefix_credit: planner.prefix_credit,
    });
    let saved = forecast.saved_tokens;
    let modalities = &turn_context.model_info.input_modalities;
    let instructions = turn_context.base_instructions.as_ref();
    let before = history.estimate_token_count(modalities, instructions);
    let publication = sess.record_retirement_checkpoint(
        turn_context, checkpoint, history, saved, cancellation_token,
    ).await;
    if !observation.publication_succeeded(publication) {
        return PressureTrim::NotEnough;
    }
    observation.published = true;
    sess.send_token_count_event(turn_context).await;
    // Publication can admit new history while persistence is awaited. Do not
    // spend the caller's one relief opportunity on an overflowing committed
    // projection. The existing compactor can use these exact pins as-is.
    let committed = sess
        .clone_history()
        .await
        .estimate_token_count(modalities, instructions);
    let Some((before, committed)) = before.zip(committed) else {
        observation.outcome = RetirementOutcome::CommittedEstimateUnavailable;
        return PressureTrim::NotEnough;
    };
    let committed_saved = sess
        .calibrated_prompt_tokens(turn_context, before)
        .await
        .saturating_sub(sess.calibrated_prompt_tokens(turn_context, committed).await);
    if !fits(committed_saved.max(1), committed) {
        observation.outcome = RetirementOutcome::CommittedPressureExceeded;
        return PressureTrim::NotEnough;
    }
    info!(target: "codex_core::session::turn",
        retired_outputs = call_ids.len(),
        estimated_saved_tokens = saved,
        "retired consumed tool outputs instead of compacting"
    );
    observation.outcome = RetirementOutcome::Retired;
    PressureTrim::Relieved
}
