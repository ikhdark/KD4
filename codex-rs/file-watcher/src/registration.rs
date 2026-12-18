//! Subscriber leases, staged path counts, and registration rollback.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use notify::RecursiveMode;
use tracing::warn;

use super::FileWatcher;
use super::FileWatcherInner;
use super::PathWatchCounts;
use super::SubscriberId;
use super::SubscriberWatchKey;
use super::SubscriberWatchState;
use super::TRACE_TARGET;
use super::WatchPath;
use super::WatchState;
use super::check_registration_active;
use super::paths::actual_watch_path;
use super::paths::path_namespaces_overlap;
use super::request_reconciliation;

/// Registration-time watch data before it is merged into subscriber state.
///
/// The key is stable for unregistering while `actual` may later move closer
/// to the requested path as missing path components are created.
#[derive(Clone)]
struct SubscriberWatchRegistration {
    /// Immutable subscriber-visible identity for this registration.
    key: SubscriberWatchKey,
    /// Existing path initially passed to the OS watcher.
    actual: WatchPath,
    /// Canonical path namespace initially used for event matching.
    matched: WatchPath,
    /// Whether registration started from a missing path fallback.
    fallback: bool,
}

struct RegisteredPaths {
    newly_covered: Vec<PathBuf>,
    matched: Vec<(PathBuf, PathBuf)>,
}

/// Handle used to register watched paths for one logical consumer.
pub struct FileWatcherSubscriber {
    pub(super) id: SubscriberId,
    pub(super) file_watcher: Arc<FileWatcher>,
}

impl FileWatcherSubscriber {
    /// Registers the provided paths for this subscriber and returns an RAII
    /// guard that unregisters them on drop.
    pub fn register_paths(
        &self,
        watched_paths: Vec<WatchPath>,
    ) -> notify::Result<WatchRegistration> {
        self.register_paths_until_abandoned(watched_paths, None)
    }

    pub(super) fn register_paths_until_abandoned(
        &self,
        watched_paths: Vec<WatchPath>,
        abandoned: Option<&AtomicBool>,
    ) -> notify::Result<WatchRegistration> {
        check_registration_active(abandoned)?;
        // Shared, nonrecursive guards cover each relocatable namespace component.
        // Include both spellings: an alias and its target can move independently.
        let mut guards = BTreeSet::new();
        let mut requests = Vec::new();
        for mut requested in dedupe_watched_paths(watched_paths) {
            check_registration_active(abandoned)?;
            let reported_path = requested.path.clone();
            if !requested.path.is_absolute() {
                requested.path = std::path::absolute(&requested.path).map_err(notify::Error::io)?;
            }
            for root in [
                requested.path.clone(),
                canonical_watch_path(&requested.path),
            ] {
                guards.extend(root.ancestors().skip(1).map(Path::to_path_buf));
            }
            requests.push(SubscriberWatchKey {
                requested,
                reported_path,
                namespace_guard: false,
            });
        }
        requests.extend(guards.into_iter().map(|path| SubscriberWatchKey {
            reported_path: path.clone(),
            requested: WatchPath {
                path,
                recursive: false,
            },
            namespace_guard: true,
        }));
        let mut watched_paths = Vec::new();
        for key in requests {
            check_registration_active(abandoned)?;
            let (actual, matched, fallback) = actual_watch_path(&key.requested);
            watched_paths.push(SubscriberWatchRegistration {
                key,
                actual,
                matched,
                fallback,
            });
        }
        let registered = self
            .file_watcher
            .register_paths(self.id, &watched_paths, abandoned)?;

        Ok(WatchRegistration {
            file_watcher: Arc::downgrade(&self.file_watcher),
            subscriber_id: self.id,
            newly_covered_paths: registered.newly_covered,
            matched_paths: registered.matched,
            watched_paths: watched_paths
                .iter()
                .map(|watch| watch.key.clone())
                .collect(),
        })
    }

}

impl Drop for FileWatcherSubscriber {
    fn drop(&mut self) {
        self.file_watcher.remove_subscriber(self.id);
    }
}

/// RAII guard for a set of active path registrations.
pub struct WatchRegistration {
    file_watcher: std::sync::Weak<FileWatcher>,
    subscriber_id: SubscriberId,
    watched_paths: Vec<SubscriberWatchKey>,
    newly_covered_paths: Vec<PathBuf>,
    matched_paths: Vec<(PathBuf, PathBuf)>,
}

impl WatchRegistration {
    /// Match path at registration time. For an absent target this is the
    /// canonical existing ancestor with the remaining components appended.
    pub fn matched_path(&self, requested: &Path) -> Option<&Path> {
        self.matched_paths
            .iter()
            .find(|(path, _)| path == requested)
            .map(|(_, matched)| matched.as_path())
    }

    /// Requested roots that had no continuously registered content owner before
    /// this lease. Consumers must reconcile snapshots made before acquisition.
    pub fn newly_covered_paths(&self) -> &[PathBuf] {
        &self.newly_covered_paths
    }
}

impl Default for WatchRegistration {
    fn default() -> Self {
        Self {
            file_watcher: std::sync::Weak::new(),
            subscriber_id: 0,
            watched_paths: Vec::new(),
            newly_covered_paths: Vec::new(),
            matched_paths: Vec::new(),
        }
    }
}

impl Drop for WatchRegistration {
    fn drop(&mut self) {
        if let Some(file_watcher) = self.file_watcher.upgrade() {
            file_watcher.unregister_paths(self.subscriber_id, &self.watched_paths);
        }
    }
}

impl FileWatcher {
    fn register_paths(
        &self,
        subscriber_id: SubscriberId,
        watched_paths: &[SubscriberWatchRegistration],
        abandoned: Option<&AtomicBool>,
    ) -> notify::Result<RegisteredPaths> {
        check_registration_active(abandoned)?;
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        check_registration_active(abandoned)?;
        let admission = Arc::clone(&state.admission);
        admission.suspend();
        let result = self.register_paths_locked(&mut state, subscriber_id, watched_paths, abandoned);
        if std::mem::take(&mut state.admission_dirty) {
            admission.refresh(&state);
        } else {
            admission.resume();
        }
        result
    }

    fn register_paths_locked(
        &self,
        state: &mut WatchState,
        subscriber_id: SubscriberId,
        watched_paths: &[SubscriberWatchRegistration],
        abandoned: Option<&AtomicBool>,
    ) -> notify::Result<RegisteredPaths> {
        if state.terminal {
            return Err(notify::Error::generic("filesystem observer has terminated"));
        }
        let mut inner_guard = self.inner.as_ref().map(|inner| {
            inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        check_registration_active(abandoned)?;
        if inner_guard
            .as_ref()
            .is_some_and(|guard| guard.raw_tx.upgrade().is_none_or(|tx| tx.is_closed()))
        {
            state.terminal = true;
            for subscriber in state.subscribers.values() {
                subscriber.tx.close();
            }
            return Err(notify::Error::generic("filesystem observer has terminated"));
        }
        let mut newly_covered_paths = Vec::new();
        for registration in watched_paths {
            check_registration_active(abandoned)?;
            if registration.key.namespace_guard {
                continue;
            }
            let needs_refresh = inner_guard.as_ref().is_some_and(|guard| {
                guard.needs_rebuild
                    || Self::native_reattach_overlaps(guard, &registration.actual.path)
                    || guard.degraded_paths.iter().any(|path| {
                        path_namespaces_overlap(path, &registration.actual.path)
                    })
            }) || state.pending_requests.iter().any(|(_, key)| {
                path_namespaces_overlap(&key.requested.path, &registration.key.requested.path)
            });
            let has_owner = !needs_refresh && state.subscribers.values().any(|subscriber| {
                subscriber.watched_paths.iter().any(|(key, watch)| {
                    !key.namespace_guard
                        && (key.requested.path == registration.key.requested.path
                            || (key.requested.recursive
                                && registration.key.requested.path.starts_with(&key.requested.path)))
                        && (watch.matched == registration.matched
                            || (watch.matched.recursive
                                && registration.matched.path.starts_with(&watch.matched.path)))
                })
            });
            if !has_owner {
                newly_covered_paths.push(registration.key.reported_path.clone());
            }
        }
        let subscriber = state
            .subscribers
            .get(&subscriber_id)
            .ok_or_else(|| notify::Error::generic("file watcher subscriber was removed"))?;
        let mut staged_counts = HashMap::new();
        let mut staged_watches = Vec::with_capacity(watched_paths.len());
        let mut moved_keys = Vec::new();

        for registration in watched_paths {
            check_registration_active(abandoned)?;
            let previous = subscriber.watched_paths.get(&registration.key);
            let registration = if previous.is_some_and(|watch| watch.actual != registration.actual)
            {
                let (actual, matched, fallback) = actual_watch_path(&registration.key.requested);
                SubscriberWatchRegistration {
                    key: registration.key.clone(),
                    actual,
                    matched,
                    fallback,
                }
            } else {
                registration.clone()
            };
            if let Some(watch) = previous
                && watch.actual != registration.actual
            {
                change_path_count(state, &mut staged_counts, &watch.actual)
                    .decrement(watch.actual.recursive, watch.count);
                change_path_count(state, &mut staged_counts, &registration.actual)
                    .increment(registration.actual.recursive, watch.count);
                moved_keys.push(registration.key.clone());
                if !registration.key.namespace_guard {
                    newly_covered_paths.push(registration.key.reported_path.clone());
                }
            }
            change_path_count(state, &mut staged_counts, &registration.actual)
                .increment(registration.actual.recursive, 1);
            staged_watches.push(registration);
        }

        check_registration_active(abandoned)?;
        let modes = changed_watch_modes(&staged_counts);
        if let Err(err) = self.configure_registration_watches(state, &modes, &mut inner_guard) {
            for path in modes.keys() {
                Self::mark_watch_degraded(path, &mut inner_guard);
                Self::mark_subscribers_rescan_for_path(state, path);
            }
            state.admission_dirty |= !moved_keys.is_empty();
            state
                .pending_requests
                .extend(moved_keys.into_iter().map(|key| (subscriber_id, key)));
            self.request_degraded_reconciliation();
            return Err(err);
        }

        commit_path_counts(state, staged_counts);
        if let Some(subscriber) = state.subscribers.get_mut(&subscriber_id) {
            if !moved_keys.is_empty() {
                subscriber.tx.mark_rescan_required();
            }
            for registration in staged_watches {
                match subscriber.watched_paths.entry(registration.key) {
                    std::collections::hash_map::Entry::Occupied(mut entry) => {
                        let watch = entry.get_mut();
                        watch.count += 1;
                        state.admission_dirty |= registration.fallback && !watch.fallback;
                        watch.fallback |= registration.fallback;
                        if watch.actual != registration.actual
                            || watch.matched != registration.matched
                        {
                            state.admission_dirty = true;
                            watch.last_exists = registration.matched.path.exists();
                            watch.actual = registration.actual;
                            watch.matched = registration.matched;
                        }
                    }
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        state.admission_dirty = true;
                        entry.insert(SubscriberWatchState {
                            actual: registration.actual,
                            last_exists: registration.matched.path.exists(),
                            matched: registration.matched,
                            count: 1,
                            fallback: registration.fallback,
                        });
                    }
                }
            }
        }

        // Re-resolve after attaching all namespace guards. An alias may have
        // retargeted between the initial resolution and installation.
        if let Err(err) = self.reconcile_registered_paths_locked(
            state,
            subscriber_id,
            watched_paths,
            &mut newly_covered_paths,
            &mut inner_guard,
            abandoned,
        ) {
            let mut retired = HashMap::new();
            for registration in watched_paths {
                let removed =
                    Self::stage_unregister_path(state, subscriber_id, &registration.key, &mut retired);
                state.admission_dirty |= removed;
            }
            self.commit_unregistration(state, retired, &mut inner_guard);
            return Err(err);
        }

        newly_covered_paths.sort_unstable();
        newly_covered_paths.dedup();
        // Reconciliation can change which target the native watcher follows.
        // Snapshot installed matches under the same lock, not the setup guesses.
        let watches = &state.subscribers[&subscriber_id].watched_paths;
        let matched = watched_paths
            .iter()
            .filter(|watch| !watch.key.namespace_guard)
            .map(|watch| {
                (
                    watch.key.reported_path.clone(),
                    watches[&watch.key].matched.path.clone(),
                )
            })
            .collect();
        Ok(RegisteredPaths {
            newly_covered: newly_covered_paths,
            matched,
        })
    }

    fn reconcile_registered_paths_locked<'a>(
        &'a self,
        state: &mut WatchState,
        subscriber_id: SubscriberId,
        registrations: &[SubscriberWatchRegistration],
        newly_covered_paths: &mut Vec<PathBuf>,
        inner_guard: &mut Option<std::sync::MutexGuard<'a, FileWatcherInner>>,
        abandoned: Option<&AtomicBool>,
    ) -> notify::Result<()> {
        // Moving to a previously uncovered canonical namespace installs its
        // target guards too. Verify once after those moves; do not loop under
        // the state lock indefinitely if the caller's namespace keeps moving.
        for verify_only in [false, true] {
            let mut staged_counts = HashMap::new();
            let mut resolutions = Vec::with_capacity(registrations.len());
            for registration in registrations {
                check_registration_active(abandoned)?;
                let key = &registration.key;
                let (actual, matched, fallback) = actual_watch_path(&key.requested);
                let Some(watch) = state
                    .subscribers
                    .get(&subscriber_id)
                    .and_then(|subscriber| subscriber.watched_paths.get(key))
                else {
                    return Err(notify::Error::generic("file watcher subscriber was removed"));
                };
                let moved = watch.actual != actual;
                let changed = moved || watch.matched != matched;
                if verify_only && changed {
                    state.admission_dirty = true;
                    state.pending_requests.insert((subscriber_id, key.clone()));
                    if let Some(subscriber) = state.subscribers.get(&subscriber_id) {
                        subscriber.tx.mark_rescan_required();
                    }
                    self.request_degraded_reconciliation();
                    return Err(notify::Error::generic(
                        "failed to reconcile the requested watch namespace",
                    ));
                }
                if moved {
                    change_path_count(state, &mut staged_counts, &watch.actual)
                        .decrement(watch.actual.recursive, watch.count);
                    change_path_count(state, &mut staged_counts, &actual)
                        .increment(actual.recursive, watch.count);
                }
                resolutions.push((key, actual, matched, fallback, moved, changed));
            }

            check_registration_active(abandoned)?;
            let coverage_moved = !staged_counts.is_empty();
            let modes = changed_watch_modes(&staged_counts);
            if let Err(err) = self.configure_registration_watches(state, &modes, inner_guard) {
                for path in modes.keys() {
                    Self::mark_watch_degraded(path, inner_guard);
                    Self::mark_subscribers_rescan_for_path(state, path);
                }
                for (key, _, _, _, moved, _) in resolutions {
                    if moved {
                        state.admission_dirty = true;
                        state.pending_requests.insert((subscriber_id, key.clone()));
                    }
                }
                if let Some(subscriber) = state.subscribers.get(&subscriber_id) {
                    subscriber.tx.mark_rescan_required();
                }
                self.request_degraded_reconciliation();
                return Err(err);
            }
            commit_path_counts(state, staged_counts);
            for (key, actual, matched, fallback, _, changed) in resolutions {
                if let Some(subscriber) = state.subscribers.get_mut(&subscriber_id) {
                    if let Some(watch) = subscriber.watched_paths.get_mut(key) {
                        state.admission_dirty |= changed || (fallback && !watch.fallback);
                        watch.actual = actual;
                        if changed {
                            watch.last_exists = matched.path.exists();
                        }
                        watch.matched = matched;
                        watch.fallback |= fallback;
                    }
                    if changed && !key.namespace_guard {
                        // Existing owners and the acquiring consumer must
                        // reconcile snapshots of the pre-coverage namespace.
                        newly_covered_paths.push(key.reported_path.clone());
                        subscriber.tx.mark_rescan_required();
                    }
                }
                state.admission_dirty |=
                    state.pending_requests.remove(&(subscriber_id, key.clone()));
            }
            if !coverage_moved {
                break;
            }
        }
        Ok(())
    }

    fn configure_registration_watches<'a>(
        &'a self,
        state: &WatchState,
        modes: &HashMap<PathBuf, Option<RecursiveMode>>,
        inner_guard: &mut Option<std::sync::MutexGuard<'a, FileWatcherInner>>,
    ) -> notify::Result<()> {
        let Err(err) = Self::reconfigure_watches_inner(self.inner.as_ref(), modes, inner_guard)
        else {
            return Ok(());
        };
        let Some(guard) = inner_guard.as_ref() else {
            return Err(err);
        };
        // A namespace move must acquire its new target even if narrowing a
        // previous root fails (for example, a still-shared old root disappeared).
        // Try keeping only the old coverage this transaction wanted to narrow.
        let retained = modes
            .iter()
            .filter_map(|(path, mode)| {
                let previous = guard.watched_paths.get(path).copied()?;
                match (previous, *mode) {
                    (_, None) | (RecursiveMode::Recursive, Some(RecursiveMode::NonRecursive)) => {
                        Some((path.clone(), Some(previous)))
                    }
                    _ => None,
                }
            })
            .collect::<Vec<_>>();
        if retained.is_empty() {
            return Err(err);
        }
        let mut expanded = modes.clone();
        expanded.extend(retained);
        Self::reconfigure_watches_inner(self.inner.as_ref(), &expanded, inner_guard)?;
        warn!(
            target: TRACE_TARGET,
            "failed to retire previous filesystem coverage while registering: {err}"
        );
        for (path, mode) in modes {
            if Self::set_watch_degraded(path, *mode, inner_guard) {
                Self::mark_subscribers_rescan_for_path(state, path);
            }
        }
        self.request_degraded_reconciliation();
        Ok(())
    }

    fn unregister_paths(&self, subscriber_id: SubscriberId, watched_paths: &[SubscriberWatchKey]) {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.subscribers.contains_key(&subscriber_id) || watched_paths.is_empty() {
            return;
        }
        let admission = Arc::clone(&state.admission);
        admission.suspend();
        let mut retired = HashMap::new();
        let mut filter_changed = false;
        for key in watched_paths {
            filter_changed |=
                Self::stage_unregister_path(&mut state, subscriber_id, key, &mut retired);
        }
        self.commit_unregistration(&mut state, retired, &mut None);
        if filter_changed {
            admission.refresh(&state);
        } else {
            admission.resume();
        }
    }

    fn stage_unregister_path(
        state: &mut WatchState,
        subscriber_id: SubscriberId,
        key: &SubscriberWatchKey,
        retired: &mut HashMap<PathBuf, PathWatchCounts>,
    ) -> bool {
        let Some(subscriber) = state.subscribers.get_mut(&subscriber_id) else {
            return false;
        };
        let Some(watch) = subscriber.watched_paths.get_mut(key) else {
            return false;
        };
        let actual = watch.actual.clone();
        watch.count -= 1;
        let removed = watch.count == 0;
        if removed {
            subscriber.watched_paths.remove(key);
            state.pending_requests.remove(&(subscriber_id, key.clone()));
        }
        change_path_count(state, retired, &actual).decrement(actual.recursive, 1);
        removed
    }

    fn remove_subscriber(&self, subscriber_id: SubscriberId) {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let admission = Arc::clone(&state.admission);
        admission.suspend();
        let pending_count = state.pending_requests.len();
        state.pending_requests.retain(|(id, _)| *id != subscriber_id);
        let Some(subscriber) = state.subscribers.remove(&subscriber_id) else {
            if pending_count != state.pending_requests.len() {
                admission.refresh(&state);
            } else {
                admission.resume();
            }
            return;
        };

        let has_watches = !subscriber.watched_paths.is_empty();
        let mut retired = HashMap::new();
        for watch in subscriber.watched_paths.into_values() {
            change_path_count(&state, &mut retired, &watch.actual)
                .decrement(watch.actual.recursive, watch.count);
        }
        self.commit_unregistration(&mut state, retired, &mut None);
        if has_watches || pending_count != state.pending_requests.len() {
            admission.refresh(&state);
        } else {
            admission.resume();
        }
    }

    fn commit_unregistration<'a>(
        &'a self,
        state: &mut WatchState,
        retired: HashMap<PathBuf, PathWatchCounts>,
        inner_guard: &mut Option<std::sync::MutexGuard<'a, FileWatcherInner>>,
    ) {
        let modes = changed_watch_modes(&retired);
        commit_path_counts(state, retired);
        if let Err(err) = Self::reconfigure_watches_inner(self.inner.as_ref(), &modes, inner_guard) {
            warn!(
                target: TRACE_TARGET,
                "failed to reconfigure filesystem coverage while unregistering: {err}"
            );
            for (path, desired_mode) in modes {
                if Self::set_watch_degraded(&path, desired_mode, inner_guard)
                    || inner_guard.as_ref().is_some_and(|guard| guard.needs_rebuild)
                {
                    Self::mark_watch_degraded(&path, inner_guard);
                    Self::mark_subscribers_rescan_for_path(state, &path);
                }
            }
            self.request_degraded_reconciliation();
        }
    }

    fn request_degraded_reconciliation(&self) {
        if let Some(reconcile_tx) = &self.reconcile_tx {
            request_reconciliation(reconcile_tx);
        }
    }
}

fn change_path_count<'a>(
    state: &WatchState,
    changes: &'a mut HashMap<PathBuf, PathWatchCounts>,
    path: &WatchPath,
) -> &'a mut PathWatchCounts {
    changes
        .entry(path.path.clone())
        .or_insert_with(|| state.path_ref_counts.get(&path.path).copied().unwrap_or_default())
}

fn changed_watch_modes(
    counts: &HashMap<PathBuf, PathWatchCounts>,
) -> HashMap<PathBuf, Option<RecursiveMode>> {
    counts
        .iter()
        .map(|(path, counts)| (path.clone(), counts.effective_mode()))
        .collect()
}

fn commit_path_counts(state: &mut WatchState, counts: HashMap<PathBuf, PathWatchCounts>) {
    for (path, count) in counts {
        if count.is_empty() {
            state.path_ref_counts.remove(&path);
        } else {
            state.path_ref_counts.insert(path, count);
        }
    }
}

fn canonical_watch_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn dedupe_watched_paths(mut watched_paths: Vec<WatchPath>) -> Vec<WatchPath> {
    watched_paths.sort_unstable_by(|a, b| {
        a.path
            .as_os_str()
            .cmp(b.path.as_os_str())
            .then(a.recursive.cmp(&b.recursive))
    });
    watched_paths.dedup();
    watched_paths
}
