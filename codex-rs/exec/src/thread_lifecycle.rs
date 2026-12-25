//! Owns what exec asks for when it starts or resumes a thread, and the session it gets back.

use std::collections::HashMap;

use codex_app_server_protocol_types::Thread as AppServerThread;
use codex_app_server_protocol_types::ThreadResumeParams;
use codex_app_server_protocol_types::ThreadResumeResponse;
use codex_app_server_protocol_types::ThreadSource;
use codex_app_server_protocol_types::ThreadStartParams;
use codex_app_server_protocol_types::ThreadStartResponse;
use codex_core::config::Config;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::SessionConfiguredEvent;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde_json::Value;

pub(super) fn thread_start_params_from_config(config: &Config) -> ThreadStartParams {
    ThreadStartParams {
        model: config.model.clone(),
        service_tier: service_tier_override_from_config(config),
        cwd: Some(config.cwd.to_string_lossy().to_string()),
        runtime_workspace_roots: Some(config.workspace_roots.clone()),
        approval_policy: Some(config.permissions.approval_policy.value().into()),
        permissions: permissions_selection_from_config(config),
        config: Some(thread_config_overrides_from_config(config)),
        thread_source: Some(ThreadSource::User),
        ..ThreadStartParams::default()
    }
}

pub(super) fn thread_resume_params_from_config(
    config: &Config,
    thread_id: String,
) -> ThreadResumeParams {
    ThreadResumeParams {
        thread_id,
        model: config.model.clone(),
        service_tier: service_tier_override_from_config(config),
        cwd: Some(config.cwd.to_string_lossy().to_string()),
        runtime_workspace_roots: Some(config.workspace_roots.clone()),
        approval_policy: Some(config.permissions.approval_policy.value().into()),
        permissions: permissions_selection_from_config(config),
        config: Some(thread_config_overrides_from_config(config)),
        exclude_turns: true,
        ..ThreadResumeParams::default()
    }
}

fn thread_config_overrides_from_config(config: &Config) -> HashMap<String, Value> {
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
    overrides
}

fn service_tier_override_from_config(config: &Config) -> Option<Option<String>> {
    config.service_tier.clone().map(Some).or_else(|| {
        (config.notices.fast_default_opt_out == Some(true))
            .then(|| Some(SERVICE_TIER_DEFAULT_REQUEST_VALUE.to_string()))
    })
}

fn permissions_selection_from_config(config: &Config) -> Option<String> {
    config
        .permissions
        .active_permission_profile()
        .map(permission_profile_id_from_active_profile)
}

fn permission_profile_id_from_active_profile(active: ActivePermissionProfile) -> String {
    active.id
}

pub(super) fn session_configured_from_thread_start_response(
    response: &ThreadStartResponse,
) -> Result<SessionConfiguredEvent, String> {
    session_configured_from_thread_response(
        &response.thread,
        response.model.clone(),
        response.model_provider.clone(),
        response.service_tier.clone(),
        response.approval_policy.to_core(),
        response.permission_profile.clone(),
        response.active_permission_profile.clone().map(Into::into),
        response.cwd.clone(),
        response.reasoning_effort.clone(),
    )
}

pub(super) fn session_configured_from_thread_resume_response(
    response: &ThreadResumeResponse,
) -> Result<SessionConfiguredEvent, String> {
    session_configured_from_thread_response(
        &response.thread,
        response.model.clone(),
        response.model_provider.clone(),
        response.service_tier.clone(),
        response.approval_policy.to_core(),
        response.permission_profile.clone(),
        response.active_permission_profile.clone().map(Into::into),
        response.cwd.clone(),
        response.reasoning_effort.clone(),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "session mapping keeps explicit fields"
)]
fn session_configured_from_thread_response(
    thread: &AppServerThread,
    model: String,
    model_provider_id: String,
    service_tier: Option<String>,
    approval_policy: AskForApproval,
    permission_profile: PermissionProfile,
    active_permission_profile: Option<codex_protocol::models::ActivePermissionProfile>,
    cwd: AbsolutePathBuf,
    reasoning_effort: Option<codex_protocol::openai_models::ReasoningEffort>,
) -> Result<SessionConfiguredEvent, String> {
    let session_id = SessionId::from_string(&thread.session_id)
        .map_err(|err| format!("session id `{}` is invalid: {err}", thread.session_id))?;
    let thread_id = ThreadId::from_string(&thread.id)
        .map_err(|err| format!("thread id `{}` is invalid: {err}", thread.id))?;
    let parent_thread_id = thread
        .parent_thread_id
        .as_deref()
        .map(ThreadId::from_string)
        .transpose()
        .map_err(|err| format!("parent thread id is invalid: {err}"))?;

    Ok(SessionConfiguredEvent {
        session_id,
        thread_id,
        forked_from_id: None,
        parent_thread_id,
        thread_source: thread.thread_source.clone(),
        thread_name: thread.name.clone(),
        model,
        model_provider_id,
        service_tier,
        approval_policy,
        permission_profile,
        active_permission_profile,
        cwd,
        reasoning_effort,
        initial_messages: None,
        rollout_path: thread.path.clone(),
    })
}
