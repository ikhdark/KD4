//! Owns which reasoning effort a request may use for a model.

use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;

pub fn request_effort_for_model(
    model_info: &ModelInfo,
    effort: Option<ReasoningEffortConfig>,
) -> Option<ReasoningEffortConfig> {
    effort
        .or_else(|| model_info.default_reasoning_level.clone())
        .map(|effort| {
            if !matches!(
                effort,
                ReasoningEffortConfig::Ultra | ReasoningEffortConfig::Max
            ) {
                return effort;
            }
            let supported = &model_info.supported_reasoning_levels;
            if effort == ReasoningEffortConfig::Ultra
                && let Some(preferred) = &model_info.multi_agent_reasoning_effort
                && *preferred != ReasoningEffortConfig::Ultra
                && supported.iter().any(|level| level.effort == ReasoningEffortConfig::Ultra)
                && supported.iter().any(|level| &level.effort == preferred)
            {
                return preferred.clone();
            }
            // Ultra otherwise falls back to Max. Older catalogs stop at xhigh;
            // do not send an unsupported Max merely because a preset requested it.
            if supported.is_empty()
                || supported.iter().any(|level| {
                    matches!(
                        level.effort,
                        ReasoningEffortConfig::Ultra | ReasoningEffortConfig::Max
                    )
                })
            {
                return ReasoningEffortConfig::Max;
            }
            [
                ReasoningEffortConfig::XHigh,
                ReasoningEffortConfig::High,
                ReasoningEffortConfig::Medium,
                ReasoningEffortConfig::Low,
                ReasoningEffortConfig::Minimal,
                ReasoningEffortConfig::None,
            ]
            .into_iter()
            .find(|candidate| supported.iter().any(|level| &level.effort == candidate))
            .or_else(|| model_info.default_reasoning_level.clone())
            // A custom-only catalog without a default has no known fallback.
            // Keep the selection so validation rejects it rather than sending None.
            .unwrap_or(effort)
        })
}

/// Validate the requested wire effort against the selected provider record.
pub fn validate_request_effort_for_model(
    model: &ModelInfo,
    effort: Option<&ReasoningEffortConfig>,
) -> std::result::Result<(), String> {
    let Some(effort) = effort else {
        return Ok(());
    };
    // An empty list may still advertise a specific default. Inheritance
    // and an implicit selection both send that same normalized wire value.
    if model.supported_reasoning_levels.is_empty()
        && request_effort_for_model(model, None).as_ref() == Some(effort)
    {
        return Ok(());
    }
    validate_reasoning_effort(&model.slug, &model.supported_reasoning_levels, effort)
}

pub fn validate_reasoning_effort(
    model: &str,
    supported: &[codex_protocol::openai_models::ReasoningEffortPreset],
    effort: &ReasoningEffortConfig,
) -> std::result::Result<(), String> {
    if supported.iter().any(|level| {
        &level.effort == effort
            || (*effort == ReasoningEffortConfig::Max
                && level.effort == ReasoningEffortConfig::Ultra)
    }) {
        return Ok(());
    }
    let choices = if supported.is_empty() {
        "none advertised; leave effort unset".to_string()
    } else {
        supported
            .iter()
            .map(|level| level.effort.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    Err(format!(
        "Reasoning effort `{effort}` is not supported for model `{model}`. Supported reasoning efforts: {choices}. Update model_reasoning_effort or the turn reasoning setting."
    ))
}
