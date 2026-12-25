//! Owns the result object of a snapshot recovery with the evidence it reports.

use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::DeterministicContinuationClass;
use codex_protocol::protocol::DeterministicContinuationHostAction;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_tool_artifacts::ToolOutputSelectorResult;
use codex_tools::CanonicalToolResult;
use codex_tools::JsonToolOutput;
use codex_tools::ToolName;
use codex_tools::ToolOutput;
use codex_tools::ToolOutputProjectionMetadata;
use serde_json::Value;

use crate::tools::command_output_artifact::ToolOutputSelectorStatus;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::read_tool_output::spec::READ_TOOL_OUTPUT_TOOL_NAME;

pub(in crate::tools::handlers::read_tool_output) struct ReadToolOutputToolOutput {
    pub(in crate::tools::handlers::read_tool_output) inner: JsonToolOutput,
    pub(in crate::tools::handlers::read_tool_output) exact_recovery: Option<TurnTimingDeterministicContinuationReceipt>,
}

impl ToolOutput for ReadToolOutputToolOutput {
    fn code_mode_failure_is_error(&self) -> bool {
        self.inner.code_mode_failure_is_error()
    }

    fn log_preview(&self) -> String {
        self.inner.log_preview()
    }

    fn success_for_logging(&self) -> bool {
        self.inner.success_for_logging()
    }

    fn sampling_request_signal(&self) -> Option<Value> {
        self.inner.sampling_request_signal()
    }

    fn deterministic_continuation_receipts(
        &self,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        self.exact_recovery
            .as_ref()
            .map(|receipt| vec![receipt.clone()])
            .unwrap_or_default()
    }

    fn deterministic_continuation_content(&self) -> Vec<Value> {
        self.exact_recovery
            .as_ref()
            .map(|_| vec![self.inner.value().clone()])
            .unwrap_or_default()
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        self.inner.projection_metadata()
    }

    fn canonical_result(&self, payload: &ToolPayload) -> Option<CanonicalToolResult> {
        self.inner.canonical_result(payload)
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        self.inner.to_response_item(call_id, payload)
    }

    fn code_mode_result(&self, payload: &ToolPayload) -> Value {
        self.inner.code_mode_result(payload)
    }
}

// Pagination is a successful bounded read, not a terminal selection failure.
// Keep selection completeness and the continuation owner's remaining selectors
// intact; cancellation, missing bytes and invalid siblings still fail the call.
pub(in crate::tools::handlers::read_tool_output) fn recovery_tool_output(
    output: Value,
    successful: bool,
    evidence: Option<Value>,
    origin_call_id: Option<&str>,
) -> JsonToolOutput {
    let projected = codex_code_mode::model_visible_tool_result(
        &ToolName::plain(READ_TOOL_OUTPUT_TOOL_NAME),
        &output,
    );
    let mut result =
        JsonToolOutput::with_success(output, Some(successful)).with_code_mode_failure_as_data();
    if let Some(projected) = projected {
        result = result.with_model_value(projected);
    }
    if successful {
        if let Some(evidence) = evidence {
            result = result.with_sampling_request_signal(
                crate::tools::context::semantic_evidence_sampling_signal(evidence),
            );
        }
    } else {
        let errors = result.value()["results"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|result| {
                ToolOutputSelectorResult::row_status(result) != Some(ToolOutputSelectorStatus::Ok)
                    || result["complete"] == false
            })
            .map(|result| {
                serde_json::json!({
                    "selector": result["selector"], "status": result["status"],
                    "complete": result["complete"], "message": result["message"],
                })
            })
            .collect::<Vec<_>>();
        let mut signal =
            crate::tools::context::semantic_failure_sampling_signal(serde_json::json!({
                "artifact": result.value()["canonical_sha256"],
                "errors": errors,
                "continuation_stop": result.value()["continuation_stop"],
            }));
        // Partial recovery has two independent facts: delivered source bytes
        // and unresolved selections. Neither may erase the other.
        if let Some(signal) = signal.as_object_mut() {
            signal.remove("semantic_evidence");
            if let Some(evidence) = evidence {
                signal.insert("semantic_evidence".to_string(), evidence);
            }
        }
        result = result.with_sampling_request_signal(signal);
    }
    if let Some(mut receipt) = crate::tools::handlers::read_file::native_read_measurement(result.value(), &serde_json::json!({
        "artifact":result.value()["artifact_id"], "thread":result.value()["source_thread_id"],
    })) {
        if let Some(origin) = origin_call_id {
            receipt["recoveredArtifactId"] = result.value()["artifact_id"].clone();
            receipt["originCallId"] = serde_json::json!(origin);
        }
        let mut signal = result.sampling_request_signal().unwrap_or_else(|| serde_json::json!({}));
        signal["native_read"] = receipt;
        result = result.with_sampling_request_signal(signal);
    }
    result
}

pub(in crate::tools::handlers::read_tool_output) fn exact_code_mode_recovery_receipt(
    code_mode_recovery: bool,
    output: &crate::tools::command_output_artifact::ReadToolOutputResult,
    action_bounds_hash: String,
    suppressed_continuation_count: u32,
) -> Option<TurnTimingDeterministicContinuationReceipt> {
    (code_mode_recovery
        && suppressed_continuation_count > 0
        && output.unavailable_ranges.is_empty()
        && !output.results.is_empty()
        && output.results.iter().all(|result| result.status.is_resumable()))
    .then(|| TurnTimingDeterministicContinuationReceipt {
        class: DeterministicContinuationClass::ArtifactRange,
        wire_identity: String::new(),
        resource_identity_hash: crate::tool_history::sha256(output.artifact_id.as_bytes()),
        state_revision: output.canonical_sha256.clone(),
        host_action: DeterministicContinuationHostAction::DrainArtifactRanges,
        action_bounds_hash,
        suppressed_continuation_count,
    })
}
