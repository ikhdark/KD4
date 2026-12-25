//! Owns matching a backend event path to the subscriptions it affects.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use crate::SubscriberWatchKey;
use crate::SubscriberWatchState;
use crate::WatchPath;
use crate::paths::path_namespaces_overlap;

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
pub(crate) fn event_may_affect_watch(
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

#[cfg(windows)]
pub(super) fn windows_child_names_match(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> bool {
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
pub(crate) struct EventPathIndex<'a> {
    paths: &'a [PathBuf],
    children_by_parent: HashMap<&'a Path, Vec<&'a Path>>,
}

impl<'a> EventPathIndex<'a> {
    pub(crate) fn new(paths: &'a [PathBuf]) -> Self {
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

    pub(crate) fn exact(&self, path: &Path) -> Option<&'a Path> {
        let idx = self
            .paths
            .binary_search_by(|candidate| candidate.as_path().cmp(path))
            .ok()?;
        Some(&self.paths[idx])
    }

    pub(crate) fn children(&self, path: &Path) -> &[&'a Path] {
        self.children_by_parent
            .get(path)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub(crate) fn add_overlapping(&self, path: &Path, descendants: bool, events: &mut Vec<&'a Path>) {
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

pub(crate) fn subscriber_watch_is_stable(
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
pub(crate) fn changed_path_for_event(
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
pub(crate) fn changed_path_for_matched_path(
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
        if subscriber_watch_state.fallback
            || subscriber_watch_state.actual.path != matched.path
            || *reported_path != matched.path
        {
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
