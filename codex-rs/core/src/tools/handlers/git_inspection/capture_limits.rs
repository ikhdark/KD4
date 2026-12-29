//! Recovery options for truncated file inventories and patch prefixes.

use codex_git_utils::DiffInspection;
use codex_git_utils::MAX_INSPECTION_ENTRIES;
use codex_git_utils::MAX_PATCH_BYTES;
use codex_git_utils::PatchEncoding;

const DIFF_FILE_RECORDS_CAPPED: &str = "The full file inventory exceeds the native record cap.";
const DIFF_PATCH_TEXT_CAPPED: &str = "The full patch exceeds the native delivery cap.";
const DIFF_CAPTURE_RECOVERY: &str = concat!(
    "For results above those caps, stream the same comparison in an authorized read-only Git workflow using the reported git_args, captured revisions and the same hardened read settings, including a private index for unstaged diffs. ",
    "Preserve the original selection and full rename candidate set, applying any post-rename path projection afterward. ",
    "Mutable endpoints require a fresh observation, not completion of the earlier capture.",
);

pub(super) fn guidance(diff: &DiffInspection, patch_limit: usize) -> Vec<String> {
    let mut guidance = Vec::new();
    let mut capped = Vec::new();
    let mut advise = |argument: &str, required: usize, ceiling: usize, limit: &'static str| {
        if required <= ceiling {
            guidance.push(format!(
                "For a fresh native observation of the same selection, set {argument} to {required}."
            ));
        } else {
            capped.push(limit);
        }
    };
    if diff.files_truncated {
        advise("max_files", diff.total_files, MAX_INSPECTION_ENTRIES, DIFF_FILE_RECORDS_CAPPED);
    }
    if patch_limit > 0 && diff.patch_truncated == Some(true)
        && let Some(raw_bytes) = diff.total_patch_bytes
    {
        // A readable prefix can still hide non-UTF-8 bytes beyond the bound.
        let required = if diff.patch_encoding == PatchEncoding::Hex || raw_bytes <= patch_limit {
            raw_bytes.saturating_mul(2)
        } else {
            raw_bytes.max(MAX_PATCH_BYTES)
        };
        advise("max_patch_bytes", required, MAX_PATCH_BYTES, DIFF_PATCH_TEXT_CAPPED);
    }
    if !capped.is_empty() {
        capped.push(DIFF_CAPTURE_RECOVERY);
        guidance.push(capped.join(" "));
    }
    guidance
}
