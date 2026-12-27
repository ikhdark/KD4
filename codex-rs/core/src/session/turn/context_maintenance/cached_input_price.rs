//! Owns the price of a cached input token relative to an uncached one.

use crate::session::turn_context::TurnContext;

/// Price of a cached input token as a fraction of an uncached one. OpenAI's
/// published API pricing bills cached input for the GPT-5 family at a tenth of
/// the uncached rate; the harness has no pricing for the model in use.
///
/// A model with a higher ratio would justify retiring somewhat earlier than
/// this assumes; the automatic-compaction limit still retires regardless.
const CACHED_INPUT_COST_NUMERATOR: u128 = 1;

const CACHED_INPUT_COST_DENOMINATOR: u128 = 10;

/// The same ratio for a comparison that weighs it against other prices.
pub(super) fn cached_input_price(turn_context: &TurnContext) -> f64 {
    let (numerator, denominator) = cached_input_cost_ratio(turn_context);
    numerator as f64 / denominator as f64
}

/// Astra Standard weights cached input at 1/20 on Pro and Pro Max.
/// This is a rewrite-cost estimate, not a claim of observed account usage.
/// The published Codex credit rate card (read 2026-12-10) bills cached input
/// at a twentieth of the uncached rate for the GPT-6.1 and GPT-6.2 models and
/// at a tenth for the other text models it lists. A cheaper cached token makes
/// keeping outputs cheaper and the rewrite relatively dearer, so those models
/// retire later. Models the card does not name keep the tenth.
pub(super) fn cached_input_cost_ratio(turn_context: &TurnContext) -> (u128, u128) {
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
