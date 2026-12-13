use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use crate::ApplyPatchError;
use crate::SourceHashRef;
use crate::UpdateFileChunk;
use crate::UpdateLineKind;
use crate::check_patch_cancelled;
use crate::json_edit::bounded_json_error;
use codex_utils_path_uri::PathUri;

pub(crate) const PREFIX: &str = "codex-replace ";
const MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
const MAX_OPERATIONS: usize = 1024;
const BASE_SEARCH_BYTES: usize = 256 * 1024 * 1024;
// Locating a rejected search string is diagnostic work on an already failed
// patch. Bound it so a refusal never costs more than the match it replaces.
const MAX_DETAIL_SOURCE_BYTES: usize = 8 * 1024 * 1024;
const MAX_DETAIL_NEEDLE_BYTES: usize = 256 * 1024;
const DETAIL_EXCERPT_BYTES: usize = 160;
const DETAIL_SITES: usize = 8;
const DETAIL_LINE_LIMIT: usize = 64;
const SITE_CONTEXT_BYTES: usize = 1024;

/// Search state for one unchanged snapshot, including independent conflict
/// diagnostics. A large existing file can still support a single literal edit:
/// its count and materialization require two traversals.
pub(crate) struct SearchWork<'a> {
    remaining_bytes: usize,
    limit: usize,
    exhausted: bool,
    is_cancelled: &'a (dyn Fn() -> bool + Sync),
    counts: HashMap<Arc<str>, usize>,
    reported_guards: HashSet<String>,
}

impl<'a> SearchWork<'a> {
    pub(crate) fn new(source_len: usize, is_cancelled: &'a (dyn Fn() -> bool + Sync)) -> Self {
        let limit = BASE_SEARCH_BYTES.max(source_len.saturating_mul(2));
        Self {
            remaining_bytes: limit,
            limit,
            exhausted: false,
            is_cancelled,
            counts: HashMap::new(),
            reported_guards: HashSet::new(),
        }
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.exhausted
    }

    pub(crate) fn already_reported_guard(&self, chunk: &UpdateFileChunk) -> bool {
        parse_descriptor(chunk)
            .is_ok_and(|(_, hash)| self.reported_guards.contains(hash.as_str()))
    }

    fn check_cancelled(&self) -> Result<(), ApplyPatchError> {
        check_patch_cancelled(self.is_cancelled)
    }

    fn try_spend(&mut self, bytes: usize) -> bool {
        let Some(remaining) = self.remaining_bytes.checked_sub(bytes) else {
            return false;
        };
        self.remaining_bytes = remaining;
        true
    }

    fn scan(
        &mut self,
        bytes: usize,
        invalid: impl FnOnce(&str) -> ApplyPatchError,
    ) -> Result<(), ApplyPatchError> {
        self.check_cancelled()?;
        if !self.try_spend(bytes) {
            self.exhausted = true;
            return Err(invalid(&format!(
                "aggregate literal search exceeds the {}-byte work limit; split the edit into smaller patches with fresh guards",
                self.limit
            )));
        }
        Ok(())
    }
}

fn parse_descriptor(chunk: &UpdateFileChunk) -> Result<(usize, SourceHashRef), String> {
    let descriptor = chunk
        .change_context
        .as_deref()
        .and_then(|context| context.strip_prefix(PREFIX))
        .ok_or("every chunk must be count-guarded; do not mix with line hunks")?;
    let (count, hash) = descriptor
        .split_once(" sha256:")
        .ok_or_else(|| format!("expected COUNT {}", SourceHashRef::FORM))?;
    if count.is_empty() || !count.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("expected a nonnegative occurrence count".into());
    }
    let hash = SourceHashRef::parse(hash).map_err(|error| error.to_string())?;
    let count = count
        .parse::<usize>()
        .map_err(|_| "occurrence count is too large")?;
    Ok((count, hash))
}

fn excerpt(text: &str) -> &str {
    &text[..text.floor_char_boundary(DETAIL_EXCERPT_BYTES.min(text.len()))]
}

// A nearby outer line often identifies the containing table or function.
// Report the actual line, not an inferred syntax scope or an edit selector.
fn site_context(source: &str, start: usize, line: usize) -> String {
    let mut left = source.ceil_char_boundary(start.saturating_sub(SITE_CONTEXT_BYTES));
    if left > 0 && !source[..left].ends_with('\n') {
        let Some(end) = source[left..start].find('\n') else {
            return format!("L{line} byte {start}: {:?}", excerpt(&source[start..]));
        };
        left += end + 1;
    }
    let right = source.floor_char_boundary((start + DETAIL_EXCERPT_BYTES).min(source.len()));
    let window = &source[left..right];
    let before = &window[..start - left];
    let offset = before.rfind('\n').map_or(0, |index| index + 1);
    let current = window[offset..].lines().next().unwrap_or_default();
    let indent = current.len() - current.trim_start().len();
    let mut context = format!("L{line} byte {start}: {:?}", excerpt(current.trim_start()));
    if let Some((distance, outer)) = window[..offset].lines().rev().enumerate().find(|(_, row)| {
        let trimmed = row.trim_start();
        !trimmed.is_empty() && row.len() - trimmed.len() < indent
    }) {
        context.push_str(&format!(
            " (less-indented L{}: {:?})",
            line - distance - 1,
            excerpt(outer.trim_start())
        ));
    }
    context
}

/// Name the rejected search string and where it stops matching, so the
/// correction is one chunk instead of a fresh read of the whole file.
/// Diagnostic only: it never selects or widens a match.
fn count_mismatch_detail(
    source: &str,
    needle: &str,
    observed: usize,
    work: &mut SearchWork<'_>,
) -> Result<String, ApplyPatchError> {
    let head = excerpt(needle);
    let short = || format!(". Search string starts {head:?}");
    if source.len() > MAX_DETAIL_SOURCE_BYTES || needle.len() > MAX_DETAIL_NEEDLE_BYTES {
        return Ok(short());
    }
    if observed != 0 {
        work.check_cancelled()?;
        // One pass for match sites and one for line numbers.
        if !work.try_spend(source.len() * 2) {
            return Ok(short());
        }
        let mut line = 1usize;
        let mut cursor = 0usize;
        let mut lines = Vec::new();
        let mut contexts = Vec::new();
        for (start, _) in source.match_indices(needle).take(DETAIL_LINE_LIMIT) {
            line += source[cursor..start].matches('\n').count();
            cursor = start;
            lines.push(line.to_string());
            if contexts.len() < DETAIL_SITES
                && work.try_spend(SITE_CONTEXT_BYTES + DETAIL_EXCERPT_BYTES)
            {
                contexts.push(site_context(source, start, line));
            }
        }
        return Ok(format!(
            ". Search string starts {head:?}; occurrences begin at source lines {}{}; nearby context for {}/{} sites: {}",
            lines.join(", "),
            if observed > lines.len() { ", ..." } else { "" },
            contexts.len(),
            observed,
            contexts.join("; ")
        ));
    }
    // Whether a prefix occurs is monotone in its length: bisect on boundaries.
    let boundaries = needle
        .char_indices()
        .map(|(index, _)| index)
        .chain([needle.len()])
        .collect::<Vec<_>>();
    let (mut low, mut high) = (0usize, boundaries.len() - 1);
    while low < high {
        work.check_cancelled()?;
        if !work.try_spend(source.len()) {
            return Ok(short());
        }
        let middle = (low + high).div_ceil(2);
        if source.contains(&needle[..boundaries[middle]]) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    let matched = boundaries[low];
    if matched == 0 {
        return Ok(format!(". Search string starts {head:?}; not even its first character occurs in the source"));
    }
    work.check_cancelled()?;
    // Locate the matching prefix, count lines and check the source's newline style.
    if !work.try_spend(source.len() * 3) {
        return Ok(short());
    }
    let Some(start) = source.find(&needle[..matched]) else {
        return Ok(short());
    };
    let end = start + matched;
    let line = source[..end].matches('\n').count() + 1;
    let line_endings = if source.contains("\r\n") && !needle.contains("\r\n") && needle.contains('\n') {
        " The source uses CRLF line endings; the search string uses LF."
    } else {
        ""
    };
    Ok(format!(
        ". Search string starts {head:?}; its first {matched} of {} bytes match the source up to line {line}, where the patch expects {:?} but the source continues {:?}.{line_endings}",
        needle.len(),
        excerpt(&needle[matched..]),
        excerpt(&source[end..]),
    ))
}

/// Derive an exact byte-preserving candidate; publication stays with the patch
/// owner, including whole-patch preflight, conditional writes and rollback.
pub(crate) fn edit(
    path: &PathUri,
    source: &str,
    current: &str,
    chunks: &[UpdateFileChunk],
    materialize: bool,
    work: &mut SearchWork<'_>,
) -> Result<Option<String>, ApplyPatchError> {
    let invalid = |message: &str| {
        ApplyPatchError::ComputeReplacements(format!(
            "Invalid codex-replace in {}: {message}",
            path.inferred_native_path_string()
        ))
    };
    if chunks.len() > MAX_OPERATIONS {
        work.exhausted = true;
        return Err(invalid(&format!(
            "at most {MAX_OPERATIONS} replacements per update; split the edit into smaller patches with fresh guards"
        )));
    }
    let mut replacements = Vec::new();
    let mut removed_bytes = 0usize;
    let mut inserted_bytes = 0usize;
    for (index, chunk) in chunks.iter().enumerate() {
        work.check_cancelled()?;
        let (expected, hash) = parse_descriptor(chunk).map_err(|reason| invalid(&reason))?;
        if !hash.matches(current) {
            work.reported_guards.insert(hash.as_str().to_owned());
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
        let (needle, observed) = if let Some((key, count)) = work.counts.get_key_value(needle.as_str()) {
            (Arc::clone(key), *count)
        } else {
            let count = if needle.len() > source.len() {
                0
            } else {
                work.scan(source.len(), invalid)?;
                source.matches(needle.as_str()).count()
            };
            let key: Arc<str> = needle.into();
            work.counts.insert(Arc::clone(&key), count);
            (key, count)
        };
        if observed != expected {
            let detail = count_mismatch_detail(source, &needle, observed, work)?;
            return Err(ApplyPatchError::ComputeReplacements(format!(
                "codex-replace count mismatch for {}: expected {expected} exact non-overlapping occurrences, found {observed}{}",
                path.inferred_native_path_string(),
                detail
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
            work.scan(source.len(), invalid)?;
            let mut result = String::with_capacity(output_bytes);
            let mut cursor = 0;
            for (index, (start, matched)) in source.match_indices(needle.as_ref()).enumerate() {
                if index.is_multiple_of(4096) {
                    work.check_cancelled()?;
                }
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
    let mut matches = Vec::with_capacity(replacements.len());
    let mut sites = BinaryHeap::with_capacity(replacements.len());
    for (index, (needle, _)) in replacements.iter().enumerate() {
        work.scan(source.len(), invalid)?;
        let mut occurrences = source.match_indices(needle.as_ref());
        if let Some((start, _)) = occurrences.next() {
            sites.push(Reverse((start, index)));
        }
        matches.push(occurrences);
    }
    let mut cursor = 0;
    let mut result = materialize.then(|| String::with_capacity(output_bytes));
    let mut iteration = 0usize;
    while let Some(Reverse((start, index))) = sites.pop() {
        if iteration.is_multiple_of(4096) {
            work.check_cancelled()?;
        }
        iteration += 1;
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
