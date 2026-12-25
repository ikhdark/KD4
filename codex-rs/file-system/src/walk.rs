//! Bounded directory traversal through the selected executor's primitives.

pub(crate) mod entry;
pub(super) mod filters;
pub(super) mod gitignore;
pub(crate) mod options;
pub(super) mod response;

use crate::ExecutorFileSystem;
use crate::FileSystemResult;
use crate::FileSystemSandboxContext;
use crate::MAX_WALK_RESPONSE_BYTES;
use crate::walk::entry::NativeWalkDirectoryEntry;
use crate::walk::entry::WalkDirectoryEntry;
use crate::WalkEntry;
use crate::WalkEntryKind;
use crate::walk::entry::WalkEntryMetadata;
use crate::walk::options::WalkOptions;
use crate::WalkOutcome;
use crate::WalkSummary;
use filters::PreparedWalkFilters;
use response::WalkResponseBudget;
use response::WalkSkip;
use response::WalkStopReason;
use response::push_walk_diagnostic;
use response::push_walk_error;
use response::record_walk_skip;
use response::record_walk_stop;
use codex_utils_path_uri::PathUri;
use futures::StreamExt;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::io;
use std::sync::Arc;

const MAX_WALK_DEPTH: usize = 64;
const MAX_WALK_DIRECTORIES: usize = 10_000;
const MAX_WALK_ENTRIES: usize = 50_000;
const MAX_CONCURRENT_WALK_METADATA: usize = 8;

pub(super) async fn walk_via_directory_reads<F: ExecutorFileSystem + ?Sized>(
    file_system: &F,
    root: &PathUri,
    options: WalkOptions,
    sandbox: Option<&FileSystemSandboxContext>,
) -> FileSystemResult<WalkOutcome> {
    options.filters.validate()?;
    if options.max_directories == 0 || options.max_entries == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "filesystem walk limits must be greater than zero",
        ));
    }
    if options.max_depth > MAX_WALK_DEPTH
        || options.max_directories > MAX_WALK_DIRECTORIES
        || options.max_entries > MAX_WALK_ENTRIES
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "filesystem walk limits exceed maximums: depth={MAX_WALK_DEPTH}, directories={MAX_WALK_DIRECTORIES}, entries={MAX_WALK_ENTRIES}"
            ),
        ));
    }

    let root_identity = if options.follow_directory_symlinks {
        if !file_system.get_metadata(root, sandbox).await?.is_directory {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "walk root is not a directory",
            ));
        }
        file_system.canonicalize(root, sandbox).await?
    } else {
        // The first guarded enumeration validates the root without a
        // target-following metadata query (including a root link's target).
        root.clone()
    };
    let mut outcome = WalkOutcome {
        no_follow_enforced: !options.follow_directory_symlinks,
        all_entries_classified: true,
        unexplored_omitted: Some(0),
        gitignore_applied: options.apply_gitignore,
        metadata_included: options.include_metadata,
        summary: options.summary_only.then(WalkSummary::default),
        applied_filters: (!options.filters.is_empty()).then(|| options.filters.clone()),
        ..WalkOutcome::default()
    };
    let mut gitignore = None;
    // Retain lexical root-relative names, not canonical paths or URI spellings.
    // A non-Unicode ancestor leaves the path unknown instead of matching its
    // replacement label. Basename-only walks do not allocate relative paths.
    // Canonical aliases are not interchangeable under a lexical filter or
    // ignore context. Keep only cycle detection on those walks; preserve
    // duplicate suppression where every alias uses the same matching policy.
    let lexical_context = options.follow_directory_symlinks
        && (options.filters.has_path_patterns() || options.apply_gitignore);
    let root_ancestry = lexical_context.then(|| {
        Arc::new(WalkAncestry {
            identity: root_identity.clone(),
            parent: None,
        })
    });
    let mut queue = VecDeque::from([(
        root.clone(),
        0usize,
        options.filters.has_path_patterns().then(String::new),
        root_ancestry,
    )]);
    let mut visited_directories = HashSet::from([root_identity]);
    let mut directory_count = 1usize;
    let mut entry_count = 0usize;
    let mut response_budget = WalkResponseBudget::new(&outcome, root)?;
    let mut returned_entries = 0usize;
    // Include patterns ask for matching files only: directories are traversed
    // for coverage but not returned, and max_entries bounds returned matches
    // rather than misses. The hard maximum still bounds raw examination, so a
    // sparse match set cannot make the walk unbounded on a huge tree.
    let matching_files_only = options.filters.has_file_includes();
    let (examination_limit, examination_reason) = if matching_files_only {
        (MAX_WALK_ENTRIES, WalkStopReason::ExaminationLimit)
    } else {
        (options.max_entries, WalkStopReason::EntryLimit)
    };
    let filters = PreparedWalkFilters::new(&options.filters);
    let mut name_chars = Vec::new();
    let mut path_chars = Vec::new();
    let read_metadata = options.include_metadata || options.summary_only;

    while let Some((directory, depth, relative_directory, ancestry)) = queue.pop_front() {
        if entry_count == examination_limit {
            return Ok(finish_stopped_walk(
                outcome,
                &mut response_budget,
                root,
                queue,
                directory,
                false,
                (examination_reason, examination_limit),
            ));
        }
        let remaining = examination_limit - entry_count;
        // Each directory gets only the budget left after earlier reads. A
        // bounded directory batch has no resume cursor: speculative reads
        // would either overrun this budget or need duplicate enumeration.
        let read = if options.follow_directory_symlinks {
            file_system
                .read_directory_bounded_for_walk(&directory, remaining, read_metadata, sandbox)
                .await
        } else {
            file_system
                .read_directory_bounded_no_follow_for_walk(&directory, remaining, read_metadata, sandbox)
                .await
        };
        let batch = match read {
            Ok(batch) => batch,
            Err(error) if &directory == root => return Err(error),
            Err(error) if error.kind() == io::ErrorKind::Unsupported => return Err(error),
            Err(error) => {
                if !push_walk_error(
                    &mut outcome,
                    &mut response_budget,
                    directory.clone(),
                    error.to_string(),
                ) {
                    return Ok(finish_stopped_walk(
                        outcome,
                        &mut response_budget,
                        root,
                        queue,
                        directory,
                        true,
                        RESPONSE_BYTES_STOP,
                    ));
                }
                continue;
            }
        };
        // Do not inspect ignore files beneath an unvalidated root link.
        if options.apply_gitignore && gitignore.is_none() {
            gitignore = Some(gitignore::WalkGitignore::new(file_system, root, sandbox).await?);
        }
        entry_count += batch.entries_examined;
        if let Some(summary) = &mut outcome.summary {
            summary.entries_examined = entry_count;
            summary.directories_read += 1;
        }
        let ignore_rules = match &mut gitignore {
            Some(gitignore) => {
                // An incomplete listing cannot prove either marker absent.
                let incomplete_listing = batch.limit_reached
                    || batch.entries.iter().any(|entry| matches!(entry, WalkDirectoryEntry::Error { .. }));
                let marker = batch
                    .entries
                    .iter()
                    .find(|entry| entry.sort_name().eq_ignore_ascii_case(".git"))
                    .map(WalkDirectoryEntry::sort_name);
                let repository_root = if marker == Some(".git") {
                    Ok(true)
                } else if marker.is_some() || incomplete_listing {
                    gitignore::WalkGitignore::is_repository_root(
                        file_system, &directory, sandbox,
                    ).await
                } else {
                    Ok(false)
                };
                let ignore_file_possible = incomplete_listing
                    || batch.entries.iter().any(|entry| {
                        entry.sort_name().eq_ignore_ascii_case(".gitignore")
                    });
                let rules = match repository_root {
                    Ok(repository_root) => gitignore
                        .enter_directory(
                            file_system,
                            &directory,
                            repository_root,
                            ignore_file_possible,
                            sandbox,
                        )
                        .await,
                    Err(error) => Err(error),
                };
                let rules = match rules {
                    Ok(rules) => rules,
                    Err(error) if &directory == root => return Err(error),
                    Err(error) => {
                        // Preserve observations outside this subtree, but
                        // never expose children whose rules we could not load.
                        if !push_walk_error(
                            &mut outcome,
                            &mut response_budget,
                            directory.clone(),
                            error.to_string(),
                        ) {
                            return Ok(finish_stopped_walk(
                                outcome,
                                &mut response_budget,
                                root,
                                queue,
                                directory,
                                false,
                                RESPONSE_BYTES_STOP,
                            ));
                        }
                        record_walk_stop(
                            &mut outcome,
                            &mut response_budget,
                            root,
                            directory,
                            false,
                            WalkStopReason::GitignoreUnavailable,
                            0,
                        );
                        continue;
                    }
                };
                for (path, message) in gitignore.take_problems() {
                    if !push_walk_diagnostic(&mut outcome, &mut response_budget, path, message) {
                        return Ok(finish_stopped_walk(
                            outcome,
                            &mut response_budget,
                            root,
                            queue,
                            directory,
                            false,
                            RESPONSE_BYTES_STOP,
                        ));
                    }
                }
                rules
            }
            None => None,
        };
        if batch.limit_reached {
            record_walk_stop(
                &mut outcome,
                &mut response_budget,
                root,
                directory.clone(),
                true,
                examination_reason,
                examination_limit,
            );
        }
        let mut entries = batch.entries;
        entries.sort_by(|left, right| left.sort_name().cmp(right.sort_name()));

        let no_follow = !options.follow_directory_symlinks;
        let mut probes = futures::stream::iter(entries)
            .map(|entry| {
                let directory = &directory;
                async move {
                    let (file_name, name_is_lossless, mut retained_metadata, native_path) =
                        match entry {
                            WalkDirectoryEntry::Entry {
                                file_name,
                                metadata,
                            } => (file_name, true, metadata, None),
                            WalkDirectoryEntry::NativeEntry(entry) => {
                                let NativeWalkDirectoryEntry {
                                    path,
                                    file_name,
                                    name_is_lossless,
                                    metadata,
                                } = *entry;
                                (file_name, name_is_lossless, metadata, Some(path))
                            }
                            WalkDirectoryEntry::Error { path, message } => {
                                return (String::new(), false, Ok((path, Err(io::Error::other(message)))));
                            }
                            WalkDirectoryEntry::UnrepresentableName { escaped_name } => {
                                return (
                                    String::new(),
                                    false,
                                    Err(io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        format!(
                                            "unrepresentable native entry name: {escaped_name}"
                                        ),
                                    )),
                                );
                            }
                        };
                    let path = match native_path {
                        Some(path) => Ok(path),
                        None => directory.join(&file_name).map_err(|error| {
                            io::Error::new(io::ErrorKind::InvalidInput, error.to_string())
                        }),
                    };
                    match path {
                        Ok(path) => {
                            let metadata = match retained_metadata.take() {
                                Some(metadata) => Ok(metadata),
                                None if no_follow => Err(io::Error::other("entry classification unavailable from no-follow enumeration; no target probe performed")),
                                None => file_system
                                    .get_metadata(&path, sandbox)
                                    .await
                                    .map(|metadata| WalkEntryMetadata::from_probe(metadata, read_metadata)),
                            };
                            (file_name, name_is_lossless, Ok((path, metadata)))
                        }
                        Err(error) => (file_name, name_is_lossless, Err(error)),
                    }
                }
            })
            .buffered(MAX_CONCURRENT_WALK_METADATA);
        while let Some((file_name, name_is_lossless, result)) = probes.next().await {
            let (path, metadata) = match result {
                Ok(path) => path,
                Err(error) => {
                    if !push_walk_error(
                        &mut outcome,
                        &mut response_budget,
                        directory.clone(),
                        error.to_string(),
                    ) {
                        return Ok(finish_stopped_walk(
                            outcome,
                            &mut response_budget,
                            root,
                            queue,
                            directory.clone(),
                            true,
                            RESPONSE_BYTES_STOP,
                        ));
                    }
                    continue;
                }
            };
            let metadata = match metadata {
                Ok(metadata) => metadata,
                Err(error) => {
                    if !push_walk_error(&mut outcome, &mut response_budget, path, error.to_string())
                    {
                        return Ok(finish_stopped_walk(
                            outcome,
                            &mut response_budget,
                            root,
                            queue,
                            directory.clone(),
                            true,
                            RESPONSE_BYTES_STOP,
                        ));
                    }
                    continue;
                }
            };
            if metadata.is_symlink && metadata.is_directory && !options.follow_directory_symlinks {
                record_walk_skip(&mut outcome, WalkSkip::DirectorySymlink);
                continue;
            }

            let kind = if metadata.is_directory {
                WalkEntryKind::Directory
            } else if metadata.is_file {
                WalkEntryKind::File
            } else {
                record_walk_skip(&mut outcome, WalkSkip::NonFileOrDirectory);
                continue;
            };
            // File filters cannot prune directories needed for coverage. Only
            // reject a non-Unicode label when this entry actually needs a text
            // match; never apply a Unicode pattern to its replacement label.
            let needs_text_match = match kind {
                WalkEntryKind::File => {
                    options.filters.has_file_includes()
                        || !options.filters.exclude.is_empty()
                        || !options.filters.exclude_paths.is_empty()
                }
                WalkEntryKind::Directory => {
                    !options.filters.exclude_directories.is_empty()
                        || !options.filters.exclude_directory_paths.is_empty()
                }
            };
            let relative_path = relative_directory.as_ref().and_then(|parent| {
                name_is_lossless.then(|| {
                    if parent.is_empty() {
                        file_name.clone()
                    } else {
                        format!("{parent}/{file_name}")
                    }
                })
            });
            let needs_path_match = match kind {
                WalkEntryKind::File => {
                    !options.filters.include_paths.is_empty()
                        || !options.filters.exclude_paths.is_empty()
                }
                WalkEntryKind::Directory => !options.filters.exclude_directory_paths.is_empty(),
            };
            // A literal ASCII suffix in a basename include is a necessary
            // condition even for an opaque native name. Skip proven misses
            // without spending the response budget on errors; retain diagnostics
            // for names that might match or still need a path/gitignore match.
            if kind == WalkEntryKind::File
                && !name_is_lossless
                && !options.apply_gitignore
                && !options.filters.include.is_empty()
                && options.filters.include_paths.is_empty()
                && path.to_abs_path().is_ok_and(|native| {
                    native.as_path().file_name().is_some_and(|name| {
                        options.filters.include.iter().all(|pattern| {
                            let suffix = pattern.rsplit(['*', '?']).next().unwrap_or_default();
                            !suffix.is_empty()
                                && suffix.is_ascii()
                                && !name.as_encoded_bytes().ends_with(suffix.as_bytes())
                        })
                    })
                })
            {
                record_walk_skip(&mut outcome, WalkSkip::PatternFilter);
                continue;
            }
            if (!name_is_lossless && (needs_text_match || options.apply_gitignore))
                || (needs_path_match && relative_path.is_none())
            {
                let message = format!("cannot apply text filters to native entry {path}");
                if !push_walk_error(&mut outcome, &mut response_budget, path, message) {
                    return Ok(finish_stopped_walk(
                        outcome,
                        &mut response_budget,
                        root,
                        queue,
                        directory.clone(),
                        true,
                        RESPONSE_BYTES_STOP,
                    ));
                }
                continue;
            }
            if ignore_rules
                .as_ref()
                .is_some_and(|rules| rules.is_ignored(&path, kind == WalkEntryKind::Directory))
            {
                outcome.gitignored_entries += 1;
                record_walk_skip(&mut outcome, WalkSkip::Gitignored);
                continue;
            }
            if needs_text_match {
                name_chars.clear();
                name_chars.extend(file_name.chars());
                path_chars.clear();
                if needs_path_match && let Some(relative_path) = &relative_path {
                    path_chars.extend(relative_path.chars());
                }
                let path_segments = if needs_path_match {
                    path_chars.split(|c| *c == '/').collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                if (kind == WalkEntryKind::File
                    && !filters.includes_file(&name_chars, &path_segments))
                    || (kind == WalkEntryKind::Directory
                        && filters.excludes_directory(&name_chars, &path_segments))
                {
                    record_walk_skip(&mut outcome, WalkSkip::PatternFilter);
                    continue;
                }
            }
            // Directories that include patterns do not return are still
            // traversed below.
            if kind == WalkEntryKind::File || !matching_files_only {
                // Misses never reach this budget. Stop at the first match it
                // cannot hold, leaving this directory partially examined.
                if matching_files_only && returned_entries == options.max_entries {
                    return Ok(finish_stopped_walk(
                        outcome,
                        &mut response_budget,
                        root,
                        queue,
                        directory.clone(),
                        true,
                        (WalkStopReason::EntryLimit, options.max_entries),
                    ));
                }
                if let Some(summary) = &mut outcome.summary
                    && kind == WalkEntryKind::File
                {
                    summary.files += 1;
                    if let Some(details) = &metadata.details {
                        summary.file_bytes = summary
                            .file_bytes
                            .checked_add(details.size)
                            .ok_or_else(|| {
                                io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "aggregate file byte total exceeds u64",
                                )
                            })?;
                    } else if !push_walk_diagnostic(
                        &mut outcome,
                        &mut response_budget,
                        path.clone(),
                        "file size unavailable from enumeration; byte total is partial".into(),
                    ) {
                        return Ok(finish_stopped_walk(
                            outcome,
                            &mut response_budget,
                            root,
                            queue,
                            directory.clone(),
                            true,
                            RESPONSE_BYTES_STOP,
                        ));
                    }
                }
                returned_entries += 1;
                let details = if options.include_metadata {
                    metadata.details
                } else {
                    None
                };
                let metadata_error = (options.include_metadata
                    && !options.summary_only
                    && details.is_none())
                .then(|| {
                    "entry metadata unavailable from enumeration; no additional probe performed"
                        .to_string()
                });
                if !options.summary_only {
                    let entry = WalkEntry {
                        path: path.clone(),
                        kind,
                        metadata: details,
                        metadata_error,
                    };
                    if !response_budget.try_push(&entry) {
                        return Ok(finish_stopped_walk(
                            outcome,
                            &mut response_budget,
                            root,
                            queue,
                            directory.clone(),
                            true,
                            RESPONSE_BYTES_STOP,
                        ));
                    }
                    outcome.entries.push(entry);
                }
            }

            if kind == WalkEntryKind::Directory {
                if let Some(summary) = &mut outcome.summary {
                    summary.directories += 1;
                }
                if options.prune_hidden_directories && file_name.starts_with('.') {
                    record_walk_skip(&mut outcome, WalkSkip::HiddenDirectorySubtree);
                    continue;
                }
                let directory_identity = if options.follow_directory_symlinks {
                    match file_system.canonicalize(&path, sandbox).await {
                        Ok(path) => path,
                        Err(error) => {
                            if !push_walk_error(
                                &mut outcome,
                                &mut response_budget,
                                path,
                                error.to_string(),
                            ) {
                                return Ok(finish_stopped_walk(
                                    outcome,
                                    &mut response_budget,
                                    root,
                                    queue,
                                    directory.clone(),
                                    true,
                                    RESPONSE_BYTES_STOP,
                                ));
                            }
                            continue;
                        }
                    }
                } else {
                    path.clone()
                };
                let child_ancestry = if let Some(ancestry) = &ancestry {
                    if ancestry.contains(&directory_identity) {
                        record_walk_skip(&mut outcome, WalkSkip::DuplicateDirectorySubtree);
                        continue;
                    }
                    Some(Arc::new(WalkAncestry {
                        identity: directory_identity,
                        parent: Some(Arc::clone(ancestry)),
                    }))
                } else {
                    if !visited_directories.insert(directory_identity) {
                        record_walk_skip(&mut outcome, WalkSkip::DuplicateDirectorySubtree);
                        continue;
                    }
                    None
                };
                if depth == options.max_depth || directory_count == options.max_directories {
                    let (reason, limit) = if depth == options.max_depth {
                        (WalkStopReason::DepthLimit, options.max_depth)
                    } else {
                        (WalkStopReason::DirectoryLimit, options.max_directories)
                    };
                    record_walk_stop(&mut outcome, &mut response_budget, root, path, false, reason, limit);
                } else {
                    directory_count += 1;
                    queue.push_back((path, depth + 1, relative_path, child_ancestry));
                }
            }
        }
    }

    Ok(outcome)
}

struct WalkAncestry {
    identity: PathUri,
    parent: Option<Arc<WalkAncestry>>,
}

impl WalkAncestry {
    fn contains(&self, identity: &PathUri) -> bool {
        let mut ancestor = Some(self);
        while let Some(node) = ancestor {
            if &node.identity == identity {
                return true;
            }
            ancestor = node.parent.as_deref();
        }
        false
    }
}

type WalkQueue = VecDeque<(PathUri, usize, Option<String>, Option<Arc<WalkAncestry>>)>;

const RESPONSE_BYTES_STOP: (WalkStopReason, usize) =
    (WalkStopReason::ResponseBytes, MAX_WALK_RESPONSE_BYTES);

fn finish_stopped_walk(
    mut outcome: WalkOutcome,
    budget: &mut WalkResponseBudget,
    root: &PathUri,
    queue: WalkQueue,
    directory: PathUri,
    partially_examined: bool,
    (reason, limit): (WalkStopReason, usize),
) -> WalkOutcome {
    record_walk_stop(&mut outcome, budget, root, directory, partially_examined, reason, limit);
    for (path, _, _, _) in queue {
        record_walk_stop(&mut outcome, budget, root, path, false, reason, limit);
    }
    outcome
}
