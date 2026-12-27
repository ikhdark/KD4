//! Owns projecting a history rewrite caused by retirement and measuring what it changes.

use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::models::ResponseItem;

use crate::context_manager::ContextManager;
use crate::session::context_window;
use crate::session::turn_context::TurnContext;

// Both retirement paths aim for the same two-thirds steady state.
// Multiply before dividing without saturating valid large model windows.
pub(super) fn retirement_target(limit: i64) -> i64 {
    (i128::from(limit) * 2 / 3) as i64
}

pub(super) fn project_retirement_checkpoint(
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

/// Where a rewrite first differs from the history sent before it.
pub(super) struct RetirementRewriteCost {
    total_tokens: u64,
    suffix_tokens: u64,
}

impl RetirementRewriteCost {
    pub(super) fn measure(history: &ContextManager, projected: &ContextManager, turn: &TurnContext) -> Self {
        let (total_tokens, suffix_tokens) =
            history.retirement_sampling_rewrite(projected, &turn.model_info.input_modalities);
        Self { total_tokens, suffix_tokens }
    }

    /// Share of the rewritten history that still equals the previous one.
    /// Whether the provider still has it cached is for the relief ledger.
    pub(super) fn shared_fraction(&self) -> f64 {
        if self.total_tokens == 0 {
            return 0.0;
        }
        1.0 - self.suffix_tokens as f64 / self.total_tokens as f64
    }
}

/// Discounting a retirement marks context usage as estimated. The next active
/// check then prices the whole rewritten history, not the provider's previous
/// total minus local savings. Keep that check in addition to the trigger.
pub(super) fn rewritten_history_reclaim(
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
