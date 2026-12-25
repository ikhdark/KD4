//! Owns the subdivision of a selection that is too large.

use codex_protocol::artifact::script_pages::serialized_len;
use codex_tools::CanonicalByteRange;
use codex_utils_string::TokenCountEstimate;

use crate::ByteSubdivisionPlan;
use crate::LogicalArtifactMetadata;
use crate::ToolOutputSelector;
use crate::ToolOutputSelectorResult;
use crate::ToolOutputSelectorStatus;
use crate::selector::line_index::SelectorSource;
use crate::selector::pricing::SelectorResponseCost;
use crate::selector::pricing::largest_fitting_byte_prefix;
use crate::selector::pricing::selector_serialized_cost;
use crate::selector::ranges::selector_range_and_children;
use crate::snapshot::authentication::validated_snapshot_range;
use super::oversized_json_selection;
use super::successful_exact_selector_result;

const MAX_AUTOMATIC_SUBDIVISIONS: u64 = 64;

const MAX_AUTOMATIC_SUBDIVISION_BYTES: u64 = 64 * 1_024;

const OMITTED_FITS_ALONE: &str = "selection does not fit beside the other results of this response, but fits a response of its own; request the continuation, which repeats the original selector, alone, or use child_selectors";

const OMITTED_TOO_LARGE_ALONE: &str = "selection does not fit even a response of its own; retry only with continuation or child_selectors, never the original selector";

/// The descriptor that stands in for a selected result which the aggregate
/// budget cannot carry. The caller knows whether a response of its own could.
pub(crate) fn aggregate_omitted_result(
    selector: ToolOutputSelector,
    selected: &ToolOutputSelectorResult,
    child_selectors: Vec<ToolOutputSelector>,
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    token_ceiling: usize,
    fits_alone: bool,
) -> ToolOutputSelectorResult {
    let original = selector.clone();
    let mut omitted = if let Some(range) = selected.canonical_range {
        too_large_result(selector, range, child_selectors, metadata, snapshot, token_ceiling)
    } else {
        let mut omitted =
            ToolOutputSelectorResult::state(selector, ToolOutputSelectorStatus::AggregateOmitted);
        omitted.continuation = child_selectors.first().cloned();
        omitted.child_selectors = child_selectors;
        omitted
    };
    if fits_alone {
        // A next-page cursor of the omitted page is not deliverable either.
        omitted.continuation = Some(original);
    }
    omitted.message = Some(
        if fits_alone { OMITTED_FITS_ALONE } else { OMITTED_TOO_LARGE_ALONE }.to_string(),
    );
    omitted.status = ToolOutputSelectorStatus::AggregateOmitted;
    omitted.exact_bytes = selected.exact_bytes;
    omitted.canonical_range = selected.canonical_range;
    omitted
}

const EXACT_SELECTOR_TOO_LARGE: &str =
    "exact selector exceeds the bounded response; retry only with continuation or child_selectors, never the parent selector";

pub(crate) fn too_large_result(
    selector: ToolOutputSelector,
    range: CanonicalByteRange,
    child_selectors: Vec<ToolOutputSelector>,
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    token_ceiling: usize,
) -> ToolOutputSelectorResult {
    let chunk_bytes = largest_fitting_byte_prefix(
        &metadata.artifact_id,
        metadata.canonical_bytes,
        range,
        snapshot,
        token_ceiling,
    );
    let mut children = Vec::new();
    if chunk_bytes != 0 {
        children.push(ToolOutputSelector::Bytes {
            start: range.start,
            end: range.start.saturating_add(chunk_bytes).min(range.end),
        });
    }
    children.extend(child_selectors);
    let mut result = ToolOutputSelectorResult {
        selector,
        status: ToolOutputSelectorStatus::SelectorTooLarge,
        complete: false,
        exact_bytes: Some(range.len()),
        canonical_range: Some(range),
        text: None,
        value: None,
        data_base64: None,
        // A uniform plan is a promise that every chunk it names can be read.
        // Advertise one only where that is verified; otherwise the recomputed
        // continuation is the honest answer, and the field already permits it.
        subdivision_plan: verified_subdivision_plan(range, chunk_bytes),
        child_selectors: children,
        continuation: None,
        message: Some(
            EXACT_SELECTOR_TOO_LARGE
                .to_string(),
        ),
    };
    // An optional directory entry is not a byte continuation, especially
    // the prefix preceding a bounded tail when no fragment fits.
    if chunk_bytes != 0 {
        result.continuation = result.child_selectors.first().cloned();
    }
    // The first child is the existing continuation and must survive even if
    // its metadata alone is above this fragment ceiling. Size the frame once,
    // then each additional child once; removing a suffix cannot affect either.
    let children = std::mem::take(&mut result.child_selectors);
    if !children.is_empty() {
        let mut size = SelectorResponseCost::new(metadata, &[])
            .with_next(selector_serialized_cost(&result), metadata.complete)
            .add_delimited(TokenCountEstimate::new(",\"child_selectors\":[]"));
        for child in children {
            let member = serialized_len(&child).unwrap_or(usize::MAX);
            size = size.add_delimited(TokenCountEstimate::from_byte_count(
                member.saturating_add(usize::from(!result.child_selectors.is_empty())),
            ));
            if !result.child_selectors.is_empty() && size.tokens() > token_ceiling {
                break;
            }
            result.child_selectors.push(child);
        }
    }
    result
}

/// A uniform subdivision plan, but only where its guarantees hold.
///
/// The plan claims every chunk of `chunk_bytes` in `range` can be drained, and
/// the auto-drain path only accepts a plan that stays inside its own limits.
/// Advertising one outside them — 265 chunks of 278 bytes, in the case that
/// motivated this — costs a round trip per chunk and never completes.
fn verified_subdivision_plan(
    range: CanonicalByteRange,
    chunk_bytes: u64,
) -> Option<ByteSubdivisionPlan> {
    if range.is_empty() || chunk_bytes == 0 || range.len() > MAX_AUTOMATIC_SUBDIVISION_BYTES {
        return None;
    }
    let chunk_count = range.len().div_ceil(chunk_bytes);
    if chunk_count > MAX_AUTOMATIC_SUBDIVISIONS {
        return None;
    }
    Some(ByteSubdivisionPlan {
        range,
        chunk_bytes,
        chunk_count,
        selector_kind: "bytes".to_string(),
    })
}

pub(crate) fn internally_drain_exact_subdivisions(
    source: &SelectorSource<'_>,
    original: &ToolOutputSelectorResult,
    token_ceiling: usize,
) -> Option<ToolOutputSelectorResult> {
    let plan = original.subdivision_plan.clone()?;
    if plan.selector_kind != "bytes"
        || plan.chunk_bytes == 0
        || plan.chunk_count == 0
        || plan.chunk_count > MAX_AUTOMATIC_SUBDIVISIONS
        || plan.range.len() > MAX_AUTOMATIC_SUBDIVISION_BYTES
        || plan.range.len().div_ceil(plan.chunk_bytes) != plan.chunk_count
    {
        return None;
    }
    let (range, children, _) = if matches!(original.selector, ToolOutputSelector::Tail { .. }) {
        (original.canonical_range, original.child_selectors.clone(), None)
    } else {
        selector_range_and_children(&original.selector, source).ok()?
    };
    if range != Some(plan.range) {
        return None;
    }
    // Every validated subdivision is contiguous in this same immutable source.
    // The checked count/width above defines that exact partition; validating
    // its complete range proves every child without reconstructing a Vec.
    let bytes = validated_snapshot_range(source.snapshot, plan.range).ok()?;
    if oversized_json_selection(
        source,
        &original.selector,
        codex_utils_string::approx_bytes_for_tokens(token_ceiling),
        None,
    ).is_some() {
        return None;
    }
    let mut completed =
        successful_exact_selector_result(original.selector.clone(), plan.range, children, bytes);
    if matches!(original.selector, ToolOutputSelector::Tail { .. }) {
        completed.value = original.value.clone();
    }
    completed.subdivision_plan = Some(plan.clone());
    completed.message = Some(format!(
        "internally drained all {} deterministic byte subdivisions",
        plan.chunk_count
    ));
    Some(completed)
}
