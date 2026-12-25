use std::collections::BTreeMap;
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

#[cfg(windows)]
use super::immutable_snapshot_cache;
use super::artifact_residency_file;
use super::lock_retention_registry;
use super::metadata_is_reparse_point;
use super::record_retention_sweep_permit_failure;
use super::retention_process_admission;
use super::retention_sweep_permit_blocking_with_deadline;
use super::run_blocking_artifact_io;
use super::transition_current_root_to_dirty;

/// A thread directory stays addressable only while its thread can be resumed:
/// `read_tool_output` resolves the caller's own directory, and only a rollout
/// can bring that caller back. Without one, the directory's protection markers
/// pin it forever, growing the shared root's disk use and the cost of every
/// full-root rescan (protected records are not indexed, so they no longer
/// exhaust the index). The grace period keeps live threads whose rollout is not
/// materialized, in any process, out of reach.
const UNRESUMABLE_THREAD_ARTIFACT_GRACE: std::time::Duration =
    std::time::Duration::from_secs(7 * 24 * 60 * 60);
const UNRESUMABLE_THREAD_ARTIFACT_SWEEP_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(24 * 60 * 60);
const UNRESUMABLE_THREAD_ARTIFACT_BATCH: usize = 64;
const UNRESUMABLE_THREAD_ARTIFACT_MOVE_BUDGET: std::time::Duration =
    std::time::Duration::from_millis(250);

/// Measurement follows the actual move owner into blocking removal, including
/// cancellation. Release the existing lock before publishing its observed window.
struct ReclaimMoveOwner {
    file: Option<File>,
    observed: Option<(std::time::Instant, u64, usize)>,
}

impl ReclaimMoveOwner {
    fn new(file: File, candidates: usize) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let observed = tracing::enabled!(target: "codex_storage_runtime", tracing::Level::TRACE)
            .then(|| {
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                tracing::trace!(target: "codex_storage_runtime", stage = "cleanup_lock_acquired",
                    batch_id = id, candidates);
                (std::time::Instant::now(), id, candidates)
            });
        Self { file: Some(file), observed }
    }
}

impl Drop for ReclaimMoveOwner {
    fn drop(&mut self) {
        drop(self.file.take());
        if let Some((started, id, candidates)) = self.observed {
            tracing::trace!(target: "codex_storage_runtime", stage = "cleanup_lock_released",
                batch_id = id, candidates, elapsed_us = started.elapsed().as_micros() as u64);
        }
    }
}

/// Starts a background reclaim at most once per sweep interval per home.
pub fn spawn_unresumable_thread_artifact_reclaim(
    codex_home: PathBuf,
    active_thread_id: String,
) {
    static LAST_SWEEPS: StdMutex<BTreeMap<PathBuf, std::time::Instant>> =
        StdMutex::new(BTreeMap::new());
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    {
        let mut last_sweeps = LAST_SWEEPS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if last_sweeps
            .get(&codex_home)
            .is_some_and(|started| started.elapsed() < UNRESUMABLE_THREAD_ARTIFACT_SWEEP_INTERVAL)
        {
            return;
        }
        last_sweeps.insert(codex_home.clone(), std::time::Instant::now());
    }
    runtime.spawn(async move {
        let observed = tracing::enabled!(target: "codex_storage_runtime", tracing::Level::TRACE)
            .then(std::time::Instant::now);
        if observed.is_some() {
            tracing::trace!(target: "codex_storage_runtime", stage = "cleanup_started");
        }
        let reclaimed = reclaim_unresumable_thread_artifacts(
            &codex_home,
            &active_thread_id,
            SystemTime::now(),
        )
        .await;
        if let Some(started) = observed {
            tracing::trace!(target: "codex_storage_runtime", stage = "cleanup_finished",
                elapsed_us = started.elapsed().as_micros() as u64,
                removed = reclaimed.as_ref().copied().unwrap_or(0), success = reclaimed.is_ok());
        }
        match reclaimed {
            Ok(0) => {}
            Ok(removed) => tracing::info!(target: "codex_core::tools::command_output_artifact", removed, "reclaimed artifacts of unresumable threads"),
            Err(error) => tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "unresumable thread artifact reclaim failed"),
        }
    });
}

async fn reclaim_unresumable_thread_artifacts(
    codex_home: &Path,
    active_thread_id: &str,
    now: SystemTime,
) -> std::io::Result<usize> {
    let mut removed = 0;
    for directory in ["tool-output", "command-output"] {
        removed += reclaim_unresumable_thread_artifacts_under_root(
            codex_home, codex_home.join(directory), active_thread_id, now,
        ).await?;
    }
    Ok(removed)
}

async fn reclaim_unresumable_thread_artifacts_under_root(
    codex_home: &Path,
    root: PathBuf,
    active_thread_id: &str,
    now: SystemTime,
) -> std::io::Result<usize> {
    // Candidate discovery needs no movement exclusion. Actual absence is
    // established by one fresh inventory after acquiring that exclusion.
    let scan_root = root.clone();
    let active_thread_id = active_thread_id.to_string();
    let (idle, mut removed) = run_blocking_artifact_io(move || {
        let removed = recover_reclaimed_artifact_directories(&scan_root)?;
        let idle = idle_thread_artifact_directories(&scan_root, &active_thread_id, now)?;
        Ok((idle, removed))
    })
    .await?;
    let mut idle = idle;
    if !idle.is_empty() {
        // Avoid holding residency or walking thousands of contents for old
        // but resumable threads. This unlocked inventory is a hint only; a
        // directory selected for deletion still needs fresh fenced proof.
        let ids = idle.iter().filter_map(|id| codex_protocol::ThreadId::from_string(id).ok())
            .collect::<Vec<_>>();
        let mut inventory = codex_rollout::ThreadRolloutInventory::scan(codex_home, &ids).await;
        let mut candidates = Vec::new();
        for thread_id in idle {
            let Ok(id) = codex_protocol::ThreadId::from_string(&thread_id) else {
                continue;
            };
            if !matches!(inventory.take_paths(id).await, Ok(paths) if !paths.is_empty()) {
                candidates.push(thread_id);
            }
        }
        idle = candidates;
    }
    tracing::trace!(target: "codex_storage_runtime", stage = "cleanup_discovery",
        eligible_directories = idle.len());
    // Preserve complete discovery outside movement ownership. Process every
    // candidate in bounded batches instead of starving entries behind a kept
    // prefix on every daily sweep.
    for batch in idle.chunks(UNRESUMABLE_THREAD_ARTIFACT_BATCH) {
        removed += reclaim_unresumable_thread_artifact_batch(
            codex_home, root.clone(), now, batch.to_vec(),
        ).await?;
        tokio::task::yield_now().await;
    }
    Ok(removed)
}

async fn reclaim_unresumable_thread_artifact_batch(
    codex_home: &Path,
    root: PathBuf,
    now: SystemTime,
    idle: Vec<String>,
) -> std::io::Result<usize> {
    // Payload writers and attachment hold shared residency. Prove the age
    // of every file under exclusive residency, but without rollout move or
    // retention ownership. A directory with many files is still reclaimable.
    let home = codex_home.to_path_buf();
    let scan_root = root.clone();
    let idle = run_blocking_artifact_io(move || {
        let mut eligible = Vec::new();
        for thread_id in idle {
            let Ok(residency) = artifact_residency_file(&home, &thread_id, true) else {
                continue;
            };
            let directory = scan_root.join(&thread_id);
            let Some(modified) = reclaim_aged_directory_mtime(&directory, now) else {
                continue;
            };
            // Appending an existing file does not refresh directory mtime.
            let contents_aged = std::fs::read_dir(&directory).is_ok_and(|mut entries| {
                entries.all(|entry| entry.is_ok_and(|entry| {
                    std::fs::symlink_metadata(entry.path()).is_ok_and(|metadata| {
                        metadata.is_file()
                            && !metadata_is_reparse_point(&metadata)
                            && reclaim_old_timestamp(&metadata, now).is_some()
                    })
                }))
            });
            if contents_aged && reclaim_aged_directory_mtime(&directory, now) == Some(modified) {
                eligible.push((thread_id, residency, modified));
            }
        }
        Ok(eligible)
    }).await?;
    if idle.is_empty() {
        return Ok(0);
    }

    // Provision a same-filesystem private destination before move ownership.
    let retire_root = root.join(ARTIFACT_RECLAIM_QUARANTINE);
    let create_retire_root = retire_root.clone();
    run_blocking_artifact_io(move || {
        match std::fs::create_dir(&create_retire_root) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let metadata = std::fs::symlink_metadata(&create_retire_root)?;
                if metadata.is_dir() && !metadata_is_reparse_point(&metadata) {
                    Ok(())
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    }).await?;

    // Residency acquisition is nonblocking above, and move acquisition here
    // is a try-lock, so this ordering cannot deadlock with rollout operations.
    let Some(move_owner) = codex_rollout::try_lock_rollout_moves(codex_home).await? else {
        return Ok(0);
    };
    let move_owner = ReclaimMoveOwner::new(move_owner, idle.len());
    let deadline = tokio::time::Instant::now() + UNRESUMABLE_THREAD_ARTIFACT_MOVE_BUDGET;
    // Reserve time to acquire retention and rename the validated prefix.
    let validation_deadline = deadline - std::time::Duration::from_millis(75);
    let Ok(delete_staging) = tokio::time::timeout_at(
        deadline,
        codex_rollout::has_recoverable_delete_staging(codex_home),
    ).await else {
        return Ok(0);
    };
    if delete_staging? {
        return Ok(0);
    }
    let ids = idle.iter()
        .filter_map(|(id, ..)| codex_protocol::ThreadId::from_string(id).ok())
        .collect::<Vec<_>>();
    let Ok(mut inventory) = tokio::time::timeout_at(
        deadline,
        codex_rollout::ThreadRolloutInventory::scan(codex_home, &ids),
    ).await else {
        tracing::trace!(target: "codex_storage_runtime", stage = "cleanup_inventory_timeout");
        return Ok(0);
    };
    // An incomplete traversal cannot prove absence for ANY candidate.
    if !inventory.is_complete() {
        return Ok(0);
    }
    let mut unresumable = Vec::new();
    for (thread_id, residency, modified) in idle {
        // Before the first positive decision there is no admitted work to
        // preserve. Once one exists, stop in time to publish the prefix.
        let check_deadline = if unresumable.is_empty() { deadline } else { validation_deadline };
        if tokio::time::Instant::now() >= check_deadline {
            break;
        }
        // Explicit-path resume has durable ownership outside the home-local
        // discovery roots. Its provenance is not proof of unresumability.
        if !matches!(
            tokio::time::timeout_at(
                check_deadline,
                tokio::fs::try_exists(
                    codex_home
                        .join("tool-output-residency")
                        .join(format!("{thread_id}.external-rollout")),
                ),
            ).await,
            Ok(Ok(false))
        ) {
            continue;
        }
        let id = codex_protocol::ThreadId::from_string(&thread_id)
            .map_err(std::io::Error::other)?;
        if matches!(tokio::time::timeout_at(check_deadline, inventory.take_paths(id)).await,
            Ok(Ok(paths)) if paths.is_empty()) {
            unresumable.push((thread_id, residency, modified));
        }
    }
    if unresumable.is_empty() {
        return Ok(0);
    }
    let Ok(Some((lock_root, process_permit))) =
        tokio::time::timeout_at(deadline, retention_process_admission(&root)).await
    else {
        return Ok(0);
    };
    run_blocking_artifact_io(move || {
        let moved = {
            let _move_owner = move_owner;
            let _permit = match retention_sweep_permit_blocking_with_deadline(
                &lock_root, process_permit, Some(deadline),
            ) {
                Ok(permit) => permit,
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => return Ok(0),
                Err(error) => {
                    record_retention_sweep_permit_failure(&lock_root, &error);
                    return Ok(0);
                }
            };
            let mut moved = Vec::new();
            for (thread_id, _residency, modified) in unresumable {
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                let source = root.join(&thread_id);
                // Another retention owner can create/remove directory entries
                // during the age scan. Exclusive residency precludes payload
                // writes, and a changed directory requires a new observation.
                if reclaim_aged_directory_mtime(&source, now) != Some(modified) {
                    continue;
                }
                let target = retire_root.join(uuid::Uuid::new_v4().to_string());
                #[cfg(windows)]
                let _cache_mutation = immutable_snapshot_cache::shared().mutating(&source);
                match std::fs::rename(&source, &target) {
                    Ok(()) => {
                        // The namespace move proves removal from this owner;
                        // a stray missing file alone would not retire a sync.
                        lock_retention_registry().pending_sync.remove(&source);
                        moved.push(target);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => tracing::warn!(target: "codex_core::tools::command_output_artifact",
                        %error, %thread_id, "failed to retire artifacts of an unresumable thread"),
                }
            }
            if !moved.is_empty() && root.file_name().is_some_and(|name| name == "tool-output") {
                // Plain command logs do not participate in this snapshot index.
                let mut registry = lock_retention_registry();
                transition_current_root_to_dirty(&mut registry, &lock_root);
            }
            moved
        };
        // The live namespace no longer names these generations. Recursive
        // deletion can continue after all broad ownership has been released.
        Ok(moved.iter().filter(|path| remove_reclaimed_artifact_directory(path)).count())
    })
    .await
}

fn reclaim_old_timestamp(metadata: &std::fs::Metadata, now: SystemTime) -> Option<SystemTime> {
    let modified = metadata.modified().ok()?;
    (now.duration_since(modified).ok()? >= UNRESUMABLE_THREAD_ARTIFACT_GRACE).then_some(modified)
}

fn reclaim_aged_directory_mtime(directory: &Path, now: SystemTime) -> Option<SystemTime> {
    let metadata = std::fs::symlink_metadata(directory).ok()?;
    if !metadata.is_dir() || metadata_is_reparse_point(&metadata) {
        return None;
    }
    reclaim_old_timestamp(&metadata, now)
}

fn remove_reclaimed_artifact_directory(path: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else { return false };
    if !metadata.is_dir() || metadata_is_reparse_point(&metadata) {
        return false;
    }
    match std::fs::remove_dir_all(path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            tracing::warn!(target: "codex_core::tools::command_output_artifact",
                %error, path = %path.display(), "failed to remove retired thread artifacts");
            false
        }
    }
}

fn recover_reclaimed_artifact_directories(root: &Path) -> std::io::Result<usize> {
    let quarantine = root.join(ARTIFACT_RECLAIM_QUARANTINE);
    let metadata = match std::fs::symlink_metadata(&quarantine) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    if !metadata.is_dir() || metadata_is_reparse_point(&metadata) {
        return Ok(0);
    }
    let mut removed = 0;
    for entry in std::fs::read_dir(quarantine)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_str().is_some_and(|name| uuid::Uuid::parse_str(name)
            .is_ok_and(|id| id.to_string() == name))
            && remove_reclaimed_artifact_directory(&entry.path())
        {
            removed += 1;
        }
    }
    Ok(removed)
}

fn idle_thread_artifact_directories(
    root: &Path,
    active_thread_id: &str,
    now: SystemTime,
) -> std::io::Result<Vec<String>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut idle = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(thread_id) = entry.file_name().into_string() else {
            continue;
        };
        // Directories without valid thread IDs are not thread-owned.
        if thread_id == active_thread_id
            || codex_protocol::ThreadId::from_string(&thread_id).is_err()
        {
            continue;
        }
        let metadata = entry.metadata()?;
        if !metadata.is_dir() || metadata_is_reparse_point(&metadata) {
            continue;
        }
        if now
            .duration_since(metadata.modified()?)
            .is_ok_and(|idle_for| idle_for >= UNRESUMABLE_THREAD_ARTIFACT_GRACE)
        {
            idle.push(thread_id);
        }
    }
    Ok(idle)
}

pub(super) const ARTIFACT_RECLAIM_QUARANTINE: &str = ".reclaimed-thread-artifacts";
