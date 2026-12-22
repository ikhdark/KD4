use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use codex_rollout::ARCHIVED_SESSIONS_SUBDIR;
use codex_rollout::DeleteStageKind;
use codex_rollout::RECOVERABLE_DELETE_PREFIX;
use codex_rollout::SESSIONS_SUBDIR;

use super::AUXILIARY_RETIREMENT_PENDING;
use super::LocalThreadStore;
use super::MAX_RECOVERY_ENTRIES;
use super::delete_recovery_error;
use super::mark_storage_retired;
use super::remove_finished_stage_path;
use super::require_sqlite_absent;
use super::restore_staged_rollout;
use super::retire_auxiliary_storage;
use super::storage_retired_marker_path;
use super::validate_storage_retired_marker;
use crate::ThreadStoreResult;
use crate::local::rollout_path::matching_rollout_file_name;

const MAX_RECOVERY_BATCHES: usize = 128;

async fn staging_marker_metadata(path: &Path) -> ThreadStoreResult<Option<std::fs::Metadata>> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata)),
        Ok(_) => Err(delete_recovery_error(
            "invalid staging marker; files retained",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(delete_recovery_error(error)),
    }
}

async fn has_storage_retired_marker(
    home: &Path,
    id: codex_protocol::ThreadId,
) -> ThreadStoreResult<bool> {
    let home = home.to_path_buf();
    tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
        let path = storage_retired_marker_path(&home, id);
        match std::fs::symlink_metadata(path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        }
        let home = std::fs::canonicalize(home)?;
        validate_storage_retired_marker(&storage_retired_marker_path(&home, id))?;
        Ok(true)
    })
    .await
    .map_err(delete_recovery_error)?
    .map_err(delete_recovery_error)
}

async fn has_retirement_evidence(
    store: &LocalThreadStore,
    id: codex_protocol::ThreadId,
) -> ThreadStoreResult<bool> {
    if let Some(db) = &store.state_db
        && db
            .is_thread_owner_deleted(id)
            .await
            .map_err(delete_recovery_error)?
    {
        return Ok(true);
    }
    has_storage_retired_marker(&store.config.codex_home, id).await
}

async fn should_restore_staged_delete(
    store: &LocalThreadStore,
    kind: DeleteStageKind,
    root: &Path,
    id: codex_protocol::ThreadId,
) -> ThreadStoreResult<bool> {
    let require_db = || {
        store.state_db.as_ref().ok_or_else(|| {
            delete_recovery_error(
                "staged deletion recovery requires its state database; staged files retained",
            )
        })
    };
    match kind {
        DeleteStageKind::Committed => return Ok(false),
        _ if has_retirement_evidence(store, id).await? => return Ok(false),
        DeleteStageKind::SqliteLess => {
            if store.state_db.is_none() {
                require_sqlite_absent(store).await?;
            }
            return Ok(true);
        }
        DeleteStageKind::SqliteBacked => {
            require_db()?;
            return Ok(true);
        }
        DeleteStageKind::LegacyIndexed | DeleteStageKind::LegacyUnindexed => {}
    }

    let mut entries = tokio::fs::read_dir(root).await.map_err(delete_recovery_error)?;
    if entries.next_entry().await.map_err(delete_recovery_error)?.is_none() {
        // A previous cleanup can stop after discarding its last artifact
        // but before removing the empty per-thread directory.
        return Ok(true);
    }
    drop(entries);
    let db = require_db()?;
    // Both legacy directory names predate the transactional tombstone. The
    // pending-retirement file was introduced with it, and identifies a stage
    // for which a successful tombstone read can prove the delete never committed.
    let pending = staging_marker_metadata(&root.join(AUXILIARY_RETIREMENT_PENDING)).await?;
    if let Some(pending) = pending {
        if pending.len() != 0 {
            return Err(delete_recovery_error(
                "invalid pending retirement marker; files retained",
            ));
        }
        return Ok(true);
    }
    if kind == DeleteStageKind::LegacyIndexed
        && db
            .get_thread(id)
            .await
            .map_err(delete_recovery_error)?
            .is_some()
    {
        return Ok(true);
    }
    Err(delete_recovery_error(
        "legacy deletion has no commit or rollback witness; staged files retained",
    ))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::local) enum DeleteRecovery {
    Complete,
    More,
    Busy,
}

/// Recover the existing staging layout, not a second journal. A live staging
/// owner holds .owner until its database decision and filesystem cleanup finish.
pub(in crate::local) async fn recover_staged_deletes(
    store: &LocalThreadStore,
) -> ThreadStoreResult<DeleteRecovery> {
    recover_staged_deletes_inner(store, None).await
}

pub(in crate::local) async fn recover_deletes_for_threads(
    store: &LocalThreadStore,
    ids: &[codex_protocol::ThreadId],
) -> ThreadStoreResult<DeleteRecovery> {
    let ids = ids.iter().copied().collect();
    recover_staged_deletes_inner(store, Some(&ids)).await
}

async fn recover_staged_deletes_inner(
    store: &LocalThreadStore,
    scope: Option<&HashSet<codex_protocol::ThreadId>>,
) -> ThreadStoreResult<DeleteRecovery> {
    // A live staging guard or other maintenance may own this lock. Never
    // wait on a caller which could itself be trying to obtain the DB handle.
    let moves = if scope.is_some() {
        match codex_rollout::lock_rollout_moves(&store.config.codex_home).await {
            Ok(moves) => moves,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return Ok(DeleteRecovery::Busy),
            Err(err) => return Err(delete_recovery_error(err)),
        }
    } else {
        let Some(moves) = codex_rollout::try_lock_rollout_moves(&store.config.codex_home)
            .await
            .map_err(delete_recovery_error)?
        else {
            return Ok(DeleteRecovery::Busy);
        };
        moves
    };
    let moves = Arc::new(moves);
    let home = store.config.codex_home.clone();
    let discovery_scope = scope.cloned();
    let (batches, mut more) = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
        let entries = match std::fs::read_dir(&home) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Vec::new(), false));
            }
            Err(err) => return Err(err),
        };
        let mut batches = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry
                .file_name()
                .to_string_lossy()
                .starts_with(RECOVERABLE_DELETE_PREFIX)
                || !entry.file_type()?.is_dir()
            {
                continue;
            }
            let directory = entry.path();
            let owner = match std::fs::File::options()
                .read(true)
                .write(true)
                .open(directory.join(DeleteStageKind::OWNER_FILE))
            {
                Ok(owner) => owner,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            match owner.try_lock() {
                Ok(()) => {
                    // Scoped callers must find their batch even behind a large
                    // unrelated backlog. This cap bounds owned recovery work,
                    // not the discovery needed to prove disjointness.
                    if let Some(ids) = &discovery_scope
                        && !staged_batch_may_overlap(&directory, ids)?
                    {
                        continue;
                    }
                    if batches.len() == MAX_RECOVERY_BATCHES {
                        return Ok((batches, true));
                    }
                    batches.push((directory, owner));
                }
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(err)) => return Err(err),
            }
        }
        Ok((batches, false))
    })
    .await
    .map_err(delete_recovery_error)?
    .map_err(delete_recovery_error)?;
    let mut remaining = MAX_RECOVERY_ENTRIES;
    for (directory, owner) in batches {
        let owner = Arc::new(owner);
        // Validate the batch and capture the selected DB decisions before any
        // filesystem mutation. Cancellation leaves the stage recoverable.
        let mut entries = match tokio::fs::read_dir(&directory).await {
            Ok(entries) => entries,
            // A live committed owner emptied the stage before unlocking it.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(delete_recovery_error(err)),
        };
        while let Some(entry) = entries.next_entry().await.map_err(delete_recovery_error)? {
            let kind = entry.file_type().await.map_err(delete_recovery_error)?;
            let name = entry.file_name();
            let known = if name == DeleteStageKind::OWNER_FILE {
                kind.is_file()
            } else {
                kind.is_dir() && DeleteStageKind::is_directory_name(&name)
            };
            if !known {
                return Err(delete_recovery_error(
                    "unknown staged deletion layout; files retained",
                ));
            }
        }
        drop(entries);
        let mut all_recovered = true;
        'kinds: for kind in DeleteStageKind::ALL {
            let root = directory.join(kind.directory_name());
            let mut entries = match tokio::fs::read_dir(&root).await {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(delete_recovery_error(err)),
            };
            while let Some(entry) = entries.next_entry().await.map_err(delete_recovery_error)? {
                let id = codex_protocol::ThreadId::from_string(&entry.file_name().to_string_lossy())
                    .map_err(delete_recovery_error)?;
                if scope.is_some_and(|ids| !ids.contains(&id)) {
                    // Knowing the name is enough to establish disjoint
                    // ownership; don't open or classify an unrelated stage.
                    all_recovered = false;
                    continue;
                }
                if !entry.file_type().await.map_err(delete_recovery_error)?.is_dir() {
                    if scope.is_some() {
                        return Err(delete_recovery_error("invalid staged thread directory"));
                    }
                    tracing::warn!(
                        target: "codex_thread_store::local::delete_thread",
                        thread_id = %id, "invalid staged thread directory; preserving stage"
                    );
                    all_recovered = false;
                    more = true;
                    continue;
                }
                if remaining == 0 {
                    all_recovered = false;
                    more = true;
                    break 'kinds;
                }
                let root = entry.path();
                let budget = remaining;
                let result = async {
                    let restore = should_restore_staged_delete(store, kind, &root, id).await?;
                    let lease = store.acquire_writer_lease(id, false).await?;
                    let moves = Arc::clone(&moves);
                    let owner = Arc::clone(&owner);
                    let home = store.config.codex_home.clone();
                    tokio::task::spawn_blocking(move || {
                        let (_lease, _moves, _owner) = (lease, moves, owner);
                        let mut left = budget;
                        let result = (|| {
                            let home = std::fs::canonicalize(home).map_err(delete_recovery_error)?;
                            recover_staged_thread(
                                &home, root, id, restore, &mut left, &mut std::collections::BTreeMap::new(),
                            )
                        })();
                        (result, left)
                    })
                    .await.map_err(delete_recovery_error)
                }.await;
                let result = match result {
                    Ok((result, left)) => {
                        remaining = left.min(budget - 1);
                        result
                    }
                    Err(error) => {
                        remaining -= 1;
                        Err(error)
                    }
                };
                match result {
                    Ok(true) => {}
                    Ok(false) => {
                        all_recovered = false;
                        more = true;
                    }
                    Err(error) if scope.is_some() => return Err(error),
                    Err(error) => {
                        // The identity is known. Preserve its stage, and let
                        // independent entries continue through the same pass.
                        tracing::warn!(
                            target: "codex_thread_store::local::delete_thread",
                            thread_id = %id, %error, "staged thread deletion recovery deferred"
                        );
                        all_recovered = false;
                        more = true;
                    }
                }
            }
        }
        if all_recovered {
            let moves = Arc::clone(&moves);
            tokio::task::spawn_blocking(move || {
                let _moves = moves;
                // Remove only directories proven empty.
                for kind in DeleteStageKind::ALL {
                    remove_finished_stage_path(std::fs::remove_dir(directory.join(kind.directory_name())))?;
                }
                drop(owner);
                remove_finished_stage_path(std::fs::remove_file(directory.join(DeleteStageKind::OWNER_FILE)))?;
                remove_finished_stage_path(std::fs::remove_dir(directory))
            }).await.map_err(delete_recovery_error)??;
        }
    }
    Ok(if more {
        DeleteRecovery::More
    } else {
        DeleteRecovery::Complete
    })
}

// Called while owning both rollout moves and the batch. Check only the
// layout and ID names; disjoint stages need no decision reads or writer leases.
fn staged_batch_may_overlap(
    directory: &Path,
    ids: &HashSet<codex_protocol::ThreadId>,
) -> std::io::Result<bool> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        if name == DeleteStageKind::OWNER_FILE && kind.is_file() {
            continue;
        }
        if !kind.is_dir() || !DeleteStageKind::is_directory_name(&name) {
            // Unknown identity/layout still needs the normal recovery gate.
            return Ok(true);
        }
        for staged in std::fs::read_dir(entry.path())? {
            let staged = staged?;
            match codex_protocol::ThreadId::from_string(&staged.file_name().to_string_lossy()) {
                Ok(id) if !ids.contains(&id) => {}
                _ => return Ok(true),
            }
        }
    }
    Ok(false)
}

fn recover_staged_thread(
    home: &Path,
    root: PathBuf,
    id: codex_protocol::ThreadId,
    restore: bool,
    remaining: &mut usize,
    rollout_locks: &mut std::collections::BTreeMap<PathBuf, std::fs::File>,
) -> ThreadStoreResult<bool> {
    if *remaining == 0 {
        return Ok(false);
    }
    if !restore {
        mark_storage_retired(home, id).map_err(delete_recovery_error)?;
    }
    let mut pending_retirement = None;
    let mut directories = vec![(
        root.clone(),
        std::fs::read_dir(&root).map_err(delete_recovery_error)?,
    )];
    while *remaining != 0 {
        let Some((_, entries)) = directories.last_mut() else {
            return Ok(true);
        };
        let Some(entry) = entries.next() else {
            let (directory, entries) = directories
                .pop()
                .ok_or_else(|| delete_recovery_error("missing staged directory"))?;
            // Close the directory handle before removing it on Windows.
            drop(entries);
            if directory == root && let Some(path) = &pending_retirement {
                // The legacy rollback witness must survive partial restoration
                // and a second crash, up to the last staged rollout.
                if !restore {
                    retire_auxiliary_storage(home, id).map_err(delete_recovery_error)?;
                }
                std::fs::remove_file(path).map_err(delete_recovery_error)?;
            }
            std::fs::remove_dir(directory).map_err(delete_recovery_error)?;
            *remaining -= 1;
            continue;
        };
        let entry = entry.map_err(delete_recovery_error)?;
        let kind = entry.file_type().map_err(delete_recovery_error)?;
        let path = entry.path();
        if kind.is_dir() {
            if directories.len() == MAX_RECOVERY_ENTRIES {
                return Err(delete_recovery_error(
                    "staged rollout directory nesting limit exceeded; files retained",
                ));
            }
            let entries = std::fs::read_dir(&path).map_err(delete_recovery_error)?;
            directories.push((path, entries));
            continue;
        }
        if !kind.is_file() {
            return Err(delete_recovery_error("non-regular staged rollout"));
        }
        let relative = path.strip_prefix(&root).map_err(delete_recovery_error)?;
        if relative == Path::new(AUXILIARY_RETIREMENT_PENDING) {
            pending_retirement = Some(path);
            continue;
        }
        let first = relative
            .components()
            .next()
            .ok_or_else(|| delete_recovery_error("empty staged identity"))?;
        if first.as_os_str() != SESSIONS_SUBDIR && first.as_os_str() != ARCHIVED_SESSIONS_SUBDIR {
            return Err(delete_recovery_error("staged rollout is outside session storage"));
        }
        let original = home.join(relative);
        matching_rollout_file_name(&path, id, &original)?;
        let plain = codex_rollout::plain_rollout_path(&original);
        if let std::collections::btree_map::Entry::Vacant(entry) = rollout_locks.entry(plain) {
            let lock = codex_rollout::try_lock_rollout_for_maintenance(entry.key())
                .map_err(delete_recovery_error)?;
            entry.insert(lock);
        }
        if restore {
            if original.try_exists().map_err(delete_recovery_error)?
                && !codex_rollout::rollout_files_same_identity(&path, &original)
                    .map_err(delete_recovery_error)?
            {
                return Err(delete_recovery_error(format!(
                    "restore conflict at {}; both files retained",
                    original.display()
                )));
            }
            let parent = original.parent().ok_or_else(|| {
                delete_recovery_error("staged rollout has no parent; files retained")
            })?;
            std::fs::create_dir_all(parent).map_err(delete_recovery_error)?;
            if !std::fs::canonicalize(parent).map_err(delete_recovery_error)?.starts_with(home) {
                return Err(delete_recovery_error("restore parent escapes codex home"));
            }
            restore_staged_rollout(&path, &original).map_err(delete_recovery_error)?;
        } else {
            std::fs::remove_file(path).map_err(delete_recovery_error)?;
        }
        *remaining -= 1;
    }
    Ok(directories.is_empty())
}
