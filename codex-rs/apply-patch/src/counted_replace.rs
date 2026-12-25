//! Parsing and applying counted replacements within the shared search budget.

mod mismatch_sites;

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
use crate::parser::COUNTED_REPLACE_FORM;
use crate::parser::form_arguments;
use codex_utils_path_uri::PathUri;
pub(crate) use mismatch_sites::StaleLocations;
pub(crate) use mismatch_sites::stale_sites;
use mismatch_sites::count_mismatch_detail;

const MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
const MAX_OPERATIONS: usize = 1024;
const BASE_SEARCH_BYTES: usize = 256 * 1024 * 1024;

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

fn search_work_exceeded(limit: usize) -> String {
    format!("aggregate literal search exceeds the {limit}-byte work limit; split the edit into smaller patches with fresh guards")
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
            return Err(invalid(&search_work_exceeded(self.limit)));
        }
        Ok(())
    }
}

const CHUNKS_MUST_BE_COUNT_GUARDED: &str = "every chunk must be count-guarded; do not mix with line hunks";

fn parse_descriptor(chunk: &UpdateFileChunk) -> Result<(usize, SourceHashRef), String> {
    let descriptor = chunk
        .change_context
        .as_deref()
        .and_then(|context| form_arguments(context, COUNTED_REPLACE_FORM))
        .ok_or(CHUNKS_MUST_BE_COUNT_GUARDED)?;
    let (count, hash) = descriptor
        .split_once(SourceHashRef::FIELD)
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

fn is_literal_pair(chunk: &UpdateFileChunk) -> bool {
    !chunk.is_end_of_file
        && chunk.old_lines.len() == 1
        && chunk.new_lines.len() == 1
        && (chunk.line_kinds.is_empty()
            || chunk.line_kinds == [UpdateLineKind::Remove, UpdateLineKind::Add])
}

impl crate::ApplyPatchAction {
    /// Single-occurrence literal pairs from one verified in-place update.
    /// Returns the 1-based chunk number and JSON strings, without re-searching
    /// the file. Only the mutation receipt establishes that the edit committed.
    pub fn single_site_literals(
        &self,
        path: &PathUri,
    ) -> Option<impl Iterator<Item = (usize, &str, &str)>> {
        let [
            hunk @ crate::Hunk::UpdateFile {
                move_path: None,
                chunks,
                ..
            },
        ] = self.prepared_hunks.as_slice()
        else {
            return None;
        };
        if hunk.resolve_path(&self.cwd).ok().as_ref() != Some(path) {
            return None;
        }
        Some(chunks.iter().enumerate().filter_map(|(index, chunk)| {
            if !is_literal_pair(chunk) || parse_descriptor(chunk).ok()?.0 != 1 {
                return None;
            }
            Some((
                index + 1,
                chunk.old_lines[0].as_str(),
                chunk.new_lines[0].as_str(),
            ))
        }))
    }
}

const LITERAL_PAIR_FORM: &str =
    "expected one -JSON-string followed by one +JSON-string, without context or End of File markers";
const EMPTY_SEARCH_STRING: &str = "the search string must not be empty";

fn replacement_too_large(output_bytes: usize, output_limit: usize) -> String {
    format!(
        "replacement output would require {output_bytes} bytes, exceeding its {output_limit}-byte limit ({} MiB or the existing file size, whichever is larger)",
        MAX_OUTPUT_BYTES / (1024 * 1024),
    )
}

fn too_many_replacements() -> String {
    format!("at most {MAX_OPERATIONS} replacements per update; split the edit into smaller patches with fresh guards")
}

fn count_mismatch(
    path: impl std::fmt::Display,
    expected: usize,
    observed: usize,
    detail: impl std::fmt::Display,
) -> String {
    format!("codex-replace count mismatch for {path}: expected {expected} exact non-overlapping occurrences, found {observed}{detail}")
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
    let overlap = || invalid("replacement matches overlap across chunks");
    let overflow = || invalid("replacement output size overflows");
    if chunks.len() > MAX_OPERATIONS {
        work.exhausted = true;
        return Err(invalid(&too_many_replacements()));
    }
    let mut replacements = Vec::new();
    let mut removed_bytes = 0usize;
    let mut inserted_bytes = 0usize;
    for (index, chunk) in chunks.iter().enumerate() {
        work.check_cancelled()?;
        let (expected, hash) = parse_descriptor(chunk).map_err(|reason| invalid(&reason))?;
        if !hash.matches(current) {
            work.reported_guards.insert(hash.as_str().to_owned());
            return Err(ApplyPatchError::stale_chunk_revision(COUNTED_REPLACE_FORM, path, &hash, current));
        }
        if !is_literal_pair(chunk) {
            return Err(invalid(
                LITERAL_PAIR_FORM,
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
            return Err(invalid(EMPTY_SEARCH_STRING));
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
            return Err(ApplyPatchError::ComputeReplacements(count_mismatch(path.inferred_native_path_string(), expected, observed, detail)));
        }
        if observed != 0 {
            // The match iterator is non-overlapping, so one chunk's matched
            // bytes cannot exceed the source length.
            removed_bytes = removed_bytes
                .checked_add(observed * needle.len())
                .ok_or_else(overlap)?;
            inserted_bytes = observed
                .checked_mul(replacement.len())
                .and_then(|bytes| inserted_bytes.checked_add(bytes))
                .ok_or_else(overflow)?;
            replacements.push((needle, replacement));
        }
    }

    // Every chunk binds to the same original snapshot, including zero-count
    // assertions. Never search replacement bytes, nor allow ordered side effects.
    let kept_bytes = source
        .len()
        .checked_sub(removed_bytes)
        .ok_or_else(overlap)?;
    let output_bytes = kept_bytes
        .checked_add(inserted_bytes)
        .ok_or_else(overflow)?;
    let output_limit = MAX_OUTPUT_BYTES.max(source.len());
    if output_bytes > output_limit {
        return Err(invalid(&replacement_too_large(output_bytes, output_limit)));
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
            return Err(overlap());
        }
        let (needle, replacement) = &replacements[index];
        // The exact output size includes all removals, including later sites.
        // Refuse rather than growing past that capacity if later overlapping
        // sites already make the projected length impossible.
        if let Some(result) = &mut result {
            if start - cursor + replacement.len() > output_bytes - result.len() {
                return Err(overlap());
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
