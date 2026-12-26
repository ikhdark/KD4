//! Owns the size limits of a Git observation with the advice for reaching them.

use codex_git_utils::{MAX_INSPECTION_ENTRIES, MAX_PATCH_BYTES, PatchEncoding};
use serde_json::json;

const DIFF_FILE_RECORDS_CAPPED: &str =
    "The full file inventory exceeds the native record cap. For file records only, stream the same comparison in an authorized read-only Git workflow using the reported git_args and the same hardened read settings, including a private index for unstaged diffs. Preserve the full rename candidate set and apply any post-rename path projection afterward. Mutable endpoints require a fresh observation, not completion of the earlier capture.";
const DIFF_PATCH_TEXT_CAPPED: &str =
    "The full patch exceeds the native delivery cap. Stream it in an authorized read-only Git workflow using the reported git_args, captured revisions and the same hardened read settings, including a private index for unstaged diffs. Preserve the original selection and full rename candidate set, applying any post-rename path projection afterward. Mutable endpoints require a fresh observation, not completion of the earlier capture.";
const LITERAL_HISTORY_CAPPED: &str =
    "Literal history caps at 100 native records. For all matches, use an authorized read-only Git log at the returned head on the same literal paths, with equivalent hardened patch settings, escaped -G selection, and no merges, renames or rename following. Count matching added and deleted lines, not Git log records.";
const COMMIT_RECORDS_CAPPED: &str =
    "The full commit list exceeds the native record cap. For all available commit records, stream an authorized read-only Git log of the captured base..head IDs with --topo-order and the same first-parent selection, without filtering by paths. Preserve the original shallow-history boundary and read raw boundary parents if reporting parent IDs.";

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

/// Route truncated native captures to a larger bound only when it can fit
/// the required count; an unknown count can try the supported ceiling.
pub(in crate::tools::handlers) fn native_limit_retry(
    argument: &str,
    requested: usize,
    ceiling: usize,
    required: Option<u64>,
) -> Option<String> {
    let limit = required.unwrap_or(ceiling as u64);
    (limit > requested as u64 && limit <= ceiling as u64).then(|| {
        format!("For a fresh native observation of the same selection and view, set {argument} to {limit}.")
    })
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
        let retry = native_limit_retry(
            "max_files", max_files, MAX_INSPECTION_ENTRIES, endpoint["total_files"].as_u64(),
        );
        guidance.push(retry.unwrap_or_else(|| DIFF_FILE_RECORDS_CAPPED.into()));
    }
    if max_patch_bytes > 0 && endpoint["patch_truncated"] == true {
        let required = endpoint["total_patch_bytes"].as_u64().map(|raw_bytes| {
            // A hex result or truncation below an otherwise sufficient UTF-8
            // bound proves non-UTF-8 bytes. A UTF-8 prefix can otherwise hide
            // mixed encoding, so use the ceiling rather than promise a fit.
            if endpoint["patch_encoding"] == json!(PatchEncoding::Hex)
                || raw_bytes <= max_patch_bytes as u64
            {
                raw_bytes.saturating_mul(2)
            } else {
                raw_bytes.max(MAX_PATCH_BYTES as u64)
            }
        });
        let retry = native_limit_retry("max_patch_bytes", max_patch_bytes, MAX_PATCH_BYTES, required);
        guidance.push(retry.unwrap_or_else(|| DIFF_PATCH_TEXT_CAPPED.into()));
    }
    if value["commits_truncated"] == true {
        let (ceiling, capped) = if literal_history {
            (100, LITERAL_HISTORY_CAPPED)
        } else {
            (MAX_INSPECTION_ENTRIES, COMMIT_RECORDS_CAPPED)
        };
        let retry = native_limit_retry("max_commits", max_commits, ceiling, value["total_commits"].as_u64());
        guidance.push(retry.unwrap_or_else(|| capped.into()));
    }
    if !guidance.is_empty() {
        value["capture_limit_guidance"] = json!(guidance);
    }
}
