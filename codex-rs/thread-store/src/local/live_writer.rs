//! Runs ordered operations on a registered recorder: append, persist, flush, shutdown, discard, behind the Git fence.

mod indexed_path;
mod opening;
mod publication_witness;
mod resume_row_repair;

use std::path::PathBuf;

use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_rollout::RolloutBatchAdmission;
use codex_rollout::RolloutRecorder;

use super::LocalThreadStore;
use super::git_compatibility::recover_git_compatibility_before_write;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::error::thread_store_io_error;
pub(super) use indexed_path::sync_materialized_rollout_path;
pub(super) use opening::create_thread_with_repository_context;
pub(super) use opening::initialize;
pub(super) use opening::resume_thread;
pub(super) use publication_witness::begin_rollout_publication;
pub(super) use publication_witness::settle_rollout_publication;
use publication_witness::cover_first_publication;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const ROLLOUT_SIZE_BYTES_METRIC: &str = "codex.rollout.size_bytes";

#[expect(
    clippy::await_holding_invalid_type,
    reason = "Writer and projection maps settle together in live-recorders -> projections order; eviction only try-locks the writer map"
)]
pub(super) async fn remove_current_recorder(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    recorder: &RolloutRecorder,
) {
    let removed = {
        let mut entries = store.live_recorders.lock().await;
        if !entries
            .get(&thread_id)
            .is_some_and(|entry| entry.recorder.same_writer(recorder))
        {
            return;
        }
        let projection = store.projections.lock().await.remove(&thread_id);
        (entries.remove(&thread_id), projection)
    };
    // A projection may own a large history. Never destroy it under either map lock.
    drop(removed);
}

pub(super) async fn append_persisted_items_ordered_with_origins(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    expected: &RolloutRecorder,
    items: Vec<RolloutItem>,
    origins: &codex_rollout::DiagnosticOriginSource,
) -> ThreadStoreResult<RolloutBatchAdmission> {
    if items.is_empty() {
        return Ok(RolloutBatchAdmission::Accepted(items));
    }
    let _order = store.lock_rollout_publication(thread_id).await;
    let recorder = recorder_before_rollout_write(store, thread_id, Some(expected)).await?;
    Ok(recorder.record_owned_canonical_items_ordered(items, origins).await)
}

/// Called only while the local publication order is held. The flag avoids
/// a SQLite read per ordinary append when no Git commit could be pending.
async fn current_recorder_and_git_fence(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadStoreResult<(RolloutRecorder, bool)> {
    let entries = store.live_recorders.lock().await;
    let entry = entries
        .get(&thread_id)
        .ok_or(ThreadStoreError::ThreadNotFound { thread_id })?;
    Ok((entry.recorder.clone(), entry.git_compatibility_needs_check))
}

pub(super) async fn recorder_before_rollout_write(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    expected: Option<&RolloutRecorder>,
) -> ThreadStoreResult<RolloutRecorder> {
    let (recorder, needs_check) = current_recorder_and_git_fence(store, thread_id).await?;
    if expected.is_some_and(|expected| !recorder.same_writer(expected)) {
        return Err(ThreadStoreError::Conflict {
            message: format!("the rollout writer for thread {thread_id} changed during admission"),
        });
    }
    if needs_check {
        let _lease = recorder.writer_lease().ok_or_else(|| ThreadStoreError::Conflict {
            message: format!("thread {thread_id} no longer owns the current rollout writer"),
        })?;
        let Some(state_db) = store.state_db.as_ref() else {
            return Err(ThreadStoreError::Internal {
                message: format!("missing SQLite handle for Git compatibility fence on thread {thread_id}"),
            });
        };
        recover_git_compatibility_before_write(store, state_db, thread_id, recorder.rollout_path())
            .await?;
    }
    Ok(recorder)
}

pub(super) async fn persist_thread(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    expected: &RolloutRecorder,
) -> ThreadStoreResult<()> {
    let _order = store.lock_rollout_publication(thread_id).await;
    let recorder = recorder_before_rollout_write(store, thread_id, Some(expected)).await?;
    persist_recorder(store, thread_id, &recorder).await
}

/// The metadata owner already holds publication order. A later metadata
/// patch may commit independently without flushing across an earlier fence.
pub(super) async fn persist_thread_for_metadata(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadStoreResult<()> {
    let (recorder, needs_check) = current_recorder_and_git_fence(store, thread_id).await?;
    if needs_check {
        return Ok(());
    }
    persist_recorder(store, thread_id, &recorder).await
}

pub(super) async fn persist_recorder(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    recorder: &RolloutRecorder,
) -> ThreadStoreResult<()> {
    cover_first_publication(store, thread_id, recorder).await?;
    recorder.persist().await.map_err(thread_store_io_error)?;
    sync_materialized_rollout_path(store, thread_id, recorder).await
}

pub(super) async fn flush_thread(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    expected: &RolloutRecorder,
    durable: bool,
) -> ThreadStoreResult<ThreadStoreResult<()>> {
    let _order = store.lock_rollout_publication(thread_id).await;
    let recorder = recorder_before_rollout_write(store, thread_id, Some(expected)).await?;
    if durable {
        recorder.flush_durable().await
    } else {
        recorder.flush().await
    }
    .map_err(thread_store_io_error)?;
    Ok(sync_materialized_rollout_path(store, thread_id, &recorder).await)
}

pub(super) async fn shutdown_thread(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    expected: Option<RolloutRecorder>,
) -> ThreadStoreResult<()> {
    let store = store.clone();
    tokio::spawn(async move { shutdown_thread_owned(&store, thread_id, expected.as_ref()).await })
        .await
        .map_err(|error| ThreadStoreError::Internal {
            message: error.to_string(),
        })?
}

async fn shutdown_thread_owned(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    expected: Option<&RolloutRecorder>,
) -> ThreadStoreResult<()> {
    let _order = store.lock_rollout_publication(thread_id).await;
    let recorder = recorder_before_rollout_write(store, thread_id, expected).await?;
    let rollout_path = recorder.rollout_path().to_path_buf();
    recorder.shutdown().await.map_err(thread_store_io_error)?;
    sync_materialized_rollout_path(store, thread_id, &recorder).await?;
    if let Some(metrics) = codex_otel::global()
        && let Ok(metadata) = tokio::fs::metadata(rollout_path).await
    {
        let size_bytes = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
        let _ = metrics.histogram(ROLLOUT_SIZE_BYTES_METRIC, size_bytes, &[]);
    }
    remove_current_recorder(store, thread_id, &recorder).await;
    Ok(())
}

async fn discard_and_retire(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    recorder: &RolloutRecorder,
) -> ThreadStoreResult<()> {
    let result = recorder.discard_owned().await;
    if result.is_ok() || recorder.wait_for_writer_retirement().await {
        remove_current_recorder(store, thread_id, recorder).await;
    }
    // Retiring an already failed writer does not turn the failure into success.
    result.map_err(thread_store_io_error)
}

pub(super) async fn discard_thread(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadStoreResult<()> {
    let store = store.clone();
    let completion = tokio::spawn(async move {
        let _order = store.lock_rollout_publication(thread_id).await;
        let recorder = store.live_recorder(thread_id).await?;
        discard_and_retire(&store, thread_id, &recorder).await
    });
    // Timing out only the observer keeps eventual terminal/map settlement owned.
    tokio::time::timeout(std::time::Duration::from_secs(30), completion)
        .await
        .map_err(|_| ThreadStoreError::Internal {
            message: "timed out waiting for rollout discard settlement".into(),
        })?
        .map_err(|error| ThreadStoreError::Internal {
            message: error.to_string(),
        })?
}

pub(super) async fn rollout_path(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadStoreResult<PathBuf> {
    Ok(store
        .live_recorders
        .lock()
        .await
        .get(&thread_id)
        .ok_or(ThreadStoreError::ThreadNotFound { thread_id })?
        .recorder
        .rollout_path()
        .to_path_buf())
}
