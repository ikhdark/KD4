//! Owns the settlement of an archive or restore move that its owner abandoned.

use std::path::Path;

use tracing::warn;

use crate::state_integration::reconcile_rollout;

/// Only this maintenance owner resolves abandoned moves. The stable logical
/// lease excludes a live mover, and checking both exact endpoints avoids a
/// request-time inventory walk or a guessed winner after an ambiguous failure.
pub(in crate::state_integration) async fn recover_pending_indexed_rollout_moves(
    runtime: &codex_state::StateRuntime,
    codex_home: &Path,
) -> anyhow::Result<()> {
    for id in runtime.pending_indexed_rollout_move_ids().await? {
        if runtime.backfill_stop_requested() {
            break;
        }
        let result = async {
            let _lease = match crate::acquire_thread_writer(codex_home, id).await {
                Ok(lease) => lease,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error.into()),
            };
            let Some((source, destination, archive)) = runtime.pending_indexed_rollout_move(id).await?
            else {
                return Ok(());
            };
            let source = crate::try_existing_rollout_path(&source).await?;
            let destination = crate::try_existing_rollout_path(&destination).await?;
            let (path, archived) = match (source, destination) {
                (Some(path), None) => (path, !archive),
                (None, Some(path)) => (path, archive),
                _ => anyhow::bail!("cannot establish one physical rollout after a pending move"),
            };
            anyhow::ensure!(crate::verified_rollout_thread_id(&path).await? == id,
                "pending rollout move path belongs to a different thread");
            let existing = runtime.get_thread(id).await?;
            let indexed = existing.as_ref().is_some_and(|row| {
                crate::plain_rollout_path(&row.rollout_path) == crate::plain_rollout_path(&path)
                    && row.archived_at.is_some() == archived
            });
            if !indexed {
                anyhow::ensure!(reconcile_rollout(runtime, &path, Some(archived)).await,
                    "failed to reconcile the committed rollout move");
            }
            runtime.finish_indexed_rollout_move(id).await
        }.await;
        if let Err(error) = result {
            warn!(target: crate::state_integration::LOG_TARGET, %id, %error, "pending rollout move still blocks thread index coverage");
        }
    }
    Ok(())
}
