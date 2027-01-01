//! Price a retirement on the complete history that admission would format.

use codex_utils_output_truncation::approx_token_count;

use crate::client_common::Prompt;
use crate::context_manager::ContextManager;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

pub(super) struct FormattedEstimate {
    prompt: Prompt,
    pub(super) history_tokens: i64,
    pub(super) tokens: i64,
    /// A rewrite also has to fit the next active-history check, which uses
    /// the local projection before model-client formatting.
    pub(super) limit_tokens: Option<i64>,
}

impl FormattedEstimate {
    pub(super) fn new(history: &ContextManager, turn: &TurnContext) -> Self {
        let (input, local) = history.retirement_sampling_input(
            &turn.model_info.input_modalities,
            &turn.base_instructions,
        );
        // Each projection needs its own reference owners. Pinning a literal
        // may turn a later reference back into a full-sized output.
        let prompt = Prompt {
            input,
            replay_snapshot: Some(history.sampling_replay_snapshot()),
            layout_choices: std::sync::Arc::clone(&turn.layout_choices),
            ..Default::default()
        };
        let history_tokens = prompt.formatted_admission_view().history_iter()
            .map(|item| prompt.estimate_history_item_tokens(item))
            .fold(0i64, i64::saturating_add);
        let instructions = approx_token_count(&turn.base_instructions.text);
        let tokens = history_tokens.saturating_add(i64::try_from(instructions).unwrap_or(i64::MAX));
        Self { prompt, history_tokens, tokens, limit_tokens: local.map(|raw| raw.max(tokens)) }
    }

    /// Only the common formatted prefix is eligible for cache credit.
    pub(super) fn shared_fraction(&self, before: &Self) -> f64 {
        if self.history_tokens == 0 {
            return 0.0;
        }
        let shared = self.prompt.formatted_admission_view().history_iter()
            .zip(before.prompt.formatted_admission_view().history_iter())
            .take_while(|(a, b)| a == b)
            .map(|(item, _)| self.prompt.estimate_history_item_tokens(item))
            .fold(0i64, i64::saturating_add);
        shared as f64 / self.history_tokens as f64
    }
}

/// Both sides must use the same calibration, even if a receipt arrives.
pub(super) async fn calibrated_savings(
    sess: &Session,
    turn: &TurnContext,
    before: i64,
    after: i64,
) -> i64 {
    let state = sess.state.lock().await;
    let calibrate = |local| state.prompt_token_calibration.estimate(&turn.model_info.slug, local);
    calibrate(before).saturating_sub(calibrate(after))
}
