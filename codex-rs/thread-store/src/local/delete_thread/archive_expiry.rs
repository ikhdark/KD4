//! Owns deleting archived threads older than the retention cutoff.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use codex_rollout::ARCHIVED_SESSIONS_SUBDIR;

use crate::ThreadStoreResult;
use crate::local::delete_thread::LocalThreadStore;
use crate::local::delete_thread::delete_recovery_error;
use crate::local::delete_thread::staging::DeleteStageOwners;
use crate::local::delete_thread::staging::acquire_delete_moves;
use crate::local::delete_thread::staging::acquire_delete_writers;
use crate::local::delete_thread::staging::require_staged_delete_recovery;
use crate::local::delete_thread::staging::stage_thread_deletes_prepared;

const EXPIRY_DEFERRED: &str = "archive expiry deferred";

const MAX_ARCHIVE_BATCH: usize = 16;

/// Use a maintenance-only store (no process-local recorder to pause). A live
/// writer in any store therefore conflicts instead of being quiesced for expiry.
pub(in crate::local) async fn expire_archives(store: &LocalThreadStore, cutoff: i64) -> ThreadStoreResult<()> {
    let Some(db) = store.state_db.as_ref() else { return Ok(()) };
    let archive = store.config.codex_home.join(ARCHIVED_SESSIONS_SUBDIR);
    let archive = match tokio::fs::canonicalize(archive).await {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(delete_recovery_error(error)),
    };
    // The index can outlive a rollout. Do not rescan all active histories for
    // each stale row or create writer leases for conversations with no archive.
    let mut physical = std::collections::HashSet::new();
    let mut entries = tokio::fs::read_dir(&archive).await.map_err(delete_recovery_error)?;
    while let Some(entry) = entries.next_entry().await.map_err(delete_recovery_error)? {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let name = name.strip_suffix(".zst").unwrap_or(name);
        if let Some(stem) = name.strip_suffix(".jsonl")
            && let Some(id) = stem.get(stem.len().saturating_sub(36)..)
            && let Ok(id) = codex_protocol::ThreadId::from_string(id) {
            physical.insert(id);
        }
    }
    if archive != tokio::fs::canonicalize(&store.config.codex_home).await.map_err(delete_recovery_error)?.join(ARCHIVED_SESSIONS_SUBDIR) {
        return Err(delete_recovery_error("archive root is redirected"));
    }
    let mut batch = Vec::with_capacity(MAX_ARCHIVE_BATCH);
    for id in db.expired_archive_ids(cutoff).await.map_err(delete_recovery_error)? {
        if !physical.contains(&id) {
            continue;
        }
        let Some(indexed) = db.get_thread(id).await.map_err(delete_recovery_error)? else {
            continue;
        };
        let Some(parent) = indexed.rollout_path.parent() else {
            continue;
        };
        if tokio::fs::canonicalize(parent).await.ok().as_ref() != Some(&archive) {
            continue;
        }
        if let Err(error) = require_staged_delete_recovery(store, &[id]).await {
            tracing::warn!(
                target: "codex_thread_store::local::delete_thread",
                thread_id = %id, %error, "archive expiry deferred by staged recovery"
            );
            continue;
        }
        batch.push((id, indexed.rollout_path));
        if batch.len() == MAX_ARCHIVE_BATCH {
            expire_archive_batch(store, cutoff, &archive, std::mem::take(&mut batch)).await?;
        }
    }
    if !batch.is_empty() {
        expire_archive_batch(store, cutoff, &archive, batch).await?;
    }
    Ok(())
}

async fn expire_archive_batch(
    store: &LocalThreadStore,
    cutoff: i64,
    archive: &Path,
    batch: Vec<(codex_protocol::ThreadId, PathBuf)>,
) -> ThreadStoreResult<()> {
    let store = store.clone();
    let archive = archive.to_path_buf();
    // After a transaction starts an observer must not drop an apparently
    // uncommitted stage if the SQLite tombstone has already been written.
    tokio::spawn(async move {
        let Some(db) = store.state_db.as_ref() else {
            return Ok(());
        };
        let mut prepared = Vec::new();
        for (id, indexed) in batch {
            // Hold every candidate's writer lease before enumeration; the
            // moves fence alone wouldn't exclude new active writer aliases.
            match acquire_delete_writers(&store, &[id]).await {
                Ok(writers) => prepared.push((id, indexed, writers)),
                Err(err) => tracing::warn!(
                    target: "codex_thread_store::local::delete_thread",
                    %id, %err, "{EXPIRY_DEFERRED}"
                ),
            }
        }
        if prepared.is_empty() {
            return Ok(());
        }
        let moves = match acquire_delete_moves(&store).await {
            Ok(moves) => moves,
            Err(err) => {
                tracing::warn!(
                    target: "codex_thread_store::local::delete_thread",
                    %err, "archive expiry batch deferred"
                );
                return Ok(());
            }
        };
        let ids: Vec<_> = prepared.iter().map(|(id, _, _)| *id).collect();
        let mut inventory =
            codex_rollout::ThreadRolloutInventory::scan(&store.config.codex_home, &ids).await;
        // take_paths consumes the common enumeration error. No candidate may
        // infer it has no active alias from an incomplete shared inventory.
        if !inventory.is_complete() {
            let error = inventory.take_paths(ids[0]).await.err();
            tracing::warn!(
                target: "codex_thread_store::local::delete_thread",
                ?error, "archive expiry batch deferred: incomplete rollout inventory"
            );
            return Ok(());
        }
        let mut committed = Vec::new();
        for (id, indexed, writers) in prepared {
            let mut staged = match stage_thread_deletes_prepared(
                &store,
                vec![id],
                DeleteStageOwners {
                    moves: Arc::clone(&moves),
                    writers,
                },
                &mut inventory,
                Some(cutoff),
                None,
            )
            .await
            {
                Ok(staged) => staged,
                Err(err) => {
                    tracing::warn!(
                        target: "codex_thread_store::local::delete_thread",
                        %id, %err, "{EXPIRY_DEFERRED}"
                    );
                    continue;
                }
            };
            // Filesystem wins over a stale index. No active alias may be retired.
            let indexed_name = codex_rollout::plain_rollout_path(&indexed);
            let only_archived = staged.files.files.as_ref().is_some_and(|files| {
                !files.staged_files.is_empty()
                    && files.staged_files.iter().all(|file| {
                        file.original_path.parent() == Some(archive.as_path())
                            && codex_rollout::plain_rollout_path(&file.original_path).file_name()
                                == indexed_name.file_name()
                    })
            });
            if !only_archived {
                staged.rollback().await;
                continue;
            }
            match staged.database_decision(db.delete_expired_archive(id, cutoff, &indexed)).await {
                Ok(_) => {
                    committed.push(staged);
                }
                Err(err) => {
                    staged.rollback().await;
                    tracing::warn!(
                        target: "codex_thread_store::local::delete_thread",
                        %id, %err, "{EXPIRY_DEFERRED}"
                    );
                }
            }
        }
        // Only commit decisions and rollback used the common fence. Thread
        // leases and the staging owner remain through the post-commit work.
        drop(moves);
        for staged in committed {
            staged.commit(/*database_committed*/ true).await?;
        }
        Ok(())
    })
    .await
    .map_err(delete_recovery_error)?
}
