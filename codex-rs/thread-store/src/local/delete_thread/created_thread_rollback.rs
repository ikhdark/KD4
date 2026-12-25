//! Owns removing a thread whose creation failed.

use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use super::StagedThreadDelete;
use super::staging::stage_thread_deletes_inner;
use super::super::LocalThreadStore;

#[derive(Clone)]
pub(super) struct RollbackStagingRetry {
    deadline: tokio::time::Instant,
    conflict_message: String,
}

pub(super) fn check_rollback_staging_cutoff(retry: Option<&RollbackStagingRetry>) -> ThreadStoreResult<()> {
    if let Some(retry) = retry
        && tokio::time::Instant::now() >= retry.deadline
    {
        return Err(ThreadStoreError::Conflict {
            message: retry.conflict_message.clone(),
        });
    }
    Ok(())
}

pub(in crate::local) async fn rollback_created_thread(
    store: &LocalThreadStore,
    thread_id: codex_protocol::ThreadId,
) -> ThreadStoreResult<()> {
    let store = store.clone();
    // StateRuntime may await auxiliary cleanup after its primary transaction
    // commits. Retain the staged files until the whole commit path finishes,
    // so dropping the caller cannot restore files for an already-deleted row.
    tokio::spawn(async move {
        if store.live_recorder(thread_id).await.is_ok() {
            super::super::live_writer::discard_thread(&store, thread_id).await?;
        }
        // Background rollout maintenance may briefly own the moves lock just
        // when startup needs to roll back an unadmitted thread. Retry only
        // pre-staging ownership conflicts, never a database commit or an
        // arbitrary persistence failure. Each failed attempt releases its
        // guards before sleeping; the existing owned task retains cleanup if
        // the request stops waiting.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut retry = None;
        let staged = loop {
            match stage_thread_deletes_inner(&store, &[thread_id], retry.clone()).await {
                Ok(staged) => break staged,
                Err(ThreadStoreError::Conflict { message }) => {
                    let retry = retry.get_or_insert(RollbackStagingRetry {
                        deadline,
                        conflict_message: message,
                    });
                    check_rollback_staging_cutoff(Some(retry))?;
                    tokio::time::sleep_until(
                        deadline.min(
                            tokio::time::Instant::now() + std::time::Duration::from_millis(25),
                        ),
                    )
                    .await;
                }
                Err(error) => return Err(error),
            }
        };
        commit_thread_delete(staged, thread_id).await
    })
    .await
    .map_err(|err| ThreadStoreError::Internal {
        message: format!("thread rollback persistence task failed: {err}"),
    })?
}

async fn commit_thread_delete(
    mut staged: StagedThreadDelete<'_>,
    thread_id: codex_protocol::ThreadId,
) -> ThreadStoreResult<()> {
    // Recovery already ran before staging acquired rollout-moves.lock.
    if let Some(state_db) = staged.store.state_db.as_ref()
        && let Err(err) = staged.database_decision(state_db.delete_thread(thread_id)).await
    {
        staged.rollback().await;
        return Err(ThreadStoreError::Internal {
            message: format!("failed to delete state for thread {thread_id}: {err}"),
        });
    }
    let database_committed = staged.store.state_db.is_some();
    staged.commit(database_committed).await
}
