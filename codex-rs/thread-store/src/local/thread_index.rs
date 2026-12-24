//! Index coverage, rollout move witnesses, and stored thread projection.

use std::path::Path;

use chrono::Utc;
use codex_git_utils::GitSha;
use codex_protocol::ThreadId;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::GitInfo;
use codex_protocol::protocol::SessionSource;
use codex_rollout::StateDbHandle;
use codex_state::ThreadMetadata;
use codex_state::thread_metadata_codec;

use super::LocalThreadStore;
use crate::StoredThread;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

pub(super) enum MoveDirection {
    Archive,
    Unarchive,
}

/// The caller holds the thread writer lease from before begin through settlement.
/// A failed move or settlement leaves the witness for lease-protected recovery.
#[must_use]
pub(super) struct IndexedRolloutMove {
    index: Option<StateDbHandle>,
    thread_id: ThreadId,
    direction: MoveDirection,
}

impl IndexedRolloutMove {
    pub(super) async fn begin(
        index: Option<StateDbHandle>,
        thread_id: ThreadId,
        source: &Path,
        destination_dir: &Path,
        direction: MoveDirection,
    ) -> ThreadStoreResult<Self> {
        if let Some(ctx) = &index {
            let logical_source = codex_rollout::plain_rollout_path(source);
            let file_name = logical_source.file_name().ok_or_else(|| ThreadStoreError::Internal {
                message: "rollout move source has no name".to_string(),
            })?;
            ctx.begin_indexed_rollout_move(
                thread_id,
                &logical_source,
                &destination_dir.join(file_name),
                matches!(direction, MoveDirection::Archive),
            )
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("cannot record rollout move in the thread index: {error}"),
            })?;
        }
        Ok(Self {
            index,
            thread_id,
            direction,
        })
    }

    pub(super) async fn settle(self, path: &Path) -> ThreadStoreResult<()> {
        let Some(ctx) = self.index else {
            return Ok(());
        };
        let thread_id = self.thread_id;
        let settlement = async {
            match self.direction {
                MoveDirection::Archive => ctx.mark_archived(thread_id, path, Utc::now()).await?,
                MoveDirection::Unarchive => ctx.mark_unarchived(thread_id, path).await?,
            }
            ctx.finish_indexed_rollout_move(thread_id).await
        }
        .await;
        settlement.map_err(|err| ThreadStoreError::Internal {
            message: format!(
                "thread {thread_id} moved on disk, but SQLite index settlement failed; \
                 reconciliation is required: {err}"
            ),
        })
    }
}

pub(super) async fn require_thread_index(
    store: &LocalThreadStore,
) -> ThreadStoreResult<StateDbHandle> {
    let db = store
        .state_db()
        .await
        .ok_or_else(|| ThreadStoreError::Internal {
            message: "state DB unavailable for thread queries".to_string(),
        })?;
    // A writer that died after publishing rollout bytes leaves its witness behind in
    // any process, not only at startup. Withdraw coverage before answering so the
    // maintenance owner reconciles it rather than this answer missing the prefix.
    // A failed inspection established nothing, so it cannot authorize an answer.
    codex_rollout::state_integration::flag_abandoned_rollout_publications(
        &db,
        &store.config.codex_home,
    )
    .await
    .map_err(|error| ThreadStoreError::Internal {
        message: format!(
            "thread index coverage is unavailable: could not inspect unsettled rollout publications: {error}"
        ),
    })?;
    if !db.await_thread_index().await {
        return Err(ThreadStoreError::Internal {
            message: "thread index coverage is incomplete or unavailable".to_string(),
        });
    }
    Ok(db)
}

pub(super) fn stored_thread_from_index(metadata: ThreadMetadata) -> StoredThread {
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

pub(super) fn permission_profile_from_metadata_value(value: &str) -> PermissionProfile {
    serde_json::from_str(value).unwrap_or_else(|_| PermissionProfile::read_only())
}

pub(super) fn permission_profile_to_metadata_value(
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

pub(super) fn distinct_thread_metadata_title(metadata: &ThreadMetadata) -> Option<String> {
    metadata.thread_name().map(str::to_owned)
}

pub(super) fn git_info_from_parts(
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
