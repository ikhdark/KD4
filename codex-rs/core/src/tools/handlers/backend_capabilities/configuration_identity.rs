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

pub(crate) fn configuration_identity(value: &impl serde::Serialize) -> Result<String, FunctionCallError> {
    let mut value = serde_json::to_value(value)
        .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
    // Provider headers/query parameters use HashMaps. Their insertion order is
    // not a configuration change; retain array order and canonicalize objects.
    value.sort_all_objects();
    let bytes = serde_json::to_vec(&value)
        .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
    Ok(format!("v1:{}", hex::encode(sha2::Sha256::digest(bytes))))
}

pub(crate) fn turn_configuration(turn: &crate::session::turn_context::TurnContext) -> Result<serde_json::Value, FunctionCallError> {
    Ok(json!({
        "model": turn.model_info.slug,
        "input_modalities": turn.model_info.input_modalities,
        "reasoning_effort": turn.request_reasoning_effort(),
        "service_tier": turn.config.service_tier,
        "developer_instructions_revision": configuration_identity(&turn.developer_instructions)?,
        "base_override_revision": configuration_identity(&turn.config.base_instructions)?,
        "approval_policy": turn.approval_policy.value(),
        "validation_mode": turn.validation_mode,
        "allow_login_shell": turn.config.permissions.allow_login_shell,
        "shell_environment_policy_revision": shell_environment_policy_identity(&turn.config.permissions.shell_environment_policy)?,
        "permission_semantics": "restrictions_only_not_a_grant",
    }))
}

pub(crate) fn shell_environment_policy_identity(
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
