//! Search bounded snapshots, account for matches and price hydrated context.
mod command_log;
mod enclosing;
mod hydration;
mod match_count;
mod page;

use codex_protocol::artifact::script_pages::serialized_len;
use std::collections::BTreeMap;

use codex_utils_string::TokenCountEstimate;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::exact_reuse::ExactReuseKey;
use crate::{
    ARTIFACT_REGEX_MAX_SEARCH_BYTES, ARTIFACT_SEARCH_MAX_CONTEXT_LINES,
    ARTIFACT_SEARCH_MAX_QUERY_BYTES, ARTIFACT_SEARCH_MAX_RESULTS,
    MAX_RAW_OUTPUT_ARTIFACT_BYTES, RECOVERY_SELECTION_CANCELLED, ToolOutputSelector,
    ToolOutputSelectorResult, ToolOutputSelectorStatus, regex_candidates,
    selection_cancelled,
};
use crate::selector::line_index::SelectorSource;
use crate::selector::pricing::{SelectorPartCost, SelectorResponseCost};
use crate::selector::ranges::{invalid_selector_result, selector_range, selector_range_and_children};

const SEARCH_SELECTOR_REQUIRED: &str = "search helper requires a search selector";
const ARTIFACT_REGEX_SIZE_LIMIT: usize = 1024 * 1024;

// The candidate matcher returns a static error; use the same literal in formatted refusals.
macro_rules! exact_selection_hint {
    () => {
        "exact byte/line selections of this artifact, never rerun its producer"
    };
}
pub(crate) use exact_selection_hint;
pub(crate) use command_log::CommandSearchSnapshot;
pub(crate) use page::MatchContext;
pub(crate) use page::SearchPage;
pub(crate) use page::mark_missing_search_context;
use hydration::SearchHydration;
use hydration::price_search_hydration;
use match_count::remember_search_count;
use match_count::search_count_cache;
use enclosing::resolve_enclosing_items;

#[derive(Clone, Copy)]
pub(crate) enum SearchBudget {
    ResponseTokens(usize),
    SelectorBytes(usize),
}

// Reuse the exact matcher, coordinates, hydration and pagination for plain logs.
// The caller bounds and pins this one observation; its legacy status is not an
// authenticated producer receipt, so it must not enter the count cache.
pub(crate) fn search_argument_error(selector: &ToolOutputSelector, retained_bytes: u64) -> Option<String> {
    let ToolOutputSelector::Search { query, max_results, start_byte, .. } = selector else {
        unreachable!("{SEARCH_SELECTOR_REQUIRED}");
    };
    if query.is_empty() || query.len() > ARTIFACT_SEARCH_MAX_QUERY_BYTES {
        Some(format!("search query must contain 1..={ARTIFACT_SEARCH_MAX_QUERY_BYTES} UTF-8 bytes"))
    } else if *max_results == 0 {
        Some(format!("max_results must be between 1 and {ARTIFACT_SEARCH_MAX_RESULTS}"))
    } else if *start_byte > retained_bytes {
        Some(format!("start_byte must be within retained bytes 0..{retained_bytes}"))
    } else {
        None
    }
}

/// Split candidate start positions, not the needle. A match which crosses a
/// boundary belongs to the left window and must keep its exact global offset.
fn find_literal_search_match(
    input: &[u8],
    query: &[u8],
    case_insensitive: bool,
    cancellation: Option<&CancellationToken>,
) -> Option<usize> {
    let find = |window: &[u8]| {
        if case_insensitive {
            codex_command_analysis::shell_output_summary::find_ascii_case_bytes(window, query)
        } else {
            memchr::memmem::find(window, query)
        }
    };
    if cancellation.is_none() {
        return find(input);
    }
    let overlap = query.len().saturating_sub(1);
    for start in (0..input.len().saturating_sub(overlap)).step_by(64 * 1024) {
        if selection_cancelled(cancellation) {
            return None;
        }
        let end = start.saturating_add(64 * 1024).saturating_add(overlap).min(input.len());
        if let Some(offset) = find(&input[start..end]) {
            return Some(start + offset);
        }
    }
    None
}

const ZERO_WIDTH_REGEX: &str = concat!(
    "zero-width regex matches are unsupported; a consuming pattern does not recover zero-width matches. Evaluate the original query using ",
    exact_selection_hint!(),
);
const MATCH_RECORD_OVER_BUDGET: &str =
    "Match record exceeds this budget; no matches delivered and the search cursor has not advanced.";

fn invalid_regex_message(error: &str) -> String {
    format!(concat!(
        "invalid or oversized regex: {}. No matches evaluated for this selector. ",
        "Retry on the same source and start_byte only with an equivalent consuming Rust byte regex (no lookaround or backreferences). ",
        "When no equivalent supported regex is available, evaluate the original query using ",
        exact_selection_hint!(),
        ". Use a literal anchor to locate candidates only if it covers every possible match; check the original query against exact source bytes, not line previews.",
    ), error)
}

fn regex_needs_prefilter() -> String {
    format!(concat!(
        "regex search above {} retained bytes requires a bounded literal prefilter on at most {} bytes. ",
        "Use a literal selector on the same source and start_byte only when it is equivalent to the original query. ",
        "Otherwise evaluate the original query using ",
        exact_selection_hint!(),
        ".",
    ), ARTIFACT_REGEX_MAX_SEARCH_BYTES, MAX_RAW_OUTPUT_ARTIFACT_BYTES)
}

pub(crate) fn search_logical_artifact(
    source: &SelectorSource<'_>,
    selector: ToolOutputSelector,
    budget: SearchBudget,
    source_bytes: usize,
    previous_results: &[ToolOutputSelectorResult],
    previous_cost: Option<&SelectorResponseCost>,
    cancellation: Option<&CancellationToken>,
) -> ToolOutputSelectorResult {
    if selection_cancelled(cancellation) {
        return invalid_selector_result(selector, RECOVERY_SELECTION_CANCELLED);
    }
    let (metadata, snapshot) = (source.metadata, source.snapshot);
    let (query, regex, start_byte, max_results, context_lines, case_insensitive, enclosing, exact_match_count) =
        match &selector {
            ToolOutputSelector::Search {
                query,
                regex,
                start_byte,
                max_results,
                context_lines,
                case_insensitive,
                enclosing,
                exact_match_count,
            } => (
                query.clone(),
                *regex,
                *start_byte,
                *max_results,
                *context_lines,
                *case_insensitive,
                *enclosing,
                *exact_match_count,
            ),
            _ => unreachable!("{SEARCH_SELECTOR_REQUIRED}"),
        };
    if let Some(message) = search_argument_error(&selector, metadata.retained_bytes) {
        return invalid_selector_result(selector, message);
    }
    let max_results = max_results.min(ARTIFACT_SEARCH_MAX_RESULTS);
    let context_lines = context_lines.min(ARTIFACT_SEARCH_MAX_CONTEXT_LINES);
    let query_bytes = query.as_bytes();
    let search_offset = usize::try_from(start_byte).unwrap_or(usize::MAX);
    let search_bytes = snapshot.get(search_offset..).unwrap_or_default();
    // Bound both compilation and repeated leftmost searches. Stop after one
    // lookahead match rather than counting an arbitrarily dense regex subject.
    // find_at uses the original bytes so anchors and boundaries survive paging.
    let mut candidates = None;
    let compiled = if regex {
        let invalid_regex = |error: String| invalid_regex_message(&error);
        if snapshot.len() > ARTIFACT_REGEX_MAX_SEARCH_BYTES {
            if snapshot.len() <= MAX_RAW_OUTPUT_ARTIFACT_BYTES {
                candidates = match regex_candidates::Candidates::new(&query, case_insensitive) {
                    Ok(candidates) => candidates,
                    Err(error) => return invalid_selector_result(selector, invalid_regex(error.to_string())),
                };
            }
            if candidates.is_none() {
                return invalid_selector_result(selector, regex_needs_prefilter());
            }
        }
        match regex::bytes::RegexBuilder::new(&query)
            .unicode(false)
            .case_insensitive(case_insensitive)
            .size_limit(ARTIFACT_REGEX_SIZE_LIMIT)
            .dfa_size_limit(ARTIFACT_REGEX_SIZE_LIMIT)
            .nest_limit(64)
            .build()
        {
            Ok(compiled) => Some(compiled),
            Err(error) => return invalid_selector_result(selector, invalid_regex(error.to_string())),
        }
    } else { None };
    // Earlier results in this transaction counted the same immutable bytes.
    // Reuse only an identical scan origin or its exact non-overlapping cursor;
    // an arbitrary offset inside a previous match changes matching semantics.
    // Cross-call reuse follows authentication, expiration and ownership checks
    // in the snapshot loader. Counts are keyed to the authenticated bytes, not
    // a mutable filename or provider-supplied canonical identity alone.
    let retained_digest = metadata.retained_sha256.as_ref().or_else(|| {
        (metadata.capture_complete && metadata.retained_bytes == metadata.canonical_bytes)
            .then_some(&metadata.canonical_sha256)
    });
    let cache_key = retained_digest.filter(|_| !regex && metadata.authenticity() == crate::HistoricalAuthenticity::Authenticated).map(|digest| ExactReuseKey {
        operation: "artifact.literal_search_count.v1",
        inputs: (query.clone(), start_byte),
        source_revision: (metadata.artifact_id.clone(), digest.clone(), metadata.retained_bytes),
        backend: "authenticated_snapshot", configuration: case_insensitive,
    });
    let known_total = previous_results.iter().rev().find_map(|previous| {
        let ToolOutputSelector::Search {
            query: previous_query,
            regex: previous_regex,
            case_insensitive: previous_case,
            start_byte: previous_start,
            ..
        } = &previous.selector else {
            return None;
        };
        if previous.status != ToolOutputSelectorStatus::Ok
            || regex || *previous_regex
            || previous_query != &query
            || *previous_case != case_insensitive
        {
            return None;
        }
        let value = previous.value.as_ref()?;
        if value["match_count_complete"] == false {
            return None;
        }
        if *previous_start == start_byte {
            value["total_matches"].as_u64().and_then(|count| usize::try_from(count).ok())
        } else if matches!(previous.continuation.as_ref(), Some(ToolOutputSelector::Search { start_byte: next, .. }) if *next == start_byte) {
            value["remaining_match_count"].as_u64().and_then(|count| usize::try_from(count).ok())
        } else {
            None
        }
    }).or_else(|| cache_key.as_ref().and_then(|key| {
        search_count_cache().get(key).map(|count| *count)
    }));
    let mut total_matches = known_total.unwrap_or(0);
    let mut indexed_matches = Vec::with_capacity(max_results);
    let mut cursor = 0;
    let mut match_count_complete = true;
    while known_total != Some(0) {
        if selection_cancelled(cancellation) {
            return invalid_selector_result(selector, RECOVERY_SELECTION_CANCELLED);
        }
        let found = if let Some(compiled) = &compiled {
            let hit = if let Some(filter) = &mut candidates {
                match filter.find(compiled, snapshot, search_offset + cursor, cancellation) {
                    Ok(hit) => hit,
                    Err(message) => return invalid_selector_result(selector, message),
                }
            } else {
                compiled.find_at(snapshot, search_offset + cursor).map(|m| (m.start(), m.end()))
            };
            hit.map(|(start, end)| (start - search_offset, end - search_offset))
        } else {
            let found = find_literal_search_match(
                &search_bytes[cursor..], query_bytes, case_insensitive, cancellation,
            );
            found.map(|offset| (cursor + offset, cursor + offset + query_bytes.len()))
        };
        let Some((relative_match_start, relative_match_end)) = found else { break };
        if relative_match_start == relative_match_end {
            return invalid_selector_result(selector, ZERO_WIDTH_REGEX);
        }
        cursor = relative_match_end;
        let match_start = search_offset.saturating_add(relative_match_start);
        let match_end = search_offset.saturating_add(relative_match_end);
        if known_total.is_none() {
            total_matches = total_matches.saturating_add(1);
        }
        if indexed_matches.len() < max_results {
            indexed_matches.push((match_start, match_end));
        } else if regex || !exact_match_count {
            match_count_complete = false;
            break;
        }
        if known_total.is_some() && indexed_matches.len() == max_results {
            break;
        }
    }

    if selection_cancelled(cancellation) {
        return invalid_selector_result(selector, RECOVERY_SELECTION_CANCELLED);
    }
    if match_count_complete && let Some(key) = cache_key.as_ref() {
        remember_search_count(key.clone(), total_matches);
    }
    let remember_continuation = |result: &ToolOutputSelectorResult| {
        if let (Some(key), Some(ToolOutputSelector::Search { start_byte, .. }), Some(value)) =
            (cache_key.as_ref(), result.continuation.as_ref(), result.value.as_ref())
            && value["match_count_complete"] != false
            && let Some(count) = value["remaining_match_count"].as_u64().and_then(|count| usize::try_from(count).ok())
        {
            let mut key = key.clone(); key.inputs.1 = *start_byte;
            remember_search_count(key, count);
        }
    };

    // Item sections are retained with the immutable snapshot. Resolve each
    // discovered hit once, before fitting/presenting prefixes of this page.
    let (enrichment_available, contexts) =
        resolve_enclosing_items(source, metadata, enclosing, context_lines, &indexed_matches);
    let page = SearchPage {
        selector: &selector, indexed_matches: &indexed_matches, contexts: &contexts,
        total_matches, match_count_complete, coverage_complete: metadata.coverage_complete(),
        enrichment_available,
    };
    let build_result = |count| page.build(count);

    let owned_cost;
    let previous_cost = match previous_cost {
        Some(cost) => cost,
        None => {
            owned_cost = SelectorResponseCost::new(metadata, previous_results);
            &owned_cost
        }
    };
    let finish_search = |mut candidate: ToolOutputSelectorResult, parts: Vec<SearchHydration>| {
        if let Some(value) = candidate.value.as_mut() {
            value["hydrated_ranges"] = Value::Array(parts.into_iter()
                .map(|part| part.materialize(snapshot)).collect());
        }
        remember_continuation(&candidate);
        candidate
    };
    let fits = |candidate: &ToolOutputSelectorResult, body_bytes: usize| {
        let serialized = serialized_len(candidate)
            .map_or(usize::MAX, |bytes| bytes.saturating_add(body_bytes));
        match budget {
            SearchBudget::ResponseTokens(ceiling) => previous_cost.with_next(
                SelectorPartCost {
                    serialized: TokenCountEstimate::from_byte_count(serialized),
                    successful: candidate.status == ToolOutputSelectorStatus::Ok,
                    complete: candidate.complete,
                }, metadata.complete,
            ).tokens() <= ceiling,
            SearchBudget::SelectorBytes(ceiling) => serialized <= ceiling,
        }
    };
    let wire_ceiling = match budget {
        SearchBudget::ResponseTokens(ceiling) => codex_utils_string::approx_bytes_for_tokens(ceiling),
        SearchBudget::SelectorBytes(ceiling) => ceiling,
    };
    let mut delivered = Vec::new();
    for prior in previous_results.iter().filter(|prior| prior.status == ToolOutputSelectorStatus::Ok) {
        if let Some(range) = prior.canonical_range
            && prior.text.is_some()
        {
            delivered.push((range.start, range.end));
        }
        if prior.selector.is_search()
            && let Some(ranges) = prior.value.as_ref().and_then(|value| value["hydrated_ranges"].as_array())
        {
            delivered.extend(ranges.iter().filter_map(|range| {
                if !range["text"].is_string() { return None; }
                Some((range["canonical_range"]["start"].as_u64()?, range["canonical_range"]["end"].as_u64()?))
            }));
        }
    }
    // Prefer the widest body at a shared start; never merge adjacent bodies
    // into a range a consumer cannot resolve from a single body.
    delivered.sort_unstable_by_key(|&(start, end)| (start, std::cmp::Reverse(end)));
    let mut body_costs = BTreeMap::new();
    let mut fallback = None;
    // Merging adjacent line ranges can change the frame cost, so examine
    // prefixes in descending order rather than assuming monotonic size.
    for count in (1..=indexed_matches.len()).rev() {
        if selection_cancelled(cancellation) {
            return invalid_selector_result(selector, RECOVERY_SELECTION_CANCELLED);
        }
        let mut candidate = build_result(count);
        let mut planned = Vec::<SearchHydration>::new();
        let mut missing = Vec::new();
        let mut remaining = source_bytes as u64;
        let mut extra = 0usize;
        for child in &candidate.child_selectors {
            if selection_cancelled(cancellation) {
                return invalid_selector_result(selector, RECOVERY_SELECTION_CANCELLED);
            }
            let Some(range) = selector_range_and_children(child, source).ok().and_then(|entry| entry.0)
            else {
                missing.push(child.clone());
                continue;
            };
            let Some(parts) = price_search_hydration(
                child, range, &delivered, snapshot, wire_ceiling.saturating_sub(extra), remaining,
                &mut body_costs,
            ) else {
                missing.push(ToolOutputSelector::Bytes { start: range.start, end: range.end });
                continue;
            };
            for part in parts {
                remaining = remaining.saturating_sub(part.source_bytes());
                extra = extra.saturating_add(part.serialized_bytes)
                    .saturating_add(usize::from(!planned.is_empty()));
                planned.push(part);
            }
        }
        if !missing.is_empty() {
            mark_missing_search_context(&mut candidate, &missing);
        }
        if fits(&candidate, extra) {
            if missing.is_empty() || !planned.is_empty() {
                return finish_search(candidate, planned);
            }
            if fallback.is_none() {
                fallback = Some((candidate, planned));
            }
            continue;
        }
        if fallback.is_none() {
            let mut coordinates = build_result(count);
            let missing = coordinates.child_selectors.iter().map(|child| {
                match selector_range(child, source) {
                    Ok(Some(range)) => ToolOutputSelector::Bytes { start: range.start, end: range.end },
                    _ => child.clone(),
                }
            }).collect::<Vec<_>>();
            mark_missing_search_context(&mut coordinates, &missing);
            if fits(&coordinates, 0) {
                fallback = Some((coordinates, Vec::new()));
            }
        }
    }
    if let Some((candidate, planned)) = fallback {
        return finish_search(candidate, planned);
    }
    let mut result = build_result(0);
    if !indexed_matches.is_empty() {
        result.status = ToolOutputSelectorStatus::SelectorTooLarge;
        result.message = Some(MATCH_RECORD_OVER_BUDGET.to_string());
    }
    remember_continuation(&result);
    result
}
