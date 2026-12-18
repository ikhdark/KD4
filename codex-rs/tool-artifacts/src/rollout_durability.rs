//! Thread residency and the durability barrier for rollout references.
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(windows)]
use std::sync::OnceLock;

use codex_file_system::write_bytes_atomically;

#[cfg(windows)]
use crate::immutable_snapshot_cache;
use crate::lock_retention_registry;
use crate::remaining_admission_time;
use crate::run_blocking_artifact_io;
use crate::sync_directory;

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

pub fn artifact_residency_file(
    home: &Path,
    thread_id: &str,
    exclusive: bool,
) -> std::io::Result<File> {
    artifact_residency_file_with_deadline(home, thread_id, exclusive, None)
}

fn artifact_residency_file_with_deadline(
    home: &Path,
    thread_id: &str,
    exclusive: bool,
    deadline: Option<tokio::time::Instant>,
) -> std::io::Result<File> {
    if let Some(deadline) = deadline {
        remaining_admission_time(deadline)?;
    }
    let directory = home.join("tool-output-residency");
    std::fs::create_dir_all(&directory)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join(format!("{thread_id}.lock")))?;
    if let Some(deadline) = deadline {
        remaining_admission_time(deadline)?;
    }
    if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    }
    .map_err(std::io::Error::from)?;
    if let Some(deadline) = deadline {
        remaining_admission_time(deadline)?;
    }
    Ok(file)
}

pub async fn acquire_artifact_residency(
    home: &Path,
    thread_id: &str,
) -> std::io::Result<Arc<File>> {
    let home = home.to_path_buf();
    let thread_id = thread_id.to_string();
    run_blocking_artifact_io(move || {
        artifact_residency_file(&home, &thread_id, false).map(Arc::new)
    })
    .await
}

pub async fn retain_external_rollout_ownership(
    home: &Path,
    thread_id: &str,
    path: &Path,
) -> std::io::Result<()> {
    let roots = [
        home.join(codex_rollout::SESSIONS_SUBDIR),
        home.join(codex_rollout::ARCHIVED_SESSIONS_SUBDIR),
    ];
    // Newly allocated managed rollouts may not have a file or directory yet.
    if roots.iter().any(|root| path.starts_with(root))
        && !path
            .components()
            .any(|component| component == std::path::Component::ParentDir)
    {
        return Ok(());
    }
    let marker = home
        .join("tool-output-residency")
        .join(format!("{thread_id}.external-rollout"));
    let path = path.to_path_buf();
    run_blocking_artifact_io(move || {
        // A resumed rollout can use a canonical Windows path (including
        // verbatim prefixes) even when the configured home uses DOS spelling.
        // Compare parents because the plain rollout may be materialized lazily.
        if let Some(parent) = path.parent()
            && let Ok(parent) = parent.canonicalize()
            && roots.iter().any(|root| {
                root.canonicalize()
                    .is_ok_and(|root| parent.starts_with(root))
            })
        {
            return Ok(());
        }
        // An unresolvable path does not prove home-local ownership.
        let bytes = serde_json::to_vec(&path).map_err(std::io::Error::other)?;
        write_bytes_atomically(&marker, &bytes)
    })
    .await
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
