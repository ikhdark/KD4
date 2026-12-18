//! Per-root process admission, shared sweep locks and interprocess generations.
use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::Weak;

use codex_file_system::AtomicWriteLock;
use codex_file_system::acquire_atomic_write_lock;
use sha2::Digest;
use sha2::Sha256;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;

use crate::{MAX_RETENTION_INDEX_ROOTS, remaining_admission_time};
use crate::retention::index::normalized_tool_output_root;

/// This process's admission for a root plus the shared lock, which
/// `held_retention_locks` owns so a full-root pass can release it meanwhile.
pub(crate) struct RetentionSweepPermit {
    pub(crate) root: PathBuf,
    pub(crate) _process_permit: OwnedSemaphorePermit,
}

impl Drop for RetentionSweepPermit {
    fn drop(&mut self) {
        // Release the shared lock before the admission that guards it.
        let lock = held_retention_locks().remove(&self.root);
        drop(lock);
    }
}

/// Shared locks held by this process's retention permits. Admission makes a
/// root's entry exclusive to its one permit holder in this process.
pub(crate) fn held_retention_locks() -> std::sync::MutexGuard<'static, BTreeMap<PathBuf, AtomicWriteLock>> {
    static LOCKS: StdMutex<BTreeMap<PathBuf, AtomicWriteLock>> = StdMutex::new(BTreeMap::new());
    LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn retention_shared_lock_held(root: &Path) -> bool {
    held_retention_locks().contains_key(&normalized_tool_output_root(root))
}

/// Runs a full-root pass without the shared lock that this process's permit
/// for `root` holds, then takes the lock back. A scan under that lock queued
/// every other process's artifact commit behind it for seconds. Commits that
/// land meanwhile leave the pass incomplete rather than wrong, and retaking
/// the lock advances the generation, which marks this index stale for them.
/// Discard the pass result if the generation changed or the lock could not be
/// retaken. If reacquisition fails, the holder must not mutate the root.
/// Without a held permit, just runs the pass as before.
pub(crate) fn without_shared_retention_lock<R>(root: &Path, pass: impl FnOnce() -> R) -> Option<R> {
    let root = normalized_tool_output_root(root);
    let released = held_retention_locks().remove(&root);
    let Some(lock) = released else {
        return Some(pass());
    };
    drop(lock);
    let result = pass();
    let lock_target = retention_interprocess_lock_target(&root);
    match acquire_atomic_write_lock(&lock_target).and_then(|lock| {
        advance_retention_interprocess_generation(&root, &lock_target, None)
            .map(|generation_changed| (lock, generation_changed))
    }) {
        Ok((lock, generation_changed)) => {
            held_retention_locks().insert(root, lock);
            (!generation_changed).then_some(result)
        }
        Err(error) => {
            record_retention_sweep_permit_failure(&root, &error);
            None
        }
    }
}

pub(crate) fn record_retention_sweep_permit_failure(root: &Path, error: &dyn fmt::Display) {
    tracing::warn!(target: "codex_core::tools::command_output_artifact",
        root = %root.display(),
        %error,
        "skipping artifact retention bookkeeping because its shared lock is unavailable"
    );
}

#[derive(Default)]
struct RetentionInterprocessRootState {
    generation: Option<u64>,
    index_stale: bool,
}

pub(crate) fn retention_interprocess_lock_target(root: &Path) -> PathBuf {
    let normalized_root = normalized_tool_output_root(root);
    let identity = hex::encode(Sha256::digest(normalized_root.to_string_lossy().as_bytes()));
    std::env::temp_dir().join(format!("openai-codex-tool-output-retention-v2-{identity}"))
}

fn retention_interprocess_states()
-> &'static StdMutex<BTreeMap<PathBuf, RetentionInterprocessRootState>> {
    static STATES: OnceLock<StdMutex<BTreeMap<PathBuf, RetentionInterprocessRootState>>> =
        OnceLock::new();
    STATES.get_or_init(|| StdMutex::new(BTreeMap::new()))
}

pub(crate) fn take_retention_interprocess_index_stale(root: &Path) -> bool {
    let root = normalized_tool_output_root(root);
    let mut states = retention_interprocess_states()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let state = states
        .entry(root)
        .or_insert_with(|| RetentionInterprocessRootState {
            generation: None,
            index_stale: true,
        });
    std::mem::take(&mut state.index_stale)
}

pub(crate) fn mark_retention_interprocess_index_stale(root: &Path) {
    let root = normalized_tool_output_root(root);
    if let Some(state) = retention_interprocess_states()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_mut(&root)
    {
        state.index_stale = true;
    }
}

pub(crate) fn advance_retention_interprocess_generation(
    root: &Path,
    lock_target: &Path,
    deadline: Option<tokio::time::Instant>,
) -> std::io::Result<bool> {
    if let Some(deadline) = deadline {
        remaining_admission_time(deadline)?;
    }
    let (previous, next, recovered) = match std::fs::read_to_string(lock_target) {
        Ok(value) => match value
            .trim()
            .parse::<u64>()
            .ok()
            .and_then(|previous| previous.checked_add(1).map(|next| (previous, next)))
        {
            Some((previous, next)) => (previous, next, false),
            None => (0, 1, true),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (0, 1, false),
        Err(err) => return Err(err),
    };
    // This counter invalidates in-memory indexes in other live processes; it
    // is not artifact recovery data. Atomic replacement under the existing OS
    // lock is required, but syncing it on every admission buys no durability:
    // after a machine restart every process rebuilds its index from disk.
    let parent = lock_target.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "retention generation has no parent",
        )
    })?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(next.to_string().as_bytes())?;
    let (_file, temporary_path) = temporary.keep().map_err(|error| error.error)?;
    let temporary_path = tempfile::TempPath::try_from_path(temporary_path)?;
    // Check at publication too: preparing the next generation can block even
    // after the lease has been acquired. Once rename starts, finish under custody.
    if let Some(deadline) = deadline {
        remaining_admission_time(deadline)?;
    }
    std::fs::rename(&temporary_path, lock_target)?;
    let root = normalized_tool_output_root(root);
    let mut states = retention_interprocess_states()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let state = retention_interprocess_state(&mut states, root);
    // Report this advance's observation separately from an older stale flag
    // retained for a deliberately deferred background scan.
    let generation_changed =
        recovered || state.generation.is_none_or(|observed| observed != previous);
    if generation_changed {
        state.index_stale = true;
    }
    state.generation = Some(next);
    Ok(generation_changed)
}

/// Records the shared generation that a scan without the shared lock starts
/// from. The lock is held only to read it, so no commit is mid-flight, and the
/// generation is left unchanged, so other processes keep their indexes. Any
/// later permit, in any process, advances past it.
pub(crate) fn observe_retention_interprocess_generation(root: &Path) -> std::io::Result<()> {
    let lock_target = retention_interprocess_lock_target(root);
    let _lock = acquire_atomic_write_lock(&lock_target)?;
    let observed = match std::fs::read_to_string(&lock_target) {
        Ok(value) => value.trim().parse::<u64>().ok(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(0),
        Err(err) => return Err(err),
    };
    let root = normalized_tool_output_root(root);
    let mut states = retention_interprocess_states()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let state = retention_interprocess_state(&mut states, root);
    // A malformed generation stays stale until the next permit repairs it.
    state.index_stale = observed.is_none();
    state.generation = observed;
    Ok(())
}

fn retention_interprocess_state(
    states: &mut BTreeMap<PathBuf, RetentionInterprocessRootState>,
    root: PathBuf,
) -> &mut RetentionInterprocessRootState {
    if !states.contains_key(&root)
        && states.len() >= MAX_RETENTION_INDEX_ROOTS
        && let Some(evicted) = states.keys().next().cloned()
    {
        states.remove(&evicted);
    }
    states
        .entry(root)
        .or_insert_with(|| RetentionInterprocessRootState {
            generation: None,
            index_stale: true,
        })
}

/// This process's retention admission, without the shared lock.
pub(crate) async fn retention_process_admission(root: &Path) -> Option<(PathBuf, OwnedSemaphorePermit)> {
    let (root, semaphore) = match retention_sweep_admission(root).await {
        Ok(admission) => admission,
        Err(error) => {
            record_retention_sweep_permit_failure(root, &error);
            return None;
        }
    };
    match semaphore.acquire_owned().await {
        Ok(permit) => Some((root, permit)),
        Err(error) => {
            record_retention_sweep_permit_failure(&root, &error);
            None
        }
    }
}

pub(crate) async fn retention_sweep_permit(root: &Path) -> Option<RetentionSweepPermit> {
    let (root, process_permit) = retention_process_admission(root).await?;
    let lock_root = root.clone();
    match tokio::task::spawn_blocking(move || {
        retention_sweep_permit_blocking(&lock_root, process_permit)
    })
    .await
    {
        Ok(Ok(permit)) => Some(permit),
        Ok(Err(error)) => {
            record_retention_sweep_permit_failure(&root, &error);
            None
        }
        Err(error) => {
            record_retention_sweep_permit_failure(&root, &error);
            None
        }
    }
}

pub(crate) fn retention_sweep_permit_blocking(
    root: &Path,
    process_permit: OwnedSemaphorePermit,
) -> std::io::Result<RetentionSweepPermit> {
    retention_sweep_permit_blocking_with_deadline(root, process_permit, None)
}

pub(crate) fn retention_sweep_permit_blocking_with_deadline(
    root: &Path,
    process_permit: OwnedSemaphorePermit,
    deadline: Option<tokio::time::Instant>,
) -> std::io::Result<RetentionSweepPermit> {
    // The OS lock acquisition can outlive its awaiter. Move admission into this
    // worker before the first filesystem wait, including on error and panic.
    if let Some(deadline) = deadline {
        remaining_admission_time(deadline)?;
    }
    let lock_target = retention_interprocess_lock_target(root);
    let interprocess_lock = if let Some(deadline) = deadline {
        loop {
            remaining_admission_time(deadline)?;
            if let Some(lock) = codex_file_system::try_acquire_atomic_write_lock(&lock_target)? {
                break lock;
            }
            std::thread::sleep(
                remaining_admission_time(deadline)?.min(std::time::Duration::from_millis(50)),
            );
        }
    } else {
        acquire_atomic_write_lock(&lock_target)?
    };
    advance_retention_interprocess_generation(root, &lock_target, deadline)?;
    let root = normalized_tool_output_root(root);
    held_retention_locks().insert(root.clone(), interprocess_lock);
    Ok(RetentionSweepPermit {
        root,
        _process_permit: process_permit,
    })
}

pub(crate) async fn retention_sweep_permit_for_directory(directory: &Path) -> Option<RetentionSweepPermit> {
    retention_sweep_permit(directory.parent().unwrap_or_else(|| Path::new("."))).await
}



pub(crate) async fn retention_sweep_admission(
    root: &Path,
) -> Result<(PathBuf, Arc<Semaphore>), tokio::task::JoinError> {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let root = normalized_tool_output_root(&root);
        let semaphore = retention_sweep_semaphore(&root);
        (root, semaphore)
    })
    .await
}

pub(crate) async fn retention_sweep_admission_for_directory(
    directory: &Path,
) -> Result<(PathBuf, Arc<Semaphore>), tokio::task::JoinError> {
    retention_sweep_admission(directory.parent().unwrap_or_else(|| Path::new("."))).await
}

static RETENTION_SWEEP_SEMAPHORES: StdMutex<BTreeMap<PathBuf, Weak<Semaphore>>> =
    StdMutex::new(BTreeMap::new());

pub(crate) fn retention_sweep_semaphore(root: &Path) -> Arc<Semaphore> {
    let root = normalized_tool_output_root(root);
    let mut semaphores = RETENTION_SWEEP_SEMAPHORES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    semaphores.retain(|_, semaphore| semaphore.strong_count() > 0);
    if let Some(semaphore) = semaphores.get(&root).and_then(Weak::upgrade) {
        return semaphore;
    }
    let semaphore = Arc::new(Semaphore::new(1));
    semaphores.insert(root, Arc::downgrade(&semaphore));
    semaphore
}
