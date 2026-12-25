//! Index coverage, rollout move witnesses, and stored thread projection.

mod rollout_move;
mod stored_thread;

use codex_rollout::StateDbHandle;

use super::LocalThreadStore;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
pub(super) use rollout_move::IndexedRolloutMove;
pub(super) use rollout_move::MoveDirection;
pub(super) use stored_thread::permission_profile_to_metadata_value;
pub(super) use stored_thread::stored_thread_from_index;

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
