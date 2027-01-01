//! How to read more of a comparison than one result can carry.

use codex_git_utils::DiffInspection;
use codex_git_utils::MAX_INSPECTION_ENTRIES;
use codex_git_utils::MAX_PATCH_BYTES;
use codex_git_utils::PatchEncoding;

const DIFF_FILE_RECORDS_CAPPED: &str = "The full file inventory exceeds the native record cap.";
const DIFF_PATCH_TEXT_CAPPED: &str = "The full patch exceeds the native delivery cap.";
const DIFF_CAPTURE_RECOVERY: &str = concat!(
    "For results above those caps, stream the same comparison in an authorized read-only Git workflow using the reported git_args, captured revisions and the same hardened read settings, including a private index for working-tree diffs. ",
    "Preserve the original selection and full rename candidate set, applying any post-rename path projection afterward. ",
    "Mutable endpoints require a fresh observation, not completion of the earlier capture.",
);

/// Nothing for a limit that the caller chose below the cap: the totals say what it left out.
pub(super) fn guidance(diff: &DiffInspection) -> Option<String> {
    let text_per_byte = if diff.patch_encoding == PatchEncoding::Hex { 2 } else { 1 };
    let patch_capped = diff.patch_truncated == Some(true)
        && diff.total_patch_bytes.is_some_and(|bytes| bytes.saturating_mul(text_per_byte) > MAX_PATCH_BYTES);
    let capped = [
        (diff.files_truncated && diff.total_files > MAX_INSPECTION_ENTRIES).then_some(DIFF_FILE_RECORDS_CAPPED),
        patch_capped.then_some(DIFF_PATCH_TEXT_CAPPED),
    ];
    let capped = capped.into_iter().flatten().collect::<Vec<_>>();
    (!capped.is_empty()).then(|| [capped.as_slice(), &[DIFF_CAPTURE_RECOVERY]].concat().join(" "))
}