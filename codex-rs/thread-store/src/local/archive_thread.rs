use chrono::Utc;

use super::LocalThreadStore;
use super::rollout_path::matching_rollout_file_name;
use super::rollout_path::scoped_rollout_path_async;
use crate::ArchiveThreadParams;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

pub(super) async fn archive_thread(
    store: &LocalThreadStore,
    params: ArchiveThreadParams,
) -> ThreadStoreResult<()> {
    let store = store.clone();
    // The relocation and its index settlement retain the logical lease even
    // when the caller stops observing the blocking filesystem operation.
    tokio::spawn(async move { archive_thread_owned(&store, params).await })
        .await
        .map_err(|error| ThreadStoreError::Internal {
            message: error.to_string(),
        })?
}

async fn archive_thread_owned(
    store: &LocalThreadStore,
    params: ArchiveThreadParams,
) -> ThreadStoreResult<()> {
    let thread_id = params.thread_id;
    // Keep the live writer generation and close only its physical handle.
    // A failed preflight or move resumes that same recorder under this order.
    let order = std::sync::Arc::new(store.lock_rollout_publication(thread_id).await);
    let (lease, paused) = match store.live_recorder(thread_id).await {
        Ok(recorder) => {
            let recorder = super::live_writer::recorder_before_rollout_write(
                store, thread_id, Some(&recorder),
            ).await?;
            let lease = recorder.writer_lease().ok_or_else(|| ThreadStoreError::Conflict {
                message: format!("thread {thread_id} no longer owns the rollout writer"),
            })?;
            // Allow a deferred writer with queued data to materialize before
            // discovery. A failed archive still retains its writer.
            super::live_writer::persist_recorder(store, thread_id, &recorder).await?;
            let guard = recorder.pause_for_maintenance_ordered(std::sync::Arc::clone(&order), false)
                .await.map_err(super::delete_thread::delete_recovery_error)?;
            (lease, Some((recorder, guard)))
        }
        Err(ThreadStoreError::ThreadNotFound { .. }) =>
            (store.acquire_writer_lease(thread_id, false).await?, None),
        Err(error) => return Err(error),
    };
    let state_db_ctx = store.state_db().await;
    let moves = codex_rollout::lock_rollout_moves(&store.config.codex_home)
        .await
        .map_err(|error| ThreadStoreError::Internal {
            message: error.to_string(),
        })?;
    let copies = codex_rollout::find_thread_rollout_paths(&store.config.codex_home, thread_id)
        .await
        .map_err(|error| ThreadStoreError::Internal {
            message: error.to_string(),
        })?;
    let logical_copies: std::collections::HashSet<_> = copies
        .iter()
        .map(|path| codex_rollout::plain_rollout_path(path))
        .collect();
    if logical_copies.len() > 1 {
        return Err(ThreadStoreError::Conflict {
            message: format!(
                "thread {thread_id} has multiple canonical rollouts; archive left every copy unchanged"
            ),
        });
    }
    let sessions_root = store.config.codex_home.join(codex_rollout::SESSIONS_SUBDIR);
    // Only an active copy can be archived; as in the mover, prefer plain
    // when both physical representations belong to this logical rollout.
    let rollout_path = copies
        .into_iter()
        .filter(|path| path.starts_with(&sessions_root))
        .min_by_key(|path| path.extension().is_some_and(|extension| extension == "zst"))
        .ok_or(ThreadStoreError::ThreadNotFound { thread_id })?;
    let canonical_rollout_path =
        scoped_rollout_path_async(sessions_root.clone(), rollout_path.clone(), "sessions")
            .await?;
    matching_rollout_file_name(
        canonical_rollout_path.as_path(),
        thread_id,
        rollout_path.as_path(),
    )?;
    // An index hit cannot select the move source. Compare it to the enrolled
    // file first; only a genuinely different path needs validation or repair.
    if let Some(ctx) = state_db_ctx.as_deref() {
        let indexed = codex_rollout::state_integration::find_rollout_path_by_id(
            Some(ctx),
            thread_id,
            Some(false),
            "archive_thread",
        )
        .await;
        let canonical_plain = codex_rollout::plain_rollout_path(&canonical_rollout_path);
        let indexed_matches = indexed.as_deref().is_some_and(|indexed| {
            let indexed_plain = codex_rollout::plain_rollout_path(indexed);
            indexed_plain == canonical_plain
                || indexed_plain == codex_rollout::plain_rollout_path(&rollout_path)
        });
        if !indexed_matches {
            let indexed_physical = match indexed {
                Some(indexed) => codex_rollout::existing_rollout_path(&indexed).await,
                None => None,
            };
            if let Some(indexed) = indexed_physical
                && codex_rollout::verified_rollout_thread_id(&indexed)
                    .await
                    .is_ok_and(|id| id == thread_id)
            {
                // Preserve the scope refusal for a verified out-of-root index
                // path, and allow another spelling of the same canonical file.
                let canonical_indexed =
                    scoped_rollout_path_async(sessions_root, indexed, "sessions").await?;
                if codex_rollout::plain_rollout_path(&canonical_indexed) != canonical_plain {
                    return Err(ThreadStoreError::Conflict {
                        message: format!(
                            "thread {thread_id} has multiple canonical rollouts; archive left every copy unchanged"
                        ),
                    });
                }
            } else {
                // Keep the old filesystem fallback's repair, including rebuilding missing rows.
                codex_rollout::state_integration::read_repair_rollout_path(
                    Some(ctx),
                    Some(thread_id),
                    Some(false),
                    rollout_path.as_path(),
                )
                .await;
            }
        }
    }

    let archive_folder = store
        .config
        .codex_home
        .join(codex_rollout::ARCHIVED_SESSIONS_SUBDIR);
    // The index can be absent or fail to settle after a successful move.
    // Record the earliest safe expiry on the stable writer lease before moving.
    let home = store.config.codex_home.clone();
    let (_lease, moves) = tokio::task::spawn_blocking(move || {
        if codex_rollout::home_retention_enabled(&home) {
            lease
                .set_modified(std::time::SystemTime::now())
                .map_err(super::delete_thread::delete_recovery_error)?;
            lease
                .sync_all()
                .map_err(super::delete_thread::delete_recovery_error)?;
        }
        Ok::<_, ThreadStoreError>((lease, moves))
    })
    .await
    .map_err(super::delete_thread::delete_recovery_error)??;
    if let Some(ctx) = state_db_ctx.as_ref() {
        let logical_source = codex_rollout::plain_rollout_path(&canonical_rollout_path);
        let file_name = logical_source.file_name().ok_or_else(|| ThreadStoreError::Internal {
            message: "rollout move source has no name".to_string(),
        })?;
        ctx.begin_indexed_rollout_move(thread_id, &logical_source, &archive_folder.join(file_name), true)
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("cannot record rollout move in the thread index: {error}"),
            })?;
    }
    let archived_path = codex_rollout::move_rollout_to_directory_with_owner(
        &canonical_rollout_path,
        &archive_folder,
        Some(moves),
    )
    .await
    .map_err(|err| ThreadStoreError::Internal {
        message: format!("failed to archive thread: {err}"),
    })?;

    if let Some((recorder, guard)) = paused {
        guard.commit();
        recorder.wait_for_writer_retirement().await;
        super::live_writer::remove_current_recorder(store, thread_id, &recorder).await;
    }
    if let Some(ctx) = state_db_ctx {
        let settlement = async {
            ctx.mark_archived(thread_id, archived_path.as_path(), Utc::now()).await?;
            ctx.finish_indexed_rollout_move(thread_id).await
        }.await;
        if let Err(err) = settlement {
            return Err(ThreadStoreError::Internal {
                message: format!(
                    "thread {thread_id} moved on disk, but SQLite index settlement failed; \
                     reconciliation is required: {err}"
                ),
            });
        }
    }
    Ok(())
}

