//! Owns the settlement of an archive or restore move that its owner abandoned.

use std::path::Path;

use codex_protocol::ThreadId;
use tracing::warn;

use super::recovery::ensure_rollout_of_thread;
use super::row_repair::reconcile_rollout_for_coverage;

/// Only this maintenance owner resolves abandoned moves. The stable logical
/// lease excludes a live mover, and checking both exact endpoints avoids a
/// request-time inventory walk or a guessed winner after an ambiguous failure.
pub(in crate::state_integration) async fn recover_pending_indexed_rollout_moves(
    runtime: &codex_state::StateRuntime,
    codex_home: &Path,
    after: &mut Option<ThreadId>,
) -> anyhow::Result<()> {
    let mut pending = runtime.pending_indexed_rollout_move_ids(*after).await?;
    if pending.is_empty() && after.is_some() {
        *after = None;
        pending = runtime.pending_indexed_rollout_move_ids(None).await?;
    }
    for id in pending {
        if runtime.backfill_stop_requested() {
            break;
        }
        *after = Some(id);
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
            ensure_rollout_of_thread(&path, id).await?;
            let existing = runtime.get_thread(id).await?;
            let indexed = existing.as_ref().is_some_and(|row| {
                crate::plain_rollout_path(&row.rollout_path) == crate::plain_rollout_path(&path)
                    && row.archived_at.is_some() == archived
            });
            if !indexed {
                anyhow::ensure!(reconcile_rollout_for_coverage(runtime, &path, archived).await,
                    "failed to reconcile the committed rollout move");
                if existing.is_some() {
                    // An unreadable rollout moves its existing row without a new extraction.
                    crate::state_integration::read_repair_rollout_path(
                        Some(runtime), Some(id), Some(archived), &path,
                    ).await;
                }
            }
            runtime.finish_indexed_rollout_move(id).await
        }.await;
        if let Err(error) = result {
            warn!(target: crate::state_integration::LOG_TARGET, %id, %error, "pending rollout move still blocks thread index coverage");
        }
    }
    Ok(())
}
