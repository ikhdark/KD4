//! Select and budget complete responses over producer or retained snapshots.
use codex_tools::CanonicalByteRange;
use tokio_util::sync::CancellationToken;

use crate::{
    LogicalArtifactMetadata, RECOVERY_AGGREGATE_TOKEN_CEILING, RECOVERY_FRAGMENT_TOKEN_CEILING,
    RECOVERY_RETRY_AVOIDANCE_TOKEN_MARGIN, RECOVERY_SELECTION_CANCELLED, ReadToolOutputError,
    ReadToolOutputResult, ToolOutputSelector, ToolOutputSelectorResult, ToolOutputSelectorStatus,
    check_selection_cancelled, selection_cancelled, source, structured,
};
use crate::json_pointers::ValidatedJsonPointers;
use crate::selector::exact::{
    exact_selector_result, internally_drain_exact_subdivisions, json_overflow_children,
    oversized_json_selection, snapshot_tail_result, successful_exact_selector_result, too_large_result,
};
use crate::selector::pricing::{
    SelectorResponseCost, largest_fitting_byte_prefix_with_text,
    response_fits_recovery_retry_avoidance_ceiling, response_fits_recovery_token_ceiling,
    selector_serialized_cost,
};
use crate::selector::ranges::{
    invalid_selector_result, normalize_tool_output_selectors_with_fit, selector_range,
    selector_range_and_children,
};
use crate::selector::search::{SearchBudget, search_logical_artifact};
use crate::snapshot::authentication::validated_snapshot_range;

/// Whether one selector would still come back complete.
///
/// A merged range is acceptable when it fits the fragment ceiling outright, or
/// when the auto-drain path can still return it whole in this same call. What
/// normalization must never produce is a range that can only come back as
/// `selector_too_large`, because the caller's own fragments would each have
/// succeeded.
///
/// This runs the same selection the read itself performs, on the real bytes, so
/// normalization and selection cannot disagree about what fits.
fn merged_selector_still_completes(
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    selector: &ToolOutputSelector,
    fragment_token_ceiling: usize,
    final_token_ceiling: usize,
) -> bool {
    let selected = select_logical_artifact(
        metadata,
        snapshot,
        selector.clone(),
        fragment_token_ceiling,
        final_token_ceiling,
        &[],
        None,
        usize::MAX,
        None,
        None,
    );
    match selected.status {
        ToolOutputSelectorStatus::Ok => true,
        ToolOutputSelectorStatus::SelectorTooLarge => {
            // Draining only counts when the read would actually accept the
            // drained result, which is the same ceiling the read applies.
            let Some(completed) =
                internally_drain_exact_subdivisions(
                    metadata,
                    snapshot,
                    &selected,
                    final_token_ceiling.saturating_add(RECOVERY_RETRY_AVOIDANCE_TOKEN_MARGIN),
                )
            else {
                return false;
            };
            let individual = ReadToolOutputResult {
                artifact_id: metadata.artifact_id.clone(),
                canonical_sha256: metadata.canonical_sha256.clone(),
                canonical_bytes: metadata.canonical_bytes,
                retained_bytes: metadata.retained_bytes,
                capture_complete: metadata.capture_complete,
                complete: true,
                unavailable_ranges: Vec::new(),
                results: vec![completed],
            };
            response_fits_recovery_retry_avoidance_ceiling(&individual, final_token_ceiling)
        }
        _ => false,
    }
}

fn normalize_tool_output_selectors(
    selectors: Vec<ToolOutputSelector>,
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    fragment_token_ceiling: usize,
    final_token_ceiling: usize,
) -> Vec<ToolOutputSelector> {
    normalize_tool_output_selectors_with_fit(selectors, metadata, |selector| {
        merged_selector_still_completes(
            metadata,
            snapshot,
            selector,
            fragment_token_ceiling,
            final_token_ceiling,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn select_logical_artifact(
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    selector: ToolOutputSelector,
    fragment_token_ceiling: usize,
    final_token_ceiling: usize,
    previous_results: &[ToolOutputSelectorResult],
    previous_cost: Option<&SelectorResponseCost>,
    structured_source_bytes: usize,
    structured_cache: Option<&structured::SnapshotRows>,
    cancellation: Option<&CancellationToken>,
) -> ToolOutputSelectorResult {
    if matches!(selector, ToolOutputSelector::Structured { .. }) {
        let owned_cost;
        let previous_cost = match previous_cost {
            Some(cost) => cost,
            None => {
                owned_cost = SelectorResponseCost::new(metadata, previous_results);
                &owned_cost
            }
        };
        // Like search, a page measures the whole response, including results
        // already selected in this transaction. Its projected JSON is also
        // charged against the caller's remaining source-byte budget, so that
        // budget shortens the page instead of discarding it.
        let coverage_complete = metadata.capture_complete
            && metadata.complete
            && metadata.unavailable_ranges.is_empty();
        return structured::select_snapshot(
            snapshot, &metadata.line_starts, structured_cache, selector, coverage_complete, cancellation, |frame| {
            let tokens = previous_cost
                .with_next(selector_serialized_cost(frame), metadata.complete)
                .tokens();
            let projected = frame
                .value
                .as_ref()
                .and_then(|value| serde_json::to_vec(value).ok())
                .map_or(usize::MAX, |value| value.len());
            codex_utils_string::approx_bytes_for_tokens(final_token_ceiling.saturating_sub(tokens))
                .min(structured_source_bytes.saturating_sub(projected))
        });
    }
    if selector.is_search() {
        return search_logical_artifact(
            (metadata, snapshot),
            selector,
            SearchBudget::ResponseTokens(final_token_ceiling),
            structured_source_bytes,
            previous_results,
            previous_cost,
            cancellation,
        );
    }
    if matches!(selector, ToolOutputSelector::JsonPointer { .. })
        && let Ok(Some(range)) = selector_range(&selector, metadata)
        && let Ok(bytes) = validated_snapshot_range(snapshot, range)
    {
        let mut individual = ReadToolOutputResult {
            artifact_id: metadata.artifact_id.clone(),
            canonical_sha256: metadata.canonical_sha256.clone(),
            canonical_bytes: metadata.canonical_bytes,
            retained_bytes: metadata.retained_bytes,
            capture_complete: metadata.capture_complete,
            complete: true,
            unavailable_ranges: Vec::new(),
            results: Vec::new(),
        };
        // The empty envelope says "failed"; adding one complete success says
        // "complete" (two more bytes), with no comma inside the results array.
        let envelope_bytes = serde_json::to_vec(&individual)
            .map_or(0, |bytes| bytes.len().saturating_add(2));
        let available = codex_utils_string::approx_bytes_for_tokens(final_token_ceiling)
            .saturating_sub(envelope_bytes);
        if oversized_json_selection(metadata, snapshot, &selector, available, cancellation).is_none()
            && !selection_cancelled(cancellation) {
            individual.results.push(successful_exact_selector_result(
                selector.clone(), range, Vec::new(), bytes,
            ));
            if response_fits_recovery_token_ceiling(&individual, final_token_ceiling)
                && let Some(result) = individual.results.pop()
            {
                return result;
            }
        }
        if selection_cancelled(cancellation) {
            return invalid_selector_result(selector, RECOVERY_SELECTION_CANCELLED);
        }
        let children =
            json_overflow_children(snapshot, range, &selector, fragment_token_ceiling, cancellation);
        if selection_cancelled(cancellation) {
            return invalid_selector_result(selector, RECOVERY_SELECTION_CANCELLED);
        }
        return too_large_result(selector, range, children, metadata, snapshot, fragment_token_ceiling);
    }
    // Exact text and base64 cannot serialize to fewer bytes than their source.
    // Validate the range before this lower-bound rejection.
    if !matches!(selector, ToolOutputSelector::JsonPointer { .. })
        && let Ok((Some(range), children, _)) = selector_range_and_children(&selector, metadata)
        && validated_snapshot_range(snapshot, range).is_ok()
        && range.len() > (final_token_ceiling as u64).saturating_mul(4)
    {
        return too_large_result(selector, range, children, metadata, snapshot, fragment_token_ceiling);
    }
    let mut result = if matches!(selector, ToolOutputSelector::Tail { .. }) {
        snapshot_tail_result(&selector, snapshot, structured_source_bytes)
    } else {
        exact_selector_result(metadata, snapshot, selector.clone())
    };
    let range = result.canonical_range;
    let children = result.child_selectors.clone();
    let individual = ReadToolOutputResult {
        artifact_id: metadata.artifact_id.clone(),
        canonical_sha256: metadata.canonical_sha256.clone(),
        canonical_bytes: metadata.canonical_bytes,
        retained_bytes: metadata.retained_bytes,
        capture_complete: metadata.capture_complete,
        complete: result.status == ToolOutputSelectorStatus::Ok && result.complete,
        unavailable_ranges: Vec::new(),
        results: vec![result.clone()],
    };
    if result.status == ToolOutputSelectorStatus::Ok
        // Try the whole exact selection under the unchanged final ceiling
        // before paying for display-sized fragments and reconstruction.
        && !response_fits_recovery_token_ceiling(&individual, final_token_ceiling)
        && let Some(range) = range
    {
        let value = matches!(selector, ToolOutputSelector::Tail { .. }).then(|| result.value.clone()).flatten();
        result = too_large_result(
            selector,
            range,
            children,
            metadata,
            snapshot,
            fragment_token_ceiling,
        );
        result.value = value;
    }
    result
}

/// Select from bytes already owned by a producer. Disk recovery uses this same
/// selector implementation after validating its persisted snapshot.
pub(crate) fn select_tool_output_snapshot(
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    selectors: Vec<ToolOutputSelector>,
    token_ceiling: usize,
) -> Result<ReadToolOutputResult, ReadToolOutputError> {
    let pointers = selectors
        .iter()
        .any(|selector| matches!(selector, ToolOutputSelector::JsonPointer { .. }))
        .then(|| ValidatedJsonPointers::for_selectors(metadata, snapshot, &selectors));
    select_tool_output_snapshot_indexed(
        (metadata, snapshot),
        selectors,
        token_ceiling,
        pointers.as_ref(),
        usize::MAX,
        None,
        None,
    )
}

/// Source bytes a successful selection charges against a recovery's
/// max_bytes, in the recovery owner's per-result terms: exact payload extents,
/// delivered search context, or a structured page's projected JSON.
pub(crate) fn recovery_source_charge(result: &ToolOutputSelectorResult) -> u64 {
    if result.status != ToolOutputSelectorStatus::Ok {
        return 0;
    }
    if matches!(result.selector, ToolOutputSelector::Structured { .. }) {
        return result
            .value
            .as_ref()
            .and_then(|value| serde_json::to_vec(value).ok())
            .map_or(0, |value| value.len() as u64);
    }
    if result.selector.is_search() {
        return result
            .value
            .as_ref()
            .and_then(|value| value["hydrated_ranges"].as_array())
            .into_iter()
            .flatten()
            .filter(|range| range["text"].is_string() || range["data_base64"].is_string())
            .filter_map(|range| {
                range["canonical_range"]["end"]
                    .as_u64()?
                    .checked_sub(range["canonical_range"]["start"].as_u64()?)
            })
            .sum();
    }
    result
        .canonical_range
        .filter(|_| result.text.is_some() || result.data_base64.is_some() || result.value.is_some())
        .map_or(0, CanonicalByteRange::len)
}

fn materialize_deferred_sections(
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    selectors: &[ToolOutputSelector],
) -> Option<LogicalArtifactMetadata> {
    let needs_missing_section = selectors.iter().any(|selector| match selector {
        ToolOutputSelector::Section { id } if id != "_code_index"
            && id != source::structure::DEFERRED_STRUCTURE =>
                !metadata.sections.iter().any(|section| section.id == *id),
        _ => false,
    });
    let needs_item_index = selectors.iter().any(|selector|
        matches!(selector, ToolOutputSelector::Search { enclosing: true, .. }))
        && !metadata.sections.iter().any(|section| section.id == "_code_index");
    if !(needs_missing_section || needs_item_index) || !metadata.capture_complete
        || !metadata.complete || !metadata.unavailable_ranges.is_empty()
        || metadata.canonical_bytes != snapshot.len() as u64
    {
        return None;
    }
    let deferred = metadata.sections.iter()
        .find(|section| section.id == source::structure::DEFERRED_STRUCTURE)?
        .value.as_ref()?;
    let markdown = deferred["markdown"].as_bool()?;
    if markdown && !needs_missing_section {
        return None;
    }
    let outline = selectors.iter().any(|selector| matches!(
        selector, ToolOutputSelector::Section { id } if source::structure::is_outline(id)
    ));
    let sections = source::structure::deferred_sections(
        deferred["path"].as_str()?, markdown, snapshot, &metadata.canonical_sha256, outline,
    )?;
    let mut enriched = metadata.clone();
    enriched.sections = sections;
    Some(enriched)
}

pub(crate) fn select_tool_output_snapshot_indexed(
    (metadata, snapshot): (&LogicalArtifactMetadata, &[u8]),
    selectors: Vec<ToolOutputSelector>,
    token_ceiling: usize,
    pointers: Option<&ValidatedJsonPointers>,
    source_bytes: usize,
    structured_cache: Option<&structured::SnapshotRows>,
    cancellation: Option<&CancellationToken>,
) -> Result<ReadToolOutputResult, ReadToolOutputError> {
    check_selection_cancelled(cancellation)?;
    let metadata = pointers.map_or(metadata, |pointers| &pointers.metadata);
    let metadata_with_structure = materialize_deferred_sections(metadata, snapshot, &selectors);
    let metadata = metadata_with_structure.as_ref().unwrap_or(metadata);
    check_selection_cancelled(cancellation)?;
    // Normalization decides merges against the same fragment ceiling selection
    // enforces, so it needs the bytes those merges would have to return.
    let selectors = normalize_tool_output_selectors(
        selectors,
        metadata,
        snapshot,
        token_ceiling.min(RECOVERY_FRAGMENT_TOKEN_CEILING),
        token_ceiling,
    );
    let mut response = ReadToolOutputResult {
        artifact_id: metadata.artifact_id.clone(),
        canonical_sha256: metadata.canonical_sha256.clone(),
        canonical_bytes: metadata.canonical_bytes,
        retained_bytes: metadata.retained_bytes,
        capture_complete: metadata.version != 0 && metadata.capture_complete,
        complete: false,
        unavailable_ranges: metadata.unavailable_ranges.clone(),
        results: Vec::with_capacity(selectors.len()),
    };
    let mut cost = SelectorResponseCost::new(metadata, &[]);
    let retry_ceiling = token_ceiling.saturating_add(RECOVERY_RETRY_AVOIDANCE_TOKEN_MARGIN);
    for (index, selector) in selectors.iter().enumerate() {
        check_selection_cancelled(cancellation)?;
        // Search and structured pages are not indivisible exact values. Share
        // the remaining response capacity so the first cannot starve later ones.
        let selection_ceiling = if selector.is_paged() {
            let occupied = cost.size(response.complete).tokens();
            // A page measures the entire response, including its existing envelope.
            occupied
                .saturating_add(token_ceiling.saturating_sub(occupied) / (selectors.len() - index))
                .min(token_ceiling)
        } else {
            token_ceiling
        };
        // Mirror the recovery owner's in-order source-byte charges so a later
        // structured page is shortened to what earlier selections leave.
        let structured_source_bytes = if source_bytes != usize::MAX
            && (selector.is_paged() || matches!(selector, ToolOutputSelector::Tail { .. }))
        {
            let remaining =
                response
                    .results
                    .iter()
                    .fold(source_bytes as u64, |remaining, result| {
                        let charge = recovery_source_charge(result);
                        if charge <= remaining {
                            remaining - charge
                        } else {
                            remaining
                        }
                    });
            usize::try_from(remaining).unwrap_or(usize::MAX)
        } else {
            source_bytes
        };
        // A lone script byte range has no siblings to starve. Size its first
        // UTF-8-aligned child against the actual escaped payload budget, leaving
        // one display fragment for the overflow descriptor and continuation.
        // Display-sized children can exhaust the drain's page limit long before
        // filling the script payload (each suffix also costs a subdivision).
        let fragment_ceiling = if selectors.len() == 1
            && matches!(selector, ToolOutputSelector::Bytes { .. })
            && selection_ceiling > RECOVERY_AGGREGATE_TOKEN_CEILING
            && source_bytes != usize::MAX
            && source_bytes >= codex_utils_string::approx_bytes_for_tokens(selection_ceiling)
        {
            selection_ceiling - RECOVERY_FRAGMENT_TOKEN_CEILING
        } else {
            selection_ceiling.min(RECOVERY_FRAGMENT_TOKEN_CEILING)
        };
        let mut selected =
            if let Some(message) = pointers.and_then(|pointers| pointers.error(selector)) {
                let mut result = ToolOutputSelectorResult::state(
                    selector.clone(),
                    ToolOutputSelectorStatus::Invalid,
                );
                result.message = Some(message.into());
                result.child_selectors = vec![ToolOutputSelector::Bytes {
                    start: 0,
                    end: metadata.retained_bytes,
                }];
                result
            } else {
                select_logical_artifact(
                    metadata,
                    snapshot,
                    selector.clone(),
                    fragment_ceiling,
                    selection_ceiling,
                    &response.results,
                    Some(&cost),
                    structured_source_bytes,
                    structured_cache,
                    cancellation,
                )
            };
        check_selection_cancelled(cancellation)?;
        if selected.status == ToolOutputSelectorStatus::SelectorTooLarge
            && let Some(completed) =
                internally_drain_exact_subdivisions(metadata, snapshot, &selected, retry_ceiling)
        {
            let completed_cost = selector_serialized_cost(&completed);
            let complete = (response.results.is_empty() || response.complete)
                && completed.status == ToolOutputSelectorStatus::Ok
                && completed.complete;
            if cost.with_next(completed_cost, complete).tokens() <= retry_ceiling
                || SelectorResponseCost::new(metadata, &[])
                    .with_next(completed_cost, true)
                    .tokens()
                    <= retry_ceiling
            {
                selected = completed;
            }
        }
        response.complete = (response.results.is_empty() || response.complete)
            && selected.status == ToolOutputSelectorStatus::Ok
            && selected.complete;
        cost.push(selector_serialized_cost(&selected));
        response.results.push(selected);
        if cost.size(response.complete).tokens() <= retry_ceiling {
            continue;
        }
        let Some(selected) = response.results.last_mut() else {
            unreachable!("the selected result was just appended");
        };
        if selected.status == ToolOutputSelectorStatus::Ok {
            let previous = &*selected;
            let mut omitted = previous
                .canonical_range
                .map(|range| {
                    too_large_result(
                        previous.selector.clone(),
                        range,
                        previous.child_selectors.clone(),
                        metadata,
                        snapshot,
                        token_ceiling.min(RECOVERY_FRAGMENT_TOKEN_CEILING),
                    )
                })
                .unwrap_or_else(|| {
                    let mut omitted = ToolOutputSelectorResult::state(
                        previous.selector.clone(),
                        ToolOutputSelectorStatus::AggregateOmitted,
                    );
                    omitted.child_selectors = previous.child_selectors.clone();
                    omitted
                });
            omitted.status = ToolOutputSelectorStatus::AggregateOmitted;
            omitted.exact_bytes = previous.exact_bytes;
            omitted.canonical_range = previous.canonical_range;
            // This page was omitted, so its next-page cursor is not deliverable.
            omitted.continuation = Some(previous.selector.clone());
            omitted.message = Some(
                "exact value cannot fit this final transaction; retry only with the advertised continuation or deterministic child selectors"
                    .to_string(),
            );
            *selected = omitted;
            cost.replace(cost.parts.len() - 1, selector_serialized_cost(selected));
        }
        response.complete = false;
        // A later selector can exhaust the envelope after an earlier value has
        // fitted. Keep the batch addressable instead of discarding every result
        // and forcing a model/tool retry with fewer selectors. Compact from the
        // tail so retained search hydration never references an omitted prefix.
        if cost.size(false).tokens() > token_ceiling {
            for index in (0..response.results.len()).rev() {
                let previous = &response.results[index];
                if !matches!(
                    previous.status,
                    ToolOutputSelectorStatus::Ok
                        | ToolOutputSelectorStatus::SelectorTooLarge
                        | ToolOutputSelectorStatus::AggregateOmitted
                ) {
                    continue;
                }
                let mut omitted = ToolOutputSelectorResult::state(
                    previous.selector.clone(),
                    ToolOutputSelectorStatus::AggregateOmitted,
                );
                omitted.exact_bytes = previous.exact_bytes;
                omitted.canonical_range = previous.canonical_range;
                omitted.continuation = Some(previous.selector.clone());
                response.results[index] = omitted;
                cost.replace(index, selector_serialized_cost(&response.results[index]));
                if cost.size(false).tokens() <= token_ceiling {
                    break;
                }
            }
        }
        if cost.size(false).tokens() > token_ceiling {
            return Err(ReadToolOutputError::InvalidRange(
                "normalized selector manifest cannot fit a bounded typed-overflow response; use fewer selectors"
                    .to_string(),
            ));
        }
    }
    response.complete = response
        .results
        .iter()
        .all(|result| result.status == ToolOutputSelectorStatus::Ok && result.complete);
    if !response_fits_recovery_retry_avoidance_ceiling(&response, token_ceiling) {
        return Err(ReadToolOutputError::InvalidRange(
            "selector response exceeds its final recovery ceiling".to_string(),
        ));
    }
    Ok(response)
}

/// Advertise a bounded window of independently readable pages. The original
/// continuation still describes the entire remaining extent.
pub fn bounded_page_selectors(
    artifact_id: &str,
    bytes: &[u8],
    mut start: u64,
    end: u64,
    token_ceiling: usize,
) -> Vec<ToolOutputSelector> {
    let mut pages = Vec::new();
    let end = end.min(bytes.len() as u64);
    // A validated UTF-8 tail can be sliced at later page boundaries without
    // rescanning the overlapping suffix. Invalid/binary tails keep the exact
    // per-range validation path, including readable suffixes after bad bytes.
    let text = bytes.get(start as usize..end as usize)
        .and_then(|tail| std::str::from_utf8(tail).ok());
    let text_start = start;
    while start < end && pages.len() < 8 {
        let range_text = text.and_then(|text| text.get((start - text_start) as usize..))
            .or_else(|| bytes.get(start as usize..end as usize)
                .and_then(|tail| std::str::from_utf8(tail).ok()));
        let length = largest_fitting_byte_prefix_with_text(
            artifact_id,
            bytes.len() as u64,
            CanonicalByteRange::new(start, end),
            bytes,
            token_ceiling,
            range_text,
        );
        if length == 0 {
            break;
        }
        pages.push(ToolOutputSelector::Bytes {
            start,
            end: start + length,
        });
        start += length;
    }
    pages
}
