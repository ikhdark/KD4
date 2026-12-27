//! Owns recording what one retirement attempt decided.

use codex_conversation::tool_history::PressureRetirementReason;

use crate::session::context_window;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tool_history::PressureRetirementTrigger;

use super::relief_ledger::ReliefLedger;
use super::relief_ledger::ReliefPrediction;

#[derive(Clone, Copy)]
pub(super) enum RetirementOutcome {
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
    pub(super) fn as_str(self) -> &'static str {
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
pub(super) struct RetirementAttemptObservation<'a> {
    timing: &'a codex_turn_timing::turn_timing::TurnTimingState,
    event_id: String,
    pub(super) output_decisions: serde_json::Value,
    pub(super) supporting_state: serde_json::Value,
    pub(super) published: bool,
    thread_id: &'a codex_protocol::ThreadId,
    turn_id: &'a str,
    started: std::time::Instant,
    pub(super) trigger: PressureRetirementTrigger,
    pub(super) outcome: RetirementOutcome,
    projected: bool,
    kept_generations: usize,
    limits_observed: bool,
    pressure_tokens: i64,
    scope_tokens: i64,
    scope_limit: Option<i64>,
    full_limit: Option<i64>,
    pub(super) selected_outputs: usize,
    pub(super) estimate_available: bool,
    pub(super) estimated_saved_tokens: i64,
    /// What the next request should cost, handed to the ledger on publication.
    pub(super) prediction: Option<ReliefPrediction>,
    ledger: std::sync::Arc<ReliefLedger>,
}

impl<'a> RetirementAttemptObservation<'a> {
    pub(super) fn new(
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
            prediction: None,
            ledger: ReliefLedger::of(sess),
        }
    }

    pub(super) fn observe_status(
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

    pub(super) fn publication_succeeded(&mut self, result: std::io::Result<bool>) -> bool {
        match result {
            Ok(true) => {
                if let Some(mut prediction) = self.prediction.take() {
                    prediction.event_id = Some(self.event_id.clone());
                    self.ledger.expect(prediction);
                }
                return true;
            }
            Ok(false) => self.outcome = RetirementOutcome::CancelledOrStale,
            Err(error) => {
                let message = match self.trigger {
                    PressureRetirementTrigger::ModelSwitch =>
                        "model-switch retirement was not recorded; leaving history unchanged",
                    PressureRetirementTrigger::ExpiredCache =>
                        "expired-cache retirement was not recorded; leaving history unchanged",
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

    pub(super) fn checkpoint_evidence(&self) -> serde_json::Value {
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
