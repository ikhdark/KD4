//! Owns keeping the indexed path equal to the live writer's file.

use codex_protocol::ThreadId;
use codex_rollout::RolloutRecorder;
use tracing::warn;

use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use super::super::LocalThreadStore;

pub(in crate::local) async fn sync_materialized_rollout_path(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    recorder: &RolloutRecorder,
) -> ThreadStoreResult<()> {
    // Publication order already binds the caller to this writer generation.
    let rollout_path = recorder.rollout_path();
    // The first use of the state database starts deletion recovery, so it waits
    // for a rollout on disk. After it, only a path mismatch can require repair.
    let first_observation = store.deletion_recovery.get().is_none();
    if first_observation && codex_rollout::existing_rollout_path(rollout_path).await.is_none() {
        return Ok(());
    }
    let Some(state_db) = store.state_db().await else {
        return Ok(());
    };
    let result: ThreadStoreResult<()> = async {
        // Read repair and other processes can change the row independently of
        // this recorder's lifetime; do not memoize the DB comparison.
        let matches = state_db.thread_rollout_path_matches(thread_id, rollout_path).await;
        if matches.as_ref().is_ok_and(|matches| *matches) {
            return Ok(());
        }
        if !first_observation && codex_rollout::existing_rollout_path(rollout_path).await.is_none() {
            return Ok(());
        }
        matches.map_err(|err| update_failed(thread_id, err))?;
        let updated = state_db
            .patch_existing_thread_metadata(thread_id, |current| {
                if codex_rollout::existing_rollout_path_blocking(rollout_path).is_none() {
                    return;
                }
                current.rollout_path = rollout_path.to_path_buf();
            })
            .await
            .map_err(|err| update_failed(thread_id, err))?;
        if !updated {
            // The first bytes of a live writer can precede its first metadata
            // barrier, which creates the row. Its witness covers that gap and the
            // maintenance owner settles it; withdrawing coverage would only add a pass.
            if state_db.has_rollout_publication(thread_id).await.unwrap_or(false) {
                return Ok(());
            }
            return Err(ThreadStoreError::Internal {
                message: format!("materialized rollout {thread_id} has no indexed row"),
            });
        }
        Ok(())
    }
    .await;
    if let Err(err) = result {
        warn!(target: super::LOG_TARGET, "failed to sync materialized rollout path for thread {thread_id}: {err}");
        if let Err(error) = state_db.invalidate_thread_index().await {
            warn!(target: super::LOG_TARGET, %thread_id, %error, "failed to withdraw coverage after rollout publication");
        }
        return Err(err);
    }
    Ok(())
}

fn update_failed(thread_id: ThreadId, err: impl std::fmt::Display) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("failed to update thread metadata for {thread_id}: {err}"),
    }
}
