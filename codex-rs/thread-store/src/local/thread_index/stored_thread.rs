//! Owns the mapping between an index row and the stored thread returned to callers.

use codex_git_utils::GitSha;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::GitInfo;
use codex_protocol::protocol::SessionSource;
use codex_state::ThreadMetadata;
use codex_state::thread_metadata_codec;

use crate::StoredThread;

pub(in crate::local) fn stored_thread_from_index(metadata: ThreadMetadata) -> StoredThread {
    let name = distinct_thread_metadata_title(&metadata);
    let rollout_path = codex_rollout::plain_rollout_path(&metadata.rollout_path);
    let mut source = metadata.session_source();
    if let Some(current_parent) = metadata.current_parent_thread_id
        && let SessionSource::SubAgent(codex_protocol::protocol::SubAgentSource::ThreadSpawn {
            parent_thread_id,
            ..
        }) = &mut source
    {
        *parent_thread_id = current_parent;
    }
    let preview = metadata
        .preview
        .clone()
        .or_else(|| metadata.first_user_message.clone())
        .unwrap_or_default();
    let permission_profile =
        permission_profile_from_metadata_value(&metadata.sandbox_policy);
    StoredThread {
        project_id: metadata.project_id,
        thread_id: metadata.id,
        session_id: metadata.session_id,
        extra_config: None,
        rollout_path: Some(rollout_path),
        forked_from_id: metadata.forked_from_id,
        parent_thread_id: metadata
            .current_parent_thread_id
            .or(metadata.rollout_parent_thread_id),
        preview,
        name,
        model_provider: metadata.model_provider,
        model: metadata.model,
        reasoning_effort: metadata.reasoning_effort,
        created_at: metadata.created_at,
        updated_at: metadata.updated_at,
        recency_at: metadata.recency_at,
        archived_at: metadata.archived_at,
        cwd: metadata.cwd,
        cli_version: metadata.cli_version,
        source,
        thread_source: metadata.thread_source,
        agent_nickname: metadata.agent_nickname,
        agent_role: metadata.agent_role,
        agent_path: metadata.agent_path,
        git_info: git_info_from_parts(
            metadata.git_sha,
            metadata.git_branch,
            metadata.git_origin_url,
        ),
        approval_mode: thread_metadata_codec::decode(&metadata.approval_mode)
            .unwrap_or(AskForApproval::OnRequest),
        permission_profile,
        token_usage: None,
        first_user_message: metadata.first_user_message,
        history: None,
    }
}

pub(in crate::local) fn permission_profile_from_metadata_value(value: &str) -> PermissionProfile {
    serde_json::from_str(value).unwrap_or_else(|_| PermissionProfile::read_only())
}

pub(in crate::local) fn permission_profile_to_metadata_value(
    permission_profile: &PermissionProfile,
) -> String {
    match serde_json::to_string(permission_profile) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(target: "codex_thread_store::local::helpers", "failed to serialize permission profile metadata: {err}");
            String::new()
        }
    }
}

pub(in crate::local) fn distinct_thread_metadata_title(metadata: &ThreadMetadata) -> Option<String> {
    metadata.thread_name().map(str::to_owned)
}

pub(in crate::local) fn git_info_from_parts(
    sha: Option<String>,
    branch: Option<String>,
    origin_url: Option<String>,
) -> Option<GitInfo> {
    if sha.is_none() && branch.is_none() && origin_url.is_none() {
        return None;
    }
    Some(GitInfo {
        commit_hash: sha.as_deref().map(GitSha::new),
        branch,
        repository_url: origin_url,
    })
}
