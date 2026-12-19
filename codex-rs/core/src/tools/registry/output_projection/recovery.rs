use std::collections::HashMap;
use std::collections::HashSet;
use codex_protocol::protocol::DeterministicContinuationClass;
use codex_protocol::protocol::DeterministicContinuationHostAction;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalJsonIndex;
use codex_tools::CanonicalToolResult;
use codex_tools::ToolOutputProjectionJsonPointer;
use codex_tools::ToolOutputProjectionRange;
use codex_tools::ToolProjectionInclusion;
use codex_tools::ToolProjectionSection;
use codex_tools::ToolProjectionV1;
use codex_utils_output_truncation::approx_token_count;
use serde_json::Value;
use crate::tools::command_output_artifact::ToolOutputSelector;
use crate::tools::command_output_artifact::ToolOutputSelectorResult;
use crate::tools::command_output_artifact::ToolOutputSelectorStatus;
use crate::tools::command_output_artifact::read_tool_output_selectors_with_ceiling_and_reuse;

use super::fragments::canonical_line_ranges;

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

pub(super) struct CellRecoveryPages {
    pub(super) selectors: Vec<Value>,
    /// Total bytes of `selectors`, so one read delivers every page.
    pub(super) max_bytes: usize,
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
pub(super) fn cell_recovery_pages(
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

pub(super) const CELL_RECOVERY_START: &str = "cell-recovery:start";

pub(super) fn cell_recovery_section_selector(id: &str) -> Value {
    serde_json::json!({"kind":"section", "id":id})
}

impl CellRecoveryPages {
    pub(super) fn continuation(&self) -> Option<Value> {
        match self.remaining.as_slice() {
            [] => None,
            [span] => Some(serde_json::json!({"kind":"bytes", "start":span.start, "end":span.end})),
            _ => Some(cell_recovery_section_selector("cell-recovery:0")),
        }
    }

    // The artifact already owns the omitted bytes. Store bounded selector
    // directories with it, not a second artifact or a widened byte span. The
    // start directory is also the compact route when the full notice won't fit.
    pub(super) fn add_recovery_directory(&self, canonical: &mut CanonicalToolResult) {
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

pub(super) fn cell_recovery_note(pages: usize, has_continuation: bool) -> String {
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

fn validated_predetermined_ranges(
    ranges: &[ToolOutputProjectionRange],
) -> Vec<ToolOutputProjectionRange> {
    if ranges.is_empty() || ranges.len() > 64 {
        return Vec::new();
    }
    let mut normalized = ranges.to_vec();
    normalized.sort_unstable_by_key(|range| (range.start_line, range.end_line, range.id.clone()));
    let mut total_lines = 0_usize;
    let mut prior_end = 0_usize;
    let mut ids = HashSet::new();
    for range in &normalized {
        let Some(lines) = range
            .end_line
            .checked_sub(range.start_line)
            .and_then(|delta| delta.checked_add(1))
        else {
            return Vec::new();
        };
        if range.id.is_empty()
            || range.start_line == 0
            || range.start_line <= prior_end
            || !ids.insert(range.id.clone())
        {
            return Vec::new();
        }
        total_lines = match total_lines.checked_add(lines) {
            Some(total) if total <= 200 => total,
            _ => return Vec::new(),
        };
        prior_end = range.end_line;
    }
    normalized
}

fn validated_omitted_predetermined_ranges(
    ranges: &[ToolOutputProjectionRange],
    sections: &[ToolProjectionSection],
) -> Vec<ToolOutputProjectionRange> {
    let section_by_id = sections
        .iter()
        .map(|section| (section.id.as_str(), section))
        .collect::<HashMap<_, _>>();
    let candidates = ranges
        .iter()
        .filter(|range| {
            section_by_id
                .get(range.id.as_str())
                .is_some_and(|section| section.inclusion != ToolProjectionInclusion::Included)
        })
        .cloned()
        .collect::<Vec<_>>();
    validated_predetermined_ranges(&candidates)
}

fn validated_predetermined_json_pointers(
    pointers: &[ToolOutputProjectionJsonPointer],
    canonical_json_pointers: &CanonicalJsonIndex,
) -> Vec<ToolOutputProjectionJsonPointer> {
    if pointers.is_empty() || pointers.len() > 64 {
        return Vec::new();
    }
    let mut normalized = pointers.to_vec();
    normalized.sort_unstable_by(|left, right| {
        left.pointer
            .cmp(&right.pointer)
            .then_with(|| left.id.cmp(&right.id))
    });
    let mut ids = HashSet::new();
    let mut selectors = HashSet::new();
    if normalized.iter().any(|selector| {
        selector.id.is_empty()
            || selector.pointer.is_empty()
            || !selector.pointer.starts_with('/')
            || !ids.insert(selector.id.clone())
            || !selectors.insert(selector.pointer.clone())
            || canonical_json_pointers.range(&selector.pointer).is_none()
    }) {
        return Vec::new();
    }
    normalized
}

fn validated_omitted_predetermined_json_pointers(
    pointers: &[ToolOutputProjectionJsonPointer],
    sections: &[ToolProjectionSection],
    canonical_json_pointers: &CanonicalJsonIndex,
) -> Vec<ToolOutputProjectionJsonPointer> {
    let validated = validated_predetermined_json_pointers(pointers, canonical_json_pointers);
    if !pointers.is_empty() && validated.len() != pointers.len() {
        return Vec::new();
    }
    let section_by_id = sections
        .iter()
        .map(|section| (section.id.as_str(), section))
        .collect::<HashMap<_, _>>();
    let has_section_identity = validated
        .iter()
        .any(|selector| section_by_id.contains_key(selector.id.as_str()));
    if !has_section_identity {
        return validated;
    }
    validated
        .into_iter()
        .filter(|selector| {
            section_by_id
                .get(selector.id.as_str())
                .is_some_and(|section| section.inclusion != ToolProjectionInclusion::Included)
        })
        .collect()
}

pub(super) fn validated_omitted_predetermined_selectors(
    ranges: &[ToolOutputProjectionRange],
    pointers: &[ToolOutputProjectionJsonPointer],
    sections: &[ToolProjectionSection],
    canonical_json_pointers: &CanonicalJsonIndex,
) -> (
    Vec<ToolOutputProjectionRange>,
    Vec<ToolOutputProjectionJsonPointer>,
) {
    if ranges.len().saturating_add(pointers.len()) > 64 {
        return (Vec::new(), Vec::new());
    }
    let validated_ranges = validated_predetermined_ranges(ranges);
    if !ranges.is_empty() && validated_ranges.len() != ranges.len() {
        return (Vec::new(), Vec::new());
    }
    let validated_pointers =
        validated_predetermined_json_pointers(pointers, canonical_json_pointers);
    if !pointers.is_empty() && validated_pointers.len() != pointers.len() {
        return (Vec::new(), Vec::new());
    }
    let mut ids = HashSet::new();
    if validated_ranges
        .iter()
        .map(|range| range.id.as_str())
        .chain(
            validated_pointers
                .iter()
                .map(|selector| selector.id.as_str()),
        )
        .any(|id| !ids.insert(id))
    {
        return (Vec::new(), Vec::new());
    }
    (
        validated_omitted_predetermined_ranges(&validated_ranges, sections),
        validated_omitted_predetermined_json_pointers(
            &validated_pointers,
            sections,
            canonical_json_pointers,
        ),
    )
}

// Range and JSON-pointer projections share this private drain boundary but
// retain separate inputs so their persisted continuation contracts stay clear.
#[allow(clippy::too_many_arguments)]
pub(super) async fn drain_predetermined_artifact_selectors(
    codex_home: &std::path::Path,
    thread_id: &str,
    artifact_id: &str,
    state_revision: &str,
    ranges: &[ToolOutputProjectionRange],
    json_pointers: &[ToolOutputProjectionJsonPointer],
    sections: &[ToolProjectionSection],
    canonical_json_pointers: &CanonicalJsonIndex,
    token_ceiling: usize,
    producer: Option<&CanonicalToolResult>,
) -> (
    Vec<Value>,
    Option<TurnTimingDeterministicContinuationReceipt>,
) {
    let make_content = |action_bounds: &Value, results: &[ToolOutputSelectorResult]| {
        serde_json::json!({
            "type": "deterministic_tool_output_recovery",
            "artifact_id": artifact_id,
            "canonical_sha256": state_revision,
            "predetermined_ranges": action_bounds["predetermined_ranges"].clone(),
            "predetermined_json_pointers": action_bounds["predetermined_json_pointers"].clone(),
            "results": results,
        })
    };
    let empty_bounds = projection_recovery_action_bounds(&[], &[]);
    let fixed_cost = approx_token_count(&make_content(&empty_bounds, &[]).to_string());
    let reader_ceiling = token_ceiling.saturating_sub(fixed_cost);
    if reader_ceiling == 0 {
        return (Vec::new(), None);
    }
    let selectors = ranges
        .iter()
        .map(|range| ToolOutputSelector::Lines {
            start: range.start_line,
            end: range.end_line,
        })
        .chain(
            json_pointers
                .iter()
                .map(|selector| ToolOutputSelector::JsonPointer {
                    pointer: selector.pointer.clone(),
                }),
        )
        .collect::<Vec<_>>();
    let selection = if let Some(canonical) = producer
        && canonical.complete
        && canonical.sha256 == state_revision
        && canonical.unavailable_ranges.is_empty()
    {
        crate::tools::command_output_artifact::select_producer_snapshot(
            canonical,
            artifact_id,
            selectors,
            reader_ceiling,
        )
    } else {
        read_tool_output_selectors_with_ceiling_and_reuse(
            codex_home,
            thread_id,
            artifact_id,
            selectors,
            reader_ceiling,
        )
        .await
        .map(|(result, _)| result)
    };
    let Ok(result) = selection else {
        return (Vec::new(), None);
    };
    if !result.unavailable_ranges.is_empty()
        || result.artifact_id != artifact_id
        || result.canonical_sha256 != state_revision
    {
        return (Vec::new(), None);
    }
    // An aggregate budget miss does not invalidate successful siblings. Carry
    // only complete rows whose exact requested address can be authenticated.
    let mut recovered = Vec::new();
    let mut delivered_ranges = Vec::new();
    let mut delivered_pointers = Vec::new();
    let mut delivered_ids = HashSet::new();
    let mut used_tokens = fixed_cost;
    for selected in result.results {
        if selected.status != ToolOutputSelectorStatus::Ok
            || !selected.complete
            || selected.continuation.is_some()
        {
            continue;
        }
        let (bound_ranges, bound_pointers) = match &selected.selector {
            ToolOutputSelector::Lines { start, end } if selected.text.is_some() => {
                let first = ranges.partition_point(|range| range.start_line < *start);
                let last = first + ranges[first..].partition_point(|range| range.end_line <= *end);
                let requested = &ranges[first..last];
                // The native reader may coalesce adjacent lines. Accept a
                // union only when it covers whole original selectors, with
                // no intervening lines and the same canonical byte addresses.
                if requested.first().map(|range| range.start_line) != Some(*start)
                    || requested.last().map(|range| range.end_line) != Some(*end)
                    || !requested.windows(2).all(|pair| {
                        pair[0].end_line.checked_add(1) == Some(pair[1].start_line)
                    })
                    || !recovery_matches_section_identity(requested, sections, &selected)
                {
                    continue;
                }
                (requested, &[][..])
            }
            ToolOutputSelector::JsonPointer { pointer } if selected.value.is_some() => {
                let Some(requested) = json_pointers.iter().find(|entry| entry.pointer == *pointer)
                else {
                    continue;
                };
                if !canonical_json_pointers
                    .range(pointer)
                    .is_some_and(|range| selected.canonical_range == Some(range))
                {
                    continue;
                }
                (&[][..], std::slice::from_ref(requested))
            }
            _ => continue,
        };
        let ids = bound_ranges
            .iter()
            .map(|range| range.id.as_str())
            .chain(bound_pointers.iter().map(|pointer| pointer.id.as_str()));
        if ids.clone().any(|id| delivered_ids.contains(id)) {
            continue;
        }
        let bounds = projection_recovery_action_bounds(bound_ranges, bound_pointers);
        let Some(cost) = serde_json::to_string(&selected).ok().map(|row| {
            approx_token_count(&row)
                .saturating_add(approx_token_count(&bounds.to_string()))
        }) else {
            continue;
        };
        if used_tokens.saturating_add(cost) > token_ceiling {
            continue;
        }
        used_tokens += cost;
        delivered_ids.extend(ids);
        delivered_ranges.extend_from_slice(bound_ranges);
        delivered_pointers.extend_from_slice(bound_pointers);
        recovered.push(selected);
    }
    if recovered.is_empty() {
        return (Vec::new(), None);
    }
    delivered_ranges.sort_unstable_by_key(|range| (range.start_line, range.end_line));
    delivered_pointers.sort_unstable_by(|left, right| left.pointer.cmp(&right.pointer));
    let action_bounds = projection_recovery_action_bounds(&delivered_ranges, &delivered_pointers);
    let drained = make_content(&action_bounds, &recovered);
    (
        vec![drained],
        Some(TurnTimingDeterministicContinuationReceipt {
            class: DeterministicContinuationClass::ArtifactRange,
            wire_identity: String::new(),
            resource_identity_hash: crate::tool_history::sha256(artifact_id.as_bytes()),
            state_revision: state_revision.to_string(),
            host_action: DeterministicContinuationHostAction::DrainArtifactRanges,
            action_bounds_hash: crate::tool_history::sha256(
                action_bounds.to_string().as_bytes(),
            ),
            suppressed_continuation_count: 1,
        }),
    )
}

fn projection_recovery_action_bounds(
    ranges: &[ToolOutputProjectionRange],
    json_pointers: &[ToolOutputProjectionJsonPointer],
) -> Value {
    serde_json::json!({
        "predetermined_ranges": ranges.iter().map(|range| {
            serde_json::json!({
                "id": range.id,
                "start_line": range.start_line,
                "end_line": range.end_line
            })
        }).collect::<Vec<_>>(),
        "predetermined_json_pointers": json_pointers,
    })
}

fn recovery_matches_section_identity(
    ranges: &[ToolOutputProjectionRange],
    sections: &[ToolProjectionSection],
    result: &ToolOutputSelectorResult,
) -> bool {
    let Some(actual) = result.canonical_range else {
        return false;
    };
    let mut end = actual.start;
    for range in ranges {
        let Some(expected) = sections
            .iter()
            .find(|section| section.id == range.id)
            .and_then(|section| section.canonical_range)
        else {
            return false;
        };
        if expected.start != end {
            return false;
        }
        end = expected.end;
    }
    end == actual.end
}

// Only the owner-created, accepted drain enters here. Complete rows were
// authenticated against the section ranges or the canonical JSON index.
// A delivered child pointer does not establish delivery of its parent.
pub(super) fn mark_delivered_recovery_sections(envelope: &mut ToolProjectionV1, content: &[Value]) {
    for id in content.iter()
        .flat_map(|record| {
            ["predetermined_ranges", "predetermined_json_pointers"]
                .into_iter()
                .filter_map(move |key| record[key].as_array())
                .flatten()
        })
        .filter_map(|selector| selector["id"].as_str())
    {
        if let Some(section) = envelope.sections.iter_mut().find(|section| section.id == id) {
            section.inclusion = ToolProjectionInclusion::Included;
        }
        envelope.omitted_sections.retain(|section| section != id);
    }
}

pub(super) fn append_projection_recovery(envelope: &mut ToolProjectionV1, content: &[Value]) {
    let preserved = &mut envelope.result["preserved_content"];
    if let Some(items) = preserved.as_array_mut() {
        items.extend_from_slice(content);
    } else {
        *preserved = Value::Array(content.to_vec());
    }
}

pub(super) fn drained_content_survived(
    envelope: &ToolProjectionV1,
    preserved_start: usize,
    drained_content: &[Value],
) -> bool {
    if drained_content.is_empty() {
        return true;
    }
    let Some(preserved) = envelope
        .result
        .get("preserved_content")
        .and_then(Value::as_array)
    else {
        return false;
    };
    preserved.get(preserved_start..preserved_start + drained_content.len()) == Some(drained_content)
}
