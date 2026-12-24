//! Search bounded snapshots, account for matches and price hydrated context.
use codex_protocol::artifact::script_pages::serialized_len;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::OnceLock;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalJsonIndex;
use codex_tools::CanonicalToolResultKind;
use codex_utils_string::TokenCountEstimate;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::exact_reuse::ExactResultCache;
use crate::exact_reuse::ExactReuseKey;
use crate::{
    ARTIFACT_REGEX_MAX_SEARCH_BYTES, ARTIFACT_SEARCH_MAX_CONTEXT_LINES,
    ARTIFACT_SEARCH_MAX_QUERY_BYTES, ARTIFACT_SEARCH_MAX_RESULTS, LogicalArtifactMetadata,
    MAX_RAW_OUTPUT_ARTIFACT_BYTES, RECOVERY_SELECTION_CANCELLED, ToolOutputSelector,
    ToolOutputSelectorResult, ToolOutputSelectorStatus, normalize_line_ranges, regex_candidates,
    selection_cancelled,
};
use crate::canonical::metadata::canonical_line_starts;
use crate::selector::line_index::SelectorSource;
use crate::selector::pricing::{SelectorPartCost, SelectorResponseCost};
use crate::selector::ranges::{invalid_selector_result, selector_range, selector_range_and_children};

const ARTIFACT_REGEX_SIZE_LIMIT: usize = 1024 * 1024;

// The candidate matcher returns a static error; use the same literal in formatted refusals.
macro_rules! exact_selection_hint {
    () => {
        "exact byte/line selections of this artifact, never rerun its producer"
    };
}
pub(crate) use exact_selection_hint;

/// A priced hydration fragment. Keep its envelope separate from the body so
/// rejected pages never allocate or serialize the underlying source.
struct SearchHydration {
    envelope: Value,
    range: CanonicalByteRange,
    body: Option<(bool, usize)>, // (UTF-8, JSON-encoded content bytes)
    serialized_bytes: usize,
}

impl SearchHydration {
    fn new(
        selector: &ToolOutputSelector,
        range: CanonicalByteRange,
        shared: bool,
        snapshot: &[u8],
        ceiling: usize,
        body_costs: &mut BTreeMap<(u64, u64), (bool, usize)>,
    ) -> Option<Self> {
        if !shared && range.len() > ceiling as u64 {
            return None;
        }
        let mut envelope = serde_json::json!({
            "selector": selector, "canonical_range": range, "exact_bytes": range.len(),
        });
        let body = if shared {
            envelope["shared"] = Value::Bool(true);
            None
        } else {
            let cost = *body_costs.entry((range.start, range.end)).or_insert_with(|| {
                let exact = &snapshot[range.start as usize..range.end as usize];
                if std::str::from_utf8(exact).is_ok() {
                    let escaped = exact.iter().map(|byte| match byte {
                        b'"' | b'\\' | b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => 2,
                        0..=31 => 6,
                        _ => 1,
                    }).sum::<usize>();
                    (true, escaped)
                } else {
                    (false, exact.len().div_ceil(3).saturating_mul(4))
                }
            });
            envelope[if cost.0 { "text" } else { "data_base64" }] = Value::String(String::new());
            Some(cost)
        };
        let serialized_bytes = serialized_len(&envelope).ok()?.saturating_add(body.map_or(0, |(_, len)| len));
        Some(Self { envelope, range, body, serialized_bytes })
    }

    fn source_bytes(&self) -> u64 {
        self.body.map_or(0, |_| self.range.len())
    }

    fn materialize(mut self, snapshot: &[u8]) -> Value {
        if let Some((text, _)) = self.body {
            let bytes = &snapshot[self.range.start as usize..self.range.end as usize];
            if text {
                self.envelope["text"] = Value::String(String::from_utf8_lossy(bytes).into_owned());
            } else {
                self.envelope["data_base64"] = Value::String(BASE64_STANDARD.encode(bytes));
            }
        }
        self.envelope
    }
}

/// Each overlap part refers to one earlier UTF-8 body in this response.
/// Compare the whole and split forms by wire size so a reference does not
/// waste budget, but permit even a small reference when source bytes run out.
fn price_search_hydration(
    child: &ToolOutputSelector,
    range: CanonicalByteRange,
    delivered: &[(u64, u64)],
    snapshot: &[u8],
    wire_ceiling: usize,
    source_ceiling: u64,
    body_costs: &mut BTreeMap<(u64, u64), (bool, usize)>,
) -> Option<Vec<SearchHydration>> {
    let whole = (range.len() <= source_ceiling)
        .then(|| SearchHydration::new(child, range, false, snapshot, wire_ceiling, body_costs))
        .flatten()
        .filter(|part| part.serialized_bytes <= wire_ceiling);
    let mut split = Vec::new();
    let mut cursor = range.start;
    let mut remaining = source_ceiling;
    let mut found_shared = false;
    for &(body_start, body_end) in delivered {
        let left = body_start.max(cursor);
        let right = body_end.min(range.end);
        let boundary = |offset| {
            offset == body_start || offset == body_end
                || snapshot.get(offset as usize).is_some_and(|byte| byte & 0xc0 != 0x80)
        };
        if left >= right
            || (whole.is_some() && right - left < 256)
            || !boundary(left)
            || !boundary(right)
        {
            continue;
        }
        if cursor < left {
            let uncovered = CanonicalByteRange::new(cursor, left);
            if uncovered.len() > remaining { return whole.map(|whole| vec![whole]); }
            let Some(part) = SearchHydration::new(
                &ToolOutputSelector::Bytes { start: cursor, end: left }, uncovered, false,
                snapshot, wire_ceiling, body_costs,
            ) else { return whole.map(|whole| vec![whole]); };
            split.push(part);
            remaining -= uncovered.len();
        }
        let start = left.max(cursor);
        let selector = ToolOutputSelector::Bytes { start, end: right };
        // An exact shared range keeps its original line selector identity.
        split.push(SearchHydration::new(
            if start == range.start && right == range.end { child } else { &selector },
            CanonicalByteRange::new(start, right), true, snapshot, wire_ceiling, body_costs,
        )?);
        found_shared = true;
        cursor = right;
    }
    if !found_shared {
        return whole.map(|whole| vec![whole]);
    }
    if cursor < range.end {
        let tail = CanonicalByteRange::new(cursor, range.end);
        if tail.len() > remaining { return whole.map(|whole| vec![whole]); }
        let Some(part) = SearchHydration::new(
            &ToolOutputSelector::Bytes { start: tail.start, end: tail.end }, tail, false,
            snapshot, wire_ceiling, body_costs,
        ) else { return whole.map(|whole| vec![whole]); };
        split.push(part);
    }
    let split_bytes = split.iter().map(|part| part.serialized_bytes).sum::<usize>()
        .saturating_add(split.len().saturating_sub(1));
    if let Some(whole) = whole && (whole.serialized_bytes <= split_bytes || split_bytes > wire_ceiling) {
        return Some(vec![whole]);
    }
    (split_bytes <= wire_ceiling).then_some(split)
}

#[derive(Clone, Copy)]
pub(crate) enum SearchBudget {
    ResponseTokens(usize),
    SelectorBytes(usize),
}

type AuthenticatedSearchCountKey = ExactReuseKey<(String, u64), (String, String, u64), &'static str, bool>;

fn search_count_cache() -> &'static ExactResultCache<AuthenticatedSearchCountKey, usize> {
    static CACHE: OnceLock<ExactResultCache<AuthenticatedSearchCountKey, usize>> = OnceLock::new();
    CACHE.get_or_init(|| ExactResultCache::new(128, 256 * 1024))
}

fn remember_search_count(key: AuthenticatedSearchCountKey, count: usize) {
    let charge = key.inputs.0.len() + key.source_revision.0.len() + key.source_revision.1.len() + 128;
    search_count_cache().insert(key, Arc::new(count), charge);
}

// Reuse the exact matcher, coordinates, hydration and pagination for plain logs.
// The caller bounds and pins this one observation; its legacy status is not an
// authenticated producer receipt, so it must not enter the count cache.
pub(crate) fn search_argument_error(selector: &ToolOutputSelector, retained_bytes: u64) -> Option<String> {
    let ToolOutputSelector::Search { query, max_results, start_byte, .. } = selector else {
        unreachable!("search helper requires a search selector");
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

pub(crate) struct CommandSearchSnapshot {
    bytes: Vec<u8>,
    metadata: LogicalArtifactMetadata,
    checkpoints: OnceLock<Vec<usize>>,
}

impl CommandSearchSnapshot {
    pub(crate) fn new(bytes: Vec<u8>, capture_complete: bool) -> Self {
        let metadata = LogicalArtifactMetadata {
            version: 0, artifact_id: String::new(),
            canonical_kind: CanonicalToolResultKind::Bytes,
            canonical_sha256: String::new(), retained_sha256: None,
            canonical_bytes: bytes.len() as u64, retained_bytes: bytes.len() as u64,
            capture_complete, complete: true, unavailable_ranges: Vec::new(),
            json_pointers: CanonicalJsonIndex::default(), sections: Vec::new(),
            line_starts: canonical_line_starts(&bytes).unwrap_or_default(), segments: Vec::new(),
        };
        Self { bytes, metadata, checkpoints: OnceLock::new() }
    }

    pub(crate) fn select_cancellable(
        &self,
        selector: ToolOutputSelector,
        wire_bytes: usize,
        source_bytes: usize,
        cancellation: Option<&CancellationToken>,
    ) -> ToolOutputSelectorResult {
        let source = match SelectorSource::new(
            &self.metadata, &self.bytes, std::slice::from_ref(&selector), &self.checkpoints, cancellation,
        ) {
            Ok(source) => source,
            Err(error) => return invalid_selector_result(selector, error.for_model()),
        };
        search_logical_artifact(&source, selector, SearchBudget::SelectorBytes(wire_bytes), source_bytes, &[], None, cancellation)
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
                "more matches are available; exact context for this page is already hydrated and continuation advances to the next page"
                    .to_string(),
            ),
            false => None,
        };
        if !enrichment_available {
            result.message = Some("Enclosing enrichment unavailable: this snapshot lacks a complete code index (absent or recovered syntax). Ordinary search evidence is returned; it is not a complete enclosing item.".into());
        }
        result
    }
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
            _ => unreachable!("search helper requires a search selector"),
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
        let invalid_regex = |error: String| format!(
            "invalid or oversized regex: {error}. No matches evaluated for this selector. \
             Retry on the same source with a simpler consuming Rust byte regex (no lookaround or backreferences), \
             or search for a literal anchor with regex:false and filter the returned lines."
        );
        if snapshot.len() > ARTIFACT_REGEX_MAX_SEARCH_BYTES {
            if snapshot.len() <= MAX_RAW_OUTPUT_ARTIFACT_BYTES {
                candidates = match regex_candidates::Candidates::new(&query, case_insensitive) {
                    Ok(candidates) => candidates,
                    Err(error) => return invalid_selector_result(selector, invalid_regex(error.to_string())),
                };
            }
            if candidates.is_none() {
                return invalid_selector_result(selector, format!(
                    "regex search above {ARTIFACT_REGEX_MAX_SEARCH_BYTES} retained bytes requires a bounded literal prefilter on at most {MAX_RAW_OUTPUT_ARTIFACT_BYTES} bytes; \
                     use literal search or {}",
                    exact_selection_hint!(),
                ));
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
            return invalid_selector_result(selector, "zero-width regex matches are unsupported; use a pattern that consumes bytes");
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
    let code_index = metadata.sections.iter().find(|section| section.id == "_code_index");
    let enrichment_available = !enclosing || match code_index {
        Some(index) => index.value.as_ref().is_some_and(|value| value["parse_complete"] == true),
        None => metadata.sections.iter().any(|section| section.id.starts_with("code:"))
            && metadata.sections.iter().any(|section| section.id == "outline"
                && section.value.as_ref().is_some_and(|value| value["parse_complete"] == true)),
    };
    let contexts = indexed_matches.iter().map(|&(match_start, match_end)| {
        let line = source.line_at(match_start as u64);
        let end_line = source.line_at(match_end.saturating_sub(1) as u64).max(line);
        let mut start = line.saturating_sub(context_lines).max(1);
        let mut end = end_line.saturating_add(context_lines).min(source.line_count());
        let mut enclosing_item = None;
        if enclosing && let Some((section, range)) = metadata.sections.iter()
            .filter(|section| section.id.starts_with("code:") && (code_index.is_none()
                || section.value.as_ref().is_some_and(|value| value.get("_code_identity").is_some())))
            .filter_map(|section| section.canonical_range.map(|range| (section, range)))
            .filter(|(_, range)| range.start <= match_start as u64 && match_end as u64 <= range.end)
            .min_by_key(|(_, range)| range.len())
        {
            start = start.min(source.line_at(range.start));
            end = end.max(source.line_at(range.end.saturating_sub(1)));
            // New snapshots retain identity on each range rather than
            // serializing the directory for searches. Old snapshots still
            // recover identity from their retained outline.
            enclosing_item = section.value.as_ref()
                .and_then(|value| value.get("_code_identity"))
                .cloned()
                .or_else(|| metadata.sections.iter()
                .filter(|page| page.id == "outline" || page.id.starts_with("outline:"))
                .filter_map(|page| page.value.as_ref()?.get("items")?.as_array())
                .flatten()
                .find(|item| item["id"] == section.id.as_str())
                .map(|item| {
                    let mut identity = serde_json::json!({"qualified_name": item["qualified_name"], "kind": item["kind"],
                        "start_line": item["start_line"], "end_line": item["end_line"]});
                    // Preserve the same parser uncertainty as symbol selectors,
                    // including when this search reuses an immutable snapshot.
                    if item["syntax_error"] == true {
                        identity["syntax_error"] = Value::Bool(true);
                    }
                    identity
                }));
        }
        (line, end_line, start, end, enclosing_item)
    }).collect::<Vec<_>>();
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
        result.message = Some("Match record exceeds this budget; no matches delivered and the search cursor has not advanced.".to_string());
    }
    remember_continuation(&result);
    result
}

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
    result.message = Some("Match coordinates delivered; some context exceeds this budget. Read missing_context for exact context; the search continuation starts after the delivered matches.".into());
}
