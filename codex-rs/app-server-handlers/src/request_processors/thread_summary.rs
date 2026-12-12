use super::Thread;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use super::ThreadConfigSnapshot;
use super::ThreadSettings;
use super::ThreadStartedNotification;

pub(super) fn with_thread_spawn_agent_metadata(
    source: codex_protocol::protocol::SessionSource,
    agent_nickname: Option<String>,
    agent_role: Option<String>,
) -> codex_protocol::protocol::SessionSource {
    if agent_nickname.is_none() && agent_role.is_none() {
        return source;
    }

    match source {
        codex_protocol::protocol::SessionSource::SubAgent(
            codex_protocol::protocol::SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth,
                agent_path,
                agent_nickname: existing_agent_nickname,
                agent_role: existing_agent_role,
            },
        ) => codex_protocol::protocol::SessionSource::SubAgent(
            codex_protocol::protocol::SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth,
                agent_path,
                agent_nickname: agent_nickname.or(existing_agent_nickname),
                agent_role: agent_role.or(existing_agent_role),
            },
        ),
        _ => source,
    }
}

pub(crate) fn thread_response_active_permission_profile(
    active_permission_profile: Option<codex_protocol::models::ActivePermissionProfile>,
) -> Option<codex_app_server_protocol_types::ActivePermissionProfile> {
    active_permission_profile.map(Into::into)
}

pub(crate) fn thread_settings_from_config_snapshot(
    config_snapshot: &ThreadConfigSnapshot,
) -> ThreadSettings {
    ThreadSettings {
        sandbox_policy: None,
        collaboration_mode: None,
        cwd: config_snapshot.cwd().clone(),
        approval_policy: config_snapshot.approval_policy.into(),
        approvals_reviewer: codex_app_server_protocol_types::ApprovalsReviewer::User,
        permission_profile: config_snapshot.permission_profile.clone(),
        active_permission_profile: thread_response_active_permission_profile(
            config_snapshot.active_permission_profile.clone(),
        ),
        model: config_snapshot.model.clone(),
        model_provider: OPENAI_PROVIDER_ID.to_string(),
        service_tier: config_snapshot.service_tier.clone(),
        effort: config_snapshot.reasoning_effort.clone(),
        summary: config_snapshot.reasoning_summary,
        personality: config_snapshot.personality,
    }
}

pub(crate) fn thread_settings_from_core_snapshot(
    snapshot: codex_protocol::protocol::ThreadSettingsSnapshot,
) -> ThreadSettings {
    let codex_protocol::protocol::ThreadSettingsSnapshot {
        model,
        service_tier,
        approval_policy,
        permission_profile,
        active_permission_profile,
        cwd,
        reasoning_effort,
        reasoning_summary,
        personality,
        ..
    } = snapshot;
    ThreadSettings {
        sandbox_policy: None,
        collaboration_mode: None,
        permission_profile,
        cwd,
        approval_policy: approval_policy.into(),
        approvals_reviewer: codex_app_server_protocol_types::ApprovalsReviewer::User,
        active_permission_profile: thread_response_active_permission_profile(
            active_permission_profile.flatten(),
        ),
        model,
        model_provider: OPENAI_PROVIDER_ID.to_string(),
        service_tier: service_tier.flatten(),
        effort: reasoning_effort.flatten(),
        summary: reasoning_summary.flatten(),
        personality: personality.flatten(),
    }
}

pub(super) fn thread_started_notification(thread: &mut Thread) -> ThreadStartedNotification {
    // Clone only metadata; the response keeps ownership of the restored history.
    let turns = std::mem::take(&mut thread.turns);
    let notification = ThreadStartedNotification {
        thread: thread.clone(),
    };
    thread.turns = turns;
    notification
}

