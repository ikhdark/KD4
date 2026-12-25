//! Owns proving a worker configuration can start before a slot is used.

use serde_json::Value as JsonValue;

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
) -> Result<JsonValue, FunctionCallError> {
    if config.validation_mode != turn.validation_mode
        || config.permissions.approval_policy.value() != turn.approval_policy.value()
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
            config.http_client_factory(),
        )
        .await
        .map_err(|error| FunctionCallError::RespondToModel(format!(
            "worker preflight could not resolve model metadata: {error}"
        )))?;
    let effort = crate::client::request_effort_for_model(&info, config.model_reasoning_effort.clone());
    crate::client::validate_request_effort_for_model(&info, effort.as_ref())
        .map_err(FunctionCallError::RespondToModel)?;
    let cwd = codex_utils_path_uri::PathUri::from_abs_path(&config.cwd);
    let sandbox = codex_file_system::FileSystemSandboxContext {
        permissions: config.permissions.permission_profile().clone().into(),
        workspace_roots: config.workspace_roots.iter()
            .map(codex_utils_path_uri::PathUri::from_abs_path).collect(),
        ..Default::default()
    };
    // Report the tier the worker would send now, without pinning inherited workers.
    let selected_tier = crate::session::get_service_tier(
        config
            .service_tier
            .clone()
            .or_else(|| session.services.agent_control.root_service_tier()),
        config.features.enabled(codex_features::Feature::FastMode),
        &info,
    );
    info.validate_explicit_flex(selected_tier.as_deref())
        .map_err(FunctionCallError::RespondToModel)?;
    let tier_at_preflight = info.service_tier_for_request(selected_tier);
    crate::tools::handlers::backend_capabilities::effective_snapshot(
        environment, &cwd, sandbox,
        serde_json::json!({
            "model": model,
            "input_modalities": info.input_modalities,
            "reasoning_effort": effort, "service_tier": config.service_tier,
            "service_tier_at_preflight": tier_at_preflight,
            "developer_instructions_revision": crate::tools::handlers::backend_capabilities::configuration_identity(&config.developer_instructions)?,
            "base_override_revision": crate::tools::handlers::backend_capabilities::configuration_identity(&config.base_instructions)?,
            "approval_policy": config.permissions.approval_policy.value(),
            "validation_mode": config.validation_mode,
            "allow_login_shell": config.permissions.allow_login_shell,
            "shell_environment_policy_revision": crate::tools::handlers::backend_capabilities::shell_environment_policy_identity(&config.permissions.shell_environment_policy)?,
            "permission_semantics": "restrictions_only_not_a_grant",
        }),
        codex_exec_server::CapabilityQuery::default(), true, cancellation,
    ).await
}
