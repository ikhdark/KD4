//! Owns the selection of the last lines of a source.

use codex_tools::CanonicalByteRange;

use crate::ARTIFACT_TAIL_MAX_BYTES;
use crate::ARTIFACT_TAIL_MAX_LINES;
use crate::ToolOutputSelector;
use crate::ToolOutputSelectorResult;
use crate::ToolOutputSelectorStatus;
use crate::selector::ranges::invalid_selector_result;
use super::successful_exact_selector_result;

/// The extra lookbehind byte distinguishes a clipped first line from a line
/// boundary without scanning the prefix. Neither it nor the prefix is delivered.
fn tail_range() -> String {
    format!("tail requires 1..{ARTIFACT_TAIL_MAX_LINES} lines and 1..{ARTIFACT_TAIL_MAX_BYTES} max_bytes")
}

pub(crate) fn tail_window_limit(
    selector: &ToolOutputSelector,
    source_budget: usize,
) -> Result<usize, String> {
    let ToolOutputSelector::Tail { lines, max_bytes } = selector else {
        return Err("expected a tail selector".into());
    };
    if !(1..=ARTIFACT_TAIL_MAX_LINES).contains(lines)
        || !(1..=ARTIFACT_TAIL_MAX_BYTES).contains(max_bytes)
    {
        return Err(tail_range());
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
