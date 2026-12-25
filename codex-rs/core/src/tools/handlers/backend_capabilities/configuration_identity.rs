//! Owns the revision that identifies a turn's effective configuration.

use std::collections::BTreeMap;

use codex_exec_server::CapabilityQuery;
use serde_json::json;
use sha2::Digest;

use crate::FunctionCallError;

/// One identity owner for discovery, startup admission and generation rechecks.
/// The real filesystem operation enforces permissions; the manifest never does.
pub(crate) async fn effective_snapshot(
    environment: &crate::session::turn_context::TurnEnvironment,
    cwd: &codex_utils_path_uri::PathUri,
    sandbox: codex_exec_server::FileSystemSandboxContext,
    configuration: serde_json::Value,
    query: CapabilityQuery,
    validate_workspace: bool,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<serde_json::Value, FunctionCallError> {
    let work = async {
        if validate_workspace {
            let metadata = environment.environment.get_filesystem()
                .get_metadata(cwd, Some(&sandbox)).await
                .map_err(|error| FunctionCallError::RespondToModel(format!("workspace preflight failed: {error}")))?;
            if !metadata.is_directory {
                return Err(FunctionCallError::RespondToModel("workspace preflight requires an accessible directory".into()));
            }
        }
        let capabilities = environment.environment.capability_report(query).await
            .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
        let configuration = json!({
            "backend_revision": capabilities.manifest.as_ref().map(|manifest| &manifest.revision),
            "environment_id": environment.environment_id,
            "owner_id": environment.owner_id(), "cwd": cwd,
            "sandbox": sandbox, "effective": configuration,
        });
        let configuration_revision = configuration_identity(&configuration)?;
        Ok(json!({
            "environment_id":environment.environment_id,
            "cwd":cwd.inferred_native_path_string(),
            "configuration_revision":configuration_revision,
            "effective_configuration": configuration,
            "workspace_checked": validate_workspace,
            "advisory_only":true, "capabilities":capabilities,
        }))
    };
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(FunctionCallError::RespondToModel("capability preflight cancelled".into())),
        result = work => result,
    }
}

fn configuration_identity(value: &impl serde::Serialize) -> Result<String, FunctionCallError> {
    let mut value = serde_json::to_value(value)
        .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
    // Provider headers/query parameters use HashMaps. Their insertion order is
    // not a configuration change; retain array order and canonicalize objects.
    value.sort_all_objects();
    let bytes = serde_json::to_vec(&value)
        .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
    Ok(format!("v1:{}", hex::encode(sha2::Sha256::digest(bytes))))
}

/// What a worker or turn would run with, where it can differ from its config.
pub(crate) struct EffectiveSettings<'a> {
    pub(crate) model: &'a str,
    pub(crate) input_modalities: &'a [codex_protocol::openai_models::InputModality],
    pub(crate) reasoning_effort: Option<codex_protocol::openai_models::ReasoningEffort>,
    /// Only a worker preflight reports the tier it would send now.
    pub(crate) service_tier_at_preflight: Option<Option<String>>,
    pub(crate) developer_instructions: &'a Option<String>,
    pub(crate) approval_policy: codex_protocol::protocol::AskForApproval,
    pub(crate) validation_mode: codex_protocol::validation::ValidationMode,
}

/// The keys of an effective configuration. A new key belongs here, so that
/// discovery and worker startup keep hashing the same facts.
pub(crate) fn effective_configuration(
    config: &crate::config::Config,
    settings: EffectiveSettings<'_>,
) -> Result<serde_json::Value, FunctionCallError> {
    let EffectiveSettings {
        model, input_modalities, reasoning_effort, service_tier_at_preflight,
        developer_instructions, approval_policy, validation_mode,
    } = settings;
    let mut configuration = json!({
        "model": model,
        "input_modalities": input_modalities,
        "reasoning_effort": reasoning_effort,
        "service_tier": config.service_tier,
    });
    if let Some(tier) = service_tier_at_preflight {
        configuration["service_tier_at_preflight"] = json!(tier);
    }
    configuration["developer_instructions_revision"] = configuration_identity(developer_instructions)?.into();
    configuration["base_override_revision"] = configuration_identity(&config.base_instructions)?.into();
    configuration["approval_policy"] = json!(approval_policy);
    configuration["validation_mode"] = json!(validation_mode);
    configuration["allow_login_shell"] = config.permissions.allow_login_shell.into();
    configuration["shell_environment_policy_revision"] =
        shell_environment_policy_identity(&config.permissions.shell_environment_policy)?.into();
    configuration["permission_semantics"] = "restrictions_only_not_a_grant".into();
    Ok(configuration)
}

pub(crate) fn turn_configuration(turn: &crate::session::turn_context::TurnContext) -> Result<serde_json::Value, FunctionCallError> {
    effective_configuration(&turn.config, EffectiveSettings {
        model: &turn.model_info.slug,
        input_modalities: &turn.model_info.input_modalities,
        reasoning_effort: turn.request_reasoning_effort(),
        service_tier_at_preflight: None,
        developer_instructions: &turn.developer_instructions,
        approval_policy: turn.approval_policy.value(),
        validation_mode: turn.validation_mode,
    })
}

fn shell_environment_policy_identity(
    policy: &codex_protocol::config_types::ShellEnvironmentPolicy,
) -> Result<String, FunctionCallError> {
    // Compiled wildcard patterns are not serializable. Hash their public
    // representation and sorted overrides without exposing environment values.
    configuration_identity(&json!({
        "inherit": policy.inherit,
        "ignore_default_excludes": policy.ignore_default_excludes,
        "exclude": policy.exclude.iter().map(|pattern| (pattern.to_string(), pattern.is_case_insensitive())).collect::<Vec<_>>(),
        "set": policy.r#set.iter().collect::<BTreeMap<_, _>>(),
        "include_only": policy.include_only.iter().map(|pattern| (pattern.to_string(), pattern.is_case_insensitive())).collect::<Vec<_>>(),
    }))
}
