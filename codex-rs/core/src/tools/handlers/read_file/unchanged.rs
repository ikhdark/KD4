//! Owns the reply to a read whose source still matches the caller's hash.

use codex_tool_artifacts::SelectionStatus;
use codex_tool_artifacts::ToolOutputSelector;
use codex_tool_artifacts::source::UNCHANGED_SELECTION_STATUS;
use codex_tool_artifacts::source::encoding;
use codex_tools::JsonToolOutput;
use codex_tools::ToolName;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;

use super::native_read::native_read_measurement;
use super::selection::Selected;
use super::selection::SourceRead;

/// Validate/resolve the original selectors before suppressing content:
/// matching bytes must not hide an invalid symbol, missing pointer,
/// mixed failure or budget-limited selection. No retained snapshot or
/// delivered-evidence signal is created by this freshness-only reply.
pub(super) fn matches_caller_hash(
    source: &SourceRead,
    selected: Option<&Selected>,
    if_source_hash: Option<&str>,
) -> bool {
    let source_hash = source.origin.decoded_source.as_ref().map_or(source.canonical.sha256.as_str(), |source| source.sha256.as_str());
    selected.is_none_or(|Selected { result, selector_errors: errors, selector_bindings: bindings, .. }| {
        errors.is_empty() && result.selection_outcome() == SelectionStatus::Complete
            && bindings.iter().all(|binding| binding["parse_complete"] != false)
            // Outline pages are exact directories, not symbol bindings.
            // A delivered directory can still describe a partial parse.
            && !result.results.iter().any(|row|
                matches!(row.selector, ToolOutputSelector::Section { .. })
                    && row.value.as_ref().is_some_and(|value| value["details"]["parse_complete"] == false))
            && if_source_hash.is_some_and(|hash| source_hash.starts_with(hash))
    })
}

pub(super) fn unchanged_output(
    invocation: &ToolInvocation,
    source: &SourceRead,
    workspace_activity: Option<serde_json::Value>,
) -> Result<JsonToolOutput, FunctionCallError> {
    let SourceRead { origin, canonical, total_lines, .. } = source;
    let mut output = json!({
        "path": origin.resolved_path,
        "environment_id": origin.environment_id,
        "canonical_uri": origin.canonical_uri,
        "source_sha256": canonical.sha256,
        "canonical_sha256": canonical.sha256,
        "canonical_bytes": canonical.exact_bytes,
        "total_lines": total_lines,
        "unchanged": true,
        "selection_status": UNCHANGED_SELECTION_STATUS,
        "complete": false,
        "delivered_selection_complete": false,
        "file_complete": false,
        "retained_bytes": 0,
        "retained_artifact_complete": false,
        "results": [],
    });
    if let Some(activity) = workspace_activity {
        output["workspace_activity"] = activity;
    }
    encoding::annotate(&mut output, origin.decoded_source.as_ref());
    if let Some(source) = &origin.git_source { output["git_source"] = source.clone(); }
    let projected = codex_code_mode::model_visible_tool_result(
        &ToolName::plain("read_file"), &output,
    ).unwrap_or_else(|| output.clone());
    let scope = json!({
        "path": origin.resolved_path, "environment": origin.environment_id, "canonical_uri": origin.canonical_uri,
    });
    let receipt = native_read_measurement(&output, &scope);
    let mut output = JsonToolOutput::with_success(output, Some(true))
        .with_model_value(projected);
    if let Some(receipt) = receipt {
        output = output.with_sampling_request_signal(json!({"native_read": receipt}));
    }
    crate::tools::context::ensure_exact_model_delivery(&output, invocation)?;
    Ok(output)
}
