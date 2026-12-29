//! Bounded walk results, diagnostic accounting and truncation markers.

use crate::walk::entry::WalkFileMetadata;
use codex_utils_path_uri::PathUri;
use std::collections::BTreeMap;
use std::io;

/// Limit for compact walk outcome JSON.
pub const MAX_WALK_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_WALK_FRONTIER: usize = 64;

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// Type of a filesystem entry returned by a walk.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum WalkEntryKind {
    Directory,
    File,
}

/// One entry returned by a walk.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalkEntry {
    pub path: PathUri,
    pub kind: WalkEntryKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Box<WalkFileMetadata>>,
}

/// A descendant that could not be inspected during a walk.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalkError {
    pub path: PathUri,
    pub message: String,
}

/// A scope to re-examine, not a resumable offset into a mutable directory.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalkStop {
    pub path: PathUri,
    pub reason: WalkStopReason,
    pub effective_limit: usize,
    pub partially_examined: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WalkStopReason {
    ExaminationLimit,
    EntryLimit,
    ResponseBytes,
    GitignoreUnavailable,
    DepthLimit,
    DirectoryLimit,
    FrontierLimit,
}

impl WalkStopReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExaminationLimit => "examination_limit",
            Self::EntryLimit => "entry_limit",
            Self::ResponseBytes => "response_bytes",
            Self::GitignoreUnavailable => "gitignore_unavailable",
            Self::DepthLimit => "depth_limit",
            Self::DirectoryLimit => "directory_limit",
            Self::FrontierLimit => "frontier_limit",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WalkSkip {
    DirectorySymlink,
    NonFileOrDirectory,
    PatternFilter,
    Gitignored,
    HiddenDirectorySubtree,
    DuplicateDirectorySubtree,
    InaccessibleOrInvalid,
}

impl WalkSkip {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::DirectorySymlink => "directory_symlink",
            Self::NonFileOrDirectory => "non_file_or_directory",
            Self::PatternFilter => "pattern_filter",
            Self::Gitignored => "gitignored",
            Self::HiddenDirectorySubtree => "hidden_directory_subtree",
            Self::DuplicateDirectorySubtree => "duplicate_directory_subtree",
            Self::InaccessibleOrInvalid => "inaccessible_or_invalid",
        }
    }
}

/// Totals for eligible descendants observed during the same bounded scan.
/// The root is excluded. Bytes are logical file sizes counted per path,
/// not unique objects or allocated storage. Errors/cutoffs make totals partial.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalkSummary {
    pub files: usize,
    pub directories: usize,
    pub file_bytes: u64,
    pub entries_examined: usize,
    pub directories_read: usize,
    /// Observed exclusions only, not unknown descendants of skipped directories.
    /// Inaccessible/invalid entries retain their paths in WalkOutcome::errors.
    pub skipped: BTreeMap<String, usize>,
}

/// Entries and recoverable errors collected by a bounded walk.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalkOutcome {
    /// Observed entries omitted by gitignore rules; an ignored directory counts
    /// once and its contents are not examined.
    #[serde(skip_serializing_if = "is_zero")]
    pub gitignored_entries: usize,
    /// Present for a summary-only walk, including on empty trees.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<WalkSummary>,
    pub entries: Vec<WalkEntry>,
    pub errors: Vec<WalkError>,
    /// Whether a traversal budget prevented inspecting all eligible descendants.
    pub truncated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unexplored: Vec<WalkStop>,
    /// Omitted cutoff records (not unvisited descendants).
    #[serde(skip_serializing_if = "is_zero")]
    pub unexplored_omitted: usize,
}

pub(super) fn record_walk_skip(outcome: &mut WalkOutcome, reason: WalkSkip) {
    if let Some(summary) = &mut outcome.summary {
        *summary.skipped.entry(reason.as_str().into()).or_default() += 1;
    }
}

pub(crate) fn record_walk_stop(
    outcome: &mut WalkOutcome,
    budget: &mut WalkResponseBudget,
    root: &PathUri,
    path: PathUri,
    partially_examined: bool,
    reason: WalkStopReason,
    effective_limit: usize,
) {
    outcome.truncated = true;
    if budget.frontier_collapsed {
        outcome.unexplored_omitted = outcome.unexplored_omitted.saturating_add(1);
        return;
    }
    let stop = WalkStop {
        path,
        reason,
        effective_limit,
        partially_examined,
    };
    // Keep a slot and its bytes reserved for a conservative root marker.
    if outcome.unexplored.len() < MAX_WALK_FRONTIER - 1 && budget.try_push(&stop) {
        outcome.unexplored.push(stop);
    } else {
        outcome.unexplored.push(frontier_fallback(root));
        outcome.unexplored_omitted = 1;
        budget.frontier_collapsed = true;
    }
}

fn frontier_fallback(root: &PathUri) -> WalkStop {
    WalkStop {
        path: root.clone(),
        reason: WalkStopReason::FrontierLimit,
        effective_limit: MAX_WALK_FRONTIER,
        partially_examined: true,
    }
}

/// An entry or subtree that was skipped because it could not be inspected.
pub(crate) fn push_walk_error(
    outcome: &mut WalkOutcome,
    budget: &mut WalkResponseBudget,
    path: PathUri,
    message: String,
) -> bool {
    record_walk_skip(outcome, WalkSkip::InaccessibleOrInvalid);
    push_walk_diagnostic(outcome, budget, path, message)
}

/// A per-path error that skips no entry.
pub(crate) fn push_walk_diagnostic(
    outcome: &mut WalkOutcome,
    budget: &mut WalkResponseBudget,
    path: PathUri,
    message: String,
) -> bool {
    let error = WalkError { path, message };
    if !budget.try_push(&error) {
        return false;
    }
    outcome.errors.push(error);
    true
}

pub(crate) struct WalkResponseBudget {
    bytes: usize,
    frontier_collapsed: bool,
}

impl WalkResponseBudget {
    pub(crate) fn new(outcome: &WalkOutcome, root: &PathUri) -> io::Result<Self> {
        // The fixed reserve covers the
        // frontier key/brackets, gitignore count, and growth of the summary's
        // counters and seven fixed skip keys. The root stop is reserved separately.
        const MAX_DYNAMIC_FIELDS_BYTES: usize = 1024;
        let bytes = compact_json_bytes(outcome)?
            .saturating_add(compact_json_bytes(&frontier_fallback(root))?)
            .saturating_add(1)
            .saturating_add(MAX_DYNAMIC_FIELDS_BYTES);
        if bytes > MAX_WALK_RESPONSE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "walk response envelope exceeds the response byte budget",
            ));
        }
        Ok(Self {
            bytes,
            frontier_collapsed: false,
        })
    }

    pub(crate) fn try_push(&mut self, item: &impl serde::Serialize) -> bool {
        let Ok(item_bytes) = compact_json_bytes(item) else {
            return false;
        };
        // Reserve a separator even for the first item in each list.
        let bytes = self.bytes.saturating_add(item_bytes).saturating_add(1);
        if bytes > MAX_WALK_RESPONSE_BYTES {
            return false;
        }
        self.bytes = bytes;
        true
    }
}

fn compact_json_bytes(value: &impl serde::Serialize) -> io::Result<usize> {
    #[derive(Default)]
    struct Counter(usize);
    impl io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter::default();
    serde_json::to_writer(&mut counter, value).map_err(io::Error::other)?;
    Ok(counter.0)
}
