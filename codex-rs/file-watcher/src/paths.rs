//! Resolve watch namespaces and map indexed backend paths to subscriber paths.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use super::SubscriberWatchKey;
use super::SubscriberWatchState;
use super::WatchPath;

/// Returns the actual OS watch path and canonical match path for a request.
///
/// Missing targets are watched non-recursively through the nearest existing
/// directory ancestor. As path components appear, the actual watch is moved
/// closer to the requested path so broad recursive ancestor watches are never
/// needed.
pub(super) fn actual_watch_path(requested: &WatchPath) -> (WatchPath, WatchPath, bool) {
    if requested.path.exists() {
        let matched_path = requested
            .path
            .canonicalize()
            .unwrap_or_else(|_| requested.path.clone());
        let matched = WatchPath {
            path: matched_path,
            recursive: requested.recursive,
        };
        return (matched.clone(), matched, false);
    }

    let requested_parent = requested.path.parent();
    let mut ancestor = requested_parent;
    while let Some(path) = ancestor {
        if path.is_dir() {
            let actual_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            let matched_path = requested
                .path
                .strip_prefix(path)
                .map(|suffix| actual_path.join(suffix))
                .unwrap_or_else(|_| requested.path.clone());
            let actual = WatchPath {
                path: actual_path,
                recursive: false,
            };
            let matched = WatchPath {
                path: matched_path,
                recursive: requested.recursive,
            };
            return (actual, matched, true);
        }
        ancestor = path.parent();
    }

    (requested.clone(), requested.clone(), false)
}

pub(super) fn path_namespaces_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

pub(super) fn is_strict_descendant(path: &Path, root: &Path) -> bool {
    path != root && path.starts_with(root)
}

/// Returns whether a backend event can change one subscriber watch.
///
/// Every watch cares about its requested and canonical namespaces. A fallback
/// watch also re-resolves for events its non-recursive ancestor watch reports:
/// the ancestor or a direct child, where a missing component or symlink target
/// can appear. `actual` is already that ancestor's canonical location, the
/// spelling the backend reports, so those checks cover it directly.
/// Unrelated events elsewhere in the watcher must not cost every fallback
/// watch a filesystem resolution under the state lock. Reports that only a
/// namespace guard can place are matched separately; see
/// `guard_mapped_event_paths`.
pub(super) fn event_may_affect_watch(
    subscriber_watch: &SubscriberWatchKey,
    subscriber_watch_state: &SubscriberWatchState,
    event_path: &Path,
) -> bool {
    if path_namespaces_overlap(event_path, &subscriber_watch.requested.path)
        || path_namespaces_overlap(event_path, &subscriber_watch_state.matched.path)
    {
        return true;
    }
    if !subscriber_watch_state.fallback {
        return false;
    }
    let actual = subscriber_watch_state.actual.path.as_path();
    event_path == actual || event_path.parent() == Some(actual)
}

pub(super) fn guard_aliases(
    watched_paths: &HashMap<SubscriberWatchKey, SubscriberWatchState>,
) -> HashMap<&Path, &Path> {
    watched_paths
        .iter()
        .filter_map(|(key, watch)| {
            let requested = key.requested.path.as_path();
            let canonical = watch.matched.path.as_path();
            (key.namespace_guard && (cfg!(windows) || requested != canonical))
                .then_some((requested, canonical))
        })
        .collect()
}

pub(super) fn canonical_guard_child(guards: &HashMap<&Path, &Path>, requested: &Path) -> Option<PathBuf> {
    let (parent, name) = requested.parent().zip(requested.file_name())?;
    Some(guards.get(parent)?.join(name))
}

/// Maps backend reports into requested spellings through namespace guards.
///
/// A native watch reports an entry in its directory's canonical spelling. When
/// a request differs from that spelling above an alias on its path (a Windows
/// path without `\\?\`, macOS `/var` for `/private/var`, or an alias inside an
/// aliased directory), the report of that alias entry, such as a retarget,
/// matches neither the requested namespace nor the canonical one, which is the
/// alias's target. A guard pairs a requested directory with its canonical
/// location, so it maps a report of that directory or of one of its entries
/// back to the requested spelling. The result maps each requested-spelling
/// path to the reports that name it.
pub(super) fn guard_mapped_event_paths<'a>(
    watched_paths: &HashMap<SubscriberWatchKey, SubscriberWatchState>,
    event_paths: &EventPathIndex<'a>,
) -> HashMap<PathBuf, Vec<&'a Path>> {
    let guards = guard_aliases(watched_paths);
    let mut mapped = HashMap::<PathBuf, Vec<&'a Path>>::new();
    if guards.is_empty() {
        return mapped;
    }
    let mut considered = HashSet::new();
    for key in watched_paths.keys() {
        // Only paths later queried by a requested watch can affect delivery.
        // Look up their projected exact reports, not every child of a guard.
        for requested in key.requested.path.ancestors() {
            if !considered.insert(requested) {
                break;
            }
            if let Some(path) = guards
                .get(requested)
                .and_then(|canonical| event_paths.exact(canonical))
            {
                mapped.entry(requested.to_path_buf()).or_default().push(path);
            }
            if let Some(projected) = canonical_guard_child(&guards, requested) {
                if let Some(path) = event_paths.exact(&projected) {
                    mapped.entry(requested.to_path_buf()).or_default().push(path);
                }
                #[cfg(windows)]
                if let Some(parent) = projected.parent()
                    && let Some(name) = projected.file_name()
                {
                    let mut variants = event_paths.children(parent).iter().copied().filter(|event| {
                        *event != projected && event.file_name().is_some_and(|event_name| {
                            windows_child_names_match(name, event_name)
                        })
                    }).peekable();
                    if variants.peek().is_some()
                        && matches!(
                            codex_file_system::directory_case_sensitive(parent),
                            Ok(Some(false))
                        )
                    {
                        mapped.entry(requested.to_path_buf()).or_default().extend(variants);
                    }
                }
            }
        }
    }
    mapped
}

#[cfg(windows)]
fn windows_child_names_match(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::CSTR_EQUAL;
    use windows_sys::Win32::Globalization::CompareStringOrdinal;

    let left: Vec<_> = left.encode_wide().collect();
    let right: Vec<_> = right.encode_wide().collect();
    let (Ok(left_len), Ok(right_len)) = (i32::try_from(left.len()), i32::try_from(right.len()))
    else {
        return false;
    };
    // SAFETY: both UTF-16 buffers live through the call, with explicit lengths.
    let result = unsafe { CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1) };
    result == CSTR_EQUAL
}

/// Per-batch lexical index: Path ordering is component-based so a subtree is
/// contiguous in normalized event order. Parent buckets support guard/fallback
/// watches without scanning deep descendants or unrelated event paths.
pub(super) struct EventPathIndex<'a> {
    paths: &'a [PathBuf],
    children_by_parent: HashMap<&'a Path, Vec<&'a Path>>,
}

impl<'a> EventPathIndex<'a> {
    pub(super) fn new(paths: &'a [PathBuf]) -> Self {
        let mut children_by_parent = HashMap::<&Path, Vec<&Path>>::new();
        for path in paths {
            if let Some(parent) = path.parent() {
                children_by_parent.entry(parent).or_default().push(path);
            }
        }
        Self {
            paths,
            children_by_parent,
        }
    }

    pub(super) fn exact(&self, path: &Path) -> Option<&'a Path> {
        let idx = self
            .paths
            .binary_search_by(|candidate| candidate.as_path().cmp(path))
            .ok()?;
        Some(&self.paths[idx])
    }

    pub(super) fn children(&self, path: &Path) -> &[&'a Path] {
        self.children_by_parent
            .get(path)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub(super) fn add_overlapping(&self, path: &Path, descendants: bool, events: &mut Vec<&'a Path>) {
        events.extend(
            path.ancestors()
                .filter_map(|ancestor| self.exact(ancestor)),
        );
        if !descendants {
            return;
        }
        let start = self.paths.partition_point(|candidate| candidate.as_path() <= path);
        events.extend(
            self.paths[start..]
                .iter()
                .take_while(|candidate| candidate.starts_with(path))
                .map(PathBuf::as_path),
        );
    }
}

pub(super) fn subscriber_watch_is_stable(
    subscriber_watch_state: &SubscriberWatchState,
) -> bool {
    subscriber_watch_state.last_exists
        && subscriber_watch_state.actual == subscriber_watch_state.matched
}

/// Converts one raw backend event path into the subscriber-visible path.
///
/// Matching first uses the canonical path namespace reported by many OS
/// backends, then falls back to the originally requested namespace for
/// synthetic tests and backends that preserve the input spelling.
pub(super) fn changed_path_for_event(
    subscriber_watch: &SubscriberWatchKey,
    subscriber_watch_state: &mut SubscriberWatchState,
    event_path: &Path,
) -> Option<PathBuf> {
    if let Some(path) = changed_path_for_matched_path(
        subscriber_watch,
        subscriber_watch_state,
        &subscriber_watch_state.matched.clone(),
        event_path,
    ) {
        return Some(path);
    }
    if subscriber_watch_state.matched.path == subscriber_watch.requested.path {
        return None;
    }
    changed_path_for_matched_path(
        subscriber_watch,
        subscriber_watch_state,
        &subscriber_watch.requested,
        event_path,
    )
}

/// Applies the watch matching rules in one path namespace and maps any emitted
/// path back into the subscriber's requested namespace.
pub(super) fn changed_path_for_matched_path(
    subscriber_watch: &SubscriberWatchKey,
    subscriber_watch_state: &mut SubscriberWatchState,
    matched: &WatchPath,
    event_path: &Path,
) -> Option<PathBuf> {
    let reported_path = &subscriber_watch.reported_path;
    if event_path == matched.path {
        subscriber_watch_state.last_exists = matched.path.exists();
        return Some(reported_path.clone());
    }
    if matched.path.starts_with(event_path) {
        let now_exists = matched.path.exists();
        if subscriber_watch_state.fallback {
            let should_notify = now_exists || subscriber_watch_state.last_exists;
            subscriber_watch_state.last_exists = now_exists;
            return should_notify.then(|| reported_path.clone());
        }
        if subscriber_watch_state.actual.path != matched.path || *reported_path != matched.path {
            let should_notify = now_exists || subscriber_watch_state.last_exists;
            subscriber_watch_state.last_exists = now_exists;
            return should_notify.then(|| reported_path.clone());
        }
        subscriber_watch_state.last_exists = now_exists;
        return Some(event_path.to_path_buf());
    }
    if !event_path.starts_with(&matched.path) {
        return None;
    }
    if !(matched.recursive || event_path.parent() == Some(matched.path.as_path())) {
        return None;
    }
    subscriber_watch_state.last_exists =
        if subscriber_watch_is_stable(subscriber_watch_state) {
            true
        } else {
            matched.path.exists()
        };
    Some(
        event_path
            .strip_prefix(&matched.path)
            .map(|suffix| reported_path.join(suffix))
            .unwrap_or_else(|_| event_path.to_path_buf()),
    )
}
