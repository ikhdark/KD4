//! Owns the recovery pages of a truncated cell.

use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalToolResult;
use codex_tools::ToolProjectionInclusion;
use codex_tools::ToolProjectionSection;
use serde_json::Value;

use crate::tools::registry::output_projection::fragments::canonical_line_ranges;

/// Room a truncated-cell recovery page leaves in a default cell for the read
/// result's envelope and the script's own status lines.
const CELL_RECOVERY_PAGE_RESERVE_TOKENS: usize = 2_000;

/// Pages one `cell_recovery` read delivers together: a nested result keeps 4/5
/// of the exec ceiling, less the reserve for its envelope. A notice names at
/// most this many and leaves the rest to `continuation`.
const CELL_RECOVERY_MAX_PAGES: usize = {
    let pages = (codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL * 4 / 5
        - CELL_RECOVERY_PAGE_RESERVE_TOKENS)
        / (codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL
            - CELL_RECOVERY_PAGE_RESERVE_TOKENS);
    if pages == 0 { 1 } else { pages }
};

/// What a truncated cell left out, as the retained artifact addresses it.
pub(in crate::tools::registry::output_projection) struct CellGap<'a> {
    pub(in crate::tools::registry::output_projection) visible_output_truncated: bool,
    pub(in crate::tools::registry::output_projection) pages: Option<CellRecoveryPages>,
    pub(in crate::tools::registry::output_projection) missing_selector: Option<&'a Value>,
    pub(in crate::tools::registry::output_projection) canonical_bytes: u64,
}

impl CellGap<'_> {
    // A carrier, an inline truncation and a deferred host notice must all
    // address the same retained gap, not guess coordinates from visible text.
    pub(in crate::tools::registry::output_projection) fn cell_recovery(&self, id: &str) -> Value {
        let selector = if self.pages.is_some() {
            cell_recovery_section_selector(CELL_RECOVERY_START)
        } else {
            let mut selector = self.missing_selector.cloned().unwrap_or_else(|| {
                serde_json::json!({"kind":"bytes","start":0,"end":self.canonical_bytes.min(4096)})
            });
            // `ranges` is internal paging input, not a read_tool_output field.
            if let Some(selector) = selector.as_object_mut() {
                selector.remove("ranges");
            }
            selector
        };
        serde_json::json!({"tool":"read_tool_output", "arguments":{
            "artifact_id":id, "selectors":[selector],
        }})
    }
}

pub(in crate::tools::registry::output_projection) struct CellRecoveryPages {
    pub(in crate::tools::registry::output_projection) selectors: Vec<Value>,
    /// Total bytes of `selectors`, so one read delivers every page.
    pub(in crate::tools::registry::output_projection) max_bytes: usize,
    remaining: Vec<CanonicalByteRange>,
}

/// Selectors one notice may name when several truncated results each leave a
/// small gap; their total size stays within `CELL_RECOVERY_MAX_PAGES` pages.
const CELL_RECOVERY_MAX_SELECTORS: usize = 16;

/// Recorded recoveries of truncated cells read the omitted lines whole and were
/// cut by the cell budget again (audit 2026-10-22 #45). Split the omitted range
/// of the saved output into contiguous byte pages that each print within a
/// default cell. Models then read one page per generation and rarely raised
/// the cell budget (audit 2026-10-28 #3), so one `cell_recovery` read takes all.
/// When several results were cut, `ranges` names each gap and pages skip the
/// lines shown between them.
pub(in crate::tools::registry::output_projection) fn cell_recovery_pages(
    canonical: &CanonicalToolResult,
    selector: &Value,
) -> Option<CellRecoveryPages> {
    if selector.get("kind").and_then(Value::as_str) != Some("lines")
        || u64::try_from(canonical.bytes.len()).ok() != Some(canonical.exact_bytes)
    {
        return None;
    }
    let line = |value: Option<&Value>| usize::try_from(value?.as_u64()?).ok();
    let ranges = match selector.get("ranges").and_then(Value::as_array) {
        // `[first, last]` pairs from `omitted_line_selector`.
        Some(ranges) => ranges
            .iter()
            .map(|range| Some((line(range.get(0))?, line(range.get(1))?)))
            .collect::<Option<Vec<_>>>()?,
        None => vec![(line(selector.get("start"))?, line(selector.get("end"))?)],
    };
    let text = std::str::from_utf8(&canonical.bytes).ok()?;
    let spans = canonical_line_ranges(canonical, ranges)
        .into_iter()
        .collect::<Option<Vec<_>>>()?;
    let page_tokens = codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL
        .saturating_sub(CELL_RECOVERY_PAGE_RESERVE_TOKENS)
        .max(1);
    // One read carries what `CELL_RECOVERY_MAX_PAGES` full pages would; small
    // gaps share that room instead of each claiming a whole page.
    let budget_tokens = page_tokens.saturating_mul(CELL_RECOVERY_MAX_PAGES);
    let mut used_tokens = 0_usize;
    let mut selectors = Vec::new();
    let mut max_bytes = 0;
    let mut remaining = Vec::new();
    let mut spans = spans.into_iter();
    'paging: for span in spans.by_ref() {
        let mut page_start = span.start as usize;
        let span_end = span.end as usize;
        while page_start < span_end {
            if selectors.len() >= CELL_RECOVERY_MAX_SELECTORS {
                remaining.push(CanonicalByteRange::new(page_start as u64, span.end));
                break 'paging;
            }
            let (page_end, tokens) =
                cell_recovery_page_end(text, page_start, span_end, page_tokens);
            if !selectors.is_empty() && used_tokens.saturating_add(tokens) > budget_tokens {
                remaining.push(CanonicalByteRange::new(page_start as u64, span.end));
                break 'paging;
            }
            used_tokens = used_tokens.saturating_add(tokens);
            max_bytes += page_end - page_start;
            selectors.push(serde_json::json!({"kind":"bytes", "start":page_start, "end":page_end}));
            page_start = page_end;
        }
    }
    if !remaining.is_empty() {
        remaining.extend(spans.filter(|span| span.start < span.end));
    }
    (!selectors.is_empty()).then_some(CellRecoveryPages {
        selectors,
        max_bytes,
        remaining,
    })
}

const CELL_RECOVERY_START: &str = "cell-recovery:start";

fn cell_recovery_section_selector(id: &str) -> Value {
    serde_json::json!({"kind":"section", "id":id})
}

impl CellRecoveryPages {
    pub(in crate::tools::registry::output_projection) fn continuation(&self) -> Option<Value> {
        match self.remaining.as_slice() {
            [] => None,
            [span] => Some(serde_json::json!({"kind":"bytes", "start":span.start, "end":span.end})),
            _ => Some(cell_recovery_section_selector("cell-recovery:0")),
        }
    }

    // The artifact already owns the omitted bytes. Store bounded selector
    // directories with it, not a second artifact or a widened byte span. The
    // start directory is also the compact route when the full notice won't fit.
    pub(in crate::tools::registry::output_projection) fn add_recovery_directory(&self, canonical: &mut CanonicalToolResult) {
        let add_directory = |canonical: &mut CanonicalToolResult,
                             id: String,
                             selectors: Vec<Value>,
                             continuation: Option<Value>| {
            let details = serde_json::json!({
                "selectors": selectors,
                "max_bytes": self.max_bytes,
                "cell_recovery": true,
                "continuation": continuation,
                "note": "Read these selectors on the same artifact with max_bytes and cell_recovery. Finish any native selector remainders before following this directory's continuation."
            });
            canonical.sections.push(ToolProjectionSection {
                id,
                value: Some(details),
                exact_bytes: 0,
                inclusion: ToolProjectionInclusion::Omitted,
                canonical_range: None,
                children: Vec::new(),
                recovery_chunk_bytes: None,
            });
        };
        add_directory(
            canonical,
            CELL_RECOVERY_START.to_owned(),
            self.selectors.clone(),
            self.continuation(),
        );
        if self.remaining.len() > 1 {
            let groups = self.remaining.chunks(CELL_RECOVERY_MAX_SELECTORS);
            let count = groups.len();
            for (index, group) in groups.enumerate() {
                add_directory(
                    canonical,
                    format!("cell-recovery:{index}"),
                    group
                        .iter()
                        .map(|span| serde_json::json!({"kind":"bytes", "start":span.start, "end":span.end}))
                        .collect(),
                    (index + 1 < count).then(|| {
                        cell_recovery_section_selector(&format!("cell-recovery:{}", index + 1))
                    }),
                );
            }
        }
    }
}

/// Model tokens of one recovery page as `read_tool_output` returns it: JSON-escaped text.
fn cell_recovery_page_tokens(page: &str) -> usize {
    serde_json::to_string(page).map_or(usize::MAX, |escaped| {
        codex_utils_output_truncation::model_token_count(&escaped)
    })
}

/// End of the page that starts at `start`: the last line boundary (or, inside
/// one long line, a character boundary) whose JSON-escaped text stays within
/// `page_tokens`. Prose averages about four UTF-8 bytes per token, so begin
/// there and shrink in proportion until the page fits.
fn cell_recovery_page_end(text: &str, start: usize, end: usize, page_tokens: usize) -> (usize, usize) {
    let mut candidate = end.min(start.saturating_add(page_tokens.saturating_mul(4)));
    loop {
        let page_end = if candidate >= end {
            end
        } else {
            let mut boundary = candidate;
            while boundary > start && !text.is_char_boundary(boundary) {
                boundary -= 1;
            }
            match text[start..boundary].rfind('\n') {
                Some(newline) => start + newline + 1,
                None if boundary > start => boundary,
                // Always make progress: at least one whole character.
                None => text[start..end]
                    .chars()
                    .next()
                    .map_or(end, |ch| start + ch.len_utf8()),
            }
        };
        let page = &text[start..page_end];
        let tokens = cell_recovery_page_tokens(page);
        if tokens <= page_tokens || page.chars().nth(1).is_none() {
            return (page_end, tokens);
        }
        let length = page_end - start;
        let scaled = (length as u128 * page_tokens as u128 * 9 / (tokens as u128 * 10)) as usize;
        candidate = start + scaled.clamp(1, length - 1);
    }
}

pub(in crate::tools::registry::output_projection) fn cell_recovery_note(pages: usize, has_continuation: bool) -> String {
    format!(
        "One call with these arguments reads all {pages} omitted pages, not lines already \
         shown; cell_recovery gives them room in that cell beyond its default output budget.{}",
        if has_continuation {
            " Then read `continuation` on the same artifact with max_bytes and cell_recovery; a section gives the next exact selectors."
        } else {
            ""
        }
    )
}
