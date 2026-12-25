//! Owns finding a thread's projection entry in the store's map.

use std::sync::Arc;

use codex_protocol::ThreadId;
use codex_rollout::RolloutRecorder;
use tokio::sync::OwnedSemaphorePermit;

use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use super::LocalThreadProjectionEntry;
use super::SharedLocalThreadProjection;
use super::projection_invariant_error;
use super::super::LocalThreadStore;

// Pair lookup uses the same registry order as retirement. The recorder is
// checked again under publication order before an admitted operation can write.
#[expect(
    clippy::await_holding_invalid_type,
    reason = "Bind the projection to its recorder in live-recorders -> projections order"
)]
pub(in crate::local) async fn live_entry(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadStoreResult<(RolloutRecorder, SharedLocalThreadProjection, OwnedSemaphorePermit)> {
    let (recorder, projection) = {
        let recorders = store.live_recorders.lock().await;
        let recorder = recorders
            .get(&thread_id)
            .ok_or(ThreadStoreError::ThreadNotFound { thread_id })?
            .recorder
            .clone();
        let projection = existing_entry(store, thread_id).await.ok_or_else(||
            projection_invariant_error("live writer has no projection"))?;
        (recorder, projection)
    };
    let operation = projection.acquire_operation().await?;
    Ok((recorder, projection, operation))
}

pub(in crate::local) async fn existing_entry(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> Option<SharedLocalThreadProjection> {
    store.projections.lock().await.get(&thread_id).cloned()
}

pub(in crate::local) async fn projection_entry(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> SharedLocalThreadProjection {
    store
        .projections
        .lock()
        .await
        .entry(thread_id)
        .or_insert_with(|| Arc::new(LocalThreadProjectionEntry::new()))
        .clone()
}
