//! Thread residency and the durability barrier for rollout references.
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
#[cfg(windows)]
use std::sync::OnceLock;

#[cfg(windows)]
use crate::immutable_snapshot_cache;
use crate::lock_retention_registry;
use crate::run_blocking_artifact_io;
use crate::sync_directory;
pub use crate::residency::acquire_artifact_residency;
pub use crate::residency::artifact_residency_file;
pub use crate::residency::retain_external_rollout_ownership;

pub(super) fn defer_artifact_sync(path: &Path) {
    let mut registry = lock_retention_registry();
    registry.next_sync = registry.next_sync.saturating_add(1);
    let sequence = registry.next_sync;
    if let Some(directory) = path.parent() {
        registry.pending_sync
            .entry(directory.to_path_buf())
            .or_default()
            .insert(path.to_path_buf(), sequence);
    }
}

pub(super) fn retire_pending_artifact_sync(path: &Path) {
    let Some(directory) = path.parent() else {
        return;
    };
    let mut registry = lock_retention_registry();
    if let Some(pending) = registry.pending_sync.get_mut(directory) {
        pending.remove(path);
        if pending.is_empty() {
            registry.pending_sync.remove(directory);
        }
    }
}

/// Flush artifacts before the rollout containing their references becomes
/// durable. Failed barriers retain their work; concurrent writes retain a newer
/// sequence and cannot be acknowledged by an older barrier.
pub async fn sync_tool_output_artifacts(
    codex_home: &Path,
    thread_id: &str,
) -> std::io::Result<()> {
    let directory = codex_home.join("tool-output").join(thread_id);
    // Preserve the full dirty-snapshot durability contract. The common empty
    // barrier needs no blocking worker; writes arriving after this observation
    // remain pending for the next barrier, just as with the worker snapshot.
    if !lock_retention_registry()
        .pending_sync
        .contains_key(&directory)
    {
        return Ok(());
    }
    run_blocking_artifact_io(move || {
        let pending = lock_retention_registry()
            .pending_sync
            .get(&directory)
            .map(|files| files.iter().map(|(path, seq)| (path.clone(), *seq)).collect::<Vec<_>>())
            .unwrap_or_default();
        if pending.is_empty() {
            return Ok(());
        }
        #[cfg(windows)]
        let sharing_retry_deadline = OnceLock::new();
        sync_artifact_files(&pending, |path| {
            // Windows fsync needs write access even for immutable data.
            #[cfg(windows)]
            let _cache_mutation = immutable_snapshot_cache::shared().mutating_if_present(path);
            let open = || std::fs::OpenOptions::new().read(true).write(true).open(path);
            let opened = open();
            #[cfg(windows)]
            let opened =
                retry_artifact_sync_open(path, opened, &sharing_retry_deadline, open);
            match opened {
                Ok(file) => file.sync_all(),
                // Only an owner-confirmed removal retires pending durability.
                // A missing file by itself may be lost referenced evidence.
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && !lock_retention_registry()
                            .pending_sync
                            .get(&directory)
                            .is_some_and(|files| files.contains_key(path)) =>
                {
                    Ok(())
                }
                Err(error) => Err(error),
            }
            .inspect_err(|error| {
                tracing::warn!(target: crate::ARTIFACT_LOG_TARGET, artifact = %path.display(), %error, "tool-output artifact sync failed");
            })
        })?;
        sync_directory(&directory)?;
        let mut registry = lock_retention_registry();
        if let Some(files) = registry.pending_sync.get_mut(&directory) {
            for (path, sequence) in pending {
                if files.get(&path) == Some(&sequence) {
                    files.remove(&path);
                }
            }
            if files.is_empty() {
                registry.pending_sync.remove(&directory);
            }
        }
        Ok(())
    })
    .await
}

#[cfg(windows)]
fn retry_artifact_sync_open(
    path: &Path,
    mut result: std::io::Result<File>,
    deadline: &OnceLock<std::time::Instant>,
    open: impl Fn() -> std::io::Result<File>,
) -> std::io::Result<File> {
    use std::time::Duration;
    use std::time::Instant;
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;

    let is_sharing_violation = |result: &std::io::Result<File>| {
        result.as_ref().is_err_and(|error| {
            error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
        })
    };
    if !is_sharing_violation(&result) {
        return result;
    }

    // A reader can still hold an in-flight authentication lease after cache
    // invalidation, or be in another process. Give those handles time to
    // close without relaxing their sharing mode. All workers in this barrier
    // share one contention window; queued files cannot each extend it.
    let deadline = *deadline.get_or_init(|| {
        Instant::now() + immutable_snapshot_cache::LEASE_TTL + Duration::from_secs(1)
    });
    let mut delay = Duration::from_millis(10);
    tracing::debug!(target: crate::ARTIFACT_LOG_TARGET, artifact = %path.display(), "waiting for tool-output artifact sharing");
    while is_sharing_violation(&result) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(delay.min(remaining));
        result = open();
        delay = (delay * 2).min(Duration::from_millis(80));
    }
    result
}

/// Keep file fsyncs inside the blocking barrier, with bounded parallelism. The
/// scope joins every worker even on error, before directory sync or acknowledgement.
fn sync_artifact_files(
    pending: &[(PathBuf, u64)],
    sync_file: impl Fn(&Path) -> std::io::Result<()> + Sync,
) -> std::io::Result<()> {
    const MAX_CONCURRENT_SYNCS: usize = 8;
    if pending.len() <= 1 {
        return pending.iter().try_for_each(|(path, _)| sync_file(path));
    }
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for chunk in pending.chunks(pending.len().div_ceil(MAX_CONCURRENT_SYNCS)) {
            let sync_file = &sync_file;
            workers.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                chunk.iter().try_for_each(|(path, _)| sync_file(path))
            })?);
        }
        workers.into_iter().try_for_each(|worker| {
            worker
                .join()
                .map_err(|_| std::io::Error::other("artifact sync worker panicked"))?
        })
    })
}
