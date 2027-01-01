//! Exact selector results, JSON miss hints and bounded subdivision recovery.
mod json_miss;
mod subdivision;
mod tail;

use codex_protocol::artifact::script_pages::serialized_len;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_tools::CanonicalByteRange;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    ToolOutputSelector, ToolOutputSelectorResult,
    ToolOutputSelectorStatus, selection_cancelled, selective_json,
};
use crate::selector::pricing::successful_byte_selector_result;
use crate::selector::line_index::SelectorSource;
use crate::selector::ranges::{invalid_selector_result, selector_range, selector_range_and_children};
use crate::snapshot::authentication::validated_snapshot_range;
pub(crate) use subdivision::aggregate_omitted_result;
pub(crate) use subdivision::internally_drain_exact_subdivisions;
pub(crate) use subdivision::too_large_result;
pub(crate) use tail::snapshot_tail_result;
pub(crate) use tail::tail_selector_result;
pub(crate) use tail::tail_window;
use json_miss::json_pointer_miss_hint;

pub(crate) fn successful_exact_selector_result(
    selector: ToolOutputSelector,
    range: CanonicalByteRange,
    children: Vec<ToolOutputSelector>,
    bytes: &[u8],
) -> ToolOutputSelectorResult {
    if matches!(selector, ToolOutputSelector::Bytes { .. }) {
        return successful_byte_selector_result(range, bytes);
    }
    let mut result =
        ToolOutputSelectorResult::state(selector.clone(), ToolOutputSelectorStatus::Ok);
    result.complete = true;
    result.exact_bytes = Some(range.len());
    result.canonical_range = Some(range);
    result.child_selectors = children;
    match &selector {
        ToolOutputSelector::JsonPointer { .. } => {
            result.value = serde_json::from_slice(bytes).ok();
            if result.value.is_none() {
                result.data_base64 = Some(BASE64_STANDARD.encode(bytes));
            } else {
                // Every direct child is already addressable from the complete
                // value and parent pointer. Repeating a potentially unbounded
                // address list can spill an otherwise fitting JSON selection.
                // Directory-only and incomplete results still need their lists.
                result.child_selectors.clear();
            }
        }
        ToolOutputSelector::Tail { .. } | ToolOutputSelector::Lines { .. } | ToolOutputSelector::Section { .. } => {
            match std::str::from_utf8(bytes) {
                Ok(text) => result.text = Some(text.to_string()),
                Err(_) => result.data_base64 = Some(BASE64_STANDARD.encode(bytes)),
            }
        }
        ToolOutputSelector::Bytes { .. } | ToolOutputSelector::Search { .. } | ToolOutputSelector::Structured { .. } => unreachable!(),
    }
    result
}

const JSON_ADDRESSES_UNAVAILABLE: &str =
    "JSON semantic addresses are unavailable for this selection; raw snapshot bytes and sibling selections remain available";

pub(crate) fn exact_selector_result(
    source: &SelectorSource<'_>,
    selector: ToolOutputSelector,
) -> ToolOutputSelectorResult {
    let (metadata, snapshot) = (source.metadata, source.snapshot);
    if matches!(selector, ToolOutputSelector::JsonPointer { .. })
        && metadata.json_pointers.is_empty()
    {
        return invalid_selector_result(
            selector,
            JSON_ADDRESSES_UNAVAILABLE,
        );
    }
    let (range, children, directory_value) = match selector_range_and_children(&selector, source)
    {
        Ok(result) => result,
        Err(status) => {
            let hint = match (&selector, status) {
                (ToolOutputSelector::JsonPointer { pointer }, ToolOutputSelectorStatus::NotFound) => {
                    json_pointer_miss_hint(source, pointer)
                }
                _ => None,
            };
            let mut result = ToolOutputSelectorResult::state(selector, status);
            result.message = Some(match status {
                ToolOutputSelectorStatus::NotFound => {
                    let mut message = "selector was not found".to_owned();
                    if let Some(hint) = hint {
                        message.push_str("; ");
                        message.push_str(&hint);
                    }
                    message
                }
                _ => "selector is invalid for this artifact".to_string(),
            });
            return result;
        }
    };
    let Some(range) = range else {
        let mut result = ToolOutputSelectorResult::state(selector, ToolOutputSelectorStatus::Ok);
        result.complete = true;
        result.value = directory_value;
        result.child_selectors = children;
        return result;
    };
    let bytes = match validated_snapshot_range(snapshot, range) {
        Ok(bytes) => bytes,
        Err(err) => {
            let mut result =
                ToolOutputSelectorResult::state(selector, ToolOutputSelectorStatus::Invalid);
            result.exact_bytes = Some(range.len());
            result.canonical_range = Some(range);
            result.message = Some(err.for_model());
            return result;
        }
    };
    successful_exact_selector_result(selector, range, children, bytes)
}

// Price the real JSON envelope and the borrowed exact body independently.
// Normalization probes and rejected selections never copy or encode the body.
pub(crate) fn exact_script_fragment_price(
    source: &SelectorSource<'_>,
    selector: &ToolOutputSelector,
    budget: usize,
) -> Option<(CanonicalByteRange, bool)> {
    if !matches!(selector,
        ToolOutputSelector::Bytes { .. } | ToolOutputSelector::Lines { .. } | ToolOutputSelector::Section { .. }
    ) {
        return None;
    }
    let (range, children, _) = selector_range_and_children(selector, source).ok()?;
    let range = range?;
    let bytes = validated_snapshot_range(source.snapshot, range).ok()?;
    if bytes.len() > budget {
        return Some((range, false));
    }
    let mut frame = successful_exact_selector_result(selector.clone(), range, children, &[]);
    let utf8 = std::str::from_utf8(bytes).is_ok();
    if !utf8 {
        frame.text = None;
        frame.data_base64 = Some(String::new());
    }
    let envelope = serialized_len(&frame).ok()?;
    let remaining = budget.saturating_sub(envelope);
    // Even a control character escaped as \u00XX takes at most six wire
    // bytes per input byte. Only scan for escapes when they could affect fit.
    let fits = envelope <= budget && if utf8 && bytes.len() <= remaining / 6 {
        true
    } else if utf8 {
        let mut wire_bytes = bytes.len();
        bytes.iter().all(|byte| {
            wire_bytes += codex_utils_string::json_escape_extra_bytes(*byte);
            wire_bytes <= remaining
        })
    } else {
        bytes.len().div_ceil(3).saturating_mul(4) <= remaining
    };
    Some((range, fits))
}

/// Returns the lexical range only when the compact semantic value and its
/// selector frame cannot fit. Whitespace and escapes may shrink on delivery.
pub(crate) fn oversized_json_selection(
    source: &SelectorSource<'_>,
    selector: &ToolOutputSelector,
    selector_bytes: usize,
    cancellation: Option<&CancellationToken>,
) -> Option<CanonicalByteRange> {
    if !matches!(selector, ToolOutputSelector::JsonPointer { .. }) {
        return None;
    }
    let range = selector_range(selector, source).ok()??;
    let bytes = validated_snapshot_range(source.snapshot, range).ok()?;
    let mut frame = ToolOutputSelectorResult::state(selector.clone(), ToolOutputSelectorStatus::Ok);
    frame.complete = true;
    frame.exact_bytes = Some(range.len());
    frame.canonical_range = Some(range);
    frame.value = Some(Value::Null);
    let overhead = serialized_len(&frame).ok()?.saturating_sub(4);
    let cancelled = || selection_cancelled(cancellation);
    selective_json::semantic_bytes_exceed(
        bytes,
        selector_bytes.saturating_sub(overhead),
        cancellation.map(|_| &cancelled as &dyn Fn() -> bool),
    ).then_some(range)
}

pub(crate) fn json_overflow_children(
    snapshot: &[u8],
    range: CanonicalByteRange,
    selector: &ToolOutputSelector,
    token_ceiling: usize,
    cancellation: Option<&CancellationToken>,
) -> Vec<ToolOutputSelector> {
    let ToolOutputSelector::JsonPointer { pointer } = selector else {
        return Vec::new();
    };
    let Ok(bytes) = validated_snapshot_range(snapshot, range) else {
        return Vec::new();
    };
    let mut remaining = codex_utils_string::approx_bytes_for_tokens(token_ceiling).min(2 * 1024 * 1024);
    let mut pointers = Vec::new();
    let cancelled = || selection_cancelled(cancellation);
    let cancelled = cancellation.map(|_| &cancelled as &dyn Fn() -> bool);
    let _ = selective_json::for_each_child(bytes, remaining, cancelled, |key| {
        if key.len().saturating_add(pointer.len()) > remaining || pointers.len() == 4_096 {
            return false;
        }
        let child = ToolOutputSelector::JsonPointer {
            pointer: selective_json::child_pointer(pointer, key),
        };
        let charge = serialized_len(&child).map_or(usize::MAX, |bytes| bytes.saturating_add(1));
        if charge > remaining {
            return false;
        }
        remaining -= charge;
        pointers.push(child);
        true
    });
    if bytes.starts_with(b"{") {
        pointers.sort_unstable_by(|left, right| match (left, right) {
            (ToolOutputSelector::JsonPointer { pointer: left }, ToolOutputSelector::JsonPointer { pointer: right }) => left.cmp(right),
            _ => std::cmp::Ordering::Equal,
        });
    }
    pointers
}
