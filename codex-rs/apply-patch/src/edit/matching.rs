//! Match ordered line edits, including guarded ranges and ambiguity resolution.
mod ambiguity;
mod placement;

use codex_utils_path_uri::PathUri;

use super::PreparedSource;
use super::mismatch::PatchMismatchSource;
use super::mismatch::bounded_patch_mismatch_region;
use super::mismatch::bounded_source_excerpt;
use super::mismatch::located_patch_mismatch;
use crate::ApplyPatchError;
use crate::PatchContextMismatchKind;
use crate::UpdateFileChunk;
use crate::parser;
use crate::seek_sequence;

pub(super) fn compute_replacements_with_hash(
    original_lines: &[&str],
    source: &PreparedSource<'_>,
    preserve_bom: bool,
    path_uri: &PathUri,
    path: &str,
    hunk_ordinal: Option<usize>,
    chunks: &[UpdateFileChunk],
) -> std::result::Result<Vec<(usize, usize, Vec<String>)>, ApplyPatchError> {
    let attempt = |chunks: &[UpdateFileChunk]| -> std::result::Result<
        Vec<(usize, usize, Vec<String>)>,
        ApplyPatchError,
    > {
        let matcher = ChunkMatcher {
            original_lines,
            source,
            preserve_bom,
            path_uri,
            path,
            hunk_ordinal,
            chunks,
        };
        let mut cursor = ChunkCursor::default();
        matcher.match_from(0, &mut cursor, Pass::Primary)?;
        Ok(cursor.into_sorted_replacements())
    };
    let strict = attempt(chunks);
    if let Err(error) = &strict
        && let Some(terminal) = trailing_blank_as_end_of_file(original_lines, chunks, error)
        && let Ok(replacements) = attempt(&terminal)
    {
        return Ok(replacements);
    }
    // A failed end-of-file reading reports the strict mismatch unchanged.
    strict
}

/// A bare blank line before the next patch marker parses as blank context.
/// When that line is the only reason the hunk's last chunk has no site, read
/// it as `*** End of File`: the remaining lines must then end at the last
/// source line and have no other site anywhere in the file, so no location is
/// guessed. Blank context that has a source line to match stays a
/// precondition, as do removed blank lines.
fn trailing_blank_as_end_of_file(
    original_lines: &[&str],
    chunks: &[UpdateFileChunk],
    error: &ApplyPatchError,
) -> Option<Vec<UpdateFileChunk>> {
    let ApplyPatchError::PatchContextMismatch(mismatch) = error else {
        return None;
    };
    let (last, earlier) = chunks.split_last()?;
    if mismatch.kind != PatchContextMismatchKind::ExpectedLinesNotFound
        || mismatch.chunk_ordinal != chunks.len()
        || last.is_end_of_file
        || last.line_kinds.last() != Some(&parser::UpdateLineKind::BareBlank)
        || !last.old_lines.last().is_some_and(String::is_empty)
        || !last.new_lines.last().is_some_and(String::is_empty)
        || last
            .change_context
            .as_deref()
            .is_some_and(|context| context.starts_with("codex-"))
    {
        return None;
    }
    let mut terminal = last.clone();
    terminal.old_lines.pop();
    terminal.new_lines.pop();
    terminal.line_kinds.pop();
    // Without text left to locate, the blank line is the whole precondition.
    if terminal.old_lines.iter().all(|line| line.trim().is_empty()) {
        return None;
    }
    // The same text earlier in the file leaves the intended site unknown.
    if seek_sequence::candidate_starts_at_any_tier(original_lines, &terminal.old_lines, 2).len()
        != 1
    {
        return None;
    }
    terminal.is_end_of_file = true;
    let mut chunks = earlier.to_vec();
    chunks.push(terminal);
    Some(chunks)
}

/// Source lines `start..end` (zero-based) that a matched chunk covers,
/// including its textual anchor, so a chunk listed out of file order cannot
/// be relocated onto another chunk's lines.
#[derive(Clone, Copy)]
struct ClaimedSpan {
    start: usize,
    end: usize,
    chunk_ordinal: usize,
}

#[derive(Clone)]
struct Replacement {
    start: usize,
    old_len: usize,
    new_lines: Vec<String>,
    /// The producing chunk's position in file order. Replacements that share
    /// a start apply in file order, even when a chunk was listed out of order.
    order: usize,
}

/// Matching progress through one hunk's chunks against one source snapshot.
#[derive(Clone, Default)]
struct ChunkCursor {
    replacements: Vec<Replacement>,
    claimed: Vec<ClaimedSpan>,
    line_index: usize,
    /// A search that follows an earlier match in this hunk is anchored: the
    /// nearest candidate is the intended one. Only a search that no match
    /// precedes must identify its location uniquely.
    anchored: bool,
}

impl ChunkCursor {
    fn push(&mut self, start: usize, old_len: usize, new_lines: Vec<String>, order: usize) {
        self.replacements.push(Replacement {
            start,
            old_len,
            new_lines,
            order,
        });
    }

    /// Stable: replacements with the same start and chunk keep their order.
    /// For chunks matched in file order this is the order they were listed.
    fn sorted(&self) -> Vec<&Replacement> {
        let mut sorted = self.replacements.iter().collect::<Vec<_>>();
        sorted.sort_by_key(|replacement| (replacement.start, replacement.order));
        sorted
    }

    fn into_sorted_replacements(self) -> Vec<(usize, usize, Vec<String>)> {
        let mut replacements = self.replacements;
        replacements.sort_by_key(|replacement| (replacement.start, replacement.order));
        replacements
            .into_iter()
            .map(|replacement| (replacement.start, replacement.old_len, replacement.new_lines))
            .collect()
    }
}

/// Where a textual chunk applies: its optional `@@` anchor line and the first
/// line of its old lines (or its insertion point).
#[derive(Clone, Copy)]
struct ChunkSite {
    anchor: Option<usize>,
    start: usize,
}

/// A search that matched more than one location at its strongest tier.
struct Ambiguity<'a> {
    error: seek_sequence::AmbiguousMatch,
    pattern: &'a [String],
    /// The textual `@@` anchor, rather than the old lines, was ambiguous.
    context: bool,
    start: usize,
    eof: bool,
    /// Set when the chunk was not found after the previous chunk's match and
    /// the whole-file search for an out-of-order site was ambiguous.
    out_of_order_after: Option<usize>,
}

enum Located<'a> {
    Site(ChunkSite),
    /// Listed out of file order: found only before the previous chunk's match.
    Relocated(ChunkSite),
    Ambiguous(Ambiguity<'a>),
}

/// Why a textual chunk has no site.
enum Missing {
    Context,
    /// The old lines do not immediately follow the anchor; one-based line.
    AfterAnchor(usize),
    Lines,
}

enum ChunkFlow {
    Next,
    /// Disambiguation already matched every remaining chunk of the hunk.
    Finished,
}

/// How far matching may depart from the listed chunk order.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// The hunk itself: a chunk found only before the previous chunk's match
    /// may be relocated, and an ambiguous first chunk tries each candidate.
    Primary,
    /// Trying a candidate with the remaining chunks in listed order.
    InOrder,
    /// Trying a candidate when none fits the listed order.
    Relocating,
}

/// Matches one hunk's chunks against one immutable source snapshot.
struct ChunkMatcher<'a, 'src> {
    original_lines: &'a [&'a str],
    source: &'a PreparedSource<'src>,
    preserve_bom: bool,
    path_uri: &'a PathUri,
    path: &'a str,
    hunk_ordinal: Option<usize>,
    chunks: &'a [UpdateFileChunk],
}

impl<'a> ChunkMatcher<'a, '_> {
    fn source_hash(&self) -> &str {
        self.source.source_hash()
    }

    fn source(&self) -> PatchMismatchSource<'a> {
        PatchMismatchSource {
            original_lines: self.original_lines,
            original_contents: self.source.contents,
            chunks: self.chunks,
            path: self.path_uri,
            hunk_ordinal: self.hunk_ordinal,
            source_hash: &self.source.hash,
        }
    }

    fn match_from(
        &self,
        first: usize,
        cursor: &mut ChunkCursor,
        pass: Pass,
    ) -> std::result::Result<(), ApplyPatchError> {
        for chunk_index in first..self.chunks.len() {
            if let ChunkFlow::Finished = self.match_chunk(chunk_index, cursor, pass)? {
                break;
            }
        }
        Ok(())
    }

    fn match_chunk(
        &self,
        chunk_index: usize,
        cursor: &mut ChunkCursor,
        pass: Pass,
    ) -> std::result::Result<ChunkFlow, ApplyPatchError> {
        let chunk = &self.chunks[chunk_index];
        if let Some(handle) = chunk
            .change_context
            .as_deref()
            .and_then(|s| s.strip_prefix("codex-range "))
        {
            self.match_range(chunk_index, handle, cursor)?;
            return Ok(ChunkFlow::Next);
        }
        // A trial only learns whether the chunk fits, so it skips diagnostics.
        let trial_miss = || ApplyPatchError::ComputeReplacements(String::new());
        let located = match self.locate(chunk_index, cursor, pass != Pass::InOrder) {
            Ok(located) => located,
            Err(_) if pass != Pass::Primary => return Err(trial_miss()),
            Err(Missing::Context) => return Err(self.context_not_found(chunk_index)),
            Err(Missing::AfterAnchor(position)) => {
                return Err(self.not_following_anchor(chunk_index, position));
            }
            Err(Missing::Lines) => return Err(self.lines_not_found(chunk_index)),
        };
        match located {
            Located::Site(site) => self.place(chunk_index, site, cursor, /*relocated*/ false)?,
            Located::Relocated(site) => {
                self.place(chunk_index, site, cursor, /*relocated*/ true)?
            }
            // A trial never nests another candidate search.
            Located::Ambiguous(_) if pass != Pass::Primary => return Err(trial_miss()),
            Located::Ambiguous(ambiguity) => {
                // An out-of-order site must be unique on its own.
                if ambiguity.out_of_order_after.is_some() {
                    let candidates = self.candidate_starts(&ambiguity);
                    return Err(self.ambiguous_error(chunk_index, &ambiguity, &candidates, None));
                }
                return self.disambiguate(chunk_index, cursor, &ambiguity);
            }
        }
        Ok(ChunkFlow::Next)
    }

    /// Find where a textual chunk applies. An anchored search takes the nearest
    /// candidate after the previous chunk. When it finds nothing, the chunk may
    /// be listed out of file order: with `relocate`, it moves only to a site
    /// that is unique in the whole file, and `place` refuses a site another
    /// chunk claims.
    fn locate(
        &self,
        chunk_index: usize,
        cursor: &ChunkCursor,
        relocate: bool,
    ) -> std::result::Result<Located<'a>, Missing> {
        let chunks = self.chunks;
        let chunk = &chunks[chunk_index];
        let lines = self.original_lines;
        let mut relocated = false;
        let mut anchor = None;
        if let Some(context) = &chunks[chunk_index].change_context {
            let pattern = std::slice::from_ref(context);
            let ambiguous = |error, start, out_of_order_after| {
                Located::Ambiguous(Ambiguity {
                    error,
                    pattern,
                    context: true,
                    start,
                    eof: false,
                    out_of_order_after,
                })
            };
            match seek_sequence::seek_sequence(
                lines,
                pattern,
                cursor.line_index,
                /*eof*/ false,
                cursor.anchored,
            ) {
                Ok(Some(index)) => anchor = Some(index),
                Ok(None) if cursor.anchored && relocate => {
                    match seek_sequence::seek_sequence(lines, pattern, 0, false, false) {
                        Ok(Some(index)) => {
                            anchor = Some(index);
                            relocated = true;
                        }
                        Ok(None) => return Err(Missing::Context),
                        Err(error) => return Ok(ambiguous(error, 0, Some(cursor.line_index))),
                    }
                }
                Ok(None) => return Err(Missing::Context),
                Err(error) => return Ok(ambiguous(error, cursor.line_index, None)),
            }
        }
        let site = |site| {
            if relocated {
                Located::Relocated(site)
            } else {
                Located::Site(site)
            }
        };
        if chunk.old_lines.is_empty() {
            // An anchor inserts immediately after itself; otherwise append.
            let start = anchor.map_or(lines.len(), |index| index + 1);
            return Ok(site(ChunkSite { anchor, start }));
        }
        if let Some(anchor_index) = anchor {
            return match self.following_anchor(chunk_index, anchor_index)
                .or_else(|| self.following_anchor_after_blank_lines(chunk_index, anchor_index))
            {
                Some(start) => Ok(site(ChunkSite {
                    anchor: Some(anchor_index),
                    start,
                })),
                None => Err(Missing::AfterAnchor(anchor_index + 1)),
            };
        }
        // Parsed blank lines are source preconditions, not newline sentinels.
        let pattern: &'a [String] = &chunks[chunk_index].old_lines;
        let eof = chunk.is_end_of_file;
        let at_eof = |start: &usize| !eof || start + pattern.len() == lines.len();
        let ambiguous = |error, start, out_of_order_after| {
            Located::Ambiguous(Ambiguity {
                error,
                pattern,
                context: false,
                start,
                eof,
                out_of_order_after,
            })
        };
        match seek_sequence::seek_sequence(lines, pattern, cursor.line_index, eof, cursor.anchored)
        {
            Ok(found) => {
                if let Some(start) = found.filter(at_eof) {
                    return Ok(Located::Site(ChunkSite {
                        anchor: None,
                        start,
                    }));
                }
            }
            Err(error) => return Ok(ambiguous(error, cursor.line_index, None)),
        }
        // Nothing matched at or after the previous chunk's end, so any match
        // starts before it: the chunk was listed out of file order.
        if cursor.anchored && relocate {
            match seek_sequence::seek_sequence(lines, pattern, 0, eof, false) {
                Ok(Some(start)) if at_eof(&start) => {
                    return Ok(Located::Relocated(ChunkSite {
                        anchor: None,
                        start,
                    }));
                }
                Ok(_) => {}
                Err(error) => return Ok(ambiguous(error, 0, Some(cursor.line_index))),
            }
        }
        Err(Missing::Lines)
    }

    /// The normal textual-anchor path binds the contiguous preimage, not an
    /// unbounded search through later siblings. Include intervening lines as
    /// context, or use a revision-bound range for a distant edit.
    fn following_anchor(&self, chunk_index: usize, anchor_index: usize) -> Option<usize> {
        let chunk = &self.chunks[chunk_index];
        let lines = self.original_lines;
        let position = anchor_index + 1;
        let end = position
            .saturating_add(chunk.old_lines.len())
            .min(lines.len());
        // The window admits only `position`, so the search cannot be ambiguous.
        seek_sequence::seek_sequence(
            &lines[..end],
            &chunk.old_lines,
            position,
            chunk.is_end_of_file,
            /*anchored*/ true,
        )
        .ok()
        .flatten()
        .filter(|start| !chunk.is_end_of_file || start + chunk.old_lines.len() == lines.len())
    }

    /// Recover a formatting-only gap without changing the bytes used for the
    /// anchor or the preimage. A second anchor at any existing matching tier
    /// would make this fallback unsafe, even if only one was chosen earlier.
    fn following_anchor_after_blank_lines(
        &self,
        chunk_index: usize,
        anchor_index: usize,
    ) -> Option<usize> {
        const MAX_BLANK_LINES: usize = 8;
        let chunk = &self.chunks[chunk_index];
        let context = chunk.change_context.as_ref()?;
        let lines = self.original_lines;
        if lines[anchor_index] != context || chunk.old_lines.first()?.trim().is_empty() {
            return None;
        }
        let start = anchor_index + 1;
        let blank_count = lines[start..]
            .iter()
            .take(MAX_BLANK_LINES + 1)
            .take_while(|line| line.trim_matches([' ', '\t']).is_empty())
            .count();
        if !(1..=MAX_BLANK_LINES).contains(&blank_count) {
            return None;
        }
        let start = start + blank_count;
        let end = start.checked_add(chunk.old_lines.len())?;
        if (chunk.is_end_of_file && end != lines.len())
            || lines.get(start..end)? != chunk.old_lines
            || seek_sequence::candidate_starts_at_any_tier(lines, std::slice::from_ref(context), 2)
                .as_slice() != [anchor_index]
        {
            return None;
        }
        Some(start)
    }

    fn context_not_found(&self, chunk_index: usize) -> ApplyPatchError {
        let chunk = &self.chunks[chunk_index];
        let path = self.path;
        let region =
            bounded_patch_mismatch_region(self.original_lines, chunk, chunk.change_context.as_slice());
        let note = region
            .as_ref()
            .map(|(_, closeness)| closeness.note())
            .unwrap_or_default();
        located_patch_mismatch(
            self.source(),
            chunk_index + 1,
            PatchContextMismatchKind::ContextNotFound,
            format!("Failed to find context in {path}{note}"),
            region.map(|(excerpt, _)| excerpt),
        )
    }

    fn not_following_anchor(&self, chunk_index: usize, position: usize) -> ApplyPatchError {
        let chunk = &self.chunks[chunk_index];
        let lines = self.original_lines;
        let path = self.path;
        let anchor = chunk.change_context.as_deref();
        let new_end = position.saturating_add(chunk.new_lines.len());
        let postimage_present = !chunk.new_lines.is_empty()
            && chunk.old_lines != chunk.new_lines
            && anchor == lines.get(position - 1).copied()
            && lines.get(position..new_end).is_some_and(|lines| lines == chunk.new_lines)
            && (!chunk.is_end_of_file || new_end == lines.len())
            && lines.iter().filter(|&&line| Some(line) == anchor).take(2).count() == 1;
        let guidance = if postimage_present {
            "The exact replacement already follows this unique anchor. No edit is needed at this site unless a different result was intended."
        } else {
            "Include intervening source as context or use a current codex-range."
        };
        located_patch_mismatch(
            self.source(),
            chunk_index + 1,
            PatchContextMismatchKind::ExpectedLinesNotFound,
            format!(
                "Expected lines must immediately follow the textual anchor in {path} at line {position}; no later sibling was searched. {guidance}"
            ),
            bounded_source_excerpt(
                lines,
                position.saturating_sub(1),
                position
                    .saturating_add(chunk.old_lines.len())
                    .min(lines.len()),
            ),
        )
    }

    /// The expected lines match nowhere in the file at any tier.
    fn lines_not_found(&self, chunk_index: usize) -> ApplyPatchError {
        let chunk = &self.chunks[chunk_index];
        let path = self.path;
        let region = bounded_patch_mismatch_region(self.original_lines, chunk, &chunk.old_lines);
        let note = region
            .as_ref()
            .map(|(_, closeness)| closeness.note())
            .unwrap_or_default();
        located_patch_mismatch(
            self.source(),
            chunk_index + 1,
            PatchContextMismatchKind::ExpectedLinesNotFound,
            format!("Failed to find expected lines in {path}{note}."),
            region.map(|(excerpt, _)| excerpt),
        )
    }
}
