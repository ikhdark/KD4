//! Owns what the model receives when a completed result cannot be delivered.

use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_tools::CanonicalToolResult;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputProjectionMetadata;
use serde_json::Value;

use crate::tool_history::MODEL_DELIVERY_UNAVAILABLE_PREFIX;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::registry::result::AnyToolResult;

const PRIVATE_RESULT_WITHHELD: &str =
    "Private tool execution completed, but result delivery is unavailable at this size. No generic recovery artifact was created. Recover the required evidence through the producer's documented read-only interface without dropping scope. If the producer has no authorized read-only route, report the missing evidence. Do not repeat a mutation just to recover its response.";

pub(in crate::tools::registry) struct UnavailableModelProjectionOutput {
    pub(in crate::tools::registry) original: Box<dyn ToolOutput>,
    pub(in crate::tools::registry) model_visible: FunctionToolOutput,
}

/// An output its producer keeps private, at a size that cannot be shown inline.
pub(in crate::tools::registry) fn withhold_private_output(result: &mut AnyToolResult) {
    let model_visible = FunctionToolOutput::from_text(
        PRIVATE_RESULT_WITHHELD.to_string(),
        Some(result.success_for_logging()),
    );
    let original = std::mem::replace(
        &mut result.result,
        Box::new(FunctionToolOutput::from_text(String::new(), None)),
    );
    result.result = Box::new(UnavailableModelProjectionOutput {
        original,
        model_visible,
    });
}

const CELL_RECOVERY_NOTICE: &str = "In Code Mode use await select_output(notice) on this whole notice; otherwise read with recovery.arguments.";

/// A host control, not cell output. Only emitted for a durable, complete
/// artifact whose exact recovery instructions could not fit inline.
pub(in crate::tools::registry) fn cell_recovery_receipt(call_id: &str, mut recovery: Value) -> ResponseItem {
    recovery["cell_output_truncated"] = call_id.into();
    recovery["notice"] = CELL_RECOVERY_NOTICE.into();
    ResponseItem::Message {
        id: None,
        role: "developer".into(),
        phase: None,
        internal_chat_message_metadata_passthrough: None,
        content: vec![codex_protocol::models::ContentItem::InputText {
            text: recovery.to_string(),
        }],
    }
}

/// Written beside the result in the existing ordered completion batch.
pub(crate) fn model_delivery_unavailable_receipt(call_id: &str) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "developer".into(),
        phase: None,
        internal_chat_message_metadata_passthrough: None,
        content: vec![codex_protocol::models::ContentItem::InputText {
            text: format!(
                "{MODEL_DELIVERY_UNAVAILABLE_PREFIX}{}",
                serde_json::json!({"version": 1, "call_id": call_id})
            ),
        }],
    }
}

impl ToolOutput for UnavailableModelProjectionOutput {
    fn tool_failure(&self) -> Option<codex_protocol::tool_failure::ToolFailure> {
        self.original.tool_failure()
    }

    fn allows_generic_artifact_retention(&self) -> bool {
        self.original.allows_generic_artifact_retention()
    }

    fn model_delivery_unavailable(&self) -> bool {
        true
    }

    fn code_mode_failure_is_error(&self) -> bool {
        self.original.code_mode_failure_is_error()
    }

    fn log_preview(&self) -> String {
        self.original.log_preview()
    }

    fn log_output_stats(&self) -> Option<(usize, usize)> {
        self.original.log_output_stats()
    }

    fn success_for_logging(&self) -> bool {
        self.original.success_for_logging()
    }

    fn outcome_for_logging(&self) -> ToolOutputOutcome {
        self.original.outcome_for_logging()
    }

    fn outcome_context(&self) -> codex_tools::ToolOutputOutcomeContext {
        self.original.outcome_context()
    }

    fn sampling_request_signal(&self) -> Option<Value> {
        self.original.sampling_request_signal()
    }

    fn deterministic_continuation_receipts(
        &self,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        self.original.deterministic_continuation_receipts()
    }

    fn deterministic_continuation_owner_key(&self) -> Option<String> {
        self.original.deterministic_continuation_owner_key()
    }

    fn deterministic_continuation_content(&self) -> Vec<Value> {
        self.original.deterministic_continuation_content()
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        self.model_visible.projection_metadata()
    }

    fn canonical_result(&self, payload: &ToolPayload) -> Option<CanonicalToolResult> {
        self.model_visible.canonical_result(payload)
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        self.model_visible.to_response_item(call_id, payload)
    }

    /// Code running in a cell reads the handler's execution result even when a
    /// model projection was unavailable. The substitute exists to bound the
    /// model-facing text, not to replace what the call returned.
    fn code_mode_result(&self, payload: &ToolPayload) -> Value {
        self.original.code_mode_result(payload)
    }

    fn code_mode_result_with_budget(&self, payload: &ToolPayload, budget: usize) -> Value {
        self.original.code_mode_result_with_budget(payload, budget)
    }
}
