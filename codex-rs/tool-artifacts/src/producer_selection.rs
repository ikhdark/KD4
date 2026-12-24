use std::sync::Arc;
use std::sync::OnceLock;

use codex_protocol::artifact::script_pages;
use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalToolResult;
use codex_tools::CanonicalToolResultKind;
use codex_utils_string::TokenCountEstimate;

use super::LOGICAL_ARTIFACT_METADATA_VERSION;
use super::LogicalArtifactMetadata;
use super::RECOVERY_AGGREGATE_TOKEN_CEILING;
use super::ReadToolOutputError;
use super::ReadToolOutputResult;
use super::SearchBudget;
use super::SelectorPartCost;
use super::SelectorResponseCost;
use super::ToolOutputSelector;
use super::ToolOutputSelectorResult;
use super::ToolOutputSelectorStatus;
use super::ValidatedJsonPointers;
use super::canonical_line_starts;
use super::exact_script_fragment_price;
use super::exact_selector_result;
use super::largest_fitting_byte_prefix;
use super::normalize_tool_output_selectors_with_fit;
use super::oversized_json_selection;
use super::response_fits_recovery_token_ceiling;
use super::search_logical_artifact;
use super::select_tool_output_snapshot;
use crate::selector::exact::snapshot_tail_result;
use crate::selector::line_index::SelectorSource;
use super::structured;
use super::successful_byte_selector_result;
use super::too_large_result;
use crate::exact_reuse::ExactResultCache;
use crate::exact_reuse::ExactReuseKey;

type FileLineIndexKey = ExactReuseKey<(), (String, u64), &'static str, ()>;

static FILE_LINE_INDEXES: OnceLock<ExactResultCache<FileLineIndexKey, Vec<u64>>> =
    OnceLock::new();

fn producer_line_starts(canonical: &CanonicalToolResult) -> Vec<u64> {
    // Reuse LF coordinates across different queries on these same bytes. An
    // absent index for newline-dense input is not a cached success.
    if canonical.kind != CanonicalToolResultKind::Text
        || !canonical.complete
        || canonical.bytes.len() < 16 * 1024
    {
        return canonical_line_starts(&canonical.bytes).unwrap_or_default();
    }
    let key = ExactReuseKey {
        operation: "source.line_starts",
        inputs: (),
        source_revision: (canonical.sha256.clone(), canonical.exact_bytes),
        backend: "canonical_utf8",
        configuration: (),
    };
    let cache = FILE_LINE_INDEXES.get_or_init(|| ExactResultCache::new(32, 1024 * 1024));
    if let Some(starts) = cache.get(&key) {
        return (*starts).clone();
    }
    let Ok(starts) = canonical_line_starts(&canonical.bytes) else {
        return Vec::new();
    };
    let charge = starts.capacity() * std::mem::size_of::<u64>() + 256;
    if charge <= 128 * 1024 {
        cache.insert(key, Arc::new(starts.clone()), charge);
    }
    starts
}

fn producer_snapshot_metadata(
    canonical: &CanonicalToolResult,
    artifact_id: String,
) -> LogicalArtifactMetadata {
    LogicalArtifactMetadata {
        version: LOGICAL_ARTIFACT_METADATA_VERSION,
        artifact_id,
        canonical_kind: canonical.kind,
        canonical_sha256: canonical.sha256.clone(),
        retained_sha256: None,
        canonical_bytes: canonical.exact_bytes,
        retained_bytes: canonical.exact_bytes,
        capture_complete: canonical.complete,
        complete: canonical.unavailable_ranges.is_empty(),
        unavailable_ranges: canonical.unavailable_ranges.clone(),
        json_pointers: canonical.json_pointers.clone(),
        sections: canonical.sections.clone(),
        // An absent dense table uses batch-local checkpoints on demand.
        line_starts: producer_line_starts(canonical),
        segments: Vec::new(),
    }
}

/// Select exact excerpts from the canonical bytes the producer still owns.
/// The caller must have persisted this same identity before exposing its handle.
pub fn select_producer_snapshot(
    canonical: &CanonicalToolResult,
    artifact_id: &str,
    selectors: Vec<ToolOutputSelector>,
    token_ceiling: usize,
) -> Result<ReadToolOutputResult, ReadToolOutputError> {
    select_tool_output_snapshot(
        &producer_snapshot_metadata(canonical, artifact_id.to_owned()),
        &canonical.bytes,
        selectors,
        token_ceiling,
    )
}


#[derive(Clone, Copy, PartialEq, Eq)]
enum FileSelectionBudget {
    Script,
    Model(usize),
}

type FileSelectionKey =
    ExactReuseKey<Option<Vec<ToolOutputSelector>>, (String, u64), &'static str, FileSelectionBudget>;

type PreparedFileSelection = (ReadToolOutputResult, Option<ToolOutputSelector>);

static FILE_SELECTIONS: OnceLock<ExactResultCache<FileSelectionKey, PreparedFileSelection>> =
    OnceLock::new();

/// Native read_file already opened and hashed the current authorized bytes.
/// Only byte-derived preparation is reused; the caller remains responsible for
/// paths, receipts, inspection, recovery artifacts and the current delivery.
pub fn select_current_file_snapshot(
    canonical: &CanonicalToolResult,
    selectors: Option<Vec<ToolOutputSelector>>,
    script: bool,
    token_ceiling: usize,
) -> Result<(ReadToolOutputResult, Option<ToolOutputSelector>), ReadToolOutputError> {
    let budget = if script {
        FileSelectionBudget::Script
    } else {
        FileSelectionBudget::Model(
            token_ceiling.min(RECOVERY_AGGREGATE_TOKEN_CEILING.saturating_sub(1_000)),
        )
    };
    // Cache only queries resolved from the current canonical bytes. JSON
    // pointers here are lexical addresses validated by the selector owner.
    // Structural indexes and other dependencies are not covered by this key.
    let key = (canonical.kind == CanonicalToolResultKind::Text
        && canonical.complete
        && canonical.unavailable_ranges.is_empty()
        && canonical.sections.is_empty()
        && canonical.bytes.len() >= 1024
        && selectors.as_ref().is_none_or(|selectors| {
            selectors.iter().all(|selector| matches!(selector,
                ToolOutputSelector::Lines { .. }
                | ToolOutputSelector::Bytes { .. }
                | ToolOutputSelector::Tail { .. }
                | ToolOutputSelector::JsonPointer { .. }
                | ToolOutputSelector::Search { regex: false, enclosing: false, .. }))
        }))
        .then(|| ExactReuseKey {
            operation: "read_file.selection",
            inputs: selectors.clone(),
            source_revision: (canonical.sha256.clone(), canonical.exact_bytes),
            backend: "current_file_text",
            configuration: budget,
        });
    let cache = FILE_SELECTIONS.get_or_init(|| ExactResultCache::new(32, 2 * 1024 * 1024));
    if let Some(result) = key.as_ref().and_then(|key| cache.get(key)) {
        return Ok((*result).clone());
    }
    let (result, continuation) = match budget {
        FileSelectionBudget::Script => select_file_snapshot_for_script(canonical, selectors)?,
        FileSelectionBudget::Model(tokens) => {
            select_file_snapshot_with_ceiling(canonical, selectors, tokens)?
        }
    };
    // A normal default preview can have an exact continuation. It carries
    // no artifact ID; the caller binds recovery to this new observation.
    // Never cache an incomplete explicit selection or search cursor.
    if let Some(key) = key
        && (continuation.is_none()
            || (key.inputs.is_none()
                && matches!(continuation, Some(ToolOutputSelector::Bytes { .. }))))
        && result.selection_outcome() == crate::SelectionStatus::Complete
        && result.results.iter().all(|row| {
            !row.selector.is_search()
                || row.value.as_ref().is_some_and(|value| {
                    value["coverage_complete"] == true && value["search_exhausted"] == true
                })
        })
        && result.results.iter().all(|row| row.exact_bytes.unwrap_or(0) <= 256 * 1024)
        && let Ok(encoded) = script_pages::serialized_len(&result)
        && let Ok(inputs) = script_pages::serialized_len(&key.inputs)
        && encoded.saturating_add(inputs) <= 256 * 1024
    {
        let charge = encoded + inputs + 1024;
        cache.insert(key, Arc::new((result.clone(), continuation.clone())), charge);
    }
    Ok((result, continuation))
}

/// Script consumers get exact data independently of the cell's display budget.
/// Bound the serialized payload, including escaping, rather than its token estimate.
pub fn select_file_snapshot_for_script(
    canonical: &CanonicalToolResult,
    selectors: Option<Vec<ToolOutputSelector>>,
) -> Result<(ReadToolOutputResult, Option<ToolOutputSelector>), ReadToolOutputError> {
    let metadata = producer_snapshot_metadata(canonical, uuid::Uuid::nil().to_string());
    let default_read = selectors.is_none();
    // Preview/full_snapshot callers reserve one page and consume a byte
    // continuation. Explicit requests instead span script pages of this same
    // immutable selection. Leave a page for the outer native receipt and keep
    // the existing aggregate transport bound, including JSON escaping.
    let selection_limit = if default_read {
        script_pages::PAGE_BYTES
    } else {
        script_pages::MAX_INLINE_RUNTIME_RESULT_BYTES - script_pages::PAGE_BYTES
    };
    let content_limit = selection_limit - script_pages::METADATA_RESERVE;
    let selectors = selectors.unwrap_or_else(|| {
        let mut end = canonical.exact_bytes.min(script_pages::PAGE_BYTES as u64) as usize;
        if let Err(error) = std::str::from_utf8(&canonical.bytes[..end])
            && error.error_len().is_none()
        {
            // A default text page must not split its last Unicode scalar.
            // Genuine binary data keeps the exact byte/base64 contract.
            end = error.valid_up_to();
        }
        vec![ToolOutputSelector::Bytes {
            start: 0,
            end: end as u64,
        }]
    });
    // Scripts get the same semantic-address validation as direct and recovered
    // selections: malformed, incomplete or ambiguous JSON never presents a
    // decoded value.
    let pointers = selectors
        .iter()
        .any(|selector| matches!(selector, ToolOutputSelector::JsonPointer { .. }))
        .then(|| ValidatedJsonPointers::for_selectors(&metadata, &canonical.bytes, &selectors));
    let metadata = pointers
        .as_ref()
        .map_or(metadata, |pointers| pointers.metadata.clone());
    let mut response = ReadToolOutputResult {
        artifact_id: metadata.artifact_id.clone(),
        canonical_sha256: canonical.sha256.clone(),
        canonical_bytes: canonical.exact_bytes,
        retained_bytes: canonical.exact_bytes,
        capture_complete: canonical.complete,
        complete: true,
        unavailable_ranges: canonical.unavailable_ranges.clone(),
        results: Vec::new(),
    };
    let mut continuation = None;
    // The envelope and previously selected fragments do not change while
    // admitting the next selector. Size each fragment once instead of
    // serializing the growing prefix (up to 64 times).
    let mut cost = SelectorResponseCost::new(&metadata, &[]);
    let envelope_bytes = script_pages::serialized_len(&response).unwrap_or(selection_limit);
    let checkpoints = OnceLock::new();
    let source = SelectorSource::new(&metadata, &canonical.bytes, &selectors, &checkpoints, None)?;
    let selectors = normalize_tool_output_selectors_with_fit(selectors, &source, |selector| {
        exact_script_fragment_price(
            &source, selector,
            script_pages::CONTENT_BYTES.saturating_sub(envelope_bytes),
        ).is_some_and(|(_, fits)| fits)
    });
    let mut result_bytes = 0usize;
    for selector in selectors {
        let remaining = content_limit
            .saturating_sub(envelope_bytes)
            .saturating_sub(result_bytes)
            .saturating_sub(usize::from(!response.results.is_empty()));
        let mut semantic_overflow = false;
        let mut selected = if let Some(invalid) = pointers
            .as_ref()
            .and_then(|pointers| pointers.invalid_result(&selector))
        {
            invalid
        } else if matches!(selector, ToolOutputSelector::Tail { .. }) {
            snapshot_tail_result(&selector, &canonical.bytes, remaining)
        } else if matches!(selector, ToolOutputSelector::Structured { .. }) {
            let coverage_complete = metadata.coverage_complete();
            structured::select_snapshot(&canonical.bytes, &metadata.line_starts, None, selector.clone(), coverage_complete, None,
                |frame| script_pages::serialized_len(frame).map_or(0, |bytes| remaining.saturating_sub(bytes)))
        } else if selector.is_search() {
            search_logical_artifact(
                &source,
                selector.clone(),
                SearchBudget::SelectorBytes(remaining),
                usize::MAX,
                &response.results,
                Some(&cost),
                None,
            )
        } else if let Some(range) = oversized_json_selection(
            &source, &selector, remaining, None,
        ).or_else(|| {
            exact_script_fragment_price(&source, &selector, remaining)
                .filter(|(_, fits)| !fits)
                .map(|(range, _)| range)
        }) {
            semantic_overflow = true;
            let mut result = ToolOutputSelectorResult::state(
                selector.clone(), ToolOutputSelectorStatus::SelectorTooLarge,
            );
            result.exact_bytes = Some(range.len());
            result.canonical_range = Some(range);
            result
        } else {
            exact_selector_result(&source, selector.clone())
        };
        loop {
            // Reserve enough room for all remaining selectors' overflow metadata.
            let serialized = script_pages::serialized_len(&selected)
                .map_err(|error| ReadToolOutputError::InvalidRange(error.to_string()))?;
            let selected_cost = SelectorPartCost {
                serialized: TokenCountEstimate::from_byte_count(serialized),
                successful: selected.status == ToolOutputSelectorStatus::Ok,
                complete: selected.complete,
            };
            let next_bytes = result_bytes
                .saturating_add(serialized)
                .saturating_add(usize::from(!response.results.is_empty()));
            let fits = envelope_bytes.saturating_add(next_bytes) <= content_limit;
            // Preserve terminal failures in the reserved manifest space. An
            // aggregate omission would advertise a retry for an invalid selector.
            let terminal = !selected.status.is_resumable();
            if terminal && !fits && selected.message.take().is_some() {
                continue;
            }
            if terminal || (fits && !semantic_overflow) {
                result_bytes = next_bytes;
                cost.push(selected_cost);
                response.results.push(selected);
                break;
            }
            if default_read
                && let Some(range) = selected.canonical_range
                && range.end > 1
            {
                if let Ok(text) = std::str::from_utf8(&canonical.bytes[..range.end as usize]) {
                    // Prefix serialization is monotonic only on this UTF-8
                    // byte-selector branch, not on merged search hydration.
                    let mut low = 0;
                    let mut high = text.len();
                    let mut best = successful_byte_selector_result(CanonicalByteRange::new(0, 0), &[]);
                    while low < high {
                        let mut end = low + (high - low).div_ceil(2);
                        while end > low && !text.is_char_boundary(end) { end -= 1; }
                        if end == low {
                            end += text[low..].chars().next().map_or(0, char::len_utf8);
                        }
                        let candidate = successful_byte_selector_result(CanonicalByteRange::new(0, end as u64), &canonical.bytes[..end]);
                        let fits = script_pages::serialized_len(&candidate)
                            .map_err(|error| ReadToolOutputError::InvalidRange(error.to_string()))?
                            <= remaining;
                        if fits { low = end; best = candidate; } else {
                            high = end.saturating_sub(1);
                            while high > low && !text.is_char_boundary(high) { high -= 1; }
                        }
                    }
                    selected = best;
                    semantic_overflow = false;
                    // The common admission path below still checks the hard cap.
                    continue;
                }
                // Binary prefixes are exact base64 selections; requiring UTF-8
                // here can shrink a leading invalid byte to an empty page.
                let end = range.end as usize / 2;
                selected = successful_byte_selector_result(
                    CanonicalByteRange::new(0, end as u64),
                    &canonical.bytes[..end],
                );
                semantic_overflow = false;
                continue;
            }
            let mut omitted = selected
                .canonical_range
                .map(|range| {
                    too_large_result(
                        selector.clone(),
                        range,
                        Vec::new(),
                        &metadata,
                        &canonical.bytes,
                        RECOVERY_AGGREGATE_TOKEN_CEILING,
                    )
                })
                .unwrap_or_else(|| {
                    ToolOutputSelectorResult::state(
                        selector.clone(),
                        ToolOutputSelectorStatus::AggregateOmitted,
                    )
                });
            omitted.status = ToolOutputSelectorStatus::AggregateOmitted;
            omitted.exact_bytes = selected.exact_bytes;
            omitted.canonical_range = selected.canonical_range;
            // The bounded prefix alone is not a complete recovery recipe when
            // the range is too large for an automatic subdivision plan.
            if let (Some(range), Some(ToolOutputSelector::Bytes { end, .. })) =
                (selected.canonical_range, omitted.child_selectors.first())
                && *end < range.end
            {
                omitted.child_selectors.push(ToolOutputSelector::Bytes {
                    start: *end,
                    end: range.end,
                });
            }
            omitted.message = Some("Selection exceeds the aggregate script delivery budget; recover the exact range through continuation or child_selectors, not the original selector.".into());
            let serialized = script_pages::serialized_len(&omitted)
                .map_err(|error| ReadToolOutputError::InvalidRange(error.to_string()))?;
            result_bytes = result_bytes
                .saturating_add(serialized)
                .saturating_add(usize::from(!response.results.is_empty()));
            cost.push(SelectorPartCost {
                serialized: TokenCountEstimate::from_byte_count(serialized),
                successful: omitted.status == ToolOutputSelectorStatus::Ok,
                complete: omitted.complete,
            });
            response.results.push(omitted);
            break;
        }
    }
    response.complete = response.results.iter().all(ToolOutputSelectorResult::is_complete);
    if default_read
        && let Some(end) = response
            .results
            .first()
            .and_then(|result| result.canonical_range.map(|range| range.end))
        && end < canonical.exact_bytes
    {
        continuation = Some(ToolOutputSelector::Bytes {
            start: end,
            end: canonical.exact_bytes,
        });
    }
    if !script_pages::serialized_len(&response).is_ok_and(|bytes| bytes <= selection_limit) {
        return Err(ReadToolOutputError::InvalidRange(
            "selector response exceeds the aggregate script delivery budget; use fewer selectors".into(),
        ));
    }
    Ok((response, continuation))
}

pub fn select_file_snapshot_with_ceiling(
    canonical: &CanonicalToolResult,
    selectors: Option<Vec<ToolOutputSelector>>,
    token_ceiling: usize,
) -> Result<(ReadToolOutputResult, Option<ToolOutputSelector>), ReadToolOutputError> {
    let token_ceiling = token_ceiling.min(RECOVERY_AGGREGATE_TOKEN_CEILING.saturating_sub(1_000));
    let artifact_id = uuid::Uuid::nil().to_string();
    if let Some(selectors) = selectors {
        let metadata = producer_snapshot_metadata(canonical, artifact_id);
        return select_tool_output_snapshot(&metadata, &canonical.bytes, selectors, token_ceiling)
            .map(|result| (result, None));
    }
    // Leave room for the file-specific path, coverage, and continuation fields,
    // and the enclosing code-mode result, outside the shared recovery envelope.
    let page_bytes = largest_fitting_byte_prefix(
        &artifact_id,
        canonical.exact_bytes,
        CanonicalByteRange::new(0, canonical.exact_bytes),
        &canonical.bytes,
        token_ceiling,
    );
    let budget_error = || ReadToolOutputError::InvalidRange(
        "response budget is too small for the first source fragment".into(),
    );
    if page_bytes == 0 && canonical.exact_bytes != 0 {
        return Err(budget_error());
    }
    let range = CanonicalByteRange::new(0, page_bytes);
    let continuation = (page_bytes < canonical.exact_bytes).then_some(ToolOutputSelector::Bytes {
        start: page_bytes,
        end: canonical.exact_bytes,
    });
    let response = ReadToolOutputResult {
        artifact_id,
        canonical_sha256: canonical.sha256.clone(),
        canonical_bytes: canonical.exact_bytes,
        retained_bytes: canonical.exact_bytes,
        capture_complete: true,
        complete: true,
        unavailable_ranges: Vec::new(),
        results: vec![successful_byte_selector_result(
            range,
            &canonical.bytes[..page_bytes as usize],
        )],
    };
    if !response_fits_recovery_token_ceiling(&response, token_ceiling) {
        return Err(budget_error());
    }
    Ok((response, continuation))
}
