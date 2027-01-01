//! Walk admitted roots and inject relative paths into the session index.

use super::IndexedPath;
use super::MatchType;
use super::SessionInner;
use super::WorkSignal;
use super::ignore_reader::SearchIgnoreReader;
use super::walk_limits::FILE_SEARCH_MAX_RAW_WALK_ENTRIES;
use super::walk_limits::FILE_SEARCH_MAX_WALK_DEPTH;
use super::walk_limits::FILE_SEARCH_MAX_WALK_DIRECTORIES;
use super::walk_limits::FILE_SEARCH_MAX_WALK_ENTRIES;
use ignore::WalkBuilder;
use nucleo::Injector;
use nucleo::Utf32String;
use std::borrow::Cow;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

pub(super) fn walker_worker(
    inner: Arc<SessionInner>,
    injector: Injector<IndexedPath>,
) {
    let explicit_roots = inner
        .search_directories
        .iter()
        .map(PathBuf::as_path)
        .collect::<HashSet<_>>();
    use super::FileSearchIncompletenessReason as Reason;
    use super::FileSearchWalkLimit as Limit;

    let mut canonical_roots = HashSet::new();
    for root in &inner.search_directories {
        if inner.stop.requested() {
            break;
        }
        match fs::canonicalize(root) {
            Ok(root) => { canonical_roots.insert(root); }
            // WalkDir can enumerate a root even when canonicalization used
            // for symlink containment fails. Do not certify that coverage.
            Err(error) => inner.diagnostics().record(
                Reason::TraversalError,
                None,
                Some(root),
                format_args!("{:?}: could not resolve search root for symlink containment: {error}", error.kind()),
            ),
        }
    }

    let entries_seen = AtomicUsize::new(0);
    let raw_entries_seen = AtomicUsize::new(0);
    let directories_seen = AtomicUsize::new(0);
    let ignore_reader = Arc::new(SearchIgnoreReader::new(Arc::clone(&inner.stop)));

    'roots: for (root_idx, root) in inner.search_directories.iter().enumerate() {
        if inner.stop.requested() {
            break;
        }
        // WalkDir treats "-" as a literal root; ignore reserves it for stdin.
        // Disambiguate only the matcher root, preserving the reported spelling.
        let matcher_root = if root == Path::new("-") {
            Path::new("./-")
        } else {
            root
        };
        let mut builder = WalkBuilder::new(matcher_root);
        builder
            .hidden(false)
            .follow_links(true)
            .require_git(true)
            .ignore_file_reader(ignore_reader.clone())
            .add_custom_ignore_filename(".rgignore");
        // Reuse ignore's hierarchy parser, but own the raw advance:
        // ignore::Walk::next may otherwise consume an entire ignored directory
        // without returning to our cancellation observation.
        let mut ignore = builder.build_matchers().remove(0);
        let depth_probe = FILE_SEARCH_MAX_WALK_DEPTH.saturating_add(1);
        let mut walk = walkdir::WalkDir::new(root)
            .follow_links(true)
            .max_depth(depth_probe)
            // Keep one handle per level so reaching the depth cap never drains
            // unvisited siblings into memory.
            .max_open(depth_probe.saturating_add(1))
            .into_iter();
        loop {
            if inner.stop.requested() {
                break 'roots;
            }
            let Some(entry) = walk.next() else {
                break;
            };
            if inner.stop.requested() {
                break 'roots;
            }
            // Charge raw work before filters can discard an entry. Looking one
            // past the allowance distinguishes a cutoff from exact exhaustion.
            if !reserve_walk_slot(&raw_entries_seen, FILE_SEARCH_MAX_RAW_WALK_ENTRIES) {
                let path = match &entry {
                    Ok(entry) => entry.path(),
                    Err(error) => error.path().unwrap_or(root),
                };
                inner.diagnostics().record_limit(Limit::RawEntries, FILE_SEARCH_MAX_RAW_WALK_ENTRIES, path);
                break 'roots;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    let path = error.path().unwrap_or(root);
                    let depth = error.depth();
                    match error.io_error() {
                        Some(source) => inner.diagnostics().record(
                            Reason::TraversalError,
                            None,
                            Some(path),
                            format_args!("depth {depth}, {:?}: {source}", source.kind()),
                        ),
                        None => inner.diagnostics().record(
                            Reason::TraversalError,
                            None,
                            Some(path),
                            format_args!("depth {depth}: {error}"),
                        ),
                    }
                    if !reserve_walk_slot(&entries_seen, FILE_SEARCH_MAX_WALK_ENTRIES) {
                        inner.diagnostics().record_limit(Limit::Entries, FILE_SEARCH_MAX_WALK_ENTRIES, path);
                        break 'roots;
                    }
                    continue;
                }
            };
            let is_dir = entry.file_type().is_dir();
            let depth = entry.depth();
            if depth > 0
                && (is_vcs_metadata(entry.file_name()) || explicit_roots.contains(entry.path()))
            {
                if is_dir {
                    walk.skip_current_dir();
                }
                continue;
            }
            if entry.path_is_symlink() {
                // Resolve containment only: in-root aliases remain distinct
                // lexical results and use their own path-based ignore rules.
                let target_within_roots = match fs::canonicalize(entry.path()) {
                    Ok(target) => target.ancestors().any(|ancestor| canonical_roots.contains(ancestor)),
                    Err(error) => {
                        inner.diagnostics().record(
                            Reason::TraversalError,
                            None,
                            Some(entry.path()),
                            format_args!("depth {depth}, {:?}: could not resolve symlink: {error}", error.kind()),
                        );
                        false
                    }
                };
                if !target_within_roots {
                    if is_dir {
                        walk.skip_current_dir();
                    }
                    continue;
                }
            }
            let explicit_file = depth == 0 && !is_dir;
            let Ok(relative) = entry.path().strip_prefix(root) else {
                inner.diagnostics().record(
                    Reason::TraversalError,
                    None,
                    Some(entry.path()),
                    "walk entry is outside its search root",
                );
                if is_dir {
                    walk.skip_current_dir();
                }
                continue;
            };
            let relative = if explicit_file {
                // An explicit file is its own walk root, so stripping that root
                // leaves nothing for the matcher. Use its basename and do not
                // apply discovery exclusions to an explicitly selected file.
                Path::new(entry.file_name())
            } else {
                // IncrementalIgnore skips an empty relative path. Initialize a
                // directory root's ignore state even when it has no children.
                let ignore_path = if depth == 0 {
                    Path::new(".codex-ignore-initialization")
                } else {
                    relative
                };
                let (matched, error) = ignore.matched_with_errors(ignore_path, is_dir);
                if let Some(error) = error {
                    if inner.stop.requested() {
                        break 'roots;
                    }
                    let fatal = error.is_ignore_reader_failure();
                    inner.diagnostics().record(Reason::IgnoreFileError, None, Some(entry.path()), error);
                    if fatal {
                        continue 'roots;
                    }
                }
                if depth > 0 && matched.is_ignore() {
                    if is_dir {
                        walk.skip_current_dir();
                    }
                    continue;
                }
                relative
            };
            if depth > FILE_SEARCH_MAX_WALK_DEPTH.saturating_add(usize::from(!is_dir)) {
                inner.diagnostics().record_limit(Limit::Depth, FILE_SEARCH_MAX_WALK_DEPTH, entry.path());
                if is_dir {
                    walk.skip_current_dir();
                }
                continue;
            }
            if depth > 0 && !reserve_walk_slot(&entries_seen, FILE_SEARCH_MAX_WALK_ENTRIES) {
                inner.diagnostics().record_limit(Limit::Entries, FILE_SEARCH_MAX_WALK_ENTRIES, entry.path());
                break 'roots;
            }
            if is_dir && !reserve_walk_slot(&directories_seen, FILE_SEARCH_MAX_WALK_DIRECTORIES) {
                inner.diagnostics().record_limit(Limit::Directories, FILE_SEARCH_MAX_WALK_DIRECTORIES, entry.path());
                break 'roots;
            }
            let Some(full_path) = entry.path().to_str() else {
                inner.diagnostics().record(
                    Reason::UnsupportedPath,
                    None,
                    Some(entry.path()),
                    "path cannot be represented as UTF-8",
                );
                continue;
            };
            // The relative slice and the ignore policy came from this walk's
            // root. Do not reassign the result to another explicit root.
            let Some(relative_path) = relative.to_str() else {
                inner.diagnostics().record(
                    Reason::UnsupportedPath,
                    None,
                    Some(entry.path()),
                    "relative path cannot be represented as UTF-8",
                );
                continue;
            };
            injector.push(
                IndexedPath {
                    full_path: Arc::from(full_path),
                    root_idx,
                    relative_start: full_path.len() - relative_path.len(),
                    explicit_file,
                    match_type: if is_dir {
                        MatchType::Directory
                    } else {
                        MatchType::File
                    },
                },
                |_, cols| cols[0] = Utf32String::from(match_text(relative_path)),
            );
        }
    }
    if inner.stop.requested() {
        inner.diagnostics().record_cancelled();
    }
    let _ = inner.work_tx.send(WorkSignal::WalkComplete);
}

/// Text the matcher indexes for a relative path. Windows paths are indexed
/// with `/` separators so that queries typed with either separator match; the
/// one-for-one replacement keeps match indices valid for the native path.
fn match_text(relative_path: &str) -> Cow<'_, str> {
    if relative_path.contains('\\') {
        Cow::Owned(relative_path.replace('\\', "/"))
    } else {
        Cow::Borrowed(relative_path)
    }
}

/// Version-control metadata is never a useful result, and a `.git` directory
/// alone can hold more entries than the walk budget, starving the worktree.
const VCS_METADATA_NAMES: [&str; 4] = [".git", ".hg", ".jj", ".svn"];

fn is_vcs_metadata(name: &OsStr) -> bool {
    VCS_METADATA_NAMES
        .iter()
        .any(|metadata_name| name.eq_ignore_ascii_case(metadata_name))
}

fn reserve_walk_slot(counter: &AtomicUsize, limit: usize) -> bool {
    counter
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
            (count < limit).then(|| count.saturating_add(1))
        })
        .is_ok()
}
