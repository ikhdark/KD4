//! Owns pricing a history rewrite caused by retirement, and proposing cheaper later cuts.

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

pub(super) struct RetirementRewriteCost {
    pub(super) shared_prefix_items: usize,
    pub(super) total_tokens: u64,
    pub(super) suffix_tokens: u64,
}

impl RetirementRewriteCost {
    pub(super) fn measure(history: &ContextManager, projected: &ContextManager, turn: &TurnContext) -> Self {
        let (shared_prefix_items, total_tokens, suffix_tokens) =
            history.retirement_sampling_rewrite(projected, &turn.model_info.input_modalities);
        Self {
            shared_prefix_items,
            total_tokens,
            suffix_tokens,
        }
    }

    // Admission, total cost and reclaim thresholds belong to each trigger.
    pub(super) fn improves_prefix_and_suffix(&self, baseline: &Self) -> bool {
        self.shared_prefix_items > baseline.shared_prefix_items
            && self.suffix_tokens < baseline.suffix_tokens
    }
}

/// Where a replacement for the default, oldest-first batch may start.
#[derive(Clone, Copy)]
pub(super) enum LaterCut {
    AfterFirstCall,
    LatestSuffix,
}

impl LaterCut {
    /// In the order they are tried.
    pub(super) const CANDIDATES: [Self; 2] = [Self::AfterFirstCall, Self::LatestSuffix];
}

/// Proposes later cuts than the default batch, within its size. Each trigger
/// prices a proposal and decides whether to take it.
pub(super) struct LaterCutSearch<'a> {
    history: &'a ContextManager,
    kept_generations: usize,
    first_call: String,
    max_calls: usize,
}

impl<'a> LaterCutSearch<'a> {
    /// `batch` is the default selection and is not empty.
    pub(super) fn new(history: &'a ContextManager, kept_generations: usize, batch: &[String]) -> Self {
        Self {
            history,
            kept_generations,
            first_call: batch[0].clone(),
            max_calls: batch.len(),
        }
    }

    /// The outputs, their estimated saving and the selection evidence of a cut
    /// that differs from `current` and saves at least `minimum_tokens`.
    pub(super) fn propose(
        &self,
        cut: LaterCut,
        target_tokens: u64,
        minimum_tokens: u64,
        current: &[String],
    ) -> Option<(Vec<String>, u64, serde_json::Value)> {
        let (ids, estimate, decisions) = match cut {
            LaterCut::AfterFirstCall => self.history.pressure_retirement_later_cut(
                self.kept_generations, target_tokens, &self.first_call, self.max_calls,
            ),
            LaterCut::LatestSuffix => self.history.pressure_retirement_suffix(
                self.kept_generations, target_tokens, &self.first_call, self.max_calls,
            ),
        };
        (!ids.is_empty()
            && ids != current
            && estimate >= minimum_tokens
            && ids.len() <= self.max_calls)
            .then_some((ids, estimate, decisions))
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
