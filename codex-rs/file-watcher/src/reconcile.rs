//! Reconcile a batch of observations with logical watches and native coverage.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
#[cfg(not(windows))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;

use tokio::sync::mpsc;
use tracing::warn;

use super::FileWatcher;
use super::FileWatcherInner;
use super::ObservedChanges;
use super::TRACE_TARGET;
use super::WatchPath;
use super::WatchState;
#[cfg(not(windows))]
use super::backend::effective_native_paths;
use super::delivery::WatchSender;
use super::delivery::insert_changed_path;
use super::paths::EventPathIndex;
use super::paths::actual_watch_path;
use super::paths::changed_path_for_event;
use super::paths::changed_path_for_matched_path;
use super::paths::event_may_affect_watch;
use super::paths::guard_mapped_event_paths;
use super::paths::is_strict_descendant;
use super::paths::subscriber_watch_is_stable;
use super::request_reconciliation;

impl FileWatcher {
    fn apply_actual_watch_move<'a>(
        state: &mut WatchState,
        old_actual: &WatchPath,
        new_actual: &WatchPath,
        count: usize,
        inner: Option<&'a Arc<Mutex<FileWatcherInner>>>,
        reconcile_tx: Option<&mpsc::Sender<()>>,
        inner_guard: &mut Option<std::sync::MutexGuard<'a, FileWatcherInner>>,
    ) -> bool {
        if old_actual == new_actual {
            return true;
        }
        if old_actual.path == new_actual.path {
            let Some(previous_counts) = state.path_ref_counts.get(&old_actual.path).copied() else {
                return false;
            };
            let mut next_counts = previous_counts;
            next_counts.decrement(old_actual.recursive, count);
            next_counts.increment(new_actual.recursive, count);
            let next_mode = next_counts.effective_mode();
            if let Err(err) =
                Self::reconfigure_watch_inner(inner, &old_actual.path, next_mode, inner_guard)
            {
                warn!(
                    target: TRACE_TARGET,
                    "failed to change file watch mode for {}: {err}",
                    old_actual.path.display()
                );
                Self::mark_watch_degraded(&old_actual.path, inner_guard);
                Self::mark_subscribers_rescan_for_path(state, &old_actual.path);
                if let Some(reconcile_tx) = reconcile_tx {
                    request_reconciliation(reconcile_tx);
                }
                return false;
            }
            state
                .path_ref_counts
                .insert(old_actual.path.clone(), next_counts);
            return true;
        }

        let Some(previous_old_counts) = state.path_ref_counts.get(&old_actual.path).copied() else {
            return false;
        };
        let mut next_old_counts = previous_old_counts;
        next_old_counts.decrement(old_actual.recursive, count);
        let next_old_mode = next_old_counts.effective_mode();

        let previous_new_counts = state
            .path_ref_counts
            .get(&new_actual.path)
            .copied()
            .unwrap_or_default();
        let mut next_new_counts = previous_new_counts;
        next_new_counts.increment(new_actual.recursive, count);
        let next_new_mode = next_new_counts.effective_mode();

        if let Err(err) =
            Self::reconfigure_watch_inner(inner, &new_actual.path, next_new_mode, inner_guard)
        {
            warn!(
                target: TRACE_TARGET,
                "failed to move file watch to {}: {err}",
                new_actual.path.display()
            );
            Self::mark_watch_degraded(&new_actual.path, inner_guard);
            Self::mark_subscribers_rescan_for_path(state, &new_actual.path);
            if let Some(reconcile_tx) = reconcile_tx {
                request_reconciliation(reconcile_tx);
            }
            return false;
        }

        let old_reconfigure_result =
            Self::reconfigure_watch_inner(inner, &old_actual.path, next_old_mode, inner_guard);

        if next_old_counts.is_empty() {
            state.path_ref_counts.remove(&old_actual.path);
        } else {
            state
                .path_ref_counts
                .insert(old_actual.path.clone(), next_old_counts);
        }
        state
            .path_ref_counts
            .insert(new_actual.path.clone(), next_new_counts);

        if let Err(err) = &old_reconfigure_result {
            warn!(
                target: TRACE_TARGET,
                "failed to release previous file watch {} after moving to {}: {err}",
                old_actual.path.display(),
                new_actual.path.display()
            );
        }
        if old_reconfigure_result.is_err() {
            Self::mark_watch_degraded(&old_actual.path, inner_guard);
            Self::mark_subscribers_rescan_for_path(state, &old_actual.path);
            if let Some(reconcile_tx) = reconcile_tx {
                request_reconciliation(reconcile_tx);
            }
        } else {
            Self::set_watch_degraded(&old_actual.path, next_old_mode, inner_guard);
        }
        true
    }

    pub(super) fn reconcile_subscribers(
        state: &RwLock<WatchState>,
        inner: Option<&Arc<Mutex<FileWatcherInner>>>,
        reconcile_tx: Option<&mpsc::Sender<()>>,
        changes: &ObservedChanges,
    ) -> Vec<(WatchSender, Vec<PathBuf>)> {
        let event_paths = EventPathIndex::new(&changes.paths);
        let mut state = state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut inner_guard: Option<std::sync::MutexGuard<'_, FileWatcherInner>> = None;
        #[cfg(windows)]
        let native_loss_paths = if let Some(inner) = inner
            && !changes.native_loss.is_empty()
        {
            let guard = inner_guard.insert(
                inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            // Resolve IDs before this pass can move or replace watches.
            guard
                .native_ids
                .iter()
                .filter_map(|(path, id)| {
                    changes.native_loss.get(id).map(|failed| (path.clone(), *failed))
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        #[cfg(windows)]
        let unknown_native_loss = native_loss_paths.len() != changes.native_loss.len();
        #[cfg(windows)]
        let rescan_roots = native_loss_paths
            .iter()
            .map(|(path, _)| path.as_path())
            .collect::<HashSet<_>>();
        let lost_roots = changes.lost_watch_roots.iter().map(PathBuf::as_path);
        #[cfg(windows)]
        let lost_roots = lost_roots.chain(
            native_loss_paths
                .iter()
                .filter_map(|(path, failed)| failed.then_some(path.as_path())),
        );
        let lost_roots = lost_roots.collect::<HashSet<_>>();
        let rescan = changes.rescan_required;
        // An ID retired before this pass cannot establish a narrower scope.
        #[cfg(windows)]
        let rescan = rescan || unknown_native_loss;
        let mut actual_watch_moves = Vec::new();
        let mut subscribers_to_rescan = Vec::new();
        let mut subscribers_to_notify = Vec::new();
        let mut relevant_paths = Vec::new();
        let admission = Arc::clone(&state.admission);
        let mut filtering_suspended = false;
        let mut filter_changed = false;
        // Subscribers sharing a requested path can share its resolution within
        // this pass. Never retain filesystem observations across event batches.
        let mut resolved_paths = HashMap::new();

        let WatchState {
            subscribers,
            path_ref_counts,
            pending_requests,
            ..
        } = &mut *state;
        for (subscriber_id, subscriber) in subscribers {
            let mut changed_paths = BTreeSet::new();
            // A lost namespace guard may hide a retargeted alias whose content
            // watch is on a different native root. Resolve the subscriber's
            // watches together, before moving any of its registrations.
            let watch_rescan = rescan;
            #[cfg(windows)]
            let watch_rescan = watch_rescan
                || (!rescan_roots.is_empty()
                    && subscriber.watched_paths.values().any(|watch| {
                        watch.actual.path.ancestors().any(|path| rescan_roots.contains(path))
                    }));
            let mut rescan_required = watch_rescan;
            let guard_mapped_paths = if watch_rescan {
                HashMap::new()
            } else {
                guard_mapped_event_paths(&subscriber.watched_paths, &event_paths)
            };
            let mut requested_namespace_paths = Vec::new();
            for (subscriber_watch, subscriber_watch_state) in &mut subscriber.watched_paths {
                relevant_paths.clear();
                requested_namespace_paths.clear();
                if !watch_rescan {
                    // Strict descendants cannot change a stable guard's
                    // resolution or be delivered to its owner. Do not walk a
                    // shared root guard's whole subtree for every subscriber.
                    let stable_guard = subscriber_watch.namespace_guard
                        && subscriber_watch_is_stable(subscriber_watch_state)
                        && (pending_requests.is_empty()
                            || !pending_requests.contains(&(*subscriber_id, subscriber_watch.clone())));
                    event_paths.add_overlapping(
                        &subscriber_watch.requested.path,
                        !stable_guard,
                        &mut relevant_paths,
                    );
                    if subscriber_watch.requested.path != subscriber_watch_state.matched.path {
                        event_paths.add_overlapping(
                            &subscriber_watch_state.matched.path,
                            !stable_guard,
                            &mut relevant_paths,
                        );
                    }
                    if subscriber_watch_state.fallback
                        && !stable_guard
                        && subscriber_watch_state.actual.path != subscriber_watch_state.matched.path
                    {
                        let actual = subscriber_watch_state.actual.path.as_path();
                        relevant_paths.extend(event_paths.exact(actual));
                        relevant_paths.extend_from_slice(event_paths.children(actual));
                    }
                    // Preserve event order and apply each path at most once
                    // when the requested, canonical and fallback sets overlap.
                    relevant_paths.sort_unstable();
                    relevant_paths.dedup();
                    relevant_paths.retain(|event_path| {
                        // A shared ancestor can report a stable directory's
                        // own timestamp on Windows. Preserve structural and
                        // descendant events.
                        !(changes.root_metadata_paths.contains(*event_path)
                            && subscriber_watch_is_stable(subscriber_watch_state)
                            && (*event_path == subscriber_watch_state.matched.path
                                || *event_path == subscriber_watch.requested.path)
                            && event_path.is_dir())
                    });
                    // Reports only a namespace guard places, such as the entry
                    // of an alias on the requested path. As below, a timestamp
                    // report for a watched directory above a stable watch is
                    // left out: the entry leading to the watch reports itself.
                    requested_namespace_paths.extend(
                        subscriber_watch
                            .requested
                            .path
                            .ancestors()
                            .filter_map(|requested_path| {
                                guard_mapped_paths.get_key_value(requested_path)
                            })
                            .filter(|(requested_path, event_paths)| {
                                event_paths.iter().any(|event_path| {
                                    !event_may_affect_watch(
                                        subscriber_watch,
                                        subscriber_watch_state,
                                        event_path,
                                    ) && !(changes.root_metadata_paths.contains(*event_path)
                                        && subscriber_watch_is_stable(
                                            subscriber_watch_state,
                                        )
                                        && **requested_path != subscriber_watch.requested.path
                                        && path_ref_counts.contains_key(*event_path)
                                        && event_path.is_dir())
                                })
                            })
                            .map(|(requested_path, _)| requested_path),
                    );
                    if relevant_paths.is_empty() && requested_namespace_paths.is_empty() {
                        continue;
                    }
                }
                // Lost events can hide a removed or replaced root, so
                // re-resolve even stable watches within the loss scope.
                let stable_descendant_event = !watch_rescan
                    && requested_namespace_paths.is_empty()
                    && subscriber_watch_is_stable(subscriber_watch_state)
                    && relevant_paths.iter().all(|event_path| {
                        is_strict_descendant(event_path, &subscriber_watch_state.matched.path)
                            || is_strict_descendant(event_path, &subscriber_watch.requested.path)
                    });
                let (new_actual, new_matched, fallback) = if stable_descendant_event {
                    (
                        subscriber_watch_state.actual.clone(),
                        subscriber_watch_state.matched.clone(),
                        false,
                    )
                } else {
                    if !filtering_suspended {
                        admission.suspend();
                        filtering_suspended = true;
                    }
                    resolved_paths
                        .entry(subscriber_watch.requested.clone())
                        .or_insert_with(|| {
                            actual_watch_path(&subscriber_watch.requested)
                        })
                        .clone()
                };
                // A Windows timestamp report for a directory above a stable
                // watch says only that the directory's entries changed. While
                // that directory is itself watched, the entry leading to this
                // watch reports its own creation, removal, or rename, and the
                // resolution above has already caught a retargeted link.
                let unmoved_stable_watch =
                    subscriber_watch_is_stable(subscriber_watch_state)
                        && subscriber_watch_state.actual == new_actual
                        && subscriber_watch_state.matched == new_matched;
                for event_path in relevant_paths
                    .iter()
                    .filter(|_| !subscriber_watch.namespace_guard)
                {
                    if unmoved_stable_watch
                        && changes.root_metadata_paths.contains(*event_path)
                        && path_ref_counts.contains_key(*event_path)
                        && (is_strict_descendant(&subscriber_watch_state.matched.path, event_path)
                            || is_strict_descendant(&subscriber_watch.requested.path, event_path))
                        && event_path.is_dir()
                    {
                        continue;
                    }
                    let changed_path = changed_path_for_event(
                        subscriber_watch,
                        subscriber_watch_state,
                        event_path,
                    )
                    .or_else(|| {
                        if subscriber_watch_state.matched == new_matched {
                            None
                        } else {
                            changed_path_for_matched_path(
                                subscriber_watch,
                                subscriber_watch_state,
                                &new_matched,
                                event_path,
                            )
                        }
                    });
                    if let Some(path) = changed_path
                        && !rescan_required
                        && !insert_changed_path(&mut changed_paths, path)
                    {
                        changed_paths.clear();
                        rescan_required = true;
                    }
                }
                // A guard placed these reports at or above the requested path.
                for requested_path in requested_namespace_paths
                    .iter()
                    .filter(|_| !subscriber_watch.namespace_guard)
                {
                    let changed_path = changed_path_for_matched_path(
                        subscriber_watch,
                        subscriber_watch_state,
                        &subscriber_watch.requested,
                        requested_path,
                    );
                    if let Some(path) = changed_path
                        && !rescan_required
                        && !insert_changed_path(&mut changed_paths, path)
                    {
                        changed_paths.clear();
                        rescan_required = true;
                    }
                }

                filter_changed |= (fallback && !subscriber_watch_state.fallback)
                    || subscriber_watch_state.matched != new_matched
                    || subscriber_watch_state.actual != new_actual;
                subscriber_watch_state.fallback |= fallback;
                if subscriber_watch_state.actual == new_actual {
                    // Re-resolution may find the target absent again. Its
                    // existing fallback/guards now own future promotion.
                    filter_changed |=
                        pending_requests.remove(&(*subscriber_id, subscriber_watch.clone()));
                    if watch_rescan || subscriber_watch_state.matched != new_matched {
                        subscriber_watch_state.last_exists = new_matched.path.exists();
                    }
                    subscriber_watch_state.matched = new_matched;
                } else {
                    actual_watch_moves.push((
                        *subscriber_id,
                        subscriber_watch.clone(),
                        subscriber_watch_state.actual.clone(),
                        new_actual,
                        new_matched,
                        subscriber_watch_state.count,
                    ));
                }
            }
            if rescan_required {
                subscribers_to_rescan.push(subscriber.tx.clone());
            } else if !changed_paths.is_empty() {
                subscribers_to_notify
                    .push((subscriber.tx.clone(), changed_paths.into_iter().collect()));
            }
        }

        let mut promoted_watches = Vec::new();
        for (subscriber_id, subscriber_watch, old_actual, new_actual, new_matched, count) in
            actual_watch_moves
        {
            let moved = Self::apply_actual_watch_move(
                &mut state,
                &old_actual,
                &new_actual,
                count,
                inner,
                reconcile_tx,
                &mut inner_guard,
            );
            let Some(subscriber) = state.subscribers.get_mut(&subscriber_id) else {
                continue;
            };
            if moved {
                if let Some(watch_state) = subscriber.watched_paths.get_mut(&subscriber_watch)
                    && watch_state.actual == old_actual
                {
                    watch_state.actual = new_actual;
                    watch_state.last_exists = new_matched.path.exists();
                    watch_state.matched = new_matched;
                }
                promoted_watches.push((subscriber_id, subscriber_watch));
            } else {
                subscriber.tx.mark_rescan_required();
                state
                    .pending_requests
                    .insert((subscriber_id, subscriber_watch));
            }
        }

        #[cfg(windows)]
        let rearm_all = changes.rearm_all || unknown_native_loss;
        #[cfg(windows)]
        if let Some(inner) = inner
            && (rearm_all || !lost_roots.is_empty() || !rescan_roots.is_empty())
        {
            let guard = inner_guard.get_or_insert_with(|| {
                inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            });
            // A callback path can name a containing namespace entry that
            // disappeared and came back with the same spelling. Its native
            // descendants may still be attached to the previous object.
            Self::queue_native_reattach(
                guard,
                &lost_roots,
                &rescan_roots,
                rearm_all,
            );
            Self::reconcile_native_reattach(&state, guard, /* retry */ false);
            if !guard.native_reattach.is_empty()
                && let Some(reconcile_tx) = reconcile_tx
            {
                request_reconciliation(reconcile_tx);
            }
        }

        #[cfg(not(windows))]
        if let Some(inner) = inner
            && (rescan || !lost_roots.is_empty())
        {
            let guard = inner_guard.get_or_insert_with(|| {
                inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            });
            let overlaps_loss = |path: &Path| {
                path.ancestors().any(|ancestor| lost_roots.contains(ancestor))
            };
            // An explicitly installed root may have been dropped. Keep
            // conservative recovery for referenced directories implicit in a
            // native recursive root too (some backends attach to each dir).
            // A regular file subsumed by surviving recursive coverage has
            // no such installation to re-arm.
            let needs_rearm = if rescan {
                !guard.native_paths.is_empty() || !state.path_ref_counts.is_empty()
            } else {
                lost_roots.iter().any(|root| {
                    guard.native_paths.contains_key(*root)
                        || (state.path_ref_counts.contains_key(*root) && !root.is_file())
                })
            };
            if needs_rearm {
                guard.needs_rebuild = true;
                let roots = effective_native_paths(&guard.watched_paths);
                if let Err(err) = Self::rebuild_backend(guard, &roots) {
                    warn!(
                        target: TRACE_TARGET,
                        "failed to re-establish native filesystem coverage: {err}"
                    );
                    let affected = |path: &Path| rescan || overlaps_loss(path);
                    guard.degraded_paths.extend(
                        state
                            .path_ref_counts
                            .keys()
                            .filter(|path| affected(path))
                            .cloned(),
                    );
                    for subscriber in state.subscribers.values() {
                        if subscriber
                            .watched_paths
                            .values()
                            .any(|watch| affected(&watch.actual.path))
                        {
                            subscriber.tx.mark_rescan_required();
                        }
                    }
                    if let Some(reconcile_tx) = reconcile_tx {
                        request_reconciliation(reconcile_tx);
                    }
                }
            }
        }
        // A fallback ancestor may not have observed an alias retarget between
        // resolution and installation. Re-read after *all* target and guard
        // moves have been installed, regardless of their iteration order.
        for (subscriber_id, key) in promoted_watches {
            let stable = state
                .subscribers
                .get(&subscriber_id)
                .and_then(|subscriber| subscriber.watched_paths.get(&key))
                .is_some_and(|watch| {
                    let (actual, matched, _) = actual_watch_path(&key.requested);
                    watch.actual == actual && watch.matched == matched
                });
            filter_changed = true;
            if stable {
                state.pending_requests.remove(&(subscriber_id, key));
            } else {
                state.pending_requests.insert((subscriber_id, key));
                if let Some(subscriber) = state.subscribers.get(&subscriber_id) {
                    subscriber.tx.mark_rescan_required();
                }
                if let Some(tx) = reconcile_tx {
                    request_reconciliation(tx);
                }
            }
        }
        if filter_changed {
            admission.refresh(&state);
        } else if filtering_suspended {
            admission.resume();
        }

        // Only after every watch is re-resolved and re-armed: a subscriber
        // must not finish its rescan before the watches it relies on exist.
        if rescan {
            for subscriber in state.subscribers.values() {
                subscriber.tx.mark_rescan_required();
            }
        } else {
            for subscriber in subscribers_to_rescan {
                subscriber.mark_rescan_required();
            }
        }
        subscribers_to_notify
    }
}
