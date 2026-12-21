//! Resolve canonical ranges and normalize selectors subject to caller fit decisions.
use codex_tools::CanonicalByteRange;
use serde_json::Value;

use crate::{
    LogicalArtifactMetadata, ToolOutputSelector, ToolOutputSelectorResult, ToolOutputSelectorStatus,
    source,
};

type SelectorRangeAndChildren = (
    Option<CanonicalByteRange>,
    Vec<ToolOutputSelector>,
    Option<Value>,
);

pub(crate) fn selector_range(
    selector: &ToolOutputSelector,
    metadata: &LogicalArtifactMetadata,
) -> Result<Option<CanonicalByteRange>, ToolOutputSelectorStatus> {
    match selector {
        ToolOutputSelector::Bytes { start, end } => {
            // Like a lines end past EOF, a bytes end past the retained output clamps.
            if start > end || *start > metadata.retained_bytes {
                Err(ToolOutputSelectorStatus::Invalid)
            } else {
                Ok(Some(CanonicalByteRange::new(*start, (*end).min(metadata.retained_bytes))))
            }
        }
        ToolOutputSelector::Lines { start, end } => {
            if *start == 0 || end < start || *start > metadata.line_starts.len() {
                return Err(ToolOutputSelectorStatus::Invalid);
            }
            Ok(Some(CanonicalByteRange::new(
                metadata.line_starts[*start - 1],
                metadata.line_starts.get(*end).copied().unwrap_or(metadata.retained_bytes),
            )))
        }
        ToolOutputSelector::JsonPointer { pointer } => {
            if (!pointer.is_empty() && !pointer.starts_with('/'))
                || pointer.split('~').skip(1).any(|escape| !escape.starts_with(['0', '1']))
            {
                return Err(ToolOutputSelectorStatus::Invalid);
            }
            metadata.json_pointers.range(pointer).map(Some)
                .ok_or(ToolOutputSelectorStatus::NotFound)
        }
        ToolOutputSelector::Section { id } => metadata.sections.iter()
            .find(|section| section.id == *id && section.id != "_code_index"
                && section.id != source::structure::DEFERRED_STRUCTURE)
            .map(|section| section.canonical_range)
            .ok_or(ToolOutputSelectorStatus::NotFound),
        ToolOutputSelector::Tail { .. } | ToolOutputSelector::Search { .. } | ToolOutputSelector::Structured { .. } => Err(ToolOutputSelectorStatus::Invalid),
    }
}

pub(crate) fn selector_range_and_children(
    selector: &ToolOutputSelector,
    metadata: &LogicalArtifactMetadata,
) -> Result<SelectorRangeAndChildren, ToolOutputSelectorStatus> {
    let range = selector_range(selector, metadata)?;
    let (children, value) = match selector {
        // Complete JSON values already contain their children. Overflow can
        // enumerate a bounded optional directory lazily.
        ToolOutputSelector::Section { id } => {
            let section = metadata.sections.iter().find(|section| section.id == *id)
                .ok_or(ToolOutputSelectorStatus::NotFound)?;
            let children = section.children.iter().map(|id|
                ToolOutputSelector::Section { id: id.clone() }).collect::<Vec<_>>();
            let value = if range.is_none() {
                let mut value = serde_json::json!({
                    "section_id": section.id, "kind": "directory", "children": children,
                });
                if let Some(details) = &section.value { value["details"] = details.clone(); }
                Some(value)
            } else {
                section.value.as_ref()
                    .filter(|value| value.get("_code_identity").is_none())
                    .cloned()
            };
            (children, value)
        }
        _ => (Vec::new(), None),
    };
    Ok((range, children, value))
}

fn normalized_selector_order_key(
    selector: &ToolOutputSelector,
    metadata: &LogicalArtifactMetadata,
) -> (u64, u64, u8, String) {
    let serialized = serde_json::to_string(selector).unwrap_or_default();
    if let ToolOutputSelector::Search { start_byte, .. } = selector {
        return (*start_byte, *start_byte, 4, serialized);
    }
    match selector_range(selector, metadata) {
        Ok(Some(range)) => {
            let kind = match selector {
                ToolOutputSelector::Bytes { .. } => 0,
                ToolOutputSelector::Lines { .. } => 1,
                ToolOutputSelector::Section { .. } => 2,
                ToolOutputSelector::JsonPointer { .. } => 3,
                ToolOutputSelector::Tail { .. } | ToolOutputSelector::Search { .. } | ToolOutputSelector::Structured { .. } => unreachable!(),
            };
            (range.start, range.end, kind, serialized)
        }
        Ok(None) => (u64::MAX - 1, u64::MAX - 1, 2, serialized),
        Err(_) => (u64::MAX, u64::MAX, u8::MAX, serialized),
    }
}

pub(crate) fn normalize_tool_output_selectors_with_fit(
    selectors: Vec<ToolOutputSelector>,
    metadata: &LogicalArtifactMetadata,
    fits: impl Fn(&ToolOutputSelector) -> bool,
) -> Vec<ToolOutputSelector> {
    let mut byte_ranges = Vec::<(u64, u64)>::new();
    let mut line_ranges = Vec::<(usize, usize)>::new();
    let mut others = Vec::<ToolOutputSelector>::new();
    for selector in selectors {
        match selector {
            ToolOutputSelector::Bytes { start, end }
                if start <= end && end <= metadata.retained_bytes =>
            {
                byte_ranges.push((start, end));
            }
            ToolOutputSelector::Lines { start, end }
                if selector_range_and_children(
                    &ToolOutputSelector::Lines { start, end },
                    metadata,
                )
                .is_ok() =>
            {
                line_ranges.push((start, end));
            }
            selector if !others.contains(&selector) => others.push(selector),
            _ => {}
        }
    }

    // Normalization exists to remove duplicate and adjacent work, not to build
    // a range the caller never asked for and that cannot be returned. A merge
    // that would no longer fit the fragment ceiling is skipped, so selectors
    // that each fit keep working instead of collapsing into one that fails.
    let merged_bytes = normalize_byte_ranges_with_fit(byte_ranges, |start, end| {
        fits(&ToolOutputSelector::Bytes { start, end })
    });
    let merged_lines = normalize_line_ranges_within_ceiling(line_ranges, |start, end| {
        fits(&ToolOutputSelector::Lines { start, end })
    });

    let mut normalized = merged_bytes
        .into_iter()
        .map(|(start, end)| ToolOutputSelector::Bytes { start, end })
        .chain(
            merged_lines
                .into_iter()
                .map(|(start, end)| ToolOutputSelector::Lines { start, end }),
        )
        .chain(others)
        .collect::<Vec<_>>();
    normalized.sort_by_cached_key(|selector| normalized_selector_order_key(selector, metadata));
    normalized
}

/// Half-open byte unions; callers retain selector bindings and apply encoding
/// only after slicing the acquired bytes at each original selector boundary.
pub fn normalize_byte_ranges_with_fit(
    mut byte_ranges: Vec<(u64, u64)>,
    fits: impl Fn(u64, u64) -> bool,
) -> Vec<(u64, u64)> {
    byte_ranges.sort_unstable();
    let mut merged_bytes = Vec::<(u64, u64)>::new();
    for (start, end) in byte_ranges {
        match merged_bytes.last_mut() {
            Some((previous_start, previous_end)) if end <= *previous_end => {
                // A rejected parent must not erase a usable independent child.
                if (start, end) != (*previous_start, *previous_end)
                    && !fits(*previous_start, *previous_end)
                {
                    merged_bytes.push((start, end));
                }
            }
            Some((previous_start, previous_end)) if start <= *previous_end => {
                if fits(*previous_start, end) {
                    *previous_end = end;
                } else {
                    merged_bytes.push((start, end));
                }
            }
            _ => merged_bytes.push((start, end)),
        }
    }
    merged_bytes
}

pub fn normalize_line_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.sort_unstable();
    let mut normalized: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match normalized.last_mut() {
            Some((_, previous_end)) if start <= previous_end.saturating_add(1) => {
                *previous_end = (*previous_end).max(end);
            }
            _ => normalized.push((start, end)),
        }
    }
    normalized
}

/// Normalizes line ranges, declining any merge whose result would no longer
/// fit. Ranges the caller supplied individually stay individually readable.
fn normalize_line_ranges_within_ceiling(
    mut ranges: Vec<(usize, usize)>,
    fits: impl Fn(usize, usize) -> bool,
) -> Vec<(usize, usize)> {
    ranges.sort_unstable();
    let mut normalized: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match normalized.last_mut() {
            Some((previous_start, previous_end)) if end <= *previous_end => {
                if (start, end) != (*previous_start, *previous_end)
                    && !fits(*previous_start, *previous_end)
                {
                    normalized.push((start, end));
                }
            }
            Some((previous_start, previous_end)) if start <= previous_end.saturating_add(1) => {
                if fits(*previous_start, end) {
                    *previous_end = end;
                } else {
                    normalized.push((start, end));
                }
            }
            _ => normalized.push((start, end)),
        }
    }
    normalized
}

pub(super) fn missing_line_index(selector: ToolOutputSelector, kind: &str) -> ToolOutputSelectorResult {
    invalid_selector_result(selector, format!(
        "{kind} indexing exceeds its bounded representation; exact byte selectors remain available"
    ))
}

pub(crate) fn invalid_selector_result(
    selector: ToolOutputSelector,
    message: impl Into<String>,
) -> ToolOutputSelectorResult {
    let mut result = ToolOutputSelectorResult::state(selector, ToolOutputSelectorStatus::Invalid);
    result.message = Some(message.into());
    result
}
