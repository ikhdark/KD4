//! Exact selector results, JSON miss hints and bounded subdivision recovery.
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_tools::CanonicalByteRange;
use codex_utils_string::TokenCountEstimate;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    ARTIFACT_TAIL_MAX_BYTES, ARTIFACT_TAIL_MAX_LINES,
    ByteSubdivisionPlan, LogicalArtifactMetadata, ToolOutputSelector, ToolOutputSelectorResult,
    ToolOutputSelectorStatus, selection_cancelled, selective_json,
};
use crate::selector::pricing::{
    SelectorResponseCost, largest_fitting_byte_prefix, selector_serialized_cost,
    successful_byte_selector_result,
};
use crate::selector::ranges::{invalid_selector_result, selector_range, selector_range_and_children};
use crate::snapshot::authentication::validated_snapshot_range;

/// The extra lookbehind byte distinguishes a clipped first line from a line
/// boundary without scanning the prefix. Neither it nor the prefix is delivered.
pub(crate) fn tail_window_limit(
    selector: &ToolOutputSelector,
    source_budget: usize,
) -> Result<usize, &'static str> {
    let ToolOutputSelector::Tail { lines, max_bytes } = selector else {
        return Err("expected a tail selector");
    };
    if !(1..=ARTIFACT_TAIL_MAX_LINES).contains(lines)
        || !(1..=ARTIFACT_TAIL_MAX_BYTES).contains(max_bytes)
    {
        return Err("tail requires 1..2000 lines and 1..1048576 max_bytes");
    }
    Ok((*max_bytes).min(source_budget).saturating_add(1))
}

/// Select at most N LF-delimited lines from a bounded EOF window. A final LF
/// terminates its line, not an extra empty line; nonempty unterminated EOF counts
/// as one line. A byte cap may return a partial first line, including split UTF-8.
pub(crate) fn tail_selector_result(
    selector: ToolOutputSelector,
    window: &[u8],
    source_end: u64,
    source_budget: usize,
) -> ToolOutputSelectorResult {
    let limit = match tail_window_limit(&selector, source_budget) {
        Ok(limit) => limit,
        Err(message) => return invalid_selector_result(selector, message),
    };
    let ToolOutputSelector::Tail { lines, .. } = &selector else {
        unreachable!("validated tail selector");
    };
    if source_budget == 0 {
        return ToolOutputSelectorResult::state(selector, ToolOutputSelectorStatus::AggregateOmitted);
    }
    let window_start = source_end.saturating_sub(window.len() as u64);
    let mut start = window.len().saturating_sub(limit - 1);
    let mut boundaries = 0;
    for index in (start..window.len()).rev() {
        if window[index] == b'\n' && index + 1 != window.len() {
            boundaries += 1;
            if boundaries == *lines {
                start = index + 1;
                break;
            }
        }
    }
    let bytes = &window[start..];
    let source_start = window_start + start as u64;
    let first_line_partial = source_start > 0
        && start.checked_sub(1).and_then(|index| window.get(index)) != Some(&b'\n');
    let last_line_unterminated = bytes.last().is_some_and(|byte| *byte != b'\n');
    let lines_returned = bytes.iter().filter(|byte| **byte == b'\n').count()
        + usize::from(last_line_unterminated);
    let children = (source_start > 0).then_some(ToolOutputSelector::Bytes {
        start: 0,
        end: source_start,
    }).into_iter().collect();
    let value = serde_json::json!({
        "lines_returned": lines_returned,
        "first_line_partial": first_line_partial,
        "last_line_unterminated": last_line_unterminated,
        "requested_lines_complete": !first_line_partial && (lines_returned == *lines || source_start == 0),
        "window_bytes": window.len(),
    });
    let mut result = successful_exact_selector_result(
        selector, CanonicalByteRange::new(source_start, source_end), children, bytes,
    );
    result.value = Some(value);
    result
}

pub(crate) fn snapshot_tail_result(
    selector: &ToolOutputSelector,
    snapshot: &[u8],
    source_budget: usize,
) -> ToolOutputSelectorResult {
    match tail_window_limit(selector, source_budget) {
        Ok(limit) => tail_selector_result(
            selector.clone(), &snapshot[snapshot.len().saturating_sub(limit)..],
            snapshot.len() as u64, source_budget,
        ),
        Err(message) => invalid_selector_result(selector.clone(), message),
    }
}

const MAX_AUTOMATIC_SUBDIVISIONS: u64 = 64;
const MAX_AUTOMATIC_SUBDIVISION_BYTES: u64 = 64 * 1_024;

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
            "exact selector exceeds the bounded response; retry only with continuation or child_selectors, never the parent selector"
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
            let member = serde_json::to_string(&child)
                .map_or(usize::MAX, |encoded| encoded.len());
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

/// Recovery for an absent JSON pointer. Every present ancestor of a requested
/// pointer is indexed, so the deepest one and its actual member addresses turn
/// a guessed path into one corrected selector. Names only; never value previews.
fn json_pointer_miss_hint(
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    pointer: &str,
) -> Option<String> {
    const LISTED: usize = 24;
    const CLOSEST: usize = 3;
    const MAX_LISTED_NAME_BYTES: usize = 96;

    #[derive(Default)]
    struct Members {
        count: usize,
        listed: Vec<String>,
        closest: Vec<(usize, String)>,
    }

    struct MemberVisitor<'a> {
        wanted: &'a str,
        edit_limit: usize,
    }

    impl<'de> serde::de::Visitor<'de> for MemberVisitor<'_> {
        type Value = Members;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a JSON object or array")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Members, A::Error> {
            let mut members = Members::default();
            while let Some((name, _)) = map.next_entry::<String, serde::de::IgnoredAny>()? {
                members.count += 1;
                if name.len() > MAX_LISTED_NAME_BYTES {
                    continue;
                }
                if members.listed.len() < LISTED {
                    members.listed.push(name.clone());
                }
                // Case and containment slips first, then small edit distances.
                let lower = name.to_lowercase();
                let rank = if lower == self.wanted {
                    Some(0)
                } else if self.wanted.len() >= 3
                    && (lower.contains(self.wanted) || self.wanted.contains(&lower))
                {
                    Some(1)
                } else {
                    bounded_edit_distance(&lower, self.wanted, self.edit_limit)
                        .map(|distance| 1 + distance)
                };
                if let Some(rank) = rank {
                    // Equal ranks keep encounter order. Retain only candidates
                    // that can appear in the result, even for huge objects.
                    let position = members.closest.partition_point(|(old, _)| *old <= rank);
                    if position < CLOSEST {
                        if members.closest.len() == CLOSEST {
                            members.closest.pop();
                        }
                        members.closest.insert(position, (rank, name));
                    }
                }
            }
            Ok(members)
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Members, A::Error> {
            let mut members = Members::default();
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                members.count += 1;
            }
            Ok(members)
        }
    }

    let mut end = pointer.len();
    let (parent, range) = loop {
        end = pointer[..end].rfind('/')?;
        if let Some(range) = metadata.json_pointers.range(&pointer[..end]) {
            break (&pointer[..end], range);
        }
    };
    let missing = pointer[end + 1..]
        .split('/')
        .next()
        .unwrap_or_default()
        .replace("~1", "/")
        .replace("~0", "~");
    let quoted = |value: &str| serde_json::to_string(value).unwrap_or_default();
    let owner = if parent.is_empty() {
        "the document root".to_string()
    } else {
        format!("the deepest present ancestor {}", quoted(parent))
    };
    let text = std::str::from_utf8(validated_snapshot_range(snapshot, range).ok()?).ok()?;
    let text = text.trim_start();
    let array = text.starts_with('[');
    if !array && !text.starts_with('{') {
        return Some(format!(
            "{owner} is a scalar value, so it has no member {}",
            quoted(&missing)
        ));
    }
    let wanted = missing.to_lowercase();
    let edit_limit = (wanted.chars().count() / 3).clamp(1, 3);
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let Members {
        count,
        listed,
        closest,
    } = serde::Deserializer::deserialize_any(
        &mut deserializer,
        MemberVisitor {
            wanted: &wanted,
            edit_limit,
        },
    )
    .ok()?;
    deserializer.end().ok()?;
    if array {
        let position = missing.parse::<usize>().ok().filter(|_| missing == "0" || !missing.starts_with('0'));
        return Some(match (count, position) {
            (0, _) => format!("{owner} is an empty array"),
            (_, Some(position)) if position >= count => format!(
                "{owner} is an array of {count} elements, so index {position} is past its end; valid members are {} through {}",
                quoted(&format!("{parent}/0")), quoted(&format!("{parent}/{}", count - 1)),
            ),
            _ => format!(
                "{owner} is an array of {count} elements; arrays are addressed by decimal index, {} through {}",
                quoted(&format!("{parent}/0")), quoted(&format!("{parent}/{}", count - 1)),
            ),
        });
    }
    if count == 0 {
        return Some(format!("{owner} is an empty object"));
    }
    let address = |name: &str| quoted(&format!("{parent}/{}", name.replace('~', "~0").replace('/', "~1")));
    let closest = closest.iter().map(|(_, name)| address(name)).collect::<Vec<_>>();
    let listed = listed.iter().map(|name| address(name)).collect::<Vec<_>>();
    let omitted = count - listed.len();
    Some(format!(
        "{owner} is an object with {} member{}{}; members: {}{}",
        count,
        if count == 1 { "" } else { "s" },
        if closest.is_empty() { String::new() } else { format!("; closest: {}", closest.join(", ")) },
        listed.join(", "),
        if omitted == 0 { String::new() } else { format!(", … (+{omitted} more)") },
    ))
}

/// Levenshtein distance when it is at most `limit`; short names only.
fn bounded_edit_distance(left: &str, right: &str, limit: usize) -> Option<usize> {
    // A 65th character suffices to reject an input outside the ranking limit.
    let left = left.chars().take(65).collect::<Vec<_>>();
    let right = right.chars().take(65).collect::<Vec<_>>();
    if left.len().abs_diff(right.len()) > limit || left.len() > 64 || right.len() > 64 {
        return None;
    }
    let mut previous = (0..=right.len()).collect::<Vec<_>>();
    for (row, left_char) in left.iter().enumerate() {
        let mut current = vec![row + 1; right.len() + 1];
        for (column, right_char) in right.iter().enumerate() {
            let substitution = previous[column] + usize::from(left_char != right_char);
            current[column + 1] = substitution.min(previous[column + 1] + 1).min(current[column] + 1);
        }
        previous = current;
    }
    previous.last().copied().filter(|distance| *distance <= limit)
}

pub(crate) fn exact_selector_result(
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    selector: ToolOutputSelector,
) -> ToolOutputSelectorResult {
    if matches!(selector, ToolOutputSelector::JsonPointer { .. })
        && metadata.json_pointers.is_empty()
    {
        return invalid_selector_result(
            selector,
            "JSON semantic addresses are unavailable for this selection; raw snapshot bytes and sibling selections remain available",
        );
    }
    if matches!(selector, ToolOutputSelector::Lines { .. }) && metadata.line_starts.is_empty() {
        return super::ranges::missing_line_index(selector, "line");
    }
    let (range, children, directory_value) = match selector_range_and_children(&selector, metadata)
    {
        Ok(result) => result,
        Err(status) => {
            let hint = match (&selector, status) {
                (ToolOutputSelector::JsonPointer { pointer }, ToolOutputSelectorStatus::NotFound) => {
                    json_pointer_miss_hint(metadata, snapshot, pointer)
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
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    selector: &ToolOutputSelector,
    budget: usize,
) -> Option<(CanonicalByteRange, bool)> {
    if !matches!(selector,
        ToolOutputSelector::Bytes { .. } | ToolOutputSelector::Lines { .. } | ToolOutputSelector::Section { .. }
    ) {
        return None;
    }
    let (range, children, _) = selector_range_and_children(selector, metadata).ok()?;
    let range = range?;
    let bytes = validated_snapshot_range(snapshot, range).ok()?;
    if bytes.len() > budget {
        return Some((range, false));
    }
    let mut frame = successful_exact_selector_result(selector.clone(), range, children, &[]);
    let utf8 = std::str::from_utf8(bytes).is_ok();
    if !utf8 {
        frame.text = None;
        frame.data_base64 = Some(String::new());
    }
    let envelope = serde_json::to_vec(&frame).ok()?.len();
    let remaining = budget.saturating_sub(envelope);
    let fits = envelope <= budget && if utf8 {
        let mut wire_bytes = bytes.len();
        bytes.iter().all(|byte| {
            wire_bytes += match byte {
                b'"' | b'\\' | b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => 1,
                0..=31 => 5,
                _ => 0,
            };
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
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    selector: &ToolOutputSelector,
    selector_bytes: usize,
    cancellation: Option<&CancellationToken>,
) -> Option<CanonicalByteRange> {
    if !matches!(selector, ToolOutputSelector::JsonPointer { .. }) {
        return None;
    }
    let range = selector_range(selector, metadata).ok()??;
    let bytes = validated_snapshot_range(snapshot, range).ok()?;
    let mut frame = ToolOutputSelectorResult::state(selector.clone(), ToolOutputSelectorStatus::Ok);
    frame.complete = true;
    frame.exact_bytes = Some(range.len());
    frame.canonical_range = Some(range);
    frame.value = Some(Value::Null);
    let overhead = serde_json::to_vec(&frame).ok()?.len().saturating_sub(4);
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
        let charge = serde_json::to_vec(&child).map_or(usize::MAX, |bytes| bytes.len().saturating_add(1));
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

pub(crate) fn internally_drain_exact_subdivisions(
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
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
        selector_range_and_children(&original.selector, metadata).ok()?
    };
    if range != Some(plan.range) {
        return None;
    }
    // Every validated subdivision is contiguous in this same immutable source.
    // The checked count/width above defines that exact partition; validating
    // its complete range proves every child without reconstructing a Vec.
    let bytes = validated_snapshot_range(snapshot, plan.range).ok()?;
    if oversized_json_selection(
        metadata,
        snapshot,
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
