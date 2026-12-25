//! Owns the bounded evidence that explains a rejected search string.

use crate::ApplyPatchError;
use crate::UpdateFileChunk;
use super::BASE_SEARCH_BYTES;
use super::MAX_OPERATIONS;
use super::SearchWork;
use super::is_literal_pair;
use super::parse_descriptor;

// Locating a rejected search string is diagnostic work on an already failed
// patch. Bound it so a refusal never costs more than the match it replaces.
const MAX_DETAIL_SOURCE_BYTES: usize = 8 * 1024 * 1024;

const MAX_DETAIL_NEEDLE_BYTES: usize = 256 * 1024;

const DETAIL_EXCERPT_BYTES: usize = 160;

const DETAIL_SITES: usize = 8;

const DETAIL_LINE_LIMIT: usize = 64;

const SITE_CONTEXT_BYTES: usize = 1024;

#[derive(Default)]
pub(crate) struct StaleLocations {
    rows: String,
    limited: bool,
}

impl StaleLocations {
    pub(crate) fn append_to(self, report: &mut String) {
        const LIMITED: &str = "\n[stale literal evidence limited by work or output budget]";
        let available = crate::MAX_CONFLICT_BYTES.saturating_sub(report.len());
        if !self.limited && self.rows.len() <= available {
            report.push_str(&self.rows);
        } else if available >= LIMITED.len() {
            // Preserve all original conflicts; append only complete ASCII rows.
            let limit = available - LIMITED.len();
            let end = if self.rows.len() <= limit {
                self.rows.len()
            } else {
                self.rows[..limit].rfind('\n').unwrap_or_default()
            };
            report.push_str(&self.rows[..end]);
            report.push_str(LIMITED);
        }
    }
}

const POSTIMAGE_OBSERVED: &str = "old absent; requested text observed (author, intent and commit unknown)";
const PREIMAGE_COUNT_ONLY: &str = "preimage count matches only";
const STALE_SITES_HEADING: &str =
    "\nStale guard; exact non-overlapping sites (1-based line:0-based bytes, end exclusive); no retry:";

// Guard failures are coalesced, but locations belong to individual literals.
// Run once on disk chunks after the independent checks, so diagnostic work
// cannot suppress an existing conflict or change the matching budget.
pub(crate) fn stale_sites(
    source: &str,
    current: &str,
    hunk: usize,
    chunks: &[UpdateFileChunk],
    work: &mut SearchWork<'_>,
    detail: &mut StaleLocations,
) -> Result<(), ApplyPatchError> {
    const MAX_BYTES: usize = 8 * 1024;
    if work.reported_guards.is_empty() {
        return Ok(());
    }
    // Even a very large source (which can raise the edit budget) may spend
    // at most the base allowance on stale diagnostics. No additional reads.
    work.remaining_bytes = work.remaining_bytes.min(BASE_SEARCH_BYTES);
    if detail.rows.len() >= MAX_BYTES {
        detail.limited = true;
        return Ok(());
    }
    let mut first = true;
    for (index, chunk) in chunks.iter().take(MAX_OPERATIONS).enumerate() {
        work.check_cancelled()?;
        if !work.try_spend(chunk.change_context.as_ref().map_or(0, String::len)) {
            detail.limited = true;
            break;
        }
        let Ok((expected, hash)) = parse_descriptor(chunk) else {
            continue;
        };
        if hash.matches(current) || expected == 0 || !is_literal_pair(chunk) {
            continue;
        }
        let removed = &chunk.old_lines[0];
        let added = &chunk.new_lines[0];
        // JSON escapes can consume six bytes per decoded ASCII byte.
        if removed.len().max(added.len()) > MAX_DETAIL_NEEDLE_BYTES * 6 + 2
            || !work.try_spend(removed.len() + added.len())
        {
            detail.limited = true;
            continue;
        }
        let (Ok(old), Ok(new)) = (
            serde_json::from_str::<String>(removed),
            serde_json::from_str::<String>(added),
        ) else {
            continue;
        };
        if old.is_empty() || old == new || old.len() > MAX_DETAIL_NEEDLE_BYTES {
            continue;
        }
        if !work.try_spend(source.len()) {
            detail.limited = true;
            break;
        }
        let mut matches = source.match_indices(old.as_str()).peekable();
        let postimage = matches.peek().is_none();
        if postimage {
            if new.len() > MAX_DETAIL_NEEDLE_BYTES || new.trim().len() < 32 {
                continue;
            }
            work.check_cancelled()?;
            if !work.try_spend(source.len()) {
                detail.limited = true;
                break;
            }
            matches = source.match_indices(new.as_str()).peekable();
        }
        // Charge a further pass for line numbers. Do not let matches in the
        // existing header excerpt crowd later sites out of the sample.
        if !work.try_spend(source.len()) {
            detail.limited = true;
            break;
        }
        let mut observed = 0usize;
        let (mut line, mut cursor) = (1, 0);
        let mut sites = Vec::new();
        for (start, matched) in matches {
            observed += 1;
            if observed > expected {
                break;
            }
            if observed.is_multiple_of(4096) {
                work.check_cancelled()?;
            }
            if sites.len() == DETAIL_SITES {
                continue;
            }
            line += source[cursor..start].matches('\n').count();
            cursor = start;
            if postimage
                || line > crate::PATCH_MISMATCH_MAX_LINES
                || start >= crate::PATCH_MISMATCH_MAX_BYTES + crate::PATCH_MISMATCH_MAX_LINES
            {
                let end = start + matched.len();
                sites.push(format!("L{line}:{start}..{end}"));
            }
        }
        if observed != expected || sites.is_empty() {
            continue;
        }
        let kind = if postimage {
            POSTIMAGE_OBSERVED
        } else {
            PREIMAGE_COUNT_ONLY
        };
        let mut row = String::new();
        if detail.rows.is_empty() {
            row.push_str(STALE_SITES_HEADING);
        }
        if first {
            row.push_str(&format!("\nHunk {hunk} observed_sha256:{current}"));
        }
        row.push_str(&format!(
            "\nChunk {} guard:{hash}: {kind}; {}/{expected} sites: {}",
            index + 1,
            sites.len(),
            sites.join(", ")
        ));
        if detail.rows.len() + row.len() > MAX_BYTES {
            detail.limited = true;
            break;
        }
        detail.rows.push_str(&row);
        first = false;
    }
    work.check_cancelled()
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

const CRLF_SOURCE_LF_SEARCH: &str = " The source uses CRLF line endings; the search string uses LF.";

/// Name the rejected search string and where it stops matching, so the
/// correction is one chunk instead of a fresh read of the whole file.
/// Diagnostic only: it never selects or widens a match.
pub(super) fn count_mismatch_detail(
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
            "{}; occurrences begin at source lines {}{}; nearby context for {}/{} sites: {}",
            short(),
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
        return Ok(format!("{}; not even its first character occurs in the source", short()));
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
        CRLF_SOURCE_LF_SEARCH
    } else {
        ""
    };
    Ok(format!(
        "{}; its first {matched} of {} bytes match the source up to line {line}, where the patch expects {:?} but the source continues {:?}.{line_endings}",
        short(),
        needle.len(),
        excerpt(&needle[matched..]),
        excerpt(&source[end..]),
    ))
}
