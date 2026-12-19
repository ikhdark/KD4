//! Reconstruct exact selections and advance uncovered search context from recovery pages.
use base64::Engine as _;

use super::ContinuationStopReason;
use crate::{ToolOutputSelector, ToolOutputSelectorResult, ToolOutputSelectorStatus};

pub(super) fn merge_adjacent_recovery_pages(results: &mut Vec<ToolOutputSelectorResult>) {
    let mut merged: Vec<ToolOutputSelectorResult> = Vec::with_capacity(results.len());
    for page in std::mem::take(results) {
        if let Some(previous) = merged.last_mut()
            && previous.status == ToolOutputSelectorStatus::Ok
            && page.status == ToolOutputSelectorStatus::Ok
            && previous.complete
            && page.complete
            && previous.continuation.is_none()
            && page.continuation.is_none()
            && matches!(previous.selector, ToolOutputSelector::Bytes { .. })
            && matches!(page.selector, ToolOutputSelector::Bytes { .. })
            && let (Some(left), Some(right)) = (previous.canonical_range, page.canonical_range)
            && left.end == right.start
            && let (Some(text), Some(next)) = (&mut previous.text, &page.text)
        {
            text.push_str(next);
            previous.canonical_range =
                Some(codex_tools::CanonicalByteRange::new(left.start, right.end));
            previous.selector = ToolOutputSelector::Bytes {
                start: left.start,
                end: right.end,
            };
            previous.exact_bytes = Some(right.end - left.start);
            previous.child_selectors.clear();
            previous.subdivision_plan = None;
            previous.message = None;
        } else {
            merged.push(page);
        }
    }
    *results = merged;
}

// Check only range metadata until coverage is complete. Incomplete owners must
// not repeatedly decode/copy all previously accepted fragments.
pub(super) fn selection_has_coverage(
    owner: &ToolOutputSelectorResult,
    pages: &[ToolOutputSelectorResult],
) -> bool {
    let mut cursor = owner.canonical_range.map_or(0, |range| range.start);
    selection_has_coverage_from(owner, pages, &mut cursor)
}

pub(super) fn selection_has_coverage_from(
    owner: &ToolOutputSelectorResult,
    pages: &[ToolOutputSelectorResult],
    cursor: &mut u64,
) -> bool {
    if pages.iter().any(|page| {
        page.selector == owner.selector
            && page.status == ToolOutputSelectorStatus::Ok
            && page.complete
            && page.continuation.is_none()
    }) {
        return true;
    }
    let Some(range) = owner.canonical_range else {
        return false;
    };
    while *cursor < range.end {
        let next = pages
            .iter()
            .filter(|page| {
                page.status == ToolOutputSelectorStatus::Ok
                    && page.complete
                    && page.continuation.is_none()
                    && (page.text.is_some() || page.data_base64.is_some())
            })
            .filter_map(|page| page.canonical_range)
            .filter(|page| page.start <= *cursor && *cursor < page.end)
            .map(|page| page.end)
            .max();
        let Some(next) = next else {
            return false;
        };
        *cursor = next;
    }
    true
}

pub(super) fn reconstruct_selection(
    owner: &ToolOutputSelectorResult,
    pages: &[ToolOutputSelectorResult],
) -> Option<ToolOutputSelectorResult> {
    if let Some(page) = pages.iter().find(|page| {
        page.selector == owner.selector
            && page.status == ToolOutputSelectorStatus::Ok
            && page.complete
            && page.continuation.is_none()
    }) {
        return Some(page.clone());
    }
    let range = owner.canonical_range?;
    let mut pages = pages
        .iter()
        .filter(|page| {
            page.status == ToolOutputSelectorStatus::Ok
                && page.complete
                && page.continuation.is_none()
                // JSON values and search metadata are not canonical byte
                // fragments, even when their selected ranges overlap.
                && (page.text.is_some() || page.data_base64.is_some())
                && page
                    .canonical_range
                    .is_some_and(|r| r.start < range.end && range.start < r.end)
        })
        .collect::<Vec<_>>();
    pages.sort_by_key(|page| page.canonical_range.map(|r| r.start));
    let mut cursor = range.start;
    let mut bytes = Vec::new();
    for page in pages {
        let page_range = page.canonical_range?;
        if page_range.end <= cursor {
            continue;
        }
        if page_range.start > cursor {
            return None;
        }
        let decoded;
        let fragment = if let Some(text) = &page.text {
            text.as_bytes()
        } else {
            decoded = base64::engine::general_purpose::STANDARD
                .decode(page.data_base64.as_ref()?)
                .ok()?;
            decoded.as_slice()
        };
        if fragment.len() as u64 != page_range.end.checked_sub(page_range.start)? {
            return None;
        }
        let end = page_range.end.min(range.end);
        bytes.extend_from_slice(
            &fragment[usize::try_from(cursor - page_range.start).ok()?
                ..usize::try_from(end - page_range.start).ok()?],
        );
        cursor = end;
    }
    if cursor != range.end || bytes.len() as u64 != range.end.checked_sub(range.start)? {
        return None;
    }
    let mut result = owner.clone();
    result.status = ToolOutputSelectorStatus::Ok;
    result.complete = true;
    result.exact_bytes = Some(bytes.len() as u64);
    result.continuation = None;
    if !matches!(owner.selector, ToolOutputSelector::Tail { .. }) {
        result.child_selectors.clear();
    }
    result.subdivision_plan = None;
    result.message = None;
    result.text = None;
    if !matches!(owner.selector, ToolOutputSelector::Tail { .. }) {
        result.value = None;
    }
    result.data_base64 = None;
    if matches!(owner.selector, ToolOutputSelector::JsonPointer { .. }) {
        result.value = Some(serde_json::from_slice(&bytes).ok()?);
    } else {
        match String::from_utf8(bytes) {
            Ok(text) => result.text = Some(text),
            Err(error) => result.data_base64 = Some(
                base64::engine::general_purpose::STANDARD.encode(error.into_bytes()),
            ),
        }
    }
    Some(result)
}

pub(super) fn missing_search_context(owner: &ToolOutputSelectorResult) -> Vec<ToolOutputSelector> {
    owner.value.as_ref()
        .and_then(|value| value["missing_context"].as_array())
        .into_iter().flatten()
        .filter_map(|value| serde_json::from_value(value.clone()).ok())
        .collect()
}

pub(super) fn push_uncovered_bytes(
    pending: &mut Vec<ToolOutputSelector>,
    delivered: &[(u64, u64)],
    mut cursor: u64,
    limit: u64,
) {
    for &(left, right) in delivered {
        let gap_end = left.min(limit);
        if cursor < gap_end {
            pending.push(ToolOutputSelector::Bytes { start: cursor, end: gap_end });
        }
        cursor = cursor.max(right.min(limit));
        if cursor >= limit {
            return;
        }
    }
    if cursor < limit {
        pending.push(ToolOutputSelector::Bytes { start: cursor, end: limit });
    }
}

pub(super) fn pending_search_context(
    owner: &ToolOutputSelectorResult,
    delivered: &[(u64, u64)],
) -> Vec<ToolOutputSelector> {
    let mut pending = Vec::new();
    for selector in missing_search_context(owner) {
        if let ToolOutputSelector::Bytes { start, end } = selector {
            push_uncovered_bytes(&mut pending, delivered, start, end);
        } else {
            pending.push(selector);
        }
    }
    pending
}

pub(super) fn shortened_search_cursor(owner: &ToolOutputSelectorResult) -> Option<ToolOutputSelector> {
    let value = owner.value.as_ref()?;
    if value["page_shortened"] != true {
        return None;
    }
    // The normal next-page cursor keeps its original width. Recovery, like
    // read_file's recipe, must request only the missing part of this page.
    let mut cursor = owner.continuation.clone()?;
    let ToolOutputSelector::Search { max_results, .. } = &mut cursor else {
        return None;
    };
    let total = usize::try_from(value["total_matches"].as_u64()?).ok()?;
    let returned = usize::try_from(value["matches_returned"].as_u64()?).ok()?;
    *max_results = (*max_results).min(total).saturating_sub(returned);
    (*max_results > 0).then_some(cursor)
}

pub(super) fn selector_stop_reason(status: ToolOutputSelectorStatus) -> Option<ContinuationStopReason> {
    match status {
        ToolOutputSelectorStatus::Invalid => Some(ContinuationStopReason::InvalidSelector),
        ToolOutputSelectorStatus::NotFound => Some(ContinuationStopReason::SelectorNotFound),
        ToolOutputSelectorStatus::Ok
        | ToolOutputSelectorStatus::SelectorTooLarge
        | ToolOutputSelectorStatus::AggregateOmitted => None,
    }
}

pub(super) fn next_owner_continuation(
    predecessor: &ToolOutputSelectorResult,
    consumed: &ToolOutputSelector,
) -> Option<ToolOutputSelector> {
    if let (
        Some(plan),
        ToolOutputSelector::Bytes {
            end: consumed_end, ..
        },
    ) = (predecessor.subdivision_plan.as_ref(), consumed)
        && *consumed_end < plan.range.end
    {
        return Some(ToolOutputSelector::Bytes {
            start: *consumed_end,
            end: consumed_end
                .saturating_add(plan.chunk_bytes.max(1))
                .min(plan.range.end),
        });
    }

    // A byte child drains only its owner's extent. Directory entries (and
    // the earlier prefix of a tail) are optional navigation, not fragments.
    if let ToolOutputSelector::Bytes { end, .. } = consumed
        && let Some(range) = predecessor.canonical_range
    {
        return (*end < range.end).then_some(ToolOutputSelector::Bytes {
            start: *end,
            end: range.end,
        });
    }
    predecessor
        .child_selectors
        .iter()
        .position(|child| child == consumed)
        .and_then(|index| predecessor.child_selectors.get(index.saturating_add(1)))
        .cloned()
}
