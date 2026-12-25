//! Stages rollout files for deletion under every needed owner.

use std::collections::HashSet;
use std::sync::Arc;

use codex_rollout::ARCHIVED_SESSIONS_SUBDIR;
use codex_rollout::DeleteStageKind;
use codex_rollout::RECOVERABLE_DELETE_PREFIX;

use super::AUXILIARY_RETIREMENT_PENDING;
use super::DeleteRecovery;
use super::LocalThreadStore;
use super::MAX_RECOVERY_ENTRIES;
use super::RollbackStagingRetry;
use super::StagedRolloutFile;
use super::StagedRolloutFiles;
use super::StagedThreadDelete;
use super::StagingCustody;
use super::check_rollback_staging_cutoff;
use super::checked_rollout_path;
use super::delete_recovery_error;
use super::recover_deletes_for_threads;
use super::require_sqlite_absent;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

pub(super) async fn require_staged_delete_recovery(
    store: &LocalThreadStore,
    ids: &[codex_protocol::ThreadId],
) -> ThreadStoreResult<()> {
    let message = match recover_deletes_for_threads(store, ids).await? {
        DeleteRecovery::Complete => return Ok(()),
        DeleteRecovery::More => "more staged deletion recovery remains; retry deletion",
        DeleteRecovery::Busy => "rollout maintenance is busy; deletion recovery deferred",
    };
    Err(ThreadStoreError::Conflict {
        message: message.into(),
    })
}

pub(super) async fn acquire_delete_moves(store: &LocalThreadStore) -> ThreadStoreResult<Arc<std::fs::File>> {
    codex_rollout::lock_rollout_moves(&store.config.codex_home)
        .await
        .map(Arc::new)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                ThreadStoreError::Conflict {
                    message: error.to_string(),
                }
            } else {
                delete_recovery_error(error)
            }
        })
}

pub(super) struct DeleteWriters {
    recorder_pauses: Vec<codex_rollout::RolloutMaintenanceGuard>,
    writer_leases: Vec<Arc<std::fs::File>>,
    publication_orders: Vec<Arc<tokio::sync::OwnedMutexGuard<()>>>,
}

pub(super) async fn acquire_delete_writers(
    store: &LocalThreadStore,
    requested_ids: &[codex_protocol::ThreadId],
) -> ThreadStoreResult<DeleteWriters> {
    let mut ordered_ids = requested_ids.to_vec();
    ordered_ids.sort_unstable();
    ordered_ids.dedup();
    // Match metadata/live writer lock order. Stale staging recovery above
    // owns moves first and must never wait for a local publication order.
    // Obtain all orders in a stable order before pausing any recorder.
    let mut publication_orders = Vec::with_capacity(ordered_ids.len());
    for &id in &ordered_ids {
        publication_orders.push(Arc::new(store.lock_rollout_publication(id).await));
    }
    let mut writer_leases = Vec::new();
    let mut recorder_pauses = Vec::new();
    for (id, order) in ordered_ids.into_iter().zip(&publication_orders) {
        // Never hold the registry mutex or moves lock while waiting for a writer.
        if let Ok(recorder) = store.live_recorder(id).await {
            let lease = match recorder.writer_lease() {
                Some(lease) => lease,
                None => store.acquire_writer_lease(id, false).await?,
            };
            // Inspect the authoritative head under the order and exact writer
            // lease, without reentering staged recovery via state_db().
            let preserve_bytes = if let Some(db) = store.state_db.as_ref() {
                match db.next_thread_git_compatibility_intent(id).await {
                    Ok(intent) => intent.is_some(),
                    Err(error) => {
                        // Unknown is not permission to repair or append. The
                        // authoritative delete transaction can still retire it.
                        tracing::warn!(
                            target: "codex_thread_store::local::delete_thread",
                            thread_id = %id, %error, "preserving rollout bytes during deletion: Git intent state is unknown"
                        );
                        true
                    }
                }
            } else {
                false
            };
            let pause = recorder
                .pause_for_maintenance_ordered(Arc::clone(order), preserve_bytes)
                .await
                .map_err(delete_recovery_error)?;
            writer_leases.push(lease);
            recorder_pauses.push(pause);
        } else {
            writer_leases.push(store.acquire_writer_lease(id, false).await?);
        }
    }
    Ok(DeleteWriters {
        writer_leases,
        recorder_pauses,
        publication_orders,
    })
}

pub(super) async fn stage_thread_deletes_inner<'a>(
    store: &'a LocalThreadStore,
    thread_ids: &[codex_protocol::ThreadId],
    rollback_retry: Option<RollbackStagingRetry>,
) -> ThreadStoreResult<StagedThreadDelete<'a>> {
    check_rollback_staging_cutoff(rollback_retry.as_ref())?;
    let mut seen = HashSet::new();
    let mut requested_ids = Vec::new();
    for &id in thread_ids {
        if seen.insert(id) {
            if requested_ids.len() == MAX_RECOVERY_ENTRIES {
                // A subtree must retain one authoritative commit; don't
                // silently split it into separately committed operations.
                return Err(delete_recovery_error("staged deletion exceeds the batch thread limit"));
            }
            requested_ids.push(id);
        }
    }
    // Retry recovery even if initial handle access deferred it.
    require_staged_delete_recovery(store, &requested_ids).await?;
    let writers = acquire_delete_writers(store, &requested_ids).await?;
    let moves = acquire_delete_moves(store).await?;
    let mut inventory =
        codex_rollout::ThreadRolloutInventory::scan(&store.config.codex_home, &requested_ids).await;
    stage_thread_deletes_prepared(
        store,
        requested_ids,
        DeleteStageOwners { moves, writers },
        &mut inventory,
        None,
        rollback_retry,
    )
    .await
}

pub(super) struct DeleteStageOwners {
    pub(super) moves: Arc<std::fs::File>,
    pub(super) writers: DeleteWriters,
}

pub(super) async fn stage_thread_deletes_prepared<'a>(
    store: &'a LocalThreadStore,
    requested_ids: Vec<codex_protocol::ThreadId>,
    mut owners: DeleteStageOwners,
    inventory: &mut codex_rollout::ThreadRolloutInventory,
    archive_cutoff: Option<i64>,
    rollback_retry: Option<RollbackStagingRetry>,
) -> ThreadStoreResult<StagedThreadDelete<'a>> {
    if let Some(cutoff) = archive_cutoff {
        // Keep the moves fence and the pre-inventory writer leases until the
        // age check settles. A stale inventory must never authorize deletion.
        owners = tokio::task::spawn_blocking(move || {
            for lease in &owners.writers.writer_leases {
                let modified: chrono::DateTime<chrono::Utc> = lease
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .map_err(delete_recovery_error)?
                    .into();
                if modified.timestamp() > cutoff {
                    return Err(ThreadStoreError::Conflict {
                        message: "recent archive or newly observed writer lease".into(),
                    });
                }
            }
            Ok(owners)
        })
        .await
        .map_err(delete_recovery_error)??;
    }
    let staging_kind = if store.state_db.is_some() {
        DeleteStageKind::SqliteBacked
    } else {
        // No handle may mean that initialization failed, not that this home
        // has no SQLite owner. Never stage a filesystem-only deletion then.
        require_sqlite_absent(store).await?;
        DeleteStageKind::SqliteLess
    };
    let mut candidates = Vec::new();
    let mut auxiliary_threads = Vec::new();
    let validated_batch = match store.state_db.as_ref() {
        Some(db) if requested_ids.len() > 1 => {
            // Keep the ordinary subtree path to a single SQLite read. If a
            // row is invalid or the batch fails, surface the individual error
            // at its original position relative to strict path validation.
            db.validate_threads_for_staged_deletion(&requested_ids).await.is_ok()
        }
        _ => false,
    };
    for thread_id in &requested_ids {
        let paths = inventory.take_paths(*thread_id).await.map_err(delete_recovery_error)?;
        if archive_cutoff.is_some() && (paths.is_empty() || paths.iter().any(|p| p.parent() != Some(store.config.codex_home.join(ARCHIVED_SESSIONS_SUBDIR).as_path()))) {
            return Err(ThreadStoreError::Conflict {message: "archive has no unique archived location".into()});
        }
        if !validated_batch && let Some(db) = store.state_db.as_ref() {
            db.get_thread(*thread_id).await.map_err(delete_recovery_error)?;
        }
        // Every ID whose auxiliary storage will be retired needs a retry record.
        auxiliary_threads.push(*thread_id);
        candidates.extend(paths.into_iter().map(|path| (*thread_id, path)));
    }
    check_rollback_staging_cutoff(rollback_retry.as_ref())?;
    let codex_home = store.config.codex_home.clone();
    let runtime = tokio::runtime::Handle::current();
    let files =
        tokio::task::spawn_blocking(move || {
            // Own pauses and locks before any fallible filesystem work so every
            // return path restores/unlocks before the existing writers resume.
            let mut files = StagedRolloutFiles {
                staged_files: Vec::new(),
                staging_dir: None,
                owner_lock: None,
                decision: super::DeleteDecision::Restore,
                _writer_leases: owners.writers.writer_leases,
                _publication_orders: owners.writers.publication_orders,
                recorder_pauses: owners.writers.recorder_pauses,
                _rollout_locks: Vec::new(),
                retirement_pending: false,
                _moves: Some(owners.moves),
            };
            // A queued worker may not start until after the retry cutoff.
            check_rollback_staging_cutoff(rollback_retry.as_ref())?;
            let mut paths: Vec<_> = candidates
                .iter()
                .map(|(_, path)| codex_rollout::plain_rollout_path(path))
                .collect();
            paths.sort();
            paths.dedup();
            for path in paths {
                files._rollout_locks.push(
                    codex_rollout::try_lock_rollout_for_maintenance(&path)
                        .map_err(delete_recovery_error)?,
                );
            }
            let mut original_paths = Vec::new();
            let mut seen_paths = HashSet::new();
            let canonical_home =
                std::fs::canonicalize(&codex_home).map_err(delete_recovery_error)?;
            for (thread_id, rollout_path) in candidates {
                let plain_path = codex_rollout::plain_rollout_path(&rollout_path);
                for path in codex_rollout::rollout_files_for_deletion(&plain_path)
                    .map_err(delete_recovery_error)?
                {
                    let checked_path = checked_rollout_path(&codex_home, &path, thread_id)?;
                    if seen_paths.insert(checked_path.clone()) {
                        original_paths.push((thread_id, checked_path));
                    }
                }
            }
            // Admit the retry before creating any staged state. Once admitted,
            // finish staging and commit (or restore) even if the cutoff passes.
            check_rollback_staging_cutoff(rollback_retry.as_ref())?;
            let staging_dir = if original_paths.is_empty() && auxiliary_threads.is_empty() {
                None
            } else {
                Some(
                    tempfile::Builder::new()
                        .prefix(RECOVERABLE_DELETE_PREFIX)
                        .tempdir_in(&codex_home)
                        .map_err(|err| ThreadStoreError::Internal {
                            message: format!(
                                "failed to create thread deletion staging directory: {err}"
                            ),
                        })?,
                )
            };
            let owner_lock = staging_dir
                .as_ref()
                .map(|directory| {
                    let lock = std::fs::File::options()
                        .create(true)
                        .truncate(false)
                        .read(true)
                        .write(true)
                        .open(directory.path().join(DeleteStageKind::OWNER_FILE))?;
                    lock.lock()?;
                    Ok::<_, std::io::Error>(lock)
                })
                .transpose()
                .map_err(delete_recovery_error)?;
            files.staging_dir = staging_dir;
            files.owner_lock = owner_lock;
            if let Some(directory) = &files.staging_dir {
                for id in auxiliary_threads {
                    let pending = directory
                        .path()
                        .join(staging_kind.directory_name())
                        .join(id.to_string())
                        .join(AUXILIARY_RETIREMENT_PENDING);
                    std::fs::create_dir_all(
                        pending
                            .parent()
                            .ok_or_else(|| delete_recovery_error("retirement has no parent"))?,
                    )
                    .map_err(delete_recovery_error)?;
                    std::fs::File::create(pending)
                        .and_then(|file| file.sync_all())
                        .map_err(delete_recovery_error)?;
                    files.retirement_pending = true;
                }
            }
            #[cfg(not(windows))]
            if !original_paths.is_empty() {
                // The portable restore uses hard links. Verify each source can
                // link into the stage before hiding any canonical rollout.
                let probe = tempfile::tempdir_in(&codex_home).map_err(delete_recovery_error)?;
                let target = probe.path().join("link");
                for (_, source) in &original_paths {
                    std::fs::hard_link(source, &target).map_err(delete_recovery_error)?;
                    std::fs::remove_file(&target).map_err(delete_recovery_error)?;
                }
            }
            for (thread_id, original_path) in original_paths {
                let relative = original_path
                    .strip_prefix(&canonical_home)
                    .map_err(delete_recovery_error)?;
                let staged_path = files
                    .staging_dir
                    .as_ref()
                    .ok_or_else(|| ThreadStoreError::Internal {
                        message: "thread deletion staging directory is missing".to_string(),
                    })?
                    .path()
                    .join(staging_kind.directory_name())
                    .join(thread_id.to_string())
                    .join(relative);
                let staged_parent = staged_path.parent().ok_or_else(|| {
                    delete_recovery_error("staged rollout has no parent; deletion not staged")
                })?;
                std::fs::create_dir_all(staged_parent).map_err(delete_recovery_error)?;
                std::fs::rename(&original_path, &staged_path).map_err(|err| {
                    ThreadStoreError::Internal {
                        message: format!(
                            "failed to stage rollout file `{}` for deletion: {err}",
                            original_path.display()
                        ),
                    }
                })?;
                files.staged_files.push(StagedRolloutFile {
                    original_path,
                    staged_path,
                });
            }
            Ok::<_, ThreadStoreError>(StagingCustody {
                files: Some(files),
                runtime,
            })
        })
        .await
        .map_err(|err| ThreadStoreError::Internal {
            message: format!("thread deletion staging worker failed: {err}"),
        })??;
    Ok(StagedThreadDelete {
        store,
        thread_ids: requested_ids,
        files,
    })
}
