use super::AutoCompactWindowSnapshot;
use super::BaseInstructions;
use super::session::Session;
use super::turn_context::TurnContext;
use crate::turn_timing::BudgetDecision;
use codex_protocol::config_types::AutoCompactTokenLimitScope;

#[derive(Debug)]
pub(crate) struct ContextWindowTokenStatus {
    pub(crate) active_context_tokens: i64,
    // Usage counted against `model_auto_compact_token_limit` for the current scope.
    pub(crate) auto_compact_scope_tokens: i64,
    pub(crate) auto_compact_scope_limit: Option<i64>,
    pub(crate) full_context_window_limit: Option<i64>,
    pub(crate) auto_compact_window_prefill_tokens: Option<i64>,
    pub(crate) full_context_window_limit_reached: bool,
    pub(crate) token_limit_reached: bool,
}

enum WindowBoundary {
    Active(i64),
    Projected(i64),
    Prepared,
}

struct BodyAfterPrefixWindowStatus {
    auto_compact_window_prefill_tokens: Option<i64>,
}

pub(crate) async fn context_window_token_status(
    sess: &Session,
    turn_context: &TurnContext,
) -> ContextWindowTokenStatus {
    let active_context_tokens = sess.get_context_tokens_for_turn(turn_context).await;
    context_window_token_status_for_pressure(
        sess,
        turn_context,
        active_context_tokens,
        active_context_tokens,
        None,
    )
    .await
}

pub(crate) async fn projected_context_window_token_status(
    sess: &Session,
    turn_context: &TurnContext,
    projected_context_tokens: i64,
    projected_auto_compact_scope_tokens: i64,
) -> ContextWindowTokenStatus {
    let active_context_tokens = sess.get_context_tokens_for_turn(turn_context).await;
    context_window_token_status_for_pressure(
        sess,
        turn_context,
        active_context_tokens,
        projected_context_tokens.max(0),
        Some(projected_auto_compact_scope_tokens.max(0)),
    )
    .await
}

/// Compare an already prepared request without estimating a second, live history.
pub(crate) fn prepared_context_window_limits_reached(
    turn_context: &TurnContext,
    projected_context_tokens: i64,
    projected_auto_compact_scope_tokens: i64,
    server_prefill: Option<i64>,
) -> (bool, bool) {
    context_window_limits_reached(
        turn_context,
        WindowBoundary::Prepared,
        projected_context_tokens.max(0),
        projected_auto_compact_scope_tokens.max(0),
        turn_context.model_context_window(),
        turn_context.model_info.auto_compact_body_limit(server_prefill),
    )
}

/// Returns (physical-window limit reached, either limit reached).
fn context_window_limits_reached(
    turn: &TurnContext,
    boundary: WindowBoundary,
    total_tokens: i64,
    scope_tokens: i64,
    full_context_window_limit: Option<i64>,
    auto_compact_scope_limit: Option<i64>,
) -> (bool, bool) {
    let full = full_context_window_limit.is_some_and(|limit| total_tokens >= limit);
    let soft = auto_compact_scope_limit.is_some_and(|limit| scope_tokens >= limit);
    // A threshold hit is independent of any later waiver or retirement.
    // Do not label a projected request as already consumed context.
    let (boundary, active, consumed_scope) = match boundary {
        WindowBoundary::Active(tokens) => ("active", Some(tokens), Some(scope_tokens)),
        WindowBoundary::Projected(tokens) => ("projected", Some(tokens), None),
        WindowBoundary::Prepared => ("prepared", None, None),
    };
    let model = &turn.model_info;
    let raw_window = model.resolved_context_window();
    let scope_id = match turn.config.model_auto_compact_token_limit_scope {
        AutoCompactTokenLimitScope::Total => "auto_compact_total",
        AutoCompactTokenLimitScope::BodyAfterPrefix => "auto_compact_body_after_prefix",
    };
    turn.turn_timing_state.record_budget_decisions(
        &model.slug,
        full_context_window_limit,
        None,
        &[
            BudgetDecision {
                owner: "session.context_window",
                unit: "tokens",
                budget_id: "context_window",
                kind: "hard",
                boundary,
                configured: raw_window,
                effective: full_context_window_limit,
                demand: Some(total_tokens),
                consumed: active,
                reserve: raw_window.zip(full_context_window_limit)
                    .map(|(window, limit)| window.saturating_sub(limit)),
                hit: full_context_window_limit.map(|_| full),
                ..Default::default()
            },
            BudgetDecision {
                owner: "session.context_window",
                unit: "tokens",
                budget_id: scope_id,
                kind: "soft",
                boundary,
                default_limit: model.default_auto_compact_token_limit(),
                configured: model.auto_compact_token_limit,
                effective: auto_compact_scope_limit,
                demand: Some(scope_tokens),
                consumed: consumed_scope,
                hit: auto_compact_scope_limit.map(|_| soft),
                ..Default::default()
            },
        ],
    );
    (full, full || soft)
}

async fn context_window_token_status_for_pressure(
    sess: &Session,
    turn_context: &TurnContext,
    active_context_tokens: i64,
    pressure_context_tokens: i64,
    projected_auto_compact_scope_tokens: Option<i64>,
) -> ContextWindowTokenStatus {
    let (auto_compact_scope_tokens, auto_compact_scope_limit, body_window) =
        match turn_context.config.model_auto_compact_token_limit_scope {
            AutoCompactTokenLimitScope::Total => (
                projected_auto_compact_scope_tokens.unwrap_or(pressure_context_tokens),
                turn_context.model_info.auto_compact_token_limit(),
                None,
            ),
            AutoCompactTokenLimitScope::BodyAfterPrefix => {
                let window = sess.auto_compact_window_snapshot().await;
                let baseline = window.prefill_input_tokens.unwrap_or(active_context_tokens);

                let scope_limit = turn_context.model_info.auto_compact_body_limit(window.prefill_input_tokens);

                (
                    projected_auto_compact_scope_tokens
                        .unwrap_or_else(|| pressure_context_tokens.saturating_sub(baseline).max(0)),
                    scope_limit,
                    Some(BodyAfterPrefixWindowStatus {
                        auto_compact_window_prefill_tokens: window.prefill_input_tokens,
                    }),
                )
            }
        };
    // The usable model window is a capability bound, not a scope-relative
    // compaction threshold.
    let full_context_window_limit = turn_context.model_context_window();
    let auto_compact_window_prefill_tokens = body_window
        .as_ref()
        .and_then(|window| window.auto_compact_window_prefill_tokens);
    let (full_context_window_limit_reached, token_limit_reached) = context_window_limits_reached(
        turn_context,
        if projected_auto_compact_scope_tokens.is_some() {
            WindowBoundary::Projected(active_context_tokens)
        } else {
            WindowBoundary::Active(active_context_tokens)
        },
        pressure_context_tokens,
        auto_compact_scope_tokens,
        full_context_window_limit,
        auto_compact_scope_limit,
    );

    ContextWindowTokenStatus {
        active_context_tokens,
        auto_compact_scope_tokens,
        auto_compact_scope_limit,
        full_context_window_limit,
        auto_compact_window_prefill_tokens,
        full_context_window_limit_reached,
        token_limit_reached,
    }
}

impl Session {
    pub(crate) async fn get_total_token_usage(&self) -> i64 {
        let (history, base_instructions) = {
            let state = self.state.lock().await;
            (
                state.history.clone(),
                BaseInstructions {
                    text: state.session_configuration.base_instructions.clone(),
                },
            )
        };
        history.get_total_token_usage(&base_instructions)
    }

    pub(crate) async fn get_context_tokens_for_turn(&self, turn: &TurnContext) -> i64 {
        let history = self.state.lock().await.history.clone();
        history.get_total_token_usage_for_modalities(
            &turn.base_instructions,
            &turn.model_info.input_modalities,
        )
    }

    pub(crate) async fn projected_prompt_state(
        &self,
        body_after_prefix: bool,
    ) -> (
        crate::context_manager::ContextManager,
        Option<AutoCompactWindowSnapshot>,
        crate::state::PromptTokenCalibration,
    ) {
        // Bind all projection inputs to one session revision. Comparing
        // provider histories and pricing images must not hold this lock.
        let state = self.state.lock().await;
        (
            state.history.clone(),
            body_after_prefix.then(|| state.auto_compact_window_snapshot()),
            state.prompt_token_calibration.clone(),
        )
    }

    pub(crate) async fn claim_ahead_snapshot(&self) -> Option<crate::context_manager::ContextManager> {
        self.state.lock().await.claim_ahead_snapshot()
    }

    pub(crate) async fn auto_compact_window_snapshot(&self) -> AutoCompactWindowSnapshot {
        let state = self.state.lock().await;
        state.auto_compact_window_snapshot()
    }

    pub(crate) async fn estimated_tokens_after_last_model_generated_item(&self) -> i64 {
        let state = self.state.lock().await;
        state
            .history
            .estimated_tokens_after_last_model_generated_item()
    }

    pub(crate) async fn get_estimated_token_count(
        &self,
        turn_context: &TurnContext,
    ) -> Option<i64> {
        let history = self.state.lock().await.history.clone();
        history.estimate_token_count(&turn_context.model_info.input_modalities, turn_context.base_instructions.as_ref())
    }

    pub(super) async fn set_auto_compact_window_estimated_prefill_for_scope(
        &self,
        turn_context: &TurnContext,
        tokens: i64,
    ) {
        if !matches!(
            turn_context.config.model_auto_compact_token_limit_scope,
            AutoCompactTokenLimitScope::BodyAfterPrefix
        ) {
            return;
        }

        let mut state = self.state.lock().await;
        state.set_auto_compact_window_estimated_prefill(tokens);
    }

    pub(crate) async fn current_window_id(&self) -> String {
        let state = self.state.lock().await;
        let thread_id = self.thread_id;
        let window_number = state.auto_compact_window_number();
        format!("{thread_id}:{window_number}")
    }
}
