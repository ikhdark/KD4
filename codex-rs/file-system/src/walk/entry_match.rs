//! Owns whether the walk's filters and ignore rules let an entry through.

use codex_utils_path_uri::PathUri;

use crate::WalkEntryKind;
use crate::walk::filters::PreparedWalkFilters;
use crate::walk::filters::components;
use crate::walk::gitignore::WalkIgnoreRules;
use crate::walk::options::WalkOptions;

pub(super) enum EntryVerdict {
    Included,
    Excluded,
    Gitignored,
    /// A filter needs text that the native name cannot provide.
    Unmatchable,
}

pub(super) struct EntryMatcher<'o> {
    options: &'o WalkOptions,
    filters: PreparedWalkFilters,
    /// The root, if a pattern asks for paths below it.
    root: Option<std::path::PathBuf>,
    name_chars: Vec<char>,
}

impl<'o> EntryMatcher<'o> {
    pub(super) fn new(options: &'o WalkOptions, root: &PathUri) -> Self {
        let filters = PreparedWalkFilters::new(&options.filters);
        let root = if filters.match_paths() { root.to_abs_path().ok().map(Into::into) } else { None };
        Self {
            options,
            filters,
            root,
            name_chars: Vec::new(),
        }
    }

    pub(super) fn judge(
        &mut self,
        path: &PathUri,
        kind: WalkEntryKind,
        (file_name, name_is_lossless): (&str, bool),
        ignore_rules: Option<&WalkIgnoreRules>,
    ) -> EntryVerdict {
        let Self { options, filters, root, name_chars } = self;
        // File filters cannot prune directories needed for coverage. Only
        // reject a non-Unicode label when this entry actually needs a text
        // match; never apply a Unicode pattern to its replacement label.
        let needs_text_match = match kind {
            WalkEntryKind::File => !options.filters.include.is_empty(),
            WalkEntryKind::Directory => !options.filters.exclude_directories.is_empty() || root.is_some(),
        };
        // A literal ASCII suffix in a basename include is a necessary
        // condition even for an opaque native name. Skip proven misses
        // without spending the response budget on errors; retain diagnostics
        // for names that might match or still need a gitignore match.
        if kind == WalkEntryKind::File
            && !name_is_lossless
            && !options.apply_gitignore
            && !options.filters.include.is_empty()
            && root.is_none()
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
            return EntryVerdict::Excluded;
        }
        if !name_is_lossless && (needs_text_match || options.apply_gitignore) {
            return EntryVerdict::Unmatchable;
        }
        if ignore_rules
            .is_some_and(|rules| rules.is_ignored(path, kind == WalkEntryKind::Directory))
        {
            return EntryVerdict::Gitignored;
        }
        if needs_text_match {
            name_chars.clear();
            name_chars.extend(file_name.chars());
            let below = root.as_ref().and_then(|root| {
                let native = path.to_abs_path().ok()?;
                Some(components(&native.as_path().strip_prefix(root).ok()?.to_string_lossy()))
            }).unwrap_or_default();
            let included = match kind {
                WalkEntryKind::File => filters.includes_file(name_chars, &below),
                WalkEntryKind::Directory => !filters.excludes_directory(name_chars, &below),
            };
            if !included {
                return EntryVerdict::Excluded;
            }
        }
        EntryVerdict::Included
    }
}
