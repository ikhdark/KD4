use std::collections::HashMap;

use codex_app_server_protocol_types::ThreadForkParams;
use codex_app_server_protocol_types::ThreadResumeParams;
use codex_app_server_protocol_types::ThreadSource;
use codex_app_server_protocol_types::ThreadStartParams;
use codex_app_server_protocol_types::ThreadStartSource;
use codex_core::config::Config;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use serde_json::Value;

/// Caller-owned values that vary between embedded and remote app-server transports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadLifecycleOverrides {
    pub cwd: Option<String>,
    pub permissions: Option<String>,
    pub developer_instructions: Option<String>,
    pub exclude_turns: bool,
}

/// Builds the common thread/start request from the resolved runtime configuration.
pub fn thread_start_params_from_config(
    config: &Config,
    overrides: ThreadLifecycleOverrides,
    session_start_source: Option<ThreadStartSource>,
) -> ThreadStartParams {
    ThreadStartParams {
        model: config.model.clone(),
        service_tier: service_tier_override_from_config(config),
        cwd: overrides.cwd,
        runtime_workspace_roots: Some(config.workspace_roots.clone()),
        approval_policy: Some(config.permissions.approval_policy.value().into()),
        permissions: overrides.permissions,
        config: thread_config_overrides_from_config(config),
        developer_instructions: overrides.developer_instructions,
        session_start_source,
        thread_source: Some(ThreadSource::User),
        ..ThreadStartParams::default()
    }
}

/// Builds the common thread/resume request.
pub fn thread_resume_params_from_config(
    config: &Config,
    thread_id: String,
    overrides: ThreadLifecycleOverrides,
) -> ThreadResumeParams {
    ThreadResumeParams {
        thread_id,
        model: config.model.clone(),
        service_tier: service_tier_override_from_config(config),
        cwd: overrides.cwd,
        runtime_workspace_roots: Some(config.workspace_roots.clone()),
        approval_policy: Some(config.permissions.approval_policy.value().into()),
        permissions: overrides.permissions,
        config: thread_config_overrides_from_config(config),
        developer_instructions: overrides.developer_instructions,
        exclude_turns: overrides.exclude_turns,
        ..ThreadResumeParams::default()
    }
}

/// Builds the common thread/fork request from the resolved runtime configuration.
pub fn thread_fork_params_from_config(
    config: &Config,
    thread_id: String,
    overrides: ThreadLifecycleOverrides,
) -> ThreadForkParams {
    ThreadForkParams {
        thread_id,
        model: config.model.clone(),
        service_tier: service_tier_override_from_config(config),
        cwd: overrides.cwd,
        runtime_workspace_roots: Some(config.workspace_roots.clone()),
        approval_policy: Some(config.permissions.approval_policy.value().into()),
        permissions: overrides.permissions,
        config: thread_config_overrides_from_config(config),
        base_instructions: config.base_instructions.clone(),
        developer_instructions: overrides.developer_instructions,
        thread_source: Some(ThreadSource::User),
        exclude_turns: overrides.exclude_turns,
        ..ThreadForkParams::default()
    }
}

pub fn thread_config_overrides_from_config(config: &Config) -> Option<HashMap<String, Value>> {
    let mut overrides = HashMap::new();
    let mut insert = |key: &str, value: Option<String>| {
        if let Some(value) = value {
            overrides.insert(key.to_string(), Value::String(value));
        }
    };
    insert(
        "model_reasoning_effort",
        config
            .model_reasoning_effort
            .as_ref()
            .map(std::string::ToString::to_string),
    );
    insert(
        "model_reasoning_summary",
        config
            .model_reasoning_summary
            .map(|summary| summary.to_string()),
    );
    insert(
        "model_verbosity",
        config
            .model_verbosity
            .map(|verbosity| verbosity.to_string()),
    );
    insert(
        "personality",
        config
            .personality
            .map(|personality| personality.to_string()),
    );
    if config.bypass_hook_trust {
        overrides.insert("bypass_hook_trust".to_string(), Value::Bool(true));
    }
    Some(overrides)
}

fn service_tier_override_from_config(config: &Config) -> Option<Option<String>> {
    config.service_tier.clone().map(Some).or_else(|| {
        (config.notices.fast_default_opt_out == Some(true))
            .then(|| Some(SERVICE_TIER_DEFAULT_REQUEST_VALUE.to_string()))
    })
}
