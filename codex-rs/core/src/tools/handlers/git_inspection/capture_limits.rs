//! Owns the size limits of a Git observation with the advice for reaching them.

use serde_json::json;

fn file_records_capped(retry: impl std::fmt::Display) -> String {
    format!("File records cap at 1000.{retry} If the native limit is insufficient, partition a fresh observation by nonoverlapping literal paths; for unknown paths beyond a wide prefix, stream the Git raw file inventory in an authorized read-only Git workflow.")
}

fn patch_text_capped(retry: impl std::fmt::Display) -> String {
    format!("Patch text caps at 131072 bytes (65536 raw bytes for hex).{retry} If the native limit is insufficient, use narrower literal paths where possible. For a single oversized file, stream the patch in an authorized read-only Git workflow using the reported git_args/captured revisions and equivalent safety setup; mutable endpoints may change, and post-rename filtered results also need path projection.")
}

fn literal_history_capped(retry: impl std::fmt::Display) -> String {
    format!("Literal history caps at 100 commits.{retry} If the native limit is insufficient, use an authorized read-only Git log at the returned head on the same literal paths, counting matching added/deleted lines without merging or following renames; Git's count alone does not limit matching commits.")
}

fn commit_records_capped(retry: impl std::fmt::Display) -> String {
    format!("Commit records cap at 1000.{retry} If the native limit is insufficient, stream a read-only Git log of the captured base..head commit IDs with --topo-order and the same first-parent selection, without filtering by paths.")
}

/// Omitted (max_patch_bytes, max_files) keep a complete direct response within
/// the default ~10k-token (~40 KB JSON) delivery budget; Code Mode may ask more.
pub(super) fn default_limits(range: bool) -> (usize, usize) {
    if range {
        (8 * 1024, 30)
    } else {
        (16 * 1024, 50)
    }
}

pub(super) const DEFAULT_MAX_COMMITS: usize = 50;

/// Suggest a larger capture only when the effective native limit permits one.
pub(in crate::tools::handlers) fn native_limit_retry(argument: &str, requested: usize, ceiling: usize) -> String {
    if requested < ceiling {
        format!(" Increase {argument} above {requested} (up to {ceiling}) on a fresh native observation first.")
    } else {
        String::new()
    }
}

pub(super) fn add_capture_limit_guidance(
    value: &mut serde_json::Value,
    range: bool,
    literal_history: bool,
    max_patch_bytes: usize,
    max_files: usize,
    max_commits: usize,
) {
    let endpoint = if range { &value["endpoint_diff"] } else { &*value };
    let mut guidance = Vec::new();
    if endpoint["files_truncated"] == true {
        let retry = native_limit_retry("max_files", max_files, 1000);
        guidance.push(file_records_capped(&retry));
    }
    if max_patch_bytes > 0 && endpoint["patch_truncated"] == true {
        let retry = native_limit_retry("max_patch_bytes", max_patch_bytes, 131_072);
        guidance.push(patch_text_capped(&retry));
    }
    if value["commits_truncated"] == true {
        let ceiling = if literal_history { 100 } else { 1000 };
        let retry = native_limit_retry("max_commits", max_commits, ceiling);
        guidance.push(if literal_history {
            literal_history_capped(&retry)
        } else {
            commit_records_capped(&retry)
        });
    }
    if !guidance.is_empty() {
        value["capture_limit_guidance"] = json!(guidance);
    }
}
