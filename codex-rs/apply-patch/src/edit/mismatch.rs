//! Build bounded mismatch evidence. Nearby locations are diagnostic, never edit targets.
mod closest_region;

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fmt::Write as _;

use codex_utils_path_uri::PathUri;
use sha2::Digest;
use sha2::Sha256;

use crate::ApplyPatchError;
use crate::PatchCandidateLocation;
use crate::PatchContextMismatch;
use crate::PatchContextMismatchKind;
use crate::SourceHashRef;
use crate::parser;
use crate::UpdateFileChunk;
use crate::seek_sequence;
pub(super) use closest_region::bounded_patch_mismatch_region;

const PATCH_MISMATCH_CONTEXT_LINES: usize = 3;
pub(crate) const PATCH_MISMATCH_MAX_LINES: usize = 20;
pub(crate) const PATCH_MISMATCH_MAX_BYTES: usize = 4 * 1024;

pub(crate) fn bounded_expected_lines<'a>(lines: impl Iterator<Item = &'a str>) -> String {
    const TRUNCATED: &str = "\n[expected lines truncated; reread the full target region]";
    let mut rendered = String::new();
    for (index, line) in lines.enumerate() {
        let separator_bytes = usize::from(index > 0);
        let remaining = PATCH_MISMATCH_MAX_BYTES
            .saturating_sub(rendered.len() + separator_bytes + TRUNCATED.len());
        if index >= PATCH_MISMATCH_MAX_LINES || remaining == 0 {
            rendered.push_str(TRUNCATED);
            break;
        }
        if index > 0 {
            rendered.push('\n');
        }
        rendered.push_str(&line[..line.floor_char_boundary(remaining)]);
        if line.len() > remaining {
            rendered.push_str(TRUNCATED);
            break;
        }
    }
    rendered
}

pub(super) struct PatchMismatchSource<'a> {
    pub(super) original_lines: &'a [&'a str],
    pub(super) original_contents: &'a str,
    pub(super) chunks: &'a [UpdateFileChunk],
    pub(super) path: &'a PathUri,
    pub(super) hunk_ordinal: Option<usize>,
    pub(super) source_hash: &'a std::cell::OnceCell<String>,
}

pub(super) fn expected_lines_mismatch(
    source: PatchMismatchSource<'_>,
    chunk_ordinal: usize,
    chunk: &UpdateFileChunk,
    message: String,
) -> ApplyPatchError {
    let excerpt = bounded_patch_mismatch_excerpt(source.original_lines, chunk);
    located_patch_mismatch(source, chunk_ordinal, PatchContextMismatchKind::ExpectedLinesNotFound, message, excerpt)
}

pub(super) fn located_patch_mismatch(
    source: PatchMismatchSource<'_>,
    chunk_ordinal: usize,
    kind: PatchContextMismatchKind,
    message: String,
    excerpt: Option<(usize, usize, String)>,
) -> ApplyPatchError {
    let chunk = source.chunks.get(chunk_ordinal.saturating_sub(1));
    let expected_excerpt = chunk.map(|chunk| {
        if kind == PatchContextMismatchKind::ContextNotFound || chunk.old_lines.is_empty() {
            bounded_expected_lines(chunk.change_context.iter()
                .filter(|context| parser::form_arguments(context, parser::RANGE_FORM).is_none()).map(String::as_str))
        } else { bounded_expected_lines(chunk.old_lines.iter().map(String::as_str)) }
    }).unwrap_or_default();
    let Some(hunk_ordinal) = source.hunk_ordinal else {
        return ApplyPatchError::ComputeReplacements(if matches!(
            kind, PatchContextMismatchKind::ContextNotFound | PatchContextMismatchKind::ExpectedLinesNotFound
        ) && !expected_excerpt.is_empty() {
            format!("{message}\nExpected excerpt (bounded):\n{expected_excerpt}")
        } else {
            message
        });
    };
    let (current_line_start, current_line_end, current_excerpt) = excerpt.unwrap_or_default();
    let current_content_sha256 = source.source_hash
        .get_or_init(|| hex::encode(Sha256::digest(source.original_contents.as_bytes())))
        .clone();
    let expected_source_sha256 = chunk.and_then(|chunk| chunk.change_context.as_deref())
        .and_then(|context| parser::form_arguments(context, parser::RANGE_FORM))
        .and_then(|handle| handle.split_once(SourceHashRef::FIELD).map(|(_, hash)| hash))
        // As supplied (a prefix or the full hash); `current_content_sha256` is the full one.
        .and_then(|hash| SourceHashRef::parse(hash).ok())
        .map(|hash| hash.to_string());
    let candidate_locations = (current_line_start != 0).then_some(PatchCandidateLocation {
        line_start: current_line_start, line_end: current_line_end, advisory_only: true,
    }).into_iter().collect();
    ApplyPatchError::PatchContextMismatch(PatchContextMismatch {
        kind,
        hunk_ordinal,
        chunk_ordinal,
        canonical_path: source.path.to_string(),
        current_content_sha256,
        current_line_start,
        current_line_end,
        current_excerpt,
        expected_excerpt,
        expected_source_sha256,
        candidate_locations,
        message,
        edits_result_of_hunk: None,
    })
}

fn bounded_patch_mismatch_excerpt(
    original_lines: &[&str],
    chunk: &UpdateFileChunk,
) -> Option<(usize, usize, String)> {
    if let Some(excerpt) = bounded_exact_patch_mismatch_excerpt(original_lines, chunk) {
        return Some(excerpt);
    }
    // Diagnostics use the patcher's matching tiers, but never guess between
    // duplicate anchors. Bound fallback work independently of the exact pass.
    let probes = chunk.old_lines.len().saturating_add(1);
    if patch_mismatch_budget_exceeded(original_lines, probes) {
        return None;
    }
    for line in chunk
        .old_lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .chain(chunk.change_context.iter())
    {
        if let Ok(Some(index)) = seek_sequence::seek_sequence(
            original_lines,
            std::slice::from_ref(line),
            0,
            false,
            false,
        ) {
            return bounded_source_excerpt(original_lines, index, index + 1);
        }
    }
    None
}

/// Whether `passes` scans of the source exceed the diagnostic work budget.
fn patch_mismatch_budget_exceeded(original_lines: &[&str], passes: usize) -> bool {
    original_lines.len().saturating_mul(passes) > 64 * 1024
        || original_lines
            .iter()
            .map(|line| line.len())
            .sum::<usize>()
            .saturating_mul(passes)
            > 4 * 1024 * 1024
}

fn bounded_exact_patch_mismatch_excerpt(
    original_lines: &[&str],
    chunk: &UpdateFileChunk,
) -> Option<(usize, usize, String)> {
    if original_lines.is_empty() {
        return None;
    }
    // Old-line offsets describe contiguous source, including blank lines.
    // Located textual-anchor failures supply their own bounded excerpt rather
    // than inferring a diagnostic location from a later sibling's old lines.
    let expected = if chunk.old_lines.is_empty() {
        std::slice::from_ref(chunk.change_context.as_ref()?)
    } else {
        chunk.old_lines.as_slice()
    };
    // A candidate start scores one per expected line equal to the current line
    // it aligns with. One pass over the source finds every equal pair, so a
    // long chunk does not cost a pass per expected line; blank expected lines
    // score but do not propose candidates.
    if original_lines.iter().map(|line| line.len()).sum::<usize>() > 16 * 1024 * 1024 {
        return None;
    }
    let mut expected_offsets = HashMap::<&str, Vec<usize>>::new();
    for (offset, line) in expected.iter().enumerate() {
        if !line.is_empty() {
            expected_offsets
                .entry(line.as_str())
                .or_default()
                .push(offset);
        }
    }
    let mut votes = 256 * 1024usize;
    let mut candidate_scores = BTreeMap::<usize, usize>::new();
    for (current_index, current_line) in original_lines.iter().enumerate() {
        let Some(offsets) = expected_offsets.get(current_line) else {
            continue;
        };
        for &offset in offsets {
            if let Some(start) = current_index.checked_sub(offset) {
                votes = votes.checked_sub(1)?;
                *candidate_scores.entry(start).or_default() += 1;
            }
        }
    }
    let blank_offsets = expected
        .iter()
        .enumerate()
        .filter_map(|(offset, line)| line.is_empty().then_some(offset))
        .collect::<Vec<_>>();
    if !blank_offsets.is_empty() {
        for (start, score) in &mut candidate_scores {
            votes = votes.checked_sub(blank_offsets.len())?;
            *score += blank_offsets
                .iter()
                .filter(|offset| {
                    original_lines
                        .get(*start + **offset)
                        .is_some_and(|line| line.is_empty())
                })
                .count();
        }
    }
    let best_score = candidate_scores.values().copied().max()?;
    let best = candidate_scores
        .into_iter()
        .filter_map(|(start, score)| (score == best_score).then_some(start))
        .collect::<Vec<_>>();
    let candidate_start = match best.as_slice() {
        [only] => *only,
        // Context leads with the line its author located, so when an insertion
        // displaces the rest of a chunk, only the true site keeps that anchor.
        // Identical candidates stay ambiguous.
        tied => {
            let (anchor_offset, anchor) = expected
                .iter()
                .enumerate()
                .find(|(_, line)| !line.is_empty())?;
            let mut anchored = tied
                .iter()
                .copied()
                .filter(|start| original_lines.get(start + anchor_offset).copied() == Some(anchor.as_str()));
            let start = anchored.next()?;
            if anchored.next().is_some() {
                return None;
            }
            start
        }
    };
    let mismatch = expected
        .iter()
        .enumerate()
        .find_map(|(offset, line)| {
            (original_lines.get(candidate_start + offset).copied() != Some(line.as_str()))
                .then_some(candidate_start + offset)
        })
        .unwrap_or(candidate_start)
        .min(original_lines.len() - 1);
    bounded_source_excerpt(original_lines, mismatch, mismatch + 1)
}

pub(super) fn bounded_source_excerpt(
    original_lines: &[&str],
    candidate_start: usize,
    expected_end: usize,
) -> Option<(usize, usize, String)> {
    const OMITTED: &str = "[some context omitted]";
    const PARTIAL: &str = " [line truncated]";
    let target = candidate_start.min(original_lines.len().checked_sub(1)?);
    let start_limit = target.saturating_sub(PATCH_MISMATCH_CONTEXT_LINES);
    let desired_end = expected_end.max(target + 1)
        .saturating_add(PATCH_MISMATCH_CONTEXT_LINES)
        .min(original_lines.len());
    let end_limit = desired_end.min(start_limit + PATCH_MISMATCH_MAX_LINES);
    let budget = PATCH_MISMATCH_MAX_BYTES - 2 * (OMITTED.len() + 1);
    let mut rendered = format!("{:>6} | ", target + 1);
    let line = &original_lines[target];
    let remaining = budget - rendered.len();
    if line.len() > remaining {
        rendered.push_str(&line[..line.floor_char_boundary(remaining - PARTIAL.len())]);
        rendered.push_str(PARTIAL);
    } else {
        rendered.push_str(line);
    }

    let mut end = target + 1;
    for line in &original_lines[end..end_limit] {
        let prefix = format!("\n{:>6} | ", end + 1);
        if rendered.len().saturating_add(prefix.len()).saturating_add(line.len()) > budget {
            break;
        }
        rendered.push_str(&prefix);
        rendered.push_str(line);
        end += 1;
    }

    let mut start = target;
    let mut before = Vec::new();
    let mut bytes = rendered.len();
    while start > start_limit {
        let prefix = format!("{start:>6} | ");
        let line = &original_lines[start - 1];
        bytes = bytes.saturating_add(prefix.len()).saturating_add(line.len()).saturating_add(1);
        if bytes > budget {
            break;
        }
        before.push((prefix, line));
        start -= 1;
    }
    let mut excerpt = String::new();
    if start > start_limit {
        let _ = writeln!(excerpt, "{OMITTED}");
    }
    for (prefix, line) in before.into_iter().rev() {
        let _ = writeln!(excerpt, "{prefix}{line}");
    }
    excerpt.push_str(&rendered);
    if end < desired_end {
        let _ = write!(excerpt, "\n{OMITTED}");
    }
    Some((start + 1, end, excerpt))
}
