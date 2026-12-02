use crate::FunctionCallError;
use crate::config::Config;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use codex_config::types::WindowsSandboxModeToml;
use codex_features::Feature;
use codex_model_provider::create_model_provider;
use codex_models_manager::manager::RefreshStrategy;
use codex_models_manager::manager::SharedModelsManager;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::error::CodexErr;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_tools::DEFAULT_READ_ONLY_AGENT_MODEL;
use codex_tools::DEFAULT_READ_ONLY_AGENT_REASONING_EFFORT;
use codex_tools::ToolOutputProjectionMetadata;
use serde::Serialize;
use serde_json::Value as JsonValue;

pub(crate) use codex_tools::DEFAULT_SPAWN_AGENT_MODEL;
pub(crate) use codex_tools::DEFAULT_SPAWN_AGENT_REASONING_EFFORT;

pub(crate) fn function_arguments(payload: ToolPayload) -> Result<String, FunctionCallError> {
    match payload {
        ToolPayload::Function { arguments } => Ok(arguments),
        _ => Err(FunctionCallError::RespondToModel(
            "collab handler received unsupported payload".to_string(),
        )),
    }
}

pub(crate) fn tool_output_json_text<T>(value: &T, tool_name: &str) -> String
where
    T: Serialize,
{
    serde_json::to_string(value).unwrap_or_else(|err| {
        JsonValue::String(format!("failed to serialize {tool_name} result: {err}")).to_string()
    })
}

pub(crate) fn tool_output_response_item<T>(
    call_id: &str,
    payload: &ToolPayload,
    value: &T,
    success: Option<bool>,
    tool_name: &str,
) -> ResponseInputItem
where
    T: Serialize,
{
    FunctionToolOutput::from_text(tool_output_json_text(value, tool_name), success)
        .to_response_item(call_id, payload)
}

pub(crate) fn tool_output_code_mode_result<T>(value: &T, tool_name: &str) -> JsonValue
where
    T: Serialize,
{
    serde_json::to_value(value).unwrap_or_else(|err| {
        JsonValue::String(format!("failed to serialize {tool_name} result: {err}"))
    })
}

pub(crate) fn tool_output_projection_metadata<T>(
    value: &T,
    success: bool,
) -> Option<ToolOutputProjectionMetadata>
where
    T: Serialize,
{
    serde_json::to_value(value)
        .ok()
        .map(|value| ToolOutputProjectionMetadata::from_json(&value, success, None))
}

const AGENT_CAPACITY_RECOVERY: &str =
    "Capacity refusal is not evidence that the target's task or result is missing. \
     Do not immediately retry or spawn a duplicate. Continue independent work; wait for a real \
     completion or capacity change before one targeted retry. Use queue-only send_message only \
     for information when no new turn is needed; it does not start work.";

pub(crate) fn collab_spawn_error(err: CodexErr) -> FunctionCallError {
    match err {
        err @ CodexErr::AgentLimitReached { .. } => FunctionCallError::RespondToModel(format!(
            "collab spawn failed: {err}. {AGENT_CAPACITY_RECOVERY}"
        )),
        CodexErr::UnsupportedOperation(message) if message == "thread manager dropped" => {
            FunctionCallError::RespondToModel("collab manager unavailable".to_string())
        }
        CodexErr::UnsupportedOperation(message) => FunctionCallError::RespondToModel(message),
        err => FunctionCallError::RespondToModel(format!("collab spawn failed: {err}")),
    }
}

pub(crate) fn collab_agent_error(agent_id: ThreadId, err: CodexErr) -> FunctionCallError {
    match err {
        err @ CodexErr::AgentLimitReached { .. } => FunctionCallError::RespondToModel(format!(
            "collab tool failed: {err}. {AGENT_CAPACITY_RECOVERY}"
        )),
        CodexErr::ThreadNotFound(id) => {
            FunctionCallError::RespondToModel(format!("agent with id {id} not found"))
        }
        CodexErr::InternalAgentDied => {
            FunctionCallError::RespondToModel(format!("agent with id {agent_id} is closed"))
        }
        CodexErr::UnsupportedOperation(message) if message == "thread manager dropped" => {
            FunctionCallError::RespondToModel("collab manager unavailable".to_string())
        }
        // The control layer's own text carries the retry or ownership guidance.
        CodexErr::UnsupportedOperation(message) => FunctionCallError::RespondToModel(message),
        err => FunctionCallError::RespondToModel(format!("collab tool failed: {err}")),
    }
}

pub(crate) fn thread_spawn_source(
    parent_thread_id: ThreadId,
    parent_session_source: &SessionSource,
    depth: i32,
    agent_role: Option<&str>,
    task_name: Option<String>,
) -> Result<SessionSource, FunctionCallError> {
    let agent_path = task_name
        .as_deref()
        .map(|task_name| {
            parent_session_source
                .get_agent_path()
                .unwrap_or_else(AgentPath::root)
                .join(task_name)
                .map_err(FunctionCallError::RespondToModel)
        })
        .transpose()?;
    Ok(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id,
        depth,
        agent_path,
        agent_nickname: None,
        agent_role: agent_role.map(str::to_string),
    }))
}


/// Builds the base config snapshot for a newly spawned sub-agent.
///
/// The returned config starts from the parent's effective config and then refreshes the
/// runtime-owned fields carried on `turn`, including the active base prompt, model selection,
/// reasoning settings, approval policy, sandbox, and cwd. Per-spawn model overrides are applied
/// after this step; cloning stale config state directly can send the child agent out with
/// the wrong provider or runtime policy.
pub(crate) fn build_agent_spawn_config(turn: &TurnContext) -> Result<Config, FunctionCallError> {
    let mut config = build_agent_shared_config(turn)?;
    config.base_instructions = (!turn.model_info.uses_default_base_instructions)
        .then(|| turn.base_instructions.text.clone());
    // Do not freeze an inherited preference into a local override. None is
    // persisted as such, so reloaded workers still follow the root. Chat-local
    // preferences and per-spawn tiers are applied after the model is resolved.
    config.service_tier = None;
    Ok(config)
}

/// New work uses the admitting step's cwd before model configuration is resolved.
/// Resume intentionally continues to use its separate stored-child configuration path.
pub(crate) fn build_agent_spawn_config_for_step(
    step: &crate::session::step_context::StepContext,
) -> Result<Config, FunctionCallError> {
    let mut config = build_agent_spawn_config(&step.turn)?;
    if let Some(cwd) = step
        .environments
        .primary()
        .and_then(|primary| primary.cwd().to_abs_path().ok())
    {
        config.cwd = cwd;
    }
    Ok(config)
}

pub(crate) fn build_agent_resume_config(turn: &TurnContext) -> Result<Config, FunctionCallError> {
    let mut config = build_agent_shared_config(turn)?;
    // For resume, keep base instructions sourced from rollout/session metadata.
    config.base_instructions = None;
    Ok(config)
}

fn build_agent_shared_config(turn: &TurnContext) -> Result<Config, FunctionCallError> {
    let base_config = turn.config.clone();
    let mut config = (*base_config).clone();
    config.model = Some(turn.model_info.slug.clone());
    config.model_provider = turn.provider.info().clone();
    config.model_reasoning_effort = turn
        .reasoning_effort
        .clone()
        .or_else(|| turn.model_info.default_reasoning_level.clone());
    config.model_reasoning_summary = Some(turn.reasoning_summary);
    config.developer_instructions = turn.developer_instructions.clone();
    apply_spawn_agent_runtime_overrides(&mut config, turn)?;

    Ok(config)
}

/// Copies runtime-only turn state onto a child config before it is handed to `AgentControl`.
///
/// These values are chosen by the live turn rather than persisted config, so leaving them stale
/// can make a child agent disagree with its parent about approval policy, cwd, or sandboxing.
pub(crate) fn apply_spawn_agent_runtime_overrides(
    config: &mut Config,
    turn: &TurnContext,
) -> Result<(), FunctionCallError> {
    config.permissions = turn.config.permissions.clone();
    config
        .permissions
        .set_permission_profile(turn.permission_profile())
        .map_err(|err| {
            FunctionCallError::RespondToModel(format!("permission_profile is invalid: {err}"))
        })?;
    config.permissions.windows_sandbox_mode = match turn.windows_sandbox_level {
        WindowsSandboxLevel::Elevated => Some(WindowsSandboxModeToml::Elevated),
        WindowsSandboxLevel::RestrictedToken => Some(WindowsSandboxModeToml::Unelevated),
        WindowsSandboxLevel::Disabled => {
            config
                .features
                .disable(Feature::WindowsSandboxElevated)
                .map_err(|err| {
                    FunctionCallError::RespondToModel(format!(
                        "windows sandbox feature state is invalid: {err}"
                    ))
                })?;
            config
                .features
                .disable(Feature::WindowsSandbox)
                .map_err(|err| {
                    FunctionCallError::RespondToModel(format!(
                        "windows sandbox feature state is invalid: {err}"
                    ))
                })?;
            None
        }
    };
    config
        .permissions
        .approval_policy
        .set(turn.approval_policy.value())
        .map_err(|err| {
            FunctionCallError::RespondToModel(format!("approval_policy is invalid: {err}"))
        })?;
    let turn_cwd = turn.cwd().clone();
    config.cwd = turn_cwd;
    config.validation_mode = turn.validation_mode;
    Ok(())
}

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
    let info = models_manager_for_spawn_config(session, turn, config)
        .get_model_info(model, &config.to_models_manager_config()).await;
    let effort = crate::client::request_effort_for_model(&info, config.model_reasoning_effort.clone());
    crate::client::validate_request_effort_for_model(&info, effort.as_ref())
        .map_err(FunctionCallError::RespondToModel)?;
    let cwd = codex_utils_path_uri::PathUri::from_abs_path(&config.cwd);
    let mut sandbox = turn.file_system_sandbox_context(None, &cwd);
    sandbox.permissions = config.permissions.permission_profile().clone().into();
    sandbox.workspace_roots = config.workspace_roots.iter()
        .map(codex_utils_path_uri::PathUri::from_abs_path).collect();
    // Report the tier the worker would send now, without pinning inherited workers.
    let tier_at_preflight = info.service_tier_for_request(crate::session::get_service_tier(
        config
            .service_tier
            .clone()
            .or_else(|| session.services.agent_control.root_service_tier()),
        config.features.enabled(codex_features::Feature::FastMode),
        &info,
    ));
    super::backend_capabilities::effective_snapshot(
        environment, &cwd, sandbox,
        serde_json::json!({
            "model_provider_id": config.model_provider_id,
            "model_provider_revision": super::backend_capabilities::configuration_identity(&config.model_provider)?,
            "model": model, "model_metadata_fallback": info.used_fallback_model_metadata,
            "input_modalities": info.input_modalities, "responses_lite": info.use_responses_lite,
            "reasoning_effort": effort, "service_tier": config.service_tier,
            "service_tier_at_preflight": tier_at_preflight,
            "developer_instructions_revision": super::backend_capabilities::configuration_identity(&config.developer_instructions)?,
            "base_override_revision": super::backend_capabilities::configuration_identity(&config.base_instructions)?,
            "approval_policy": config.permissions.approval_policy.value(),
            "validation_mode": config.validation_mode,
            "allow_login_shell": config.permissions.allow_login_shell,
            "shell_environment_policy_revision": super::backend_capabilities::shell_environment_policy_identity(&config.permissions.shell_environment_policy)?,
            "permission_semantics": "restrictions_only_not_a_grant",
        }),
        codex_exec_server::CapabilityQuery::default(), true, cancellation,
    ).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpawnAgentModelDefaults {
    ReadOnly,
    General,
}

/// Resolves explicit per-spawn model settings and built-in defaults.
///
/// Provider catalogs may qualify the built-in model slug, so default resolution accepts a
/// provider prefix while explicit model
/// overrides continue to require an exact advertised model name. Omitted settings fall back to
/// the effective provider catalog and supported effort.
pub(crate) async fn apply_spawn_agent_model_defaults_and_overrides(
    session: &Session,
    turn: &TurnContext,
    config: &mut Config,
    defaults: SpawnAgentModelDefaults,
    requested_model: Option<&str>,
    requested_reasoning_effort: Option<ReasoningEffort>,
) -> Result<(), FunctionCallError> {
    let models_manager = models_manager_for_spawn_config(session, turn, config);
    let preferences = session.thread_config_snapshot().await.subagent_settings;
    let requested_model = requested_model.or_else(|| preferences.as_ref().map(|s| s.model.as_str()));
    let preferred_effort = preferences.as_ref().map(|s| s.reasoning_effort.clone());
    let available_models = models_manager
        .list_models_shared(RefreshStrategy::Offline, config.http_client_factory())
        .await
        .map_err(|error| {
            // Leading text matched by multi_agents_v2/spawn.rs pre_effect_settings_refusal.
            FunctionCallError::RespondToModel(format!(
                "could not resolve the child model catalog: {error}"
            ))
        })?;
    let selected_model_name = match requested_model {
        Some(requested_model) => {
            find_spawn_agent_model_name(&available_models, requested_model)?
        }
        None => {
            find_default_spawn_agent_model_name(
                &available_models,
                config.model.as_deref(),
                defaults,
            )?
        }
    };

    config.model = Some(selected_model_name.clone());
    let selected_model_info = models_manager
        .get_model_info(&selected_model_name, &config.to_models_manager_config())
        .await;
    // Resolved catalog limits are not configuration overrides. Bounded forks
    // resolve their admission budget from the selected model at admission.
    let reasoning_effort = requested_reasoning_effort
        .or_else(|| {
            preferred_effort.filter(|effort| {
                // Check advertised support with only the Ultra/Max alias, not the
                // request normalizer's fallback to lower effort levels.
                let equivalent_effort = match effort {
                    ReasoningEffort::Ultra => &ReasoningEffort::Max,
                    effort => effort,
                };
                crate::client::validate_reasoning_effort(
                    &selected_model_info.slug,
                    &selected_model_info.supported_reasoning_levels,
                    equivalent_effort,
                )
                .is_ok()
            })
        })
        .or_else(|| {
            // The measured read-only effort belongs to the selected read-only model,
            // not an explicitly chosen different model or a provider fallback.
            let preferred = if defaults == SpawnAgentModelDefaults::ReadOnly
                && matches_spawn_model_slug(&selected_model_name, DEFAULT_READ_ONLY_AGENT_MODEL)
            {
                DEFAULT_READ_ONLY_AGENT_REASONING_EFFORT
            } else {
                DEFAULT_SPAWN_AGENT_REASONING_EFFORT
            };
            default_spawn_reasoning_effort(
                preferred,
                &selected_model_info.supported_reasoning_levels,
                selected_model_info.default_reasoning_level.clone(),
            )
        });

    if let Some(reasoning_effort) = reasoning_effort.as_ref() {
        let wire_effort = crate::client::request_effort_for_model(
            &selected_model_info,
            Some(reasoning_effort.clone()),
        );
        crate::client::validate_request_effort_for_model(
            &selected_model_info,
            wire_effort.as_ref(),
        )
        .map_err(FunctionCallError::RespondToModel)?;
    }
    config.model_reasoning_effort = reasoning_effort;

    Ok(())
}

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
    turn: &TurnContext,
    config: &mut Config,
    requested_service_tier: Option<&str>,
) -> Result<(), FunctionCallError> {
    let preferences = session.thread_config_snapshot().await.subagent_settings;
    let candidate_service_tiers = [
        requested_service_tier.map(str::to_string),
        config.service_tier.clone(),
        preferences.and_then(|settings| settings.service_tier),
    ];
    if candidate_service_tiers.iter().all(Option::is_none) {
        config.service_tier = None;
        return Ok(());
    }

    let model = config.model.clone().ok_or_else(|| {
        // Leading text matched by multi_agents_v2/spawn.rs pre_effect_settings_refusal.
        FunctionCallError::RespondToModel(
            "spawn_agent could not resolve the child model for service tier validation".to_string(),
        )
    })?;
    let models_manager = models_manager_for_spawn_config(session, turn, config);
    let model_info = models_manager
        .get_model_info(model.as_str(), &config.to_models_manager_config())
        .await;

    if let Some(requested_service_tier) = requested_service_tier
        && !spawn_service_tier_is_supported(&model_info, requested_service_tier)
    {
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
        // Leading text matched by multi_agents_v2/spawn.rs pre_effect_settings_refusal.
        return Err(FunctionCallError::RespondToModel(format!(
            "Service tier `{requested_service_tier}` is not supported for model `{model}`. Supported service tiers: {supported_service_tiers}"
        )));
    }

    config.service_tier =
        candidate_service_tiers
            .into_iter()
            .flatten()
            .find(|candidate_service_tier| {
                spawn_service_tier_is_supported(&model_info, candidate_service_tier.as_str())
            });
    Ok(())
}

fn models_manager_for_spawn_config(
    session: &Session,
    turn: &TurnContext,
    config: &Config,
) -> SharedModelsManager {
    if config.model_provider_id == turn.config.model_provider_id
        && config.model_provider == turn.config.model_provider
    {
        return session.services.models_manager.clone();
    }

    create_model_provider(config.model_provider.clone(), turn.auth_manager.clone()).models_manager(
        &config.model_provider_id,
        config.codex_home.to_path_buf(),
        config.model_catalog.clone(),
    )
}

fn find_spawn_agent_model_name(
    available_models: &[codex_protocol::openai_models::ModelPreset],
    requested_model: &str,
) -> Result<String, FunctionCallError> {
    available_models
        .iter()
        .find(|model| model.model == requested_model)
        .map(|model| model.model.clone())
        .ok_or_else(|| {
            const MAX_SUGGESTIONS: usize = 6;
            const MAX_MODEL_NAME_BYTES: usize = 96;

            let requested_preview = &requested_model[..requested_model
                .floor_char_boundary(requested_model.len().min(MAX_MODEL_NAME_BYTES))];
            let requested_suffix = if requested_preview.len() < requested_model.len() {
                "…"
            } else {
                ""
            };
            let mut suggestions = Vec::with_capacity(MAX_SUGGESTIONS);
            for model in available_models {
                let name = model.model.as_str();
                // Don't print truncated names as if they were valid exact overrides.
                if name.len() > MAX_MODEL_NAME_BYTES || name.chars().any(char::is_control) {
                    continue;
                }
                let shared_prefix = name
                    .bytes()
                    .zip(requested_preview.bytes())
                    .take_while(|(left, right)| left.eq_ignore_ascii_case(right))
                    .count();
                let score = (shared_prefix, model.is_default);
                let index = suggestions.partition_point(|(current, _)| *current >= score);
                if index < MAX_SUGGESTIONS {
                    if suggestions.len() == MAX_SUGGESTIONS {
                        suggestions.pop();
                    }
                    suggestions.insert(index, (score, name));
                }
            }
            let catalog_size = available_models.len();
            let catalog_hint = if suggestions.len() < catalog_size {
                " For the full catalog, page app-server model/list with includeHidden: true and the same provider configuration."
            } else {
                ""
            };
            let suggestions = if suggestions.is_empty() {
                "none shown".to_string()
            } else {
                suggestions
                    .into_iter()
                    .map(|(_, name)| name)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            // Leading text matched by multi_agents_v2/spawn.rs pre_effect_settings_refusal.
            FunctionCallError::RespondToModel(format!(
                "Unknown model `{requested_preview}{requested_suffix}` for spawn_agent. Available models ({catalog_size} total): {suggestions}.{catalog_hint}"
            ))
        })
}

fn find_default_spawn_agent_model_name(
    available_models: &[codex_protocol::openai_models::ModelPreset],
    effective_model: Option<&str>,
    defaults: SpawnAgentModelDefaults,
) -> Result<String, FunctionCallError> {
    let preferred = |slug: &str| {
        available_models
            .iter()
            .find(|model| model.model == slug)
            .or_else(|| {
                available_models
                    .iter()
                    .find(|model| matches_spawn_model_slug(&model.model, slug))
            })
    };
    let read_only_model = match defaults {
        SpawnAgentModelDefaults::ReadOnly => preferred(DEFAULT_READ_ONLY_AGENT_MODEL),
        SpawnAgentModelDefaults::General => None,
    };
    read_only_model
        .or_else(|| preferred(DEFAULT_SPAWN_AGENT_MODEL))
        .or_else(|| {
            available_models
                .iter()
                .find(|model| Some(model.model.as_str()) == effective_model)
        })
        .or_else(|| available_models.iter().find(|model| model.is_default))
        .or_else(|| available_models.first())
        .map(|model| model.model.clone())
        .ok_or_else(|| {
            // Leading text matched by multi_agents_v2/spawn.rs pre_effect_settings_refusal.
            FunctionCallError::RespondToModel(
                "spawn_agent has no models in the effective provider catalog".to_string(),
            )
        })
}

fn matches_spawn_model_slug(model: &str, slug: &str) -> bool {
    model == slug
        || model
            .strip_suffix(slug)
            .and_then(|prefix| prefix.strip_suffix('.'))
            .is_some_and(|provider| !provider.is_empty())
}

fn default_spawn_reasoning_effort(
    preferred: ReasoningEffort,
    supported: &[ReasoningEffortPreset],
    default: Option<ReasoningEffort>,
) -> Option<ReasoningEffort> {
    [Some(preferred), default]
        .into_iter()
        .flatten()
        .find(|effort| supported.iter().any(|preset| &preset.effort == effort))
        .or_else(|| supported.first().map(|preset| preset.effort.clone()))
}


