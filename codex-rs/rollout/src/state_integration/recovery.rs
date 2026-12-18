use codex_protocol::ThreadId;
use std::path::Path;
use tracing::warn;

use super::reconcile_rollout;

/// Only this maintenance owner resolves abandoned moves. The stable logical
/// lease excludes a live mover, and checking both exact endpoints avoids a
/// request-time inventory walk or a guessed winner after an ambiguous failure.
pub(super) async fn recover_pending_indexed_rollout_moves(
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
            warn!(target: super::LOG_TARGET, %id, %error, "pending rollout move still blocks thread index coverage");
        }
    }
    Ok(())
}

/// A live writer commits a publication witness before it publishes rollout
/// bytes its row does not cover, and removes it once its metadata settled. A
/// free writer lease proves that no owner is left to settle a witness, so the
/// certificate is withdrawn until [`recover_pending_rollout_publications`]
/// reconciles that rollout. A held lease is a live owner, whose bounded lag is
/// the ordinary settlement delay, not a crash. Marking only an exact epoch keeps
/// a witness that a newer owner opened after the probe. A lease that could not
/// be probed proves no live owner either, so it withholds coverage the same way
/// until recovery under that lease, or a still-live owner, settles the epoch.
pub async fn flag_abandoned_rollout_publications(
    runtime: &codex_state::StateRuntime,
    codex_home: &Path,
) -> anyhow::Result<()> {
    // One probe per thread, as in recovery: two handles of this process probing
    // one lease at once would each read the other as a live owner.
    let mut slots = std::collections::HashMap::new();
    let mut threads: Vec<(ThreadId, Vec<i64>)> = Vec::new();
    for (id, generation, abandoned) in runtime.rollout_publication_witnesses().await? {
        if abandoned {
            continue;
        }
        let slot = *slots.entry(id).or_insert_with(|| {
            threads.push((id, Vec::new()));
            threads.len() - 1
        });
        threads[slot].1.push(generation);
    }
    for batch in threads.chunks(PUBLICATION_LEASE_PROBE_CONCURRENCY) {
        let ownerless = futures::future::join_all(
            batch
                .iter()
                .map(|(id, _)| rollout_publication_owner_is_gone(codex_home, *id)),
        )
        .await;
        // Only the epochs read before the probe, in witness order.
        for ((id, generations), ownerless) in batch.iter().zip(ownerless) {
            if !ownerless {
                continue;
            }
            for generation in generations {
                runtime.mark_rollout_publication_abandoned(*id, *generation).await?;
            }
        }
    }
    Ok(())
}

/// Thread leases probed at once by [`flag_abandoned_rollout_publications`].
const PUBLICATION_LEASE_PROBE_CONCURRENCY: usize = 8;

/// Whether no live owner is left to settle this thread's publication witnesses.
async fn rollout_publication_owner_is_gone(codex_home: &Path, id: ThreadId) -> bool {
    match crate::acquire_thread_writer(codex_home, id).await {
        // Release at once: this probe must not delay a real owner's acquisition.
        Ok(free) => {
            drop(free);
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
        Err(error) => {
            warn!(target: super::LOG_TARGET, %id, %error, "could not probe the writer lease of an unsettled rollout publication; withholding thread index coverage");
            true
        }
    }
}

/// [`flag_abandoned_rollout_publications`] for one thread, for a reader that
/// relies on that thread's row alone. It marks only the epochs read before the
/// probe, and says nothing about any other thread.
pub async fn flag_abandoned_rollout_publications_of(
    runtime: &codex_state::StateRuntime,
    codex_home: &Path,
    id: ThreadId,
) -> anyhow::Result<()> {
    let witnesses = runtime.rollout_publications(id).await?;
    if witnesses.is_empty() || !rollout_publication_owner_is_gone(codex_home, id).await {
        return Ok(());
    }
    for (_, generation) in witnesses {
        runtime.mark_rollout_publication_abandoned(id, generation).await?;
    }
    Ok(())
}

/// Reconcile the canonical rollout of an ownerless publication witness, then
/// remove exactly the epoch that was reconciled. The caller must own the stable
/// writer lease for `id`: the maintenance owner after it acquired a free lease,
/// or an opener that must not wait on the certificate this witness withholds.
pub async fn settle_abandoned_rollout_publication(
    runtime: &codex_state::StateRuntime,
    codex_home: &Path,
    id: ThreadId,
) -> anyhow::Result<()> {
    // Only the epochs read here are settled; the caller's lease means nobody can
    // open a newer one meanwhile, and a later one would keep its own witness.
    let witnesses = runtime.rollout_publications(id).await?;
    let Some((recorded, _)) = witnesses.last() else {
        return Ok(());
    };
    // Archival may have moved the file after the witness named its active path.
    let plain = crate::plain_rollout_path(recorded);
    let active = crate::try_existing_rollout_path(&plain).await?;
    let archived = match plain.file_name() {
        Some(name) => {
            crate::try_existing_rollout_path(
                &codex_home.join(crate::ARCHIVED_SESSIONS_SUBDIR).join(name),
            )
            .await?
        }
        None => None,
    };
    let (path, archived) = match (active, archived) {
        (Some(path), None) => (Some(path), false),
        (None, Some(path)) => (Some(path), true),
        // The witness preceded every byte, so a crash can leave no rollout at all.
        (None, None) => (None, false),
        // A writer resumed in the archive recorded the archived path itself, so
        // both probes can name one file. Only two distinct files are ambiguous.
        (Some(active), Some(archived)) => {
            anyhow::ensure!(
                tokio::fs::canonicalize(&active).await? == tokio::fs::canonicalize(&archived).await?,
                "cannot establish one physical rollout for an unsettled publication"
            );
            (Some(archived), true)
        }
    };
    if let Some(path) = path {
        anyhow::ensure!(
            crate::verified_rollout_thread_id(&path).await? == id,
            "unsettled rollout publication path belongs to a different thread"
        );
        anyhow::ensure!(
            reconcile_rollout(runtime, &path, Some(archived)).await,
            "failed to reconcile the published rollout"
        );
    }
    for (_, generation) in witnesses {
        runtime.finish_rollout_publication(id, generation).await?;
    }
    Ok(())
}

/// Only this maintenance owner settles witnesses of writers that are gone; the
/// stable lease excludes a live owner exactly as it does for abandoned moves.
pub(super) async fn recover_pending_rollout_publications(
    runtime: &codex_state::StateRuntime,
    codex_home: &Path,
) -> anyhow::Result<()> {
    let mut settled = std::collections::HashSet::new();
    for (id, _, _) in runtime.rollout_publication_witnesses().await? {
        if runtime.backfill_stop_requested() {
            break;
        }
        // One lease and reconciliation covers every epoch of the thread.
        if !settled.insert(id) {
            continue;
        }
        let result = async {
            let _lease = match crate::acquire_thread_writer(codex_home, id).await {
                Ok(lease) => lease,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error.into()),
            };
            settle_abandoned_rollout_publication(runtime, codex_home, id).await
        }
        .await;
        if let Err(error) = result {
            warn!(target: super::LOG_TARGET, %id, %error, "unsettled rollout publication still blocks thread index coverage");
        }
    }
    Ok(())
}
