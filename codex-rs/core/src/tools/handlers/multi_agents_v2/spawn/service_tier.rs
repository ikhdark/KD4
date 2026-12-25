//! Owns which service tier a spawned worker runs on.

use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;

use crate::FunctionCallError;
use crate::config::Config;
use crate::session::session::Session;
use crate::tools::handlers::argument_refusal;

/// An explicit `default` is a valid choice for every model: it selects the
/// default tier rather than inheriting one.
fn spawn_service_tier_is_supported(
    model_info: &codex_protocol::openai_models::ModelInfo,
    service_tier: &str,
) -> bool {
    model_info.accepts_configured_service_tier(service_tier)
}

pub(crate) async fn apply_spawn_agent_service_tier(
    session: &Session,
    config: &mut Config,
    read_only: bool,
    requested_service_tier: Option<&str>,
) -> Result<(), FunctionCallError> {
    // `None` follows the root's live tier. Pin Standard for read-only workers
    // so a root tier change cannot switch these workers to priority or Flex.
    let Some(requested_service_tier) = requested_service_tier else {
        config.service_tier = read_only.then(|| SERVICE_TIER_DEFAULT_REQUEST_VALUE.to_string());
        return Ok(());
    };

    let model = config.model.clone().ok_or_else(|| {
        FunctionCallError::RespondToModel(
            "spawn_agent could not resolve the child model for service tier validation".to_string(),
        )
    })?;
    let models_manager = &session.services.models_manager;
    let model_info = models_manager
        .get_model_info(
            model.as_str(),
            &config.to_models_manager_config(),
            config.http_client_factory(),
        )
        .await
        .map_err(|error| FunctionCallError::RespondToModel(format!(
            "spawn_agent could not resolve the child model for service tier validation: {error}"
        )))?;

    if !spawn_service_tier_is_supported(&model_info, requested_service_tier) {
        let supported_service_tiers = if model_info.service_tiers.is_empty() {
            "none".to_string()
        } else {
            model_info
                .service_tiers
                .iter()
                .map(|tier| tier.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        // Only the tier is caller-selectable, so only this is an argument error.
        return Err(argument_refusal(format!(
            "Service tier `{requested_service_tier}` is not supported for model `{model}`. Supported service tiers: {supported_service_tiers}"
        ), "spawn_agent_settings"));
    }

    config.service_tier = Some(requested_service_tier.to_string());
    Ok(())
}
