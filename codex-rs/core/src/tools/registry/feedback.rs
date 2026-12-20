use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use codex_hooks::PostToolUseOutcome;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_tools::CanonicalToolResult;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputProjectionMetadata;
use serde_json::Value;

use super::AnyToolResult;

pub(super) struct PostToolUseFeedbackOutput {
    pub(super) original: Box<dyn ToolOutput>,
    pub(super) model_visible: FunctionToolOutput,
    pub(super) context_error: Option<String>,
    pub(super) accounting_error: Option<String>,
}

pub(super) fn apply_post_tool_use_outcome(
    result: &mut AnyToolResult,
    outcome: PostToolUseOutcome,
) -> Vec<String> {
    // A post hook observes a call whose side effects have already happened. Its
    // block decision cannot undo the call, so returning a failed tool result
    // would only invite the model to repeat the mutation. Deliver the rejecting
    // owner's verdict separately; do not accept its optional additional context.
    if outcome.should_block {
        let reason = outcome.feedback_message.unwrap_or_else(|| {
            "The PostToolUse hook rejected the result without a reason.".to_string()
        });
        return vec![format!(
            "PostToolUse rejected this result after the tool completed. Its effects have not been undone; do not repeat the operation merely because of this rejection. Resolve the hook's objection: {reason}"
        )];
    }
    if let Some(feedback_message) = outcome.feedback_message {
        let mut model_visible =
            FunctionToolOutput::from_text(feedback_message, /*success*/ None);
        result.code_mode_feedback.extend(model_visible.body.clone());
        // Preserve earlier runtime warnings for direct callers as well as
        // code mode; a later hook must not hide a failed durable effect commit.
        model_visible.body = result.code_mode_feedback.clone();
        result.result = Box::new(PostToolUseFeedbackOutput {
            original: std::mem::replace(
                &mut result.result,
                Box::new(FunctionToolOutput::from_text(String::new(), None)),
            ),
            model_visible,
            context_error: None,
            accounting_error: None,
        });
    }
    outcome.additional_contexts
}

impl ToolOutput for PostToolUseFeedbackOutput {
    fn tool_failure(&self) -> Option<codex_protocol::tool_failure::ToolFailure> {
        if self.accounting_error.is_some() || self.context_error.is_some() {
            None
        } else {
            self.original.tool_failure()
        }
    }

    fn allows_generic_artifact_retention(&self) -> bool {
        self.original.allows_generic_artifact_retention()
    }

    fn model_delivery_unavailable(&self) -> bool {
        self.original.model_delivery_unavailable()
    }

    fn code_mode_failure_is_error(&self) -> bool {
        self.accounting_error.is_some() || self.original.code_mode_failure_is_error()
    }

    fn model_delivery_notice(&self) -> Option<&str> {
        self.accounting_error
            .as_deref()
            .or_else(|| self.original.model_delivery_notice())
    }

    fn log_preview(&self) -> String {
        self.original.log_preview()
    }

    fn log_output_stats(&self) -> Option<(usize, usize)> {
        self.original.log_output_stats()
    }

    fn success_for_logging(&self) -> bool {
        self.accounting_error.is_none() && self.original.success_for_logging()
    }

    fn outcome_for_logging(&self) -> ToolOutputOutcome {
        if self.accounting_error.is_some() {
            ToolOutputOutcome::Failure
        } else {
            self.original.outcome_for_logging()
        }
    }

    fn outcome_context(&self) -> codex_tools::ToolOutputOutcomeContext {
        if self.accounting_error.is_some() {
            codex_tools::ToolOutputOutcomeContext::new(ToolOutputOutcome::Failure)
        } else {
            self.original.outcome_context()
        }
    }

    fn requires_canonical_artifact(&self) -> bool {
        self.original.requires_canonical_artifact()
    }

    fn sampling_request_signal(&self) -> Option<Value> {
        let mut signal = self.original.sampling_request_signal();
        if let Some(error) = &self.context_error {
            signal.get_or_insert_with(|| serde_json::json!({}))["post_tool_context_error"] =
                Value::String(error.clone());
        }
        if let Some(error) = &self.accounting_error {
            signal.get_or_insert_with(|| serde_json::json!({}))["required_accounting_error"] =
                Value::String(error.clone());
        }
        signal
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

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        let mut metadata = self.original.projection_metadata()?;
        if let Some(feedback) = self.model_visible.projection_metadata() {
            // Typed projection uses fragments instead of spillable_text. Give
            // hook feedback the same diagnostic priority there, without
            // changing canonical tool bytes or the separate nested feedback.
            if !metadata.fragments.is_empty() {
                metadata.fragments.extend(feedback.spillable_text.iter().map(|text| {
                    codex_tools::ToolOutputProjectionFragment::new(
                        codex_tools::ToolOutputProjectionFragmentKind::ErrorOrDiagnostic,
                        format!("PostToolUse feedback: {text}"),
                    )
                }));
            }
            metadata.spillable_text.extend(feedback.spillable_text);
        }
        Some(metadata)
    }

    fn canonical_result(&self, payload: &ToolPayload) -> Option<CanonicalToolResult> {
        self.original.canonical_result(payload)
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        let mut response = self.original.to_response_item(call_id, payload);
        if let ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } = &mut response
        {
            match &mut output.body {
                FunctionCallOutputBody::Text(text) => {
                    for item in &self.model_visible.body {
                        if let FunctionCallOutputContentItem::InputText { text: feedback } = item {
                            text.push_str(if self.accounting_error.is_some() {
                                "\n\nHost settlement: "
                            } else {
                                "\n\nPostToolUse feedback: "
                            });
                            text.push_str(feedback);
                        }
                    }
                }
                FunctionCallOutputBody::ContentItems(items) => {
                    items.extend(self.model_visible.body.clone());
                }
            }
        }
        if matches!(&response, ResponseInputItem::McpToolCallOutput { .. }) {
            with_model_delivery_notice(response, self.model_delivery_notice())
        } else {
            response
        }
    }

    fn code_mode_result(&self, payload: &ToolPayload) -> Value {
        self.original.code_mode_result(payload)
    }

    fn code_mode_result_with_budget(&self, payload: &ToolPayload, budget: usize) -> Value {
        self.original.code_mode_result_with_budget(payload, budget)
    }
}

pub(super) struct UnavailableModelProjectionOutput {
    pub(super) original: Box<dyn ToolOutput>,
    pub(super) model_visible: FunctionToolOutput,
}

const MODEL_DELIVERY_UNAVAILABLE_PREFIX: &str = "<tool_result_delivery_unavailable>";

/// A host control, not cell output. Only emitted for a durable, complete
/// artifact when even its ID would exceed the per-cell text cap.
pub(super) fn cell_recovery_receipt(call_id: &str, artifact_id: &str) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "developer".into(),
        phase: None,
        internal_chat_message_metadata_passthrough: None,
        content: vec![codex_protocol::models::ContentItem::InputText {
            text: serde_json::json!({
                "cell_output_truncated":call_id,
                "artifact_id":artifact_id,
                "recovery_tool":"read_tool_output",
                "notice":"Cell output omitted under the hard limit. Recover from this artifact; do not replay effects."
            }).to_string(),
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

pub(crate) fn is_model_delivery_unavailable_receipt(item: &ResponseItem, call_id: &str) -> bool {
    let ResponseItem::Message { role, content, .. } = item else {
        return false;
    };
    let [codex_protocol::models::ContentItem::InputText { text }] = content.as_slice() else {
        return false;
    };
    role == "developer"
        && text
            .strip_prefix(MODEL_DELIVERY_UNAVAILABLE_PREFIX)
            .and_then(|json| serde_json::from_str::<Value>(json).ok())
            .is_some_and(|value| value["version"] == 1 && value["call_id"] == call_id)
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

pub(super) fn with_operation_history_notice(
    mut response: ResponseInputItem,
    history: Option<&Value>,
) -> ResponseInputItem {
    let Some(history) = history else {
        return response;
    };
    let history = crate::tools::operation_history::retry_advice_for_delivery(history);
    let current = history.as_ref();
    // Preserve an existing JSON object as one parseable object, not JSON
    // followed by prose. Scalar/programmatic result shapes remain unchanged.
    if let ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } = &mut response
        && let FunctionCallOutputBody::Text(text) = &mut output.body
        && let Ok(mut value) = serde_json::from_str::<Value>(text)
        && let Some(fields) = value.as_object_mut()
    {
        match fields.entry("operation_history") {
            serde_json::map::Entry::Vacant(entry) => {
                entry.insert(current.clone());
            }
            serde_json::map::Entry::Occupied(entry) if entry.get() == current => {}
            serde_json::map::Entry::Occupied(_) => {
                // Keep the producer's JSON intact and add the current host notice separately.
                let notice = serde_json::json!({"operation_history": current}).to_string();
                return with_model_delivery_notice(response, Some(&notice));
            }
        }
        *text = value.to_string();
        return response;
    }
    // Appended notices are display. A first attempt without a fingerprint has
    // neither an earlier outcome nor a failure signature for this to carry.
    if current["previous_attempt_count"] == 0
        && current["last_unsuccessful_attempt"].is_null()
        && current["recovery_required"] != true
        && current["instance"]["fingerprint"].is_null()
    {
        return response;
    }
    let notice = serde_json::json!({"operation_history": current}).to_string();
    with_model_delivery_notice(response, Some(&notice))
}

pub(super) fn with_model_delivery_notice(
    mut response: ResponseInputItem,
    notice: Option<&str>,
) -> ResponseInputItem {
    let Some(notice) = notice else {
        return response;
    };
    match &mut response {
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => match &mut output.body {
            FunctionCallOutputBody::Text(text) => {
                text.push_str("\n\nHost settlement: ");
                text.push_str(notice);
            }
            FunctionCallOutputBody::ContentItems(items) => {
                items.push(FunctionCallOutputContentItem::InputText {
                    text: notice.to_string(),
                })
            }
        },
        ResponseInputItem::McpToolCallOutput { output, .. } => output
            .content
            .push(serde_json::json!({"type":"text", "text":notice})),
        _ => {}
    }
    response
}
