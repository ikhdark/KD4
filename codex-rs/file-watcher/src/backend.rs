//! Native watch coverage, replacement, and recovery of lost registrations.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

#[cfg(windows)]
use notify::RecommendedWatcher;
use notify::RecursiveMode;
use notify::Watcher;
use tracing::warn;

use super::FileWatcher;
use super::FileWatcherInner;
use super::TRACE_TARGET;
use super::WatchState;
use super::ingress::create_backend;
use super::paths::path_namespaces_overlap;

pub(crate) const OBSERVER_TERMINATED: &str = "filesystem observer has terminated";

impl FileWatcherInner {
    pub(super) fn observer_live(&self) -> bool {
        self.raw_tx.upgrade().is_some_and(|tx| !tx.is_closed())
    }

    // Acquisition and post-rescan probes must agree about native coverage.
    // Pending logical requests are scoped separately by each caller.
    pub(super) fn coverage_needs_refresh<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a Path>,
    ) -> bool {
        self.needs_rebuild
            || paths.into_iter().any(|path| {
                #[cfg(windows)]
                if self.native_reattach.iter().any(|root| path.starts_with(root)) {
                    return true;
                }
                self.degraded_paths
                    .iter()
                    .any(|root| path_namespaces_overlap(root, path))
            })
    }
}

impl FileWatcher {
    pub(super) fn reconfigure_watch_inner<'a>(
        inner: Option<&'a Arc<Mutex<FileWatcherInner>>>,
        path: &Path,
        next_mode: Option<RecursiveMode>,
        inner_guard: &mut Option<std::sync::MutexGuard<'a, FileWatcherInner>>,
    ) -> notify::Result<()> {
        let modes = HashMap::from([(path.to_path_buf(), next_mode)]);
        Self::reconfigure_watches_inner(inner, &modes, inner_guard)
    }

    pub(super) fn reconfigure_watches_inner<'a>(
        inner: Option<&'a Arc<Mutex<FileWatcherInner>>>,
        modes: &HashMap<PathBuf, Option<RecursiveMode>>,
        inner_guard: &mut Option<std::sync::MutexGuard<'a, FileWatcherInner>>,
    ) -> notify::Result<()> {
        if modes.is_empty() {
            return Ok(());
        }
        let Some(inner) = inner else {
            return Ok(());
        };
        if inner_guard.is_none() {
            let guard = inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *inner_guard = Some(guard);
        }
        let Some(guard) = inner_guard.as_mut() else {
            return Ok(());
        };

        let mut changed = false;
        for (path, next_mode) in modes {
            let existing_mode = guard.watched_paths.get(path).copied();
            if existing_mode == *next_mode
                && !guard.needs_rebuild
                && !guard.degraded_paths.contains(path)
            {
                continue;
            }
            changed = true;
            if next_mode.is_some() && !path.exists() {
                let message = format!("watch path no longer exists: {}", path.display());
                return Err(notify::Error::generic(&message));
            }
        }
        if !changed {
            return Ok(());
        }

        let mut desired = guard.watched_paths.clone();
        for (path, next_mode) in modes {
            if let Some(mode) = next_mode {
                desired.insert(path.clone(), *mode);
            } else {
                desired.remove(path);
            }
        }
        let effective = effective_native_paths(&desired);
        let retires_coverage = guard
            .native_paths
            .iter()
            .any(|(path, mode)| effective.get(path) != Some(mode));
        // The injected failure models stopping a native root that leaves the
        // effective set. A mode change stages the root's replacement instead.
        if guard.needs_rebuild || retires_coverage {
            #[cfg(windows)]
            let retired_in_place = modes.iter().all(|(path, mode)| {
                mode.is_none() || guard.watched_paths.get(path) == mode.as_ref()
            }) && Self::retire_disjoint_native_paths(guard, &effective)?;
            #[cfg(not(windows))]
            let retired_in_place = false;
            if !retired_in_place {
                Self::rebuild_backend(guard, &effective)?;
            }
        } else {
            for (root, mode) in namespace_ordered_native_paths(&effective) {
                if guard.native_paths.get(root) != Some(&mode) {
                    if let Err(err) = Self::watch_backend(guard, root, mode) {
                        // A failed recursive add may already have installed descendants.
                        // Replace that uncertain instance, never accept its idempotent fast path.
                        guard.needs_rebuild = true;
                        let previous = effective_native_paths(&guard.watched_paths);
                        if let Err(cleanup) = Self::rebuild_backend(guard, &previous) {
                            warn!(
                                target: TRACE_TARGET,
                                "failed to clean partial native registration: {cleanup}"
                            );
                        }
                        return Err(err);
                    }
                    guard.native_paths.insert(root.clone(), mode);
                }
            }
        }
        guard.watched_paths = desired;
        for path in modes.keys() {
            guard.degraded_paths.remove(path);
        }
        Ok(())
    }

    /// Windows acknowledges exact retirement. Keep the fast path disjoint.
    #[cfg(windows)]
    fn retire_disjoint_native_paths(
        guard: &mut FileWatcherInner,
        remaining: &HashMap<PathBuf, RecursiveMode>,
    ) -> notify::Result<bool> {
        if guard.needs_rebuild || !guard.degraded_paths.is_empty()
            || remaining.iter().any(|(root, mode)| guard.native_paths.get(root) != Some(mode))
        {
            return Ok(false);
        }
        let retired = guard
            .native_paths
            .keys()
            .filter(|root| !remaining.contains_key(*root))
            .cloned()
            .collect::<HashSet<_>>();
        if retired.is_empty()
            || remaining.keys().any(|root| {
                root.ancestors().any(|ancestor| retired.contains(ancestor))
            })
            || retired.iter().any(|root| {
                root.ancestors()
                    .any(|ancestor| remaining.get(ancestor) == Some(&RecursiveMode::Recursive))
            })
        {
            return Ok(false);
        }
        for root in retired {
            if let Err(error) = guard.watcher.unwatch(&root)
                && !matches!(&error.kind, notify::ErrorKind::WatchNotFound)
            {
                // Some exact removals may already have completed. Restore the
                // previous committed coverage before reporting the failed retire;
                // a failed restore keeps the existing degraded retry obligation.
                guard.needs_rebuild = true;
                let previous = effective_native_paths(&guard.watched_paths);
                if let Err(cleanup) = Self::rebuild_backend(guard, &previous) {
                    warn!(
                        target: TRACE_TARGET,
                        "failed to restore partially retired native registration: {cleanup}"
                    );
                }
                return Err(error);
            }
            guard.native_reattach.remove(&root);
            guard.native_ids.remove(&root);
        }
        guard.native_paths = remaining.clone();
        Ok(true)
    }

    /// Stage complete coverage on one replacement instance before retiring the old
    /// instance. This bypasses notify's same-mode no-op and subtree unwatch hazards.
    pub(super) fn rebuild_backend(
        guard: &mut FileWatcherInner,
        roots: &HashMap<PathBuf, RecursiveMode>,
    ) -> notify::Result<()> {
        let tx = guard
            .raw_tx
            .upgrade()
            .ok_or_else(|| notify::Error::generic(OBSERVER_TERMINATED))?;
        let mut watcher = create_backend(tx, Arc::clone(&guard.raw_ingress))?;
        #[cfg(windows)]
        let mut native_ids = HashMap::with_capacity(roots.len());
        for (root, mode) in namespace_ordered_native_paths(roots) {
            #[cfg(windows)]
            native_ids.insert(
                root.clone(),
                Self::watch_with_native_id(&mut watcher, &mut guard.next_native_id, root, mode)?,
            );
            #[cfg(not(windows))]
            watcher.watch(root, mode)?;
        }
        guard.watcher = watcher;
        guard.native_paths = roots.clone();
        guard.needs_rebuild = false;
        #[cfg(windows)]
        {
            guard.native_ids = native_ids;
            // Keep the retry obligation for surviving roots so a subscriber
            // that already consumed a loss hint learns coverage was restored.
            guard.native_reattach.retain(|path| roots.contains_key(path));
        }
        Ok(())
    }

    #[cfg(windows)]
    pub(super) fn queue_native_reattach(
        guard: &mut FileWatcherInner,
        lost_roots: &HashSet<&Path>,
        rescan_roots: &HashSet<&Path>,
        rearm_all: bool,
    ) {
        guard.native_reattach.extend(
            guard
                .native_paths
                .keys()
                .filter(|path| {
                    rearm_all
                        || path.ancestors().any(|ancestor| lost_roots.contains(ancestor))
                        // The registration supplying an overflow re-armed unless a
                        // separate error says otherwise. Its lost reports could
                        // still have hidden replacement of descendant native roots.
                        || path.ancestors().skip(1).any(|ancestor| rescan_roots.contains(ancestor))
                })
                .cloned(),
        );
    }

    #[cfg(windows)]
    pub(super) fn reconcile_native_reattach(
        state: &WatchState,
        guard: &mut FileWatcherInner,
        retry: bool,
    ) {
        let pending = guard
            .native_reattach
            .iter()
            .filter_map(|path| guard.native_paths.get(path).map(|mode| (path.clone(), *mode)))
            .collect::<HashMap<_, _>>();
        let mut affected_paths = Vec::new();
        for (path, mode) in namespace_ordered_native_paths(&pending) {
            // Windows opens the replacement before stopping the exact old
            // registration. A failed open changes neither sibling coverage
            // nor the bookkeeping for another root that was already restored.
            let failed = match Self::watch_backend(guard, path, mode) {
                Ok(()) => {
                    guard.native_reattach.remove(path);
                    false
                }
                Err(err) => {
                    warn!(
                        target: TRACE_TARGET,
                        "failed to re-establish native filesystem coverage at {}: {err}",
                        path.display()
                    );
                    true
                }
            };
            // A fresh observation after successful retry covers events lost
            // while this native handle was missing. A failed reattach also
            // notifies immediately, even if the caller had a precise path.
            if !retry || !failed {
                affected_paths.push(path);
            }
        }
        if !affected_paths.is_empty() {
            for subscriber in state.subscribers.values() {
                if subscriber.watched_paths.values().any(|watch| {
                    affected_paths.iter().any(|root| watch.actual.path.starts_with(root))
                }) {
                    subscriber.tx.mark_rescan_required();
                }
            }
        }
    }

    fn watch_backend(
        guard: &mut FileWatcherInner,
        path: &Path,
        mode: RecursiveMode,
    ) -> notify::Result<()> {
        #[cfg(windows)]
        {
            let id =
                Self::watch_with_native_id(&mut guard.watcher, &mut guard.next_native_id, path, mode)?;
            guard.native_ids.insert(path.to_path_buf(), id);
            Ok(())
        }
        #[cfg(not(windows))]
        guard.watcher.watch(path, mode)
    }

    #[cfg(windows)]
    fn watch_with_native_id(
        watcher: &mut RecommendedWatcher,
        next_id: &mut u64,
        path: &Path,
        mode: RecursiveMode,
    ) -> notify::Result<u64> {
        let id = *next_id;
        *next_id = id
            .checked_add(1)
            .ok_or_else(|| notify::Error::generic("filesystem watch identity exhausted"))?;
        watcher.watch_with(path, notify::WatchPathConfig::new(mode).with_user_data(id))?;
        Ok(id)
    }

    pub(super) fn set_watch_degraded(
        path: &Path,
        desired_mode: Option<RecursiveMode>,
        inner_guard: &mut Option<std::sync::MutexGuard<'_, FileWatcherInner>>,
    ) -> bool {
        let Some(guard) = inner_guard.as_mut() else {
            return false;
        };
        if guard.watched_paths.get(path).copied() == desired_mode {
            guard.degraded_paths.remove(path);
            false
        } else {
            guard.degraded_paths.insert(path.to_path_buf());
            true
        }
    }

    pub(super) fn mark_watch_degraded(
        path: &Path,
        inner_guard: &mut Option<std::sync::MutexGuard<'_, FileWatcherInner>>,
    ) {
        if let Some(guard) = inner_guard.as_mut() {
            guard.degraded_paths.insert(path.to_path_buf());
        }
    }

    pub(super) fn degrade_watch_and_rescan(
        state: &WatchState,
        path: &Path,
        inner_guard: &mut Option<std::sync::MutexGuard<'_, FileWatcherInner>>,
    ) {
        Self::mark_watch_degraded(path, inner_guard);
        Self::mark_subscribers_rescan_for_path(state, path);
    }

    pub(super) fn mark_subscribers_rescan_for_path(state: &WatchState, path: &Path) {
        for subscriber in state.subscribers.values() {
            if subscriber
                .watched_paths
                .values()
                .any(|watch| watch.actual.path == path)
            {
                subscriber.tx.mark_rescan_required();
            }
        }
    }
}

/// Native recursive coverage subsumes child registrations, not their delivery scope.
pub(super) fn effective_native_paths(
    paths: &HashMap<PathBuf, RecursiveMode>,
) -> HashMap<PathBuf, RecursiveMode> {
    let mut paths = paths.clone();
    // Derived target guards move with canonical content roots, including after
    // an alias retarget. Explicit requested guards protect the alias namespace.
    let parents = paths
        .keys()
        .flat_map(|path| path.ancestors().skip(1).map(Path::to_path_buf))
        .collect::<HashSet<_>>();
    for parent in parents {
        if parent.is_dir() {
            paths.entry(parent).or_insert(RecursiveMode::NonRecursive);
        }
    }
    paths
        .iter()
        .filter(|(path, _)| {
            !path.ancestors().skip(1).any(|ancestor| {
                paths.get(ancestor) == Some(&RecursiveMode::Recursive)
            })
        })
        .map(|(path, mode)| (path.clone(), *mode))
        .collect()
}

/// Cover a root's namespace before attaching to its current object. A removal
/// and recreation during attachment must be observable even at the same path.
fn namespace_ordered_native_paths(
    paths: &HashMap<PathBuf, RecursiveMode>,
) -> Vec<(&PathBuf, RecursiveMode)> {
    let mut paths = paths
        .iter()
        .map(|(path, mode)| (path, *mode))
        .collect::<Vec<_>>();
    paths.sort_unstable_by_key(|(path, _)| path.components().count());
    paths
}
