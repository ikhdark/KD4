//! Owns the search for the current region closest to lines that no longer match.

use crate::UpdateFileChunk;
use crate::seek_sequence;
use super::bounded_patch_mismatch_excerpt;
use super::bounded_source_excerpt;
use super::patch_mismatch_budget_exceeded;

/// How a chunk's diagnostic region relates to the lines it expected.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::edit) enum RegionCloseness {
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
    pub(in crate::edit) fn note(&self) -> String {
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
pub(in crate::edit) fn bounded_patch_mismatch_region(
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
