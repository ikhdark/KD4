//! Bounded directory traversal through the filesystem's primitives.

pub(crate) mod entry;
mod entry_delivery;
mod entry_match;
mod entry_probe;
pub(super) mod filters;
pub(super) mod gitignore;
pub(crate) mod options;
pub(super) mod response;

use crate::ExecutorFileSystem;
use crate::FileSystemResult;
use crate::MAX_WALK_RESPONSE_BYTES;
use crate::WalkEntryKind;
use crate::walk::options::WalkOptions;
use crate::WalkOutcome;
use entry_delivery::EntryDelivery;
use entry_match::EntryMatcher;
use entry_match::EntryVerdict;
use entry_probe::ProbedEntry;
use entry_probe::probe_entry;
use response::WalkResponseBudget;
use response::WalkSkip;
use response::WalkStopReason;
use response::push_walk_diagnostic;
use response::push_walk_error;
use response::record_walk_skip;
use response::record_walk_stop;
use codex_utils_path_uri::PathUri;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::io;
use std::ops::ControlFlow;

const MAX_WALK_DEPTH: usize = 64;
const MAX_WALK_DIRECTORIES: usize = 10_000;
const MAX_WALK_ENTRIES: usize = 50_000;

pub(super) async fn walk_via_directory_reads<F: ExecutorFileSystem + ?Sized>(
    file_system: &F,
    root: &PathUri,
    options: WalkOptions,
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

    let mut outcome = WalkOutcome::default();
    let mut gitignore = None;
    let mut queue = VecDeque::from([(root.clone(), 0usize)]);
    // The first guarded enumeration validates the root without a
    // target-following metadata query (including a root link's target).
    let mut visited_directories = HashSet::from([root.clone()]);
    let mut directory_count = 1usize;
    let mut entry_count = 0usize;
    let mut response_budget = WalkResponseBudget::new(&outcome, root)?;
    // Include patterns ask for matching files only: directories are traversed
    // for coverage but not returned, and max_entries bounds returned matches
    // rather than misses. The hard maximum still bounds raw examination, so a
    // sparse match set cannot make the walk unbounded on a huge tree.
    let matching_files_only = !options.filters.include.is_empty();
    let (examination_limit, examination_reason) = if matching_files_only {
        (MAX_WALK_ENTRIES, WalkStopReason::ExaminationLimit)
    } else {
        (options.max_entries, WalkStopReason::EntryLimit)
    };
    let mut matcher = EntryMatcher::new(&options, root);
    let mut delivery = EntryDelivery::new(&options, matching_files_only);

    while let Some((directory, depth)) = queue.pop_front() {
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
        let read = file_system
            .read_directory_bounded_no_follow_for_walk(&directory, remaining)
            .await;
        let batch = match read {
            Ok(batch) => batch,
            Err(error) if &directory == root => return Err(error),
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
            gitignore = Some(gitignore::WalkGitignore::new(file_system, root).await?);
        }
        entry_count += batch.entries_examined;
        outcome.summary.entries_examined = entry_count;
        outcome.summary.directories_read += 1;
        let ignore_rules = match &mut gitignore {
            Some(gitignore) => {
                let rules = match gitignore
                    .enter_listed_directory(file_system, &directory, &batch)
                    .await
                {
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

        for entry in entries {
            let ProbedEntry { file_name, name_is_lossless, result } = probe_entry(&directory, entry);
            let (path, metadata) = match result {
                Ok(entry) => entry,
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
            if metadata.is_symlink && metadata.is_directory {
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
            match matcher.judge(
                &path,
                kind,
                (&file_name, name_is_lossless),
                ignore_rules.as_deref(),
            ) {
                EntryVerdict::Included => {}
                EntryVerdict::Excluded => {
                    record_walk_skip(&mut outcome, WalkSkip::PatternFilter);
                    continue;
                }
                EntryVerdict::Gitignored => {
                    outcome.gitignored_entries += 1;
                    record_walk_skip(&mut outcome, WalkSkip::Gitignored);
                    continue;
                }
                EntryVerdict::Unmatchable => {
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
            }
            let had_room = !delivery.full;
            if let ControlFlow::Break(limit) =
                delivery.deliver(&mut outcome, &mut response_budget, &path, kind, metadata)?
            {
                return Ok(finish_stopped_walk(
                    outcome,
                    &mut response_budget,
                    root,
                    queue,
                    directory.clone(),
                    true,
                    limit,
                ));
            }
            if had_room && delivery.full {
                let (reason, limit) = RESPONSE_BYTES_STOP;
                record_walk_stop(&mut outcome, &mut response_budget, root, directory.clone(), true, reason, limit);
            }

            if kind == WalkEntryKind::Directory {
                outcome.summary.directories += 1;
                if options.prune_hidden_directories && file_name.starts_with('.') {
                    record_walk_skip(&mut outcome, WalkSkip::HiddenDirectorySubtree);
                    continue;
                }
                if !visited_directories.insert(path.clone()) {
                    record_walk_skip(&mut outcome, WalkSkip::DuplicateDirectorySubtree);
                    continue;
                }
                if depth == options.max_depth && options.depth_is_scope {
                    record_walk_skip(&mut outcome, WalkSkip::BelowChosenDepth);
                } else if depth == options.max_depth || directory_count == options.max_directories {
                    let (reason, limit) = if depth == options.max_depth {
                        (WalkStopReason::DepthLimit, options.max_depth)
                    } else {
                        (WalkStopReason::DirectoryLimit, options.max_directories)
                    };
                    record_walk_stop(&mut outcome, &mut response_budget, root, path, false, reason, limit);
                } else {
                    directory_count += 1;
                    queue.push_back((path, depth + 1));
                }
            }
        }
    }

    Ok(outcome)
}

type WalkQueue = VecDeque<(PathUri, usize)>;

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
    for (path, _) in queue {
        record_walk_stop(&mut outcome, budget, root, path, false, reason, limit);
    }
    outcome
}
