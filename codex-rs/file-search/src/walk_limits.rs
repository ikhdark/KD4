//! Traversal ceilings and the bounded diagnostics reported by both walker and matcher.

use std::fmt;
use std::path::Path;

use serde::Serialize;

const FILE_SEARCH_MAX_WALK_DEPTH: usize = 64;
const FILE_SEARCH_MAX_WALK_DIRECTORIES: usize = 10_000;
const FILE_SEARCH_MAX_WALK_ENTRIES: usize = 50_000;
// Leave room for filtered entries without reducing the existing admission limit.
const FILE_SEARCH_MAX_RAW_WALK_ENTRIES: usize = 2 * FILE_SEARCH_MAX_WALK_ENTRIES;
const DIAGNOSTIC_TEXT_LIMIT: usize = 512;

#[derive(Clone, Copy)]
pub(super) struct FileSearchWalkLimits {
    pub(super) max_depth: usize,
    pub(super) max_directories: usize,
    pub(super) max_entries: usize,
    pub(super) max_raw_entries: usize,
}

pub(super) const FILE_SEARCH_WALK_LIMITS: FileSearchWalkLimits = FileSearchWalkLimits {
    max_depth: FILE_SEARCH_MAX_WALK_DEPTH,
    max_directories: FILE_SEARCH_MAX_WALK_DIRECTORIES,
    max_entries: FILE_SEARCH_MAX_WALK_ENTRIES,
    max_raw_entries: FILE_SEARCH_MAX_RAW_WALK_ENTRIES,
};

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileSearchIncompletenessReason {
    WalkLimit,
    TraversalError,
    IgnoreFileError,
    UnsupportedPath,
    Cancelled,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileSearchWalkLimit {
    Depth,
    Directories,
    Entries,
    RawEntries,
}

/// A count and one bounded representative diagnostic per reason or specific walk limit.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FileSearchIncompletenessDetail {
    pub reason: FileSearchIncompletenessReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub walk_limit: Option<FileSearchWalkLimit>,
    pub occurrences: usize,
    /// A display path, which may be lossy or truncated and is not intended for reopening.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub message: String,
}

#[derive(Clone, Default)]
pub(super) struct WalkDiagnostics {
    pub(super) reasons: Vec<FileSearchIncompletenessReason>,
    pub(super) details: Vec<FileSearchIncompletenessDetail>,
}

impl WalkDiagnostics {
    pub(super) fn record(
        &mut self,
        reason: FileSearchIncompletenessReason,
        walk_limit: Option<FileSearchWalkLimit>,
        path: Option<&Path>,
        message: impl fmt::Display,
    ) {
        if let Some(detail) = self
            .details
            .iter_mut()
            .find(|detail| detail.reason == reason && detail.walk_limit == walk_limit)
        {
            detail.occurrences = detail.occurrences.saturating_add(1);
            return;
        }
        if !self.reasons.contains(&reason) {
            self.reasons.push(reason);
        }
        self.details.push(FileSearchIncompletenessDetail {
            reason,
            walk_limit,
            occurrences: 1,
            path: path.map(|path| bounded_diagnostic_text(path.display())),
            message: bounded_diagnostic_text(message),
        });
    }

    pub(super) fn record_limit(&mut self, kind: FileSearchWalkLimit, limit: usize, path: &Path) {
        let resource = match kind {
            FileSearchWalkLimit::Depth => "walk depth",
            FileSearchWalkLimit::Directories => "traversed directories",
            FileSearchWalkLimit::Entries => "admission-budget entries (including traversal errors)",
            FileSearchWalkLimit::RawEntries => "raw walk entries (including skipped entries)",
        };
        self.record(
            FileSearchIncompletenessReason::WalkLimit,
            Some(kind),
            Some(path),
            format_args!("{resource} exceeded the configured limit of {limit}"),
        );
    }

    pub(super) fn record_cancelled(&mut self) {
        if self.reasons.contains(&FileSearchIncompletenessReason::Cancelled) {
            return;
        }
        self.record(
            FileSearchIncompletenessReason::Cancelled,
            None,
            None,
            "search cancelled before completion",
        );
    }
}

fn bounded_diagnostic_text(value: impl fmt::Display) -> String {
    struct BoundedText(String);
    impl fmt::Write for BoundedText {
        fn write_str(&mut self, chunk: &str) -> fmt::Result {
            let remaining = DIAGNOSTIC_TEXT_LIMIT.saturating_sub(self.0.len());
            if chunk.len() <= remaining {
                self.0.push_str(chunk);
                return Ok(());
            }
            let mut boundary = remaining;
            while !chunk.is_char_boundary(boundary) {
                boundary -= 1;
            }
            self.0.push_str(&chunk[..boundary]);
            Err(fmt::Error)
        }
    }

    let mut output = BoundedText(String::new());
    let _ = fmt::write(&mut output, format_args!("{value}"));
    output.0
}
