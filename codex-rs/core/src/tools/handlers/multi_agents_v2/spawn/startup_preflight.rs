//! Owns proving a worker configuration can start before a slot is used.

use crate::FunctionCallError;
use crate::config::Config;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

pub(crate) async fn worker_startup_preflight(
    session: &Session,
    turn: &TurnContext,
    config: &Config,
    environment: &crate::session::turn_context::TurnEnvironment,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<(), FunctionCallError> {
    if config.permissions.approval_policy.value() != turn.approval_policy.value()
        || config.permissions.allow_login_shell != turn.config.permissions.allow_login_shell
    {
        return Err(FunctionCallError::RespondToModel("worker preflight rejected divergent inherited restrictions".into()));
    }
    let model = config.model.as_deref().filter(|model| !model.trim().is_empty())
        .ok_or_else(|| FunctionCallError::RespondToModel("worker preflight requires a resolved model".into()))?;
    let info = session.services.models_manager
        .get_model_info(
            model,
            &config.to_models_manager_config(),
        )
        .await
        .map_err(|error| FunctionCallError::RespondToModel(format!(
            "worker preflight could not resolve model metadata: {error}"
        )))?;
    let effort = crate::client::request_effort_for_model(&info, config.model_reasoning_effort.clone());
    crate::client::validate_request_effort_for_model(&info, effort.as_ref())
        .map_err(FunctionCallError::RespondToModel)?;
    let selected_tier = crate::session::get_service_tier(
        session.services.agent_control.root_service_tier(),
        config.features.enabled(codex_features::Feature::FastMode),
        &info,
    );
    info.validate_explicit_flex(selected_tier.as_deref())
        .map_err(FunctionCallError::RespondToModel)?;
    crate::tools::workspace_preflight::require_accessible_workspace(
        environment, &codex_utils_path_uri::PathUri::from_abs_path(&config.cwd), cancellation,
    ).await
}
