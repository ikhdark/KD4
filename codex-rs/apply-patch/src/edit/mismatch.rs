//! Build bounded mismatch evidence. Nearby locations are diagnostic, never edit targets.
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
use crate::UpdateFileChunk;
use crate::seek_sequence;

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

pub(super) fn patch_context_mismatch(
    source: PatchMismatchSource<'_>,
    chunk_ordinal: usize,
    chunk: &UpdateFileChunk,
    kind: PatchContextMismatchKind,
    message: String,
) -> ApplyPatchError {
    let excerpt = bounded_patch_mismatch_excerpt(source.original_lines, chunk);
    located_patch_mismatch(source, chunk_ordinal, kind, message, excerpt)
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
                .filter(|context| !context.starts_with("codex-range ")).map(String::as_str))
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
        .and_then(|context| context.strip_prefix("codex-range "))
        .and_then(|handle| handle.split_once(" sha256:").map(|(_, hash)| hash))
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

/// How a chunk's diagnostic region relates to the lines it expected.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RegionCloseness {
    /// Where the expected lines first diverge from their best partial match,
    /// or a line that matches one of them uniquely.
    Located,
    /// The chunk's replacement lines already match current lines `start..end`.
    AlreadyApplied { start: usize, end: usize },
    /// Current lines `start..end` match after lossy textual normalization.
    Rewrapped { start: usize, end: usize },
    /// Current lines `start..end` hold the expected text; only blank lines differ.
    BlankLines { start: usize, end: usize },
    /// The line most similar to an expected line, ahead of every other line.
    Similar { line: usize },
}

impl RegionCloseness {
    /// A parenthetical naming the region, for the failure message.
    pub(super) fn note(&self) -> String {
        match *self {
            Self::Located => String::new(),
            Self::AlreadyApplied { start, end } if end - start == 1 => format!(
                " (the chunk's replacement lines already match current line {}; the change may already be applied)",
                start + 1
            ),
            Self::AlreadyApplied { start, end } => format!(
                " (the chunk's replacement lines already match current lines {}-{end}; the change may already be applied)",
                start + 1
            ),
            Self::Rewrapped { start, end } if end - start == 1 => format!(
                " (current line {} is a possible textual match after ignoring whitespace and trailing commas; inspect before editing)",
                start + 1
            ),
            Self::Rewrapped { start, end } => format!(
                " (current lines {}-{end} are a possible textual match after ignoring whitespace and trailing commas; inspect before editing)",
                start + 1
            ),
            Self::BlankLines { start, end } if end - start == 1 => format!(
                " (current line {} holds the expected text; only blank lines differ. A blank patch line is context that must exist in the source: remove it or copy the source's blank lines exactly)",
                start + 1
            ),
            Self::BlankLines { start, end } => format!(
                " (current lines {}-{end} hold the expected text; only blank lines differ. A blank patch line is context that must exist in the source: remove it or copy the source's blank lines exactly)",
                start + 1
            ),
            Self::Similar { line } => format!(
                " (line {} is the closest current line and is shown below)",
                line + 1
            ),
        }
    }
}

/// The current region closest to `expected` lines that match nowhere, checked
/// in order: the chunk's replacement lines already present, a textual match
/// after lossy normalization, the established mismatch excerpt, then the most
/// similar line. Each tier is bounded and never chooses between equally close
/// regions.
pub(super) fn bounded_patch_mismatch_region(
    original_lines: &[&str],
    chunk: &UpdateFileChunk,
    expected: &[String],
) -> Option<((usize, usize, String), RegionCloseness)> {
    let region = |start: usize, end: usize, closeness| {
        bounded_source_excerpt(original_lines, start, end).map(|excerpt| (excerpt, closeness))
    };
    if let Some(start) = already_applied_start(original_lines, chunk) {
        let end = start + chunk.new_lines.len();
        return region(start, end, RegionCloseness::AlreadyApplied { start, end });
    }
    if let Some((start, end)) = rewrapped_region(original_lines, expected) {
        // Identical text lines are not reformatted code; name the blank lines.
        let current = original_lines[start..end].iter().copied().filter(|line| !line.trim().is_empty());
        let expected = expected.iter().map(String::as_str).filter(|line| !line.trim().is_empty());
        let closeness = if current.eq(expected) {
            RegionCloseness::BlankLines { start, end }
        } else {
            RegionCloseness::Rewrapped { start, end }
        };
        return region(start, end, closeness);
    }
    if let Some(excerpt) = bounded_patch_mismatch_excerpt(original_lines, chunk) {
        return Some((excerpt, RegionCloseness::Located));
    }
    let line = most_similar_line(original_lines, expected)?;
    region(line, line + 1, RegionCloseness::Similar { line })
}

/// Where the chunk's replacement lines match uniquely, when they contain text
/// that its expected lines lack.
fn already_applied_start(original_lines: &[&str], chunk: &UpdateFileChunk) -> Option<usize> {
    let old_lines = chunk
        .old_lines
        .iter()
        .collect::<std::collections::HashSet<_>>();
    let adds_text = chunk
        .new_lines
        .iter()
        .any(|line| !line.trim().is_empty() && !old_lines.contains(line));
    // A missing textual anchor is not evidence that the same replacement
    // elsewhere in the file belongs to this site.
    if chunk.change_context.is_some() || !adds_text || patch_mismatch_budget_exceeded(original_lines, /*passes*/ 1) {
        return None;
    }
    seek_sequence::seek_sequence(
        original_lines,
        &chunk.new_lines,
        0,
        chunk.is_end_of_file,
        /*anchored*/ false,
    )
    .ok()
    .flatten()
    // Normalization can locate context, but cannot establish that requested
    // replacement bytes (including indentation and punctuation) are present.
    .filter(|&start| original_lines[start..start + chunk.new_lines.len()] == chunk.new_lines)
}

/// The one current region whose code equals the code of `expected` apart from
/// formatting (whitespace, line breaks, and a trailing comma before a closing
/// bracket), unless its lines already equal `expected` up to surrounding
/// whitespace.
fn rewrapped_region(original_lines: &[&str], expected: &[String]) -> Option<(usize, usize)> {
    if patch_mismatch_budget_exceeded(original_lines, /*passes*/ 1) {
        return None;
    }
    let (text, starts) = formatting_free_text(original_lines);
    let (target, _) = formatting_free_text(expected);
    if target.is_empty() {
        return None;
    }
    // Overlapping occurrences count too; only those on line boundaries are
    // regions. Bound the search where the target occurs inside many lines.
    let mut searches = 1024usize;
    let mut found = None;
    let mut from = 0;
    while let Some(relative) = text.get(from..).and_then(|rest| rest.find(target.as_str())) {
        searches = searches.checked_sub(1)?;
        let offset = from + relative;
        from = offset + text[offset..].chars().next().map_or(1, char::len_utf8);
        let first = starts.partition_point(|&start| start < offset);
        let end = starts.partition_point(|&start| start < offset + target.len());
        if starts.get(first) != Some(&offset) || starts.get(end) != Some(&(offset + target.len())) {
            continue;
        }
        // Lines without code share the next line's start; begin at the line
        // that holds code.
        let mut start = first;
        while starts.get(start + 1) == Some(&offset) {
            start += 1;
        }
        if found.replace((start, end)).is_some() {
            return None;
        }
    }
    let (start, end) = found?;
    // Equal lines up to surrounding whitespace already match a seek tier, so
    // formatting is not why the chunk failed.
    let same_lines = end - start == expected.len()
        && original_lines[start..end]
            .iter()
            .zip(expected)
            .all(|(current, expected)| current.trim() == expected.trim());
    (!same_lines).then_some((start, end))
}

/// `lines` without whitespace or a comma before a closing bracket, as one
/// string, with the offset in it where each line and the end begin.
fn formatting_free_text(lines: &[impl AsRef<str>]) -> (String, Vec<usize>) {
    let mut text = String::new();
    let mut starts = Vec::with_capacity(lines.len() + 1);
    for line in lines {
        let mut start = None;
        for character in line.as_ref().chars().filter(|character| !character.is_whitespace()) {
            // Formatters add a trailing comma when they wrap a list.
            if matches!(character, ')' | ']' | '}') && text.ends_with(',') {
                text.pop();
            }
            start.get_or_insert(text.len());
            text.push(character);
        }
        starts.push(start.unwrap_or(text.len()));
    }
    starts.push(text.len());
    // A comma removed for a later line moves the boundary before that line.
    for index in (0..lines.len()).rev() {
        starts[index] = starts[index].min(starts[index + 1]);
    }
    (text, starts)
}

/// The line most similar to an expected line by character-bigram Dice
/// coefficient, when that is at least 0.7 and ahead of every other line by at
/// least 0.05.
fn most_similar_line(original_lines: &[&str], expected: &[String]) -> Option<usize> {
    // Shorter lines, such as braces, carry too little text to compare; the
    // longest expected lines are the most distinctive.
    const MIN_CHARS: usize = 8;
    const MAX_PROBES: usize = 8;
    let bigrams = |line: &str| {
        let characters = line.trim().chars().collect::<Vec<_>>();
        let mut pairs = characters
            .windows(2)
            .map(|pair| (pair[0], pair[1]))
            .collect::<Vec<_>>();
        pairs.sort_unstable();
        pairs
    };
    let mut probes = expected
        .iter()
        .map(|line| line.trim())
        .filter(|line| line.chars().count() >= MIN_CHARS)
        .collect::<Vec<_>>();
    probes.sort_unstable_by(|left, right| right.len().cmp(&left.len()).then(left.cmp(right)));
    probes.dedup();
    probes.truncate(MAX_PROBES);
    if probes.is_empty() || patch_mismatch_budget_exceeded(original_lines, probes.len()) {
        return None;
    }
    let probes = probes.into_iter().map(bigrams).collect::<Vec<_>>();
    let mut best: Option<(f64, usize)> = None;
    let mut runner_up = 0.0f64;
    for (index, line) in original_lines.iter().enumerate() {
        if line.trim().chars().count() < MIN_CHARS {
            continue;
        }
        let current = bigrams(line);
        let score = probes
            .iter()
            .map(|probe| bigram_dice(probe, &current))
            .fold(0.0, f64::max);
        match best {
            Some((top, _)) if score <= top => runner_up = runner_up.max(score),
            _ => {
                if let Some((top, _)) = best {
                    runner_up = runner_up.max(top);
                }
                best = Some((score, index));
            }
        }
    }
    let (score, line) = best?;
    (score >= 0.7 && score - runner_up >= 0.05).then_some(line)
}

/// Dice coefficient of two sorted bigram multisets.
fn bigram_dice(left: &[(char, char)], right: &[(char, char)]) -> f64 {
    let (mut left_index, mut right_index, mut common) = (0, 0, 0usize);
    while left_index < left.len() && right_index < right.len() {
        match left[left_index].cmp(&right[right_index]) {
            std::cmp::Ordering::Less => left_index += 1,
            std::cmp::Ordering::Greater => right_index += 1,
            std::cmp::Ordering::Equal => {
                common += 1;
                left_index += 1;
                right_index += 1;
            }
        }
    }
    let total = left.len() + right.len();
    if total == 0 {
        return 0.0;
    }
    (2 * common) as f64 / total as f64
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
