//! Owns when an exact read may be offered to the provider in place of its body.

use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::ResponseInputItem;
use serde_json::Value;

use crate::tools::context::ToolCallSource;
use crate::tools::registry::output_projection::projection_is_provider_visible;
use crate::tools::registry::result::AnyToolResult;

const SOURCE_BYTES_WITHHELD: &str =
    "The read succeeded, but this request carried no source bytes from it. Use recovery.arguments with read_tool_output for the exact retained ranges.";

/// The response and artifact still settle normally. Only a matching immutable
/// provider input may replace this exact body with the recovery-only view.
#[derive(Debug)]
pub(crate) struct ProviderReadOffer {
    pub(crate) call_id: String,
    pub(crate) execution_id: String,
    pub(crate) full: String,
    pub(crate) offer: String,
    pub(crate) receipt: Value,
    pub(crate) history: Option<Value>,
}

/// A hook that changed the input or saw the output ends the result's claim to be exact.
pub(super) fn settle_offer_eligibility(result: &mut AnyToolResult, source: &ToolCallSource, hook_involved: bool) {
    if projection_is_provider_visible(source) && !hook_involved
        && let Some(signal) = result.result.sampling_request_signal()
    {
        result.provider_read_offer_eligible = signal["provider_exact_read_offer_eligible"] == true
            || signal["provider_terminal_read_eligible"] == true;
    }
}

pub(super) fn exact_read_offer(output: &ResponseInputItem, receipt: &Value) -> Option<(String, String)> {
    let ResponseInputItem::FunctionCallOutput { output, .. } = output else {
        return None;
    };
    let FunctionCallOutputBody::Text(full) = &output.body else {
        return None;
    };
    let mut packet: Value = serde_json::from_str(full).ok()?;
    let artifact_id = packet["artifact_id"].as_str()?;
    let bytes = packet["canonical_bytes"].as_u64()?;
    if output.success != Some(true)
        || packet["complete"] != true
        || packet["retained_artifact_complete"] != true
        || packet["retained_bytes"] != bytes
        || packet["source_sha256"] != receipt["contentSha256"]
        || receipt["contentBytes"] != bytes
        || ["recovery", "continuation", "delivery_note", "selector_errors",
            "selector_bindings", "inspection_proof_error", "snapshot_error"]
            .iter().any(|key| packet.get(*key).is_some())
    {
        return None;
    }
    let rows = packet["results"].as_array()?;
    if rows.is_empty() || rows.iter().any(|row| {
        row["selector"]["kind"] != "bytes" || !codex_tool_artifacts::ToolOutputSelectorResult::is_complete_row(row)
        || !row["text"].is_string()
        || row.as_object().is_none_or(|row| row.keys().any(|key| !matches!(
            key.as_str(), "selector" | "status" | "complete" | "canonical_range" | "text" | "selector_index"
        )))
    }) {
        return None;
    }
    let selectors = receipt["ranges"].as_array()?.iter().map(|range| {
        let start = range[0].as_u64()?;
        let end = range[1].as_u64()?;
        (start < end && end <= bytes).then(|| serde_json::json!({"kind":"bytes", "start":start, "end":end}))
    }).collect::<Option<Vec<_>>>()?;
    if selectors.is_empty() || selectors.len() > 64 {
        return None;
    }
    let mut recovery = codex_tool_artifacts::recovery_recipe(artifact_id, selectors);
    recovery["selection_complete"] = false.into();
    recovery["file_complete"] = false.into();
    packet["complete"] = Value::Bool(false);
    packet["file_complete"] = Value::Bool(false);
    packet["delivered_selection_complete"] = Value::Bool(false);
    packet["selection_status"] = serde_json::json!(codex_tool_artifacts::SelectionStatus::Partial);
    packet["results"] = serde_json::json!([]);
    packet.as_object_mut()?.remove("readback_sha256");
    packet["recovery"] = recovery;
    packet["delivery_note"] = serde_json::json!(
        SOURCE_BYTES_WITHHELD
    );
    let offer = packet.to_string();
    (offer.len() < full.len()).then(|| (full.clone(), offer))
}
