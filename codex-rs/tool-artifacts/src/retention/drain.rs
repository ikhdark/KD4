//! Owns the background eviction of a backlog that bounded passes left.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex as StdMutex;

use crate::retention::eviction::EvictionBudget;
use crate::retention::index::normalized_retention_path;
use crate::retention::locks::retention_sweep_permit;
use super::enforce_retention_pass_blocking;

const RETENTION_EVICTION_DRAIN_REST: std::time::Duration = std::time::Duration::from_millis(75);

/// Thread directories whose root's backlog is being drained, by root. A root
/// has at most one drain task in this process; later passes add to its set.
static RETENTION_DRAINS: StdMutex<BTreeMap<PathBuf, BTreeSet<PathBuf>>> =
    StdMutex::new(BTreeMap::new());

fn lock_retention_drains() -> std::sync::MutexGuard<'static, BTreeMap<PathBuf, BTreeSet<PathBuf>>> {
    RETENTION_DRAINS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Hands the eviction that a bounded pass left over to a background drain.
/// Returns false without a runtime, where the caller keeps evicting itself.
pub(super) fn schedule_retention_drain(root: &Path, directory: &Path) -> bool {
    schedule_normalized_retention_drains(root, BTreeSet::from([normalized_retention_path(directory)]))
}

pub(super) fn schedule_normalized_retention_drains(root: &Path, directories: BTreeSet<PathBuf>) -> bool {
    if directories.is_empty() {
        return true;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    let mut drains = lock_retention_drains();
    if let Some(pending) = drains.get_mut(root) {
        pending.extend(directories);
        return true;
    }
    drains.insert(root.to_path_buf(), directories);
    drop(drains);
    runtime.spawn(drain_retention_backlog(root.to_path_buf()));
    true
}

fn next_retention_drain_directory(root: &Path) -> Option<PathBuf> {
    let mut drains = lock_retention_drains();
    let directory = drains.get_mut(root)?.pop_first();
    if directory.is_none() {
        drains.remove(root);
    }
    directory
}

/// Releases the root for a later drain if the task ends before its work does.
struct RetentionDrainGuard {
    root: PathBuf,
    finished: bool,
}

impl Drop for RetentionDrainGuard {
    fn drop(&mut self) {
        if !self.finished {
            lock_retention_drains().remove(&self.root);
        }
    }
}

/// Evicts what bounded passes left over, one batch per hold of the shared lock.
/// Each batch takes this process's admission and the shared lock like any
/// commit, then rests, so a commit in this or another process waits for at most
/// one batch, never for the whole backlog. Eviction rechecks protection and
/// writer locks for every artifact exactly as an inline pass does.
async fn drain_retention_backlog(root: PathBuf) {
    let mut guard = RetentionDrainGuard { root: root.clone(), finished: false };
    let started = std::time::Instant::now();
    let (mut batches, mut evicted) = (0_usize, 0_usize);
    loop {
        tokio::time::sleep(RETENTION_EVICTION_DRAIN_REST).await;
        let Some(directory) = next_retention_drain_directory(&root) else {
            guard.finished = true;
            break;
        };
        let Some(permit) = retention_sweep_permit(&root).await else {
            break;
        };
        let batch_directory = directory.clone();
        let Ok(Ok(budget)) = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut budget = EvictionBudget::new();
            enforce_retention_pass_blocking(
                &batch_directory,
                &batch_directory.join(".drain"),
                0,
                0,
                &mut budget,
            )
            .map(|_| budget)
        })
        .await
        else {
            break;
        };
        batches += 1;
        evicted += budget.removed;
        // A batch that evicted nothing met only active artifacts; a later pass retries.
        if budget.backlog()
            && budget.removed > 0
            && let Some(pending) = lock_retention_drains().get_mut(&root)
        {
            pending.insert(directory);
        }
    }
    tracing::info!(target: "codex_retention_pressure",
        root = %root.display(),
        batches,
        evicted,
        elapsed_ms = %started.elapsed().as_millis(),
        "background artifact retention drain finished"
    );
}
