//! Validate guarded ranges and located text, then record the edits and claimed spans.
use super::ChunkCursor;
use super::ChunkMatcher;
use super::ChunkSite;
use super::ClaimedSpan;
use crate::ApplyPatchError;
use crate::PatchContextMismatchKind;
use crate::SourceHashRef;
use crate::UpdateFileChunk;
use crate::edit::mismatch::bounded_source_excerpt;
use crate::edit::mismatch::located_patch_mismatch;
use crate::edit::mismatch::patch_context_mismatch;
use crate::parser;

const INVALID_LINE_PROVENANCE: &str = "invalid patch line provenance";

fn chunk_edit_operations(chunk: &UpdateFileChunk, pattern: &[String]) -> Result<Vec<similar::DiffOp>, ApplyPatchError> {
    use crate::parser::UpdateLineKind;
    if chunk.line_kinds.is_empty() {
        return Ok(similar::capture_diff_slices(similar::Algorithm::RawMyers, pattern, &chunk.new_lines));
    }
    let (mut old, mut new) = (0, 0);
    let mut group: Option<(usize, usize)> = None;
    let mut operations = Vec::new();
    for kind in chunk.line_kinds.iter().copied().chain(std::iter::once(UpdateLineKind::Context)) {
        match kind {
            UpdateLineKind::Context | UpdateLineKind::BareBlank => {
                if let Some((old_index, new_index)) = group.take() {
                    let (old_len, new_len) = (old - old_index, new - new_index);
                    if old > pattern.len() || new > chunk.new_lines.len() {
                        return Err(ApplyPatchError::ComputeReplacements(INVALID_LINE_PROVENANCE.into()));
                    }
                    operations.push(match (old_len, new_len) {
                        (0, _) => similar::DiffOp::Insert { old_index, new_index, new_len },
                        (_, 0) => similar::DiffOp::Delete { old_index, old_len, new_index },
                        _ => similar::DiffOp::Replace { old_index, old_len, new_index, new_len },
                    });
                }
                old += 1; new += 1;
            }
            UpdateLineKind::Add => { group.get_or_insert((old, new)); new += 1; }
            UpdateLineKind::Remove => { group.get_or_insert((old, new)); old += 1; }
        }
    }
    if old != chunk.old_lines.len() + 1 || new != chunk.new_lines.len() + 1 {
        return Err(ApplyPatchError::ComputeReplacements(INVALID_LINE_PROVENANCE.into()));
    }
    Ok(operations)
}

const RANGE_OUT_OF_BOUNDS: &str =
    "codex-range bounds must name an inclusive region within the current source";
const RANGE_HASH_CHANGED: &str = "codex-range source hash changed; reconcile current source before editing";
const EOF_RANGE_MUST_END_AT_EOF: &str = "EOF-marked codex-range must end at the final source line";
const RANGES_MUST_BE_ORDERED: &str =
    "codex-range overlaps or precedes an earlier chunk; ranges must be ordered and nonoverlapping";
const RANGE_OLD_LINES_DIFFER: &str =
    "codex-range old lines do not match the requested region; no relocation was attempted";

fn malformed_range() -> String {
    format!("Malformed codex-range handle; expected START:END or additions-only after:N followed by {}", SourceHashRef::FORM)
}

fn indentation_differs(line: usize, path: impl std::fmt::Display) -> String {
    format!("Indentation differs on removed line {line} in {path}; use the exact indentation in the current source excerpt.")
}

fn removed_line_differs(line: usize, path: impl std::fmt::Display) -> String {
    format!("Removed line {line} differs from current source in {path}; normalization is only allowed for unchanged context. Reconcile the exact current bytes before retrying.")
}

fn overlapping_relocation(
    path: impl std::fmt::Display,
    line_index: usize,
    claim_start: usize,
    claim_end: usize,
    other_chunk: usize,
    other_start: usize,
    other_end: usize,
) -> String {
    format!("Failed to find expected lines in {path} after line {line_index}, where the previous chunk matched; their only earlier match, lines {claim_start}-{claim_end}, overlaps chunk {other_chunk} at lines {other_start}-{other_end}. Merge the two chunks into one chunk listed in file order.")
}

impl ChunkMatcher<'_, '_> {
    pub(super) fn match_range(
        &self,
        chunk_index: usize,
        handle: &str,
        cursor: &mut ChunkCursor,
    ) -> std::result::Result<(), ApplyPatchError> {
        let chunk = &self.chunks[chunk_index];
        let original_lines = self.original_lines;
        let invalid = |kind, message: &str, excerpt| {
            located_patch_mismatch(
                self.source(),
                chunk_index + 1,
                kind,
                message.into(),
                excerpt,
            )
        };
        let malformed = || {
            invalid(
                PatchContextMismatchKind::MalformedRange,
                &malformed_range(),
                None,
            )
        };
        let out_of_bounds = |excerpt| {
            invalid(
                PatchContextMismatchKind::RangeOutOfBounds,
                RANGE_OUT_OF_BOUNDS,
                excerpt,
            )
        };
        let (range, hash) = handle.split_once(SourceHashRef::FIELD).ok_or_else(malformed)?;
        let (start, end) = range.split_once(':').ok_or_else(malformed)?;
        let end = end.parse::<usize>().map_err(|_| malformed())?;
        let hash = SourceHashRef::parse(hash).map_err(|error| {
            invalid(
                PatchContextMismatchKind::MalformedRange,
                &format!("Malformed codex-range handle: {error}"),
                None,
            )
        })?;
        // Original coordinates are half-open internally. An insertion is a
        // gap, not a replacement of an adjacent line. Stable cursor ordering
        // keeps repeated inserts before a replacement at the same position.
        let start = if start == "after" {
            if !chunk.old_lines.is_empty() || chunk.new_lines.is_empty() {
                return Err(malformed());
            }
            end
        } else {
            let first = start.parse::<usize>().map_err(|_| malformed())?;
            if first == 0 || end < first {
                return Err(out_of_bounds(None));
            }
            first - 1
        };
        let excerpt = || bounded_source_excerpt(original_lines, start, end);
        if !hash.matches(self.source_hash()) {
            return Err(invalid(
                PatchContextMismatchKind::StaleRange,
                RANGE_HASH_CHANGED,
                excerpt(),
            ));
        }
        if chunk.is_end_of_file && end != original_lines.len() {
            return Err(invalid(
                PatchContextMismatchKind::RangeOutOfBounds,
                EOF_RANGE_MUST_END_AT_EOF,
                excerpt(),
            ));
        }
        if end > original_lines.len() {
            return Err(out_of_bounds(excerpt()));
        }
        if start < cursor.line_index {
            return Err(invalid(
                PatchContextMismatchKind::RangeOrderMismatch,
                RANGES_MUST_BE_ORDERED,
                excerpt(),
            ));
        }
        if !chunk.old_lines.is_empty() && chunk.old_lines != original_lines[start..end] {
            return Err(invalid(
                PatchContextMismatchKind::RangeOldLinesMismatch,
                RANGE_OLD_LINES_DIFFER,
                excerpt(),
            ));
        }
        // A range selects the full preimage, but explicit context lines still
        // identify the site rather than replace bytes. Emitting them as part of
        // a whole-range replacement can borrow a different line ending after
        // an insertion or removal shifts their position.
        if chunk.line_kinds.iter().any(|kind| {
            matches!(
                kind,
                parser::UpdateLineKind::Context | parser::UpdateLineKind::BareBlank
            )
        }) {
            for operation in chunk_edit_operations(chunk, &chunk.old_lines)? {
                let old_range = operation.old_range();
                cursor.push(
                    start + old_range.start,
                    old_range.len(),
                    chunk.new_lines[operation.new_range()].to_vec(),
                    start,
                );
            }
        } else {
            cursor.push(start, end - start, chunk.new_lines.clone(), start);
        }
        cursor.claimed.push(ClaimedSpan {
            start,
            end,
            chunk_ordinal: chunk_index + 1,
        });
        cursor.line_index = end;
        cursor.anchored = true;
        Ok(())
    }

    /// Record a located chunk's replacements. A relocated chunk leaves the
    /// cursor where in-order matching reached, and must not share a line with
    /// another chunk's match.
    pub(super) fn place(
        &self,
        chunk_index: usize,
        site: ChunkSite,
        cursor: &mut ChunkCursor,
        relocated: bool,
    ) -> std::result::Result<(), ApplyPatchError> {
        let chunk = &self.chunks[chunk_index];
        let lines = self.original_lines;
        let path = self.path;
        let pattern: &[String] = &chunk.old_lines;
        let claim = ClaimedSpan {
            start: site.anchor.unwrap_or(site.start),
            end: site.start + pattern.len(),
            chunk_ordinal: chunk_index + 1,
        };
        if relocated
            && let Some(other) = cursor
                .claimed
                .iter()
                .find(|other| claim.start < other.end && other.start < claim.end)
        {
            return Err(self.relocation_conflict(chunk_index, claim, *other, cursor.line_index));
        }
        // A bare addition appends at EOF and leaves in-order matching unchanged;
        // it sorts where in-order matching had reached when it was listed.
        let bare_addition = site.anchor.is_none() && pattern.is_empty();
        let order = if bare_addition {
            cursor.line_index
        } else {
            claim.start
        };
        if pattern.is_empty() {
            if chunk.is_end_of_file && site.start != lines.len() {
                return Err(patch_context_mismatch(
                    self.source(),
                    chunk_index + 1,
                    chunk,
                    PatchContextMismatchKind::ExpectedLinesNotFound,
                    format!("End-of-file insertion anchor is not at the end of {path}"),
                ));
            }
            cursor.push(site.start, 0, chunk.new_lines.clone(), order);
        } else {
            let start_idx = site.start;
            let new_slice: &[String] = &chunk.new_lines;
            for operation in chunk_edit_operations(chunk, pattern)? {
                // Context identifies the location; preserve its original bytes even
                // when it matched only after whitespace or Unicode normalization.
                if matches!(operation, similar::DiffOp::Equal { .. }) {
                    continue;
                }
                let old_range = operation.old_range();
                for old_index in old_range.clone() {
                    let expected = &pattern[old_index];
                    let actual = lines[start_idx + old_index];
                    if !expected.trim().is_empty()
                        && expected[..expected.len() - expected.trim_start().len()]
                            != actual[..actual.len() - actual.trim_start().len()]
                    {
                        let line = start_idx + old_index;
                        return Err(located_patch_mismatch(
                            self.source(),
                            chunk_index + 1,
                            PatchContextMismatchKind::IndentationMismatch,
                            indentation_differs(line + 1, path),
                            bounded_source_excerpt(lines, line, line + 1),
                        ));
                    }
                    if expected != actual {
                        let line = start_idx + old_index;
                        return Err(located_patch_mismatch(
                            self.source(),
                            chunk_index + 1,
                            PatchContextMismatchKind::RemovedLineMismatch,
                            removed_line_differs(line + 1, path),
                            bounded_source_excerpt(lines, line, line + 1),
                        ));
                    }
                }
                cursor.push(
                    start_idx + old_range.start,
                    old_range.len(),
                    new_slice[operation.new_range()].to_vec(),
                    order,
                );
            }
        }
        if !bare_addition {
            cursor.claimed.push(claim);
            if !relocated {
                cursor.line_index = claim.end;
                cursor.anchored = true;
            }
        }
        Ok(())
    }

    fn relocation_conflict(
        &self,
        chunk_index: usize,
        claim: ClaimedSpan,
        other: ClaimedSpan,
        line_index: usize,
    ) -> ApplyPatchError {
        let path = self.path;
        located_patch_mismatch(
            self.source(),
            chunk_index + 1,
            PatchContextMismatchKind::ExpectedLinesNotFound,
            overlapping_relocation(path, line_index, claim.start + 1, claim.end, other.chunk_ordinal, other.start + 1, other.end),
            bounded_source_excerpt(self.original_lines, claim.start, claim.end),
        )
    }
}
