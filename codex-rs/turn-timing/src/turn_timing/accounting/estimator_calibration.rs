//! Compares a local prompt estimate with the input the provider reported.

use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TurnTimingAttemptKind;

use super::super::TurnTimingState;

impl TurnTimingState {
    pub fn record_model_estimator_model(&self, sampling: &str, attempt: &str, model: &str) {
        let mut state = self.state();
        if let Some(request) = state.model_requests.iter_mut().find(|request| request.has_attempt(sampling, attempt)) {
            request.estimator_model = Some(model.to_owned());
        }
    }

    pub fn prompt_token_calibration_with_estimator(
        &self, model: &str, usage: &TokenUsage, local: i64,
    ) -> Option<(u64, u64)> {
        let input = usage.known_input()?;
        let (completed, primary, single_attempt, estimator_matches, usage_matches) = {
            let state = self.state();
            let request = state.model_requests.last()?;
            (
                request.completed_ns.is_some(),
                request.attempt_kind == TurnTimingAttemptKind::Primary,
                request.physical_attempt_ids.len() == 1,
                request.estimator_model.as_deref() == Some(model),
                request
                    .token_usage
                    .as_ref()
                    .is_some_and(|usage| usage.input_tokens == input as u64),
            )
        };
        (completed && primary && single_attempt && estimator_matches && usage_matches
            && input > 0 && local > 0)
            .then_some((local as u64, input as u64))
    }
}
