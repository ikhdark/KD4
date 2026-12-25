//! Resolve ambiguous sites against the rest of the hunk or report bounded candidates.
use super::Ambiguity;
use super::ChunkCursor;
use super::ChunkFlow;
use super::ChunkMatcher;
use super::ChunkSite;
use super::Pass;
use crate::ApplyPatchError;
use crate::PatchCandidateLocation;
use crate::PatchContextMismatchKind;
use crate::edit::materialize_line_edits;
use crate::SourceHashRef;
use crate::edit::mismatch::bounded_source_excerpt;
use crate::edit::mismatch::located_patch_mismatch;
use crate::parser::CHANGE_CONTEXT_MARKER;
use crate::parser::RANGE_FORM;
use crate::seek_sequence;

/// Candidate sites tried when an unanchored search is ambiguous. Each costs one
/// pass over the hunk's remaining chunks against the same snapshot.
const DISAMBIGUATION_CANDIDATE_LIMIT: usize = 8;
/// Candidate line numbers listed in an ambiguity report.
const AMBIGUITY_REPORT_LIMIT: usize = 16;
/// Candidates rendered with a revision-bound anchor and source excerpt.
const AMBIGUITY_EXCERPT_LIMIT: usize = 4;

const NO_CONSISTENT_CANDIDATE: &str =
    " No candidate lets this chunk and the rest of this hunk apply; check each excerpt.";
const RECONCILE_ONE_CANDIDATE: &str =
    " Reconcile one candidate against current source. Where a full revision-bound range is shown, preserve unchanged context within it:";

fn ambiguous_match(
    strictness: impl std::fmt::Display,
    line_list: impl std::fmt::Display,
    path: impl std::fmt::Display,
) -> String {
    format!("Ambiguous {strictness} match at lines {line_list}; add more context to select one location in {path}.")
}

fn out_of_order_match(
    subject: &str,
    path: impl std::fmt::Display,
    after: impl std::fmt::Display,
    verb: &str,
    line_list: impl std::fmt::Display,
    strictness: impl std::fmt::Display,
) -> String {
    format!("Failed to find {subject} in {path} after line {after}, where the previous chunk matched; earlier in the file {verb} at lines {line_list} ({strictness} match). A chunk listed out of file order must match one location; add more context to select one location.")
}

fn consistent_candidates(noun: &str, lines: impl std::fmt::Display, verb: &str) -> String {
    format!(" Only {noun} {lines} {verb} this chunk and the rest of this hunk apply.")
}

fn anchor_location_only(line: usize) -> String {
    format!("\nTextual anchor at line {line} (location only; the expected body does not follow):\n")
}

fn candidates_without_excerpts(omitted: usize) -> String {
    format!("\n[{omitted} more candidates are listed above without excerpts]")
}

impl<'a> ChunkMatcher<'a, '_> {
    /// An unanchored search matched several sites. Each candidate is tried with
    /// the rest of the hunk against the same snapshot, in listed order first;
    /// only when no candidate fits that order may later chunks be relocated.
    /// When exactly one candidate lets every remaining chunk apply, or all that
    /// do write the same bytes, the listed chunks select it; otherwise report
    /// every candidate.
    pub(super) fn disambiguate(
        &self,
        chunk_index: usize,
        cursor: &mut ChunkCursor,
        ambiguity: &Ambiguity<'a>,
    ) -> std::result::Result<ChunkFlow, ApplyPatchError> {
        let candidates = self.candidate_starts(ambiguity);
        let chunk = &self.chunks[chunk_index];
        if candidates.len() > DISAMBIGUATION_CANDIDATE_LIMIT {
            // A repeated anchor alone may exceed the trial budget even though
            // the anchor and its contiguous preimage identify exactly one site.
            // Rule out even normalized alternatives before accepting an exact site.
            if ambiguity.context && !chunk.old_lines.is_empty() {
                let pattern = ambiguity.pattern.iter().chain(&chunk.old_lines).cloned().collect::<Vec<_>>();
                let lines = &self.original_lines[ambiguity.start..];
                let sites = seek_sequence::candidate_starts_at_any_tier(lines, &pattern, 2);
                if let [offset] = sites.as_slice()
                    && lines[*offset..*offset + pattern.len()] == pattern
                {
                    let anchor = ambiguity.start + offset;
                    if !chunk.is_end_of_file || anchor + pattern.len() == self.original_lines.len() {
                        self.place(chunk_index, ChunkSite { anchor: Some(anchor), start: anchor + 1 }, cursor, false)?;
                        return Ok(ChunkFlow::Next);
                    }
                }
            }
            return Err(self.ambiguous_error(chunk_index, ambiguity, &candidates, None));
        }
        let mut placed = Vec::new();
        // Removed lines must match exact bytes, but that exactness never
        // chooses a location: a candidate that rejects this chunk's own edit
        // leaves the ambiguity unresolved.
        let mut placed_everywhere = true;
        for &candidate in &candidates {
            let site = if !ambiguity.context {
                Some(ChunkSite {
                    anchor: None,
                    start: candidate,
                })
            } else if chunk.old_lines.is_empty() {
                Some(ChunkSite {
                    anchor: Some(candidate),
                    start: candidate + 1,
                })
            } else {
                // An anchor whose old lines do not follow it is not a site.
                self.following_anchor(chunk_index, candidate)
                    .map(|start| ChunkSite {
                        anchor: Some(candidate),
                        start,
                    })
            };
            let Some(site) = site else {
                continue;
            };
            let mut trial = cursor.clone();
            if self
                .place(chunk_index, site, &mut trial, /*relocated*/ false)
                .is_ok()
            {
                placed.push((candidate, trial));
            } else {
                placed_everywhere = false;
            }
        }
        let mut consistent = Vec::new();
        for pass in [Pass::InOrder, Pass::Relocating] {
            let mut viable = placed
                .iter()
                .filter_map(|(candidate, placed)| {
                    let mut trial = placed.clone();
                    self.match_from(chunk_index + 1, &mut trial, pass)
                        .is_ok()
                        .then_some((*candidate, trial))
                })
                .collect::<Vec<_>>();
            if viable.is_empty() {
                continue;
            }
            if placed_everywhere && self.write_same_bytes(&viable) {
                let (_, trial) = viable.swap_remove(0);
                *cursor = trial;
                return Ok(ChunkFlow::Finished);
            }
            consistent = viable.into_iter().map(|(candidate, _)| candidate).collect();
            break;
        }
        Err(self.ambiguous_error(chunk_index, ambiguity, &candidates, Some(&consistent)))
    }

    /// Whether every trial writes the same bytes.
    fn write_same_bytes(&self, trials: &[(usize, ChunkCursor)]) -> bool {
        let Some(((_, first), rest)) = trials.split_first() else {
            return false;
        };
        if rest.is_empty() {
            return true;
        }
        // Compare exactly the bytes publication would produce, not whether a
        // line was kept or inserted. Keep at most two materializations live.
        let materialize = |trial: &ChunkCursor| {
            materialize_line_edits(
                self.source,
                self.preserve_bom,
                trial.sorted().into_iter().map(|edit| {
                    (edit.start, edit.old_len, edit.new_lines.as_slice())
                }),
            )
        };
        let output = materialize(first);
        rest.iter().all(|(_, trial)| materialize(trial) == output)
    }

    /// Zero-based candidate starts for an ambiguous search, one past the report
    /// limit so the report can say that more exist.
    pub(super) fn candidate_starts(&self, ambiguity: &Ambiguity<'_>) -> Vec<usize> {
        let mut candidates = seek_sequence::ambiguous_candidates(
            self.original_lines,
            ambiguity.pattern,
            ambiguity.start,
            ambiguity.eof,
            &ambiguity.error,
            AMBIGUITY_REPORT_LIMIT + 1,
        );
        if candidates.len() < 2 {
            // Never report fewer candidates than the search found.
            candidates = vec![
                ambiguity.error.first_line - 1,
                ambiguity.error.second_line - 1,
            ];
        }
        candidates
    }

    pub(super) fn ambiguous_error(
        &self,
        chunk_index: usize,
        ambiguity: &Ambiguity<'_>,
        candidates: &[usize],
        consistent: Option<&[usize]>,
    ) -> ApplyPatchError {
        let path = self.path;
        let lines = self.original_lines;
        let strictness = ambiguity.error.strictness;
        let truncated = candidates.len() > AMBIGUITY_REPORT_LIMIT;
        let listed = &candidates[..candidates.len().min(AMBIGUITY_REPORT_LIMIT)];
        let line_list = line_number_list(listed, truncated);
        let mut message = match ambiguity.out_of_order_after {
            None => ambiguous_match(strictness, line_list, path),
            Some(after) => {
                let (subject, verb) = if ambiguity.context {
                    ("the textual anchor", "it matches")
                } else {
                    ("expected lines", "they match")
                };
                out_of_order_match(subject, path, after, verb, line_list, strictness)
            }
        };
        match consistent {
            Some([]) => message.push_str(
                NO_CONSISTENT_CANDIDATE,
            ),
            Some(consistent) if consistent.len() < candidates.len() => {
                let verb = if consistent.len() == 1 { "lets" } else { "let" };
                message.push_str(&consistent_candidates(if consistent.len() == 1 { "line" } else { "lines" }, line_number_list(consistent, /*truncated*/ false), verb));
            }
            _ => {}
        }
        message.push_str(
            RECONCILE_ONE_CANDIDATE,
        );
        // Render the candidates consistent with the rest of the hunk first.
        let mut rendered = consistent
            .unwrap_or_default()
            .iter()
            .chain(listed)
            .copied()
            .collect::<Vec<_>>();
        let mut seen = std::collections::BTreeSet::new();
        rendered.retain(|candidate| seen.insert(*candidate));
        let hash = self.source_hash();
        let range_end = |start| {
            if !ambiguity.context {
                return Some(start + ambiguity.pattern.len());
            }
            let chunk = &self.chunks[chunk_index];
            if chunk.old_lines.is_empty() {
                // Preserve the anchor as context for an insertion after it.
                return Some(start + 1);
            }
            Some(self.following_anchor(chunk_index, start)? + chunk.old_lines.len())
        };
        for &start in rendered.iter().take(AMBIGUITY_EXCERPT_LIMIT) {
            let end = if let Some(end) = range_end(start) {
                message.push_str(&format!("\n{CHANGE_CONTEXT_MARKER}{RANGE_FORM} {}:{end}{}{hash}\n", start + 1, SourceHashRef::FIELD));
                end
            } else {
                message.push_str(&anchor_location_only(start + 1));
                start + 1
            };
            if let Some((_, _, excerpt)) = bounded_source_excerpt(lines, start, end) {
                message.push_str(&excerpt);
            }
        }
        if rendered.len() > AMBIGUITY_EXCERPT_LIMIT {
            message.push_str(&candidates_without_excerpts(rendered.len() - AMBIGUITY_EXCERPT_LIMIT));
        }
        let first = rendered.first().copied().unwrap_or_default();
        let mut error = located_patch_mismatch(
            self.source(),
            chunk_index + 1,
            PatchContextMismatchKind::AmbiguousMatch,
            message,
            bounded_source_excerpt(lines, first, first + 1),
        );
        if let ApplyPatchError::PatchContextMismatch(mismatch) = &mut error {
            mismatch.candidate_locations = rendered.iter().take(AMBIGUITY_EXCERPT_LIMIT)
                .map(|&start| PatchCandidateLocation {
                    line_start: start + 1, line_end: range_end(start).unwrap_or(start + 1), advisory_only: true,
                }).collect();
        }
        error
    }
}

/// One-based line numbers for zero-based starts: "4", "4 and 7", "4, 7 and 9".
fn line_number_list(starts: &[usize], truncated: bool) -> String {
    let numbers = starts
        .iter()
        .map(|start| (start + 1).to_string())
        .collect::<Vec<_>>();
    match (numbers.as_slice(), truncated) {
        ([], _) => String::new(),
        (numbers, true) => format!("{} and more", numbers.join(", ")),
        ([only], false) => only.clone(),
        ([init @ .., last], false) => format!("{} and {last}", init.join(", ")),
    }
}
