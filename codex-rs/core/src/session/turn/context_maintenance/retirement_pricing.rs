//! Owns projecting a history rewrite caused by retirement and measuring what it changes.

use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::models::ResponseItem;

use crate::context_manager::ContextManager;
use crate::session::context_window;
use crate::session::turn_context::TurnContext;

/// Less is not worth a rewritten prefix, whatever the prices say.
const MIN_SAVED_TOKENS: i64 = 16_384;
const MIN_SAVED_DIVISOR: i64 = 5;

/// Whether an optional retirement saves enough, in itself and of its context.
pub(super) fn saves_enough(saved: i64, context: i64) -> bool {
    saved >= MIN_SAVED_TOKENS && saved.saturating_mul(MIN_SAVED_DIVISOR) >= context
}

// The steady state that retirement at the limit aims for.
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
