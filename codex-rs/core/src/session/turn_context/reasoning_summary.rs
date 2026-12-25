//! Whether a turn asks the provider to summarize its reasoning.
//!
//! The provider releases no output until a requested summary is written. In
//! recorded standard-tier sessions that held the first output back by about
//! three seconds on nearly every request.

use super::*;

const CONFIG_KEY: &str = "model_reasoning_summary";

/// A client can attach a summary mode to every message without the user having
/// chosen one, so a configured value decides first. A worker never asks for
/// summaries: its result goes to the agent that started it.
pub(super) fn resolve(
    session: &SessionConfiguration,
    model_info: &ModelInfo,
) -> ReasoningSummaryConfig {
    if session.session_source.is_non_root_agent() {
        return ReasoningSummaryConfig::None;
    }
    configured(&session.original_config_do_not_use)
        .or(session.model_reasoning_summary)
        .unwrap_or(model_info.default_reasoning_summary)
}

/// Read the layers rather than `Config::model_reasoning_summary`, which can
/// already hold the mode a client left behind in a resumed thread.
fn configured(config: &Config) -> Option<ReasoningSummaryConfig> {
    config
        .config_layer_stack
        .layers_high_to_low()
        .into_iter()
        .find_map(|layer| layer.config.get(CONFIG_KEY))
        .and_then(|value| value.clone().try_into().ok())
}
