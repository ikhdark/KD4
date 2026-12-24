//! Fit retained selections to the delivery budget and project evidence and continuation receipts.
use super::DrainedRecoveryTransaction;
use super::spec::READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES;
use super::spec::READ_TOOL_OUTPUT_TOOL_NAME;
use crate::tools::command_output_artifact::ReadToolOutputError;
use crate::tools::command_output_artifact::ToolOutputSelector;
use crate::tools::command_output_artifact::ToolOutputSelectorStatus;
use codex_tool_artifacts::ToolOutputSelectorResult;
use crate::tools::command_output_artifact::ToolOutputSnapshot;
use crate::tools::context::ToolPayload;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::DeterministicContinuationClass;
use codex_protocol::protocol::DeterministicContinuationHostAction;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_tools::CanonicalToolResult;
use codex_tools::JsonToolOutput;
use codex_tools::ToolName;
use codex_tools::ToolOutput;
use codex_tools::ToolOutputProjectionMetadata;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use codex_tool_artifacts::recovery::{drain_recovery_snapshot_with_byte_limit, recovery_envelope};

const MAX_AUTOMATIC_CONTINUATION_PAGES: u32 = 64;

pub(super) struct ReadToolOutputToolOutput {
    pub(super) inner: JsonToolOutput,
    pub(super) exact_recovery: Option<TurnTimingDeterministicContinuationReceipt>,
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
pub(super) fn recovery_tool_output(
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

// Fit and deliver exactly the same snapshot envelope. Authenticity and the
// verified descendant owner are part of the direct delivery budget, too.
pub(super) fn snapshot_envelope(
    snapshot: &ToolOutputSnapshot,
    transaction: &DrainedRecoveryTransaction,
    source_thread_id: Option<codex_protocol::ThreadId>,
) -> serde_json::Result<Value> {
    let mut envelope = recovery_envelope(&transaction.output, transaction.continuation_stop.as_ref())?;
    envelope["historical_authenticity"] = serde_json::json!(snapshot.authenticity());
    if let Some(source_thread_id) = source_thread_id {
        envelope["source_thread_id"] = serde_json::json!(source_thread_id);
    }
    Ok(envelope)
}

pub(super) async fn drain_recovery_snapshot_for_delivery(
    snapshot: &std::sync::Arc<ToolOutputSnapshot>,
    selectors: Vec<ToolOutputSelector>,
    mut token_ceiling: usize,
    max_bytes: usize,
    cancellation_token: &CancellationToken,
    policy: Option<codex_protocol::protocol::TruncationPolicy>,
    source_thread_id: Option<codex_protocol::ThreadId>,
) -> Result<DrainedRecoveryTransaction, ReadToolOutputError> {
    loop {
        let result = drain_recovery_snapshot_with_byte_limit(
            snapshot,
            selectors.clone(),
            token_ceiling,
            max_bytes,
            cancellation_token,
            READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES,
            MAX_AUTOMATIC_CONTINUATION_PAGES,
        )
        .await?;
        let Some(policy) = policy else {
            return Ok(result);
        };
        let envelope = snapshot_envelope(snapshot, &result, source_thread_id)
            .map_err(|error| ReadToolOutputError::Io(error.to_string()))?;
        let projected = codex_code_mode::model_visible_tool_result(
            &ToolName::plain(READ_TOOL_OUTPUT_TOOL_NAME),
            &envelope,
        )
        .unwrap_or(envelope);
        let bytes = codex_protocol::artifact::script_pages::serialized_len(&projected)
            .map_err(|error| ReadToolOutputError::Io(error.to_string()))?;
        // Check the final escaped model view in bytes. Byte policies must not
        // round up to tokens, and the drain's retry margin is inside this cap.
        if bytes <= policy.byte_budget() {
            return Ok(result);
        }
        let margin = crate::tools::command_output_artifact::RECOVERY_RETRY_AVOIDANCE_TOKEN_MARGIN;
        let smaller = token_ceiling
            .saturating_add(margin)
            .saturating_mul(policy.byte_budget())
            / bytes.max(1);
        let smaller = smaller
            .saturating_sub(margin)
            .min(token_ceiling - token_ceiling.div_ceil(4));
        if smaller == 0 || cancellation_token.is_cancelled() {
            return Err(ReadToolOutputError::InvalidRange(
                "Recovery metadata cannot fit the current delivery budget; request fewer or narrower selectors.".into(),
            ));
        }
        token_ceiling = smaller;
    }
}

pub(super) fn exact_code_mode_recovery_receipt(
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
