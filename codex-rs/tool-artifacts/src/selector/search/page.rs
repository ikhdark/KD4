//! Owns the result record of one search page.

use serde_json::Value;

use crate::ARTIFACT_SEARCH_MAX_CONTEXT_LINES;
use crate::ARTIFACT_SEARCH_MAX_RESULTS;
use crate::ToolOutputSelector;
use crate::ToolOutputSelectorResult;
use crate::ToolOutputSelectorStatus;
use crate::normalize_line_ranges;

pub(crate) type MatchContext = (usize, usize, usize, usize, Option<Value>);

/// Shared page coordinates, counts and cursor. Snapshot and live readers
/// differ only in how they find hits and acquire the requested context.
pub(crate) struct SearchPage<'a> {
    pub selector: &'a ToolOutputSelector,
    pub indexed_matches: &'a [(usize, usize)],
    pub contexts: &'a [MatchContext],
    pub total_matches: usize,
    pub match_count_complete: bool,
    pub coverage_complete: bool,
    pub enrichment_available: bool,
}

const MORE_MATCHES: &str =
    "more matches are available; exact context for this page is already hydrated and continuation advances to the next page";
const ENCLOSING_UNAVAILABLE: &str =
    "Enclosing enrichment unavailable: this snapshot lacks a complete code index (absent or recovered syntax). Ordinary search evidence is returned; it is not a complete enclosing item.";

impl SearchPage<'_> {
    pub fn build(&self, matches_returned: usize) -> ToolOutputSelectorResult {
        let Self { selector, indexed_matches, contexts, total_matches, match_count_complete,
            enrichment_available, .. } = *self;
        let ToolOutputSelector::Search {
            ref query, regex, start_byte, max_results, context_lines, case_insensitive,
            enclosing, exact_match_count,
        } = *selector else { unreachable!("search page requires a search selector") };
        let max_results = max_results.min(ARTIFACT_SEARCH_MAX_RESULTS);
        let context_lines = context_lines.min(ARTIFACT_SEARCH_MAX_CONTEXT_LINES);
        let mut matches = Vec::with_capacity(matches_returned);
        let mut ranges = Vec::with_capacity(matches_returned);
        for (
            (match_start, match_end),
            (line, end_line, context_start, context_end, enclosing_item),
        ) in indexed_matches
            .iter()
            .copied()
            .zip(contexts)
            .take(matches_returned)
        {
            let mut record = serde_json::json!({
                "line": line,
                "end_line": end_line,
                "start_byte": match_start,
                "end_byte": match_end,
            });
            if let Some(item) = enclosing_item {
                record["enclosing_item"] = item.clone();
            }
            matches.push(record);
            ranges.push((*context_start, *context_end));
        }
        let child_selectors = normalize_line_ranges(ranges)
            .into_iter()
            .map(|(start, end)| ToolOutputSelector::Lines { start, end })
            .collect::<Vec<_>>();

        let remaining_match_count = total_matches.saturating_sub(matches_returned);
        let continuation = (remaining_match_count > 0).then(|| ToolOutputSelector::Search {
            query: query.clone(),
            regex,
            enclosing,
            exact_match_count,
            case_insensitive,
            start_byte: indexed_matches
                .get(..matches_returned)
                .and_then(|delivered| delivered.last())
                .map(|(_, end)| *end as u64)
                .unwrap_or(start_byte),
            max_results,
            context_lines,
        });
        let mut result =
            ToolOutputSelectorResult::state(selector.clone(), ToolOutputSelectorStatus::Ok);
        result.complete = matches_returned == indexed_matches.len() && enrichment_available;
        result.value = Some(serde_json::json!({
            "query": query,
            "start_byte": start_byte,
            "coverage_complete": self.coverage_complete,
            "total_matches": total_matches,
            "matches_returned": matches_returned,
            "remaining_match_count": remaining_match_count,
            "search_exhausted": remaining_match_count == 0,
            "matches": matches,
            "hydrated_ranges": [],
        }));
        if matches_returned < indexed_matches.len() && let Some(value) = result.value.as_mut() {
            value["page_shortened"] = Value::Bool(true);
        }
        if let Some(value) = result.value.as_mut() {
            if regex {
                value["regex"] = Value::Bool(true);
            }
            if regex || !exact_match_count {
                value["match_count_complete"] = Value::Bool(match_count_complete);
            }
        }
        if enclosing && let Some(value) = result.value.as_mut() {
            value["enclosing_complete"] = Value::Bool(enrichment_available);
        }
        result.child_selectors = child_selectors;
        result.continuation = continuation;
        result.message = match remaining_match_count > 0 {
            true => Some(
                MORE_MATCHES
                    .to_string(),
            ),
            false => None,
        };
        if !enrichment_available {
            result.message = Some(ENCLOSING_UNAVAILABLE.into());
        }
        result
    }
}

const MISSING_SEARCH_CONTEXT: &str =
    "Match coordinates delivered; some context exceeds this budget. Read missing_context for exact context; the search continuation starts after the delivered matches.";

/// Keep the original exact child directory for direct consumers, and expose
/// only undelivered context to the recovery continuation owner.
pub(crate) fn mark_missing_search_context(result: &mut ToolOutputSelectorResult, missing: &[ToolOutputSelector]) {
    if missing.is_empty() { return; }
    result.complete = false;
    if let Some(value) = result.value.as_mut() {
        value["missing_context"] = serde_json::json!(missing);
        if value.get("enclosing_complete").is_some() {
            value["enclosing_complete"] = Value::Bool(false);
        }
    }
    result.message = Some(MISSING_SEARCH_CONTEXT.into());
}
