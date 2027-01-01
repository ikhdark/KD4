//! The questions a caller can ask a graph. Each answer names what it left out.

use crate::index::Coverage;
use crate::index::Snapshot;

pub mod after_patch;
pub mod dependencies;
pub mod flow_across;
pub mod impact;
pub mod outline;
pub mod paths;
pub mod runs;
pub mod stale_uses;
pub mod unused;
pub mod usages;

mod changed_symbols;
mod reach;
mod select;
mod sites;

pub use reach::ReachLimits;
pub use changed_symbols::ChangedFiles;
pub use changed_symbols::FileVersions;
pub use select::SelectError;
pub use select::in_path;

/// What the index behind an answer covers. An absence counts only inside this.
#[derive(serde::Serialize)]
pub struct Scope {
    pub files: usize,
    /// No file was skipped, cut off or only partly understood.
    pub complete: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub vendored_folders_left_out: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub partly_parsed: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

const LISTED_PROBLEMS: usize = 8;

impl Scope {
    pub fn of(snapshot: &Snapshot) -> Self {
        let Coverage { partly_parsed, skipped, vendored, walk_errors, truncated } = &snapshot.coverage;
        let mut problems: Vec<String> = skipped
            .iter()
            .take(LISTED_PROBLEMS)
            .map(|(path, reason)| format!("{path}: {}", reason.label()))
            .collect();
        if skipped.len() > LISTED_PROBLEMS {
            problems.push(format!("{} more", skipped.len() - LISTED_PROBLEMS));
        }
        if *walk_errors > 0 {
            problems.push(format!("{walk_errors} unreadable folder entries"));
        }
        let mut partly: Vec<String> = partly_parsed.iter().take(LISTED_PROBLEMS).cloned().collect();
        if partly_parsed.len() > LISTED_PROBLEMS {
            partly.push(format!("{} more", partly_parsed.len() - LISTED_PROBLEMS));
        }
        Self {
            files: snapshot.graph.files.len(),
            complete: problems.is_empty() && partly.is_empty() && !truncated,
            vendored_folders_left_out: vendored.clone(),
            partly_parsed: partly,
            skipped: problems,
            truncated: *truncated,
        }
    }
}

/// Keep at most `limit` rows and say how many more there were.
fn cap<T>(rows: &mut Vec<T>, limit: usize) -> usize {
    let omitted = rows.len().saturating_sub(limit);
    rows.truncate(limit);
    omitted
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(count: &usize) -> bool {
    *count == 0
}
