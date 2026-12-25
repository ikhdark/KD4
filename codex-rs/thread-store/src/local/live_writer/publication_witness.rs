//! Owns the witness committed before a live rollout runs ahead of its index row.

use codex_protocol::ThreadId;
use codex_rollout::RolloutRecorder;

use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use super::rollout_path;
use super::super::LocalThreadStore;

/// The barrier that creates a deferred rollout publishes a file that has no
/// indexed row. A live-thread owner commits its own witness before that; a
/// direct store caller has none, so commit one here, before any byte exists.
pub(super) async fn cover_first_publication(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    recorder: &RolloutRecorder,
) -> ThreadStoreResult<()> {
    let Some(state_db) = store.state_db.as_ref() else {
        return Ok(());
    };
    if codex_rollout::existing_rollout_path(recorder.rollout_path()).await.is_some() {
        return Ok(());
    }
    let witnessed = state_db
        .has_rollout_publication(thread_id)
        .await
        .map_err(|error| publication_error(thread_id, error))?;
    if !witnessed {
        state_db
            .begin_rollout_publication(thread_id, recorder.rollout_path())
            .await
            .map_err(|error| publication_error(thread_id, error))?;
    }
    Ok(())
}

fn publication_error(thread_id: ThreadId, error: impl std::fmt::Display) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("rollout publication witness for {thread_id}: {error}"),
    }
}

/// Commit the witness before the rollout of this live thread can run ahead of its
/// indexed row. The caller owns the returned epoch; `None` means no index exists.
pub(in crate::local) async fn begin_rollout_publication(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadStoreResult<Option<i64>> {
    let Some(state_db) = store.state_db.as_ref() else {
        return Ok(None);
    };
    let path = rollout_path(store, thread_id).await?;
    state_db
        .begin_rollout_publication(thread_id, &path)
        .await
        .map(Some)
        .map_err(|error| publication_error(thread_id, error))
}

/// Retire exactly the epoch the caller settled; a newer epoch stays untouched.
pub(in crate::local) async fn settle_rollout_publication(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    generation: i64,
) -> ThreadStoreResult<()> {
    let Some(state_db) = store.state_db.as_ref() else {
        return Ok(());
    };
    state_db
        .finish_rollout_publication(thread_id, generation)
        .await
        .map_err(|error| publication_error(thread_id, error))
}
