use super::IndexedPath;
use super::MatchType;
use super::SessionInner;
use super::WorkSignal;
use super::ignore_reader::SearchIgnoreReader;
use ignore::WalkBuilder;
use ignore::overrides::OverrideBuilder;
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

pub(super) fn build_override_matcher(
    search_directory: &Path,
    exclude: &[String],
) -> anyhow::Result<Option<ignore::overrides::Override>> {
    if exclude.is_empty() {
        return Ok(None);
    }
    let mut override_builder = OverrideBuilder::new(search_directory);
    for exclude in exclude {
        let exclude_pattern = format!("!{exclude}");
        override_builder.add(&exclude_pattern)?;
    }
    let matcher = override_builder.build()?;
    Ok(Some(matcher))
}

pub(super) fn walker_worker(
    inner: Arc<SessionInner>,
    walk_roots: Vec<(PathBuf, Option<ignore::overrides::Override>)>,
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
    let limits = inner.walk_limits;
    let ignore_reader = Arc::new(SearchIgnoreReader::new(Arc::clone(&inner.stop)));

    'roots: for (root_idx, (root, overrides)) in walk_roots.into_iter().enumerate() {
        if inner.stop.requested() {
            break;
        }
        // WalkDir treats "-" as a literal root; ignore reserves it for stdin.
        // Disambiguate only the matcher root, preserving the reported spelling.
        let matcher_root = if root == Path::new("-") {
            Path::new("./-")
        } else {
            &root
        };
        let mut builder = WalkBuilder::new(matcher_root);
        builder
            .hidden(false)
            .follow_links(true)
            .require_git(true)
            .ignore_file_reader(ignore_reader.clone())
            .add_custom_ignore_filename(".rgignore");
        if !inner.respect_gitignore {
            builder
                .git_ignore(false)
                .git_global(false)
                .git_exclude(false);
        }
        if let Some(overrides) = overrides {
            builder.overrides(overrides);
        }
        // Reuse ignore's hierarchy/override parser, but own the raw advance:
        // ignore::Walk::next may otherwise consume an entire ignored directory
        // without returning to our cancellation observation.
        let mut ignore = builder.build_matchers().remove(0);
        let depth_probe = limits.max_depth.saturating_add(1);
        let mut walk = walkdir::WalkDir::new(&root)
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
            if !reserve_walk_slot(&raw_entries_seen, limits.max_raw_entries) {
                let path = match &entry {
                    Ok(entry) => entry.path(),
                    Err(error) => error.path().unwrap_or(&root),
                };
                inner.diagnostics().record_limit(Limit::RawEntries, limits.max_raw_entries, path);
                break 'roots;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    let path = error.path().unwrap_or(&root);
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
                    if !reserve_walk_slot(&entries_seen, limits.max_entries) {
                        inner.diagnostics().record_limit(Limit::Entries, limits.max_entries, path);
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
            let Ok(relative) = entry.path().strip_prefix(&root) else {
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
            if depth > limits.max_depth.saturating_add(usize::from(!is_dir)) {
                inner.diagnostics().record_limit(Limit::Depth, limits.max_depth, entry.path());
                if is_dir {
                    walk.skip_current_dir();
                }
                continue;
            }
            if depth > 0 && !reserve_walk_slot(&entries_seen, limits.max_entries) {
                inner.diagnostics().record_limit(Limit::Entries, limits.max_entries, entry.path());
                break 'roots;
            }
            if is_dir && !reserve_walk_slot(&directories_seen, limits.max_directories) {
                inner.diagnostics().record_limit(Limit::Directories, limits.max_directories, entry.path());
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
                |_, cols| cols[0] = Utf32String::from(&*match_text(relative_path)),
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
    if cfg!(windows) && relative_path.contains('\\') {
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
