use std::path::PathBuf;

use codex_app_server_client::ThreadLifecycleOverrides;
use codex_app_server_client::thread_resume_params_from_config as build_thread_resume_params;
use codex_app_server_client::thread_start_params_from_config as build_thread_start_params;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_core::config::Config;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::SessionConfiguredEvent;
use codex_utils_absolute_path::AbsolutePathBuf;

pub(super) fn thread_start_params_from_config(config: &Config) -> ThreadStartParams {
    build_thread_start_params(
        config,
        thread_lifecycle_overrides_from_config(config, /*exclude_turns*/ false),
        /*session_start_source*/ None,
    )
}

pub(super) fn thread_resume_params_from_config(
    config: &Config,
    thread_id: String,
) -> ThreadResumeParams {
    build_thread_resume_params(
        config,
        thread_id,
        thread_lifecycle_overrides_from_config(config, /*exclude_turns*/ true),
    )
}

fn thread_lifecycle_overrides_from_config(
    config: &Config,
    exclude_turns: bool,
) -> ThreadLifecycleOverrides {
    ThreadLifecycleOverrides {
        cwd: Some(config.cwd.to_string_lossy().to_string()),
        permissions: permissions_selection_from_config(config),
        developer_instructions: None,
        exclude_turns,
    }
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
        &response.thread.session_id,
        &response.thread.id,
        response.thread.parent_thread_id.as_deref(),
        response.thread.thread_source.clone(),
        response.thread.name.clone(),
        response.thread.path.clone(),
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
        &response.thread.session_id,
        &response.thread.id,
        response.thread.parent_thread_id.as_deref(),
        response.thread.thread_source.clone(),
        response.thread.name.clone(),
        response.thread.path.clone(),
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
    session_id: &str,
    thread_id: &str,
    parent_thread_id: Option<&str>,
    thread_source: Option<codex_protocol::protocol::ThreadSource>,
    thread_name: Option<String>,
    rollout_path: Option<PathBuf>,
    model: String,
    model_provider_id: String,
    service_tier: Option<String>,
    approval_policy: AskForApproval,
    permission_profile: PermissionProfile,
    active_permission_profile: Option<codex_protocol::models::ActivePermissionProfile>,
    cwd: AbsolutePathBuf,
    reasoning_effort: Option<codex_protocol::openai_models::ReasoningEffort>,
) -> Result<SessionConfiguredEvent, String> {
    let session_id = SessionId::from_string(session_id)
        .map_err(|err| format!("session id `{session_id}` is invalid: {err}"))?;
    let thread_id = ThreadId::from_string(thread_id)
        .map_err(|err| format!("thread id `{thread_id}` is invalid: {err}"))?;
    let parent_thread_id = parent_thread_id
        .map(ThreadId::from_string)
        .transpose()
        .map_err(|err| format!("parent thread id is invalid: {err}"))?;

    Ok(SessionConfiguredEvent {
        session_id,
        thread_id,
        forked_from_id: None,
        parent_thread_id,
        thread_source,
        thread_name,
        model,
        model_provider_id,
        service_tier,
        approval_policy,
        permission_profile,
        active_permission_profile,
        cwd,
        reasoning_effort,
        initial_messages: None,
        rollout_path,
    })
}
