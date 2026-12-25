//! Owns the result rows of selectors that deliver no bytes.

use crate::ReadToolOutputError;
use crate::ToolOutputSelector;
use crate::ToolOutputSelectorResult;
use crate::ToolOutputSelectorStatus;

// Selector-local errors must not discard independent retained evidence.
// Reuse the snapshot owner's invalid-result contract for command logs.
pub(super) fn invalid(
    selector: &ToolOutputSelector, message: String,
) -> Result<serde_json::Value, ReadToolOutputError> {
    serde_json::to_value(crate::invalid_selector_result(selector.clone(), message))
        .map_err(|error| ReadToolOutputError::Io(error.to_string()))
}

pub(super) fn line_past_end(
    selector: &ToolOutputSelector,
) -> Result<serde_json::Value, ReadToolOutputError> {
    invalid(selector, "line range starts beyond the retained log".into())
}

pub(super) fn omitted(
    selector: &ToolOutputSelector,
) -> Result<serde_json::Value, ReadToolOutputError> {
    serde_json::to_value(ToolOutputSelectorResult::state(
        selector.clone(), ToolOutputSelectorStatus::AggregateOmitted,
    )).map_err(|error| ReadToolOutputError::Io(error.to_string()))
}
