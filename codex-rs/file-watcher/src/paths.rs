//! Resolve watch namespaces and map indexed backend paths to subscriber paths.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use super::SubscriberWatchKey;
use super::SubscriberWatchState;
use super::WatchPath;
use crate::event_paths::EventPathIndex;
#[cfg(windows)]
use crate::event_paths::windows_child_names_match;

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
