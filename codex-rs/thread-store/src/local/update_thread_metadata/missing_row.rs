//! Owns the baseline row for a thread that has no index row yet.

use std::path::Path;

use chrono::Utc;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionSource;
use codex_rollout::read_session_meta_line;
use codex_rollout::state_integration::apply_archive_hint;
use codex_rollout::state_integration::normalize_cwd_for_state_db;
use codex_state::ThreadMetadataBuilder;

use crate::ThreadMetadataPatch;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use super::super::LocalThreadStore;

pub(super) async fn metadata_for_missing_sqlite_row(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    rollout_path: &Path,
    rollout_path_archived: bool,
    patch: &ThreadMetadataPatch,
) -> ThreadStoreResult<codex_state::ThreadMetadata> {
    let archived_only = rollout_path_archived.then_some(true);
    if codex_rollout::try_existing_rollout_path(rollout_path)
        .await.map_err(crate::error::thread_store_io_error)?.is_some() {
        let mut metadata = codex_rollout::state_integration::extract_rollout_metadata(rollout_path)
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("failed to rebuild thread metadata for {thread_id} from {}: {error}", rollout_path.display()),
            })?;
        if metadata.id != thread_id {
            return Err(ThreadStoreError::InvalidRequest {
                message: format!("rollout identity mismatch: expected {thread_id}, found {}", metadata.id),
            });
        }
        metadata.cwd = normalize_cwd_for_state_db(&metadata.cwd);
        apply_archive_hint(&mut metadata.archived_at, archived_only, metadata.updated_at);
        return Ok(metadata);
    }
    let created_at = patch
        .created_at
        .or(patch.updated_at)
        .unwrap_or_else(Utc::now);
    let mut builder = ThreadMetadataBuilder::new(
        thread_id,
        rollout_path.to_path_buf(),
        created_at,
        patch.source.clone().unwrap_or(SessionSource::Unknown),
    );
    builder.model_provider = patch.model_provider.clone();
    validate_rollout_identity_for_new_row(store, thread_id, rollout_path).await?;
    builder.thread_source = patch.thread_source.clone().flatten();
    builder.agent_nickname = patch.agent_nickname.clone().flatten();
    builder.agent_role = patch.agent_role.clone().flatten();
    builder.agent_path = patch.agent_path.clone().flatten();
    builder.cwd = patch.cwd.as_deref().map(normalize_cwd_for_state_db).unwrap_or_default();
    builder.cli_version = patch.cli_version.clone();
    let mut metadata = builder.build();
    apply_archive_hint(&mut metadata.archived_at, archived_only, metadata.updated_at);
    Ok(metadata)
}

async fn validate_rollout_identity_for_new_row(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    rollout_path: &Path,
) -> ThreadStoreResult<()> {
    let session_meta = match read_session_meta_line(rollout_path).await {
        Ok(session_meta) => session_meta,
        Err(err) => {
            if codex_rollout::existing_rollout_path(rollout_path)
                .await
                .is_none()
                && store.live_recorders.lock().await.contains_key(&thread_id)
            {
                // A live writer may not have written its deferred SessionMeta yet.
                return Ok(());
            }
            return Err(ThreadStoreError::Internal {
                message: format!(
                    "failed to read canonical session metadata for {thread_id}: {err}"
                ),
            });
        }
    };
    if session_meta.meta.id != thread_id {
        return Err(ThreadStoreError::Internal {
            message: format!(
                "failed to rebuild thread metadata: rollout session metadata id mismatch: expected {thread_id}, found {}",
                session_meta.meta.id
            ),
        });
    }
    Ok(())
}
