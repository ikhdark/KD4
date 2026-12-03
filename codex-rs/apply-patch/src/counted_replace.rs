use std::cmp::Reverse;
use std::collections::BinaryHeap;

use crate::ApplyPatchError;
use crate::SourceHashRef;
use crate::UpdateFileChunk;
use crate::UpdateLineKind;
use crate::json_edit::bounded_json_error;
use codex_utils_path_uri::PathUri;
use sha2::Digest;
use sha2::Sha256;

pub(crate) const PREFIX: &str = "codex-replace ";
const MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
// Locating a rejected search string is diagnostic work on an already failed
// patch. Bound it so a refusal never costs more than the match it replaces.
const MAX_DETAIL_SOURCE_BYTES: usize = 8 * 1024 * 1024;
const MAX_DETAIL_NEEDLE_BYTES: usize = 256 * 1024;
const DETAIL_EXCERPT_BYTES: usize = 160;
const DETAIL_SITES: usize = 8;

fn excerpt(text: &str) -> &str {
    &text[..text.floor_char_boundary(DETAIL_EXCERPT_BYTES.min(text.len()))]
}

/// Name the rejected search string and where it stops matching, so the
/// correction is one chunk instead of a fresh read of the whole file.
/// Diagnostic only: it never selects or widens a match.
fn count_mismatch_detail(source: &str, needle: &str, observed: usize) -> String {
    let head = excerpt(needle);
    if source.len() > MAX_DETAIL_SOURCE_BYTES || needle.len() > MAX_DETAIL_NEEDLE_BYTES {
        return format!(". Search string starts {head:?}");
    }
    if observed != 0 {
        let mut line = 1usize;
        let mut cursor = 0usize;
        let mut lines = Vec::new();
        for (start, _) in source.match_indices(needle).take(DETAIL_SITES) {
            line += source[cursor..start].matches('\n').count();
            cursor = start;
            lines.push(line.to_string());
        }
        return format!(
            ". Search string starts {head:?}; occurrences begin at source lines {}{}",
            lines.join(", "),
            if observed > lines.len() { ", ..." } else { "" }
        );
    }
    // Whether a prefix occurs is monotone in its length: bisect on boundaries.
    let boundaries = needle
        .char_indices()
        .map(|(index, _)| index)
        .chain([needle.len()])
        .collect::<Vec<_>>();
    let (mut low, mut high) = (0usize, boundaries.len() - 1);
    while low < high {
        let middle = (low + high).div_ceil(2);
        if source.contains(&needle[..boundaries[middle]]) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    let matched = boundaries[low];
    let Some(start) = (matched != 0).then(|| source.find(&needle[..matched])).flatten() else {
        return format!(". Search string starts {head:?}; not even its first character occurs in the source");
    };
    let end = start + matched;
    let line = source[..end].matches('\n').count() + 1;
    let line_endings = if source.contains("\r\n") && !needle.contains("\r\n") && needle.contains('\n') {
        " The source uses CRLF line endings; the search string uses LF."
    } else {
        ""
    };
    format!(
        ". Search string starts {head:?}; its first {matched} of {} bytes match the source up to line {line}, where the patch expects {:?} but the source continues {:?}.{line_endings}",
        needle.len(),
        excerpt(&needle[matched..]),
        excerpt(&source[end..]),
    )
}

/// Derive an exact byte-preserving candidate; publication stays with the patch
/// owner, including whole-patch preflight, conditional writes and rollback.
pub(crate) fn edit(
    path: &PathUri,
    source: &str,
    chunks: &[UpdateFileChunk],
    materialize: bool,
) -> Result<Option<String>, ApplyPatchError> {
    let invalid = |message: &str| {
        ApplyPatchError::ComputeReplacements(format!(
            "Invalid codex-replace in {}: {message}",
            path.inferred_native_path_string()
        ))
    };
    let current = hex::encode(Sha256::digest(source.as_bytes()));
    let mut replacements = Vec::new();
    let mut removed_bytes = 0usize;
    let mut inserted_bytes = 0usize;
    for (index, chunk) in chunks.iter().enumerate() {
        let descriptor = chunk
            .change_context
            .as_deref()
            .and_then(|context| context.strip_prefix(PREFIX))
            .ok_or_else(|| invalid("every chunk must be count-guarded; do not mix with line hunks"))?;
        let (count, hash) = descriptor
            .split_once(" sha256:")
            .ok_or_else(|| invalid(&format!("expected COUNT {}", SourceHashRef::FORM)))?;
        if count.is_empty() || !count.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid("expected a nonnegative occurrence count"));
        }
        let hash = SourceHashRef::parse(hash).map_err(|error| invalid(&error.to_string()))?;
        let expected = count
            .parse::<usize>()
            .map_err(|_| invalid("occurrence count is too large"))?;
        if !hash.matches(&current) {
            return Err(ApplyPatchError::RevisionGuardMismatch(format!(
                "codex-replace revision guard failed for {}: expected {hash}, current {current}. Re-read and reconcile before submitting a fresh patch.",
                path.inferred_native_path_string()
            )));
        }
        if chunk.is_end_of_file
            || chunk.old_lines.len() != 1
            || chunk.new_lines.len() != 1
            || (!chunk.line_kinds.is_empty()
                && chunk.line_kinds != [UpdateLineKind::Remove, UpdateLineKind::Add])
        {
            return Err(invalid(
                "expected one -JSON-string followed by one +JSON-string, without context or End of File markers",
            ));
        }
        let bad_string = |line, error: serde_json::Error| {
            invalid(&format!(
                "chunk {} {line} line must contain one JSON string: {}",
                index + 1,
                bounded_json_error(&error)
            ))
        };
        let needle: String = serde_json::from_str(&chunk.old_lines[0])
            .map_err(|error| bad_string("removed", error))?;
        let replacement: String = serde_json::from_str(&chunk.new_lines[0])
            .map_err(|error| bad_string("added", error))?;
        if needle.is_empty() {
            return Err(invalid("the search string must not be empty"));
        }
        let observed = source.matches(needle.as_str()).count();
        if observed != expected {
            return Err(ApplyPatchError::ComputeReplacements(format!(
                "codex-replace count mismatch for {}: expected {expected} exact non-overlapping occurrences, found {observed}{}",
                path.inferred_native_path_string(),
                count_mismatch_detail(source, &needle, observed)
            )));
        }
        if observed != 0 {
            // The match iterator is non-overlapping, so one chunk's matched
            // bytes cannot exceed the source length.
            removed_bytes = removed_bytes
                .checked_add(observed * needle.len())
                .ok_or_else(|| invalid("replacement matches overlap across chunks"))?;
            inserted_bytes = observed
                .checked_mul(replacement.len())
                .and_then(|bytes| inserted_bytes.checked_add(bytes))
                .ok_or_else(|| invalid("replacement output size overflows"))?;
            replacements.push((needle, replacement));
        }
    }

    // Every chunk binds to the same original snapshot, including zero-count
    // assertions. Never search replacement bytes, nor allow ordered side effects.
    let kept_bytes = source
        .len()
        .checked_sub(removed_bytes)
        .ok_or_else(|| invalid("replacement matches overlap across chunks"))?;
    let output_bytes = kept_bytes
        .checked_add(inserted_bytes)
        .ok_or_else(|| invalid("replacement output size overflows"))?;
    let output_limit = MAX_OUTPUT_BYTES.max(source.len());
    if output_bytes > output_limit {
        return Err(invalid(&format!(
            "replacement output would require {output_bytes} bytes, exceeding its {output_limit}-byte limit (64 MiB or the existing file size, whichever is larger)"
        )));
    }

    match replacements.as_slice() {
        [] => return Ok(materialize.then(|| source.to_owned())),
        [_] if !materialize => return Ok(None),
        [(needle, replacement)] => {
            let mut result = String::with_capacity(output_bytes);
            let mut cursor = 0;
            for (start, matched) in source.match_indices(needle.as_str()) {
                result.push_str(&source[cursor..start]);
                result.push_str(replacement);
                cursor = start + matched.len();
            }
            result.push_str(&source[cursor..]);
            return Ok(Some(result));
        }
        _ => {}
    }

    // Keep only the next match from each chunk instead of retaining and sorting
    // a record per occurrence. All iterators scan the immutable source.
    let mut matches = replacements
        .iter()
        .map(|(needle, _)| source.match_indices(needle.as_str()))
        .collect::<Vec<_>>();
    let mut sites = BinaryHeap::from(
        matches
            .iter_mut()
            .enumerate()
            .filter_map(|(index, matches)| {
                matches.next().map(|(start, _)| Reverse((start, index)))
            })
            .collect::<Vec<_>>(),
    );
    let mut cursor = 0;
    let mut result = materialize.then(|| String::with_capacity(output_bytes));
    while let Some(Reverse((start, index))) = sites.pop() {
        if start < cursor {
            return Err(invalid("replacement matches overlap across chunks"));
        }
        let (needle, replacement) = &replacements[index];
        // The exact output size includes all removals, including later sites.
        // Refuse rather than growing past that capacity if later overlapping
        // sites already make the projected length impossible.
        if let Some(result) = &mut result {
            if start - cursor + replacement.len() > output_bytes - result.len() {
                return Err(invalid("replacement matches overlap across chunks"));
            }
            result.push_str(&source[cursor..start]);
            result.push_str(replacement);
        }
        cursor = start + needle.len();
        if let Some((next, _)) = matches[index].next() {
            sites.push(Reverse((next, index)));
        }
    }
    if let Some(result) = &mut result {
        result.push_str(&source[cursor..]);
    }
    Ok(result)
}
