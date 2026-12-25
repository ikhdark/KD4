//! Owns the paired response item of a failed call.

use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use tracing::warn;

use crate::FunctionCallError;
use crate::tools::context::ToolPayload;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::router::ToolCall;

const TOOL_SEARCH_INTERNAL_FAILURE: &str =
    "Tool search could not complete because of an internal failure.";

impl ToolCallRuntime {
    pub(crate) fn search_failure_detail(
        call: &ToolCall,
        error: &FunctionCallError,
    ) -> Option<ResponseItem> {
        if !matches!(call.payload, ToolPayload::ToolSearch { .. }) {
            return None;
        }
        Some(Self::search_failure_detail_for_call_id(
            &call.call_id,
            error,
        ))
    }

    pub(crate) fn search_failure_detail_for_call_id(
        call_id: &str,
        error: &FunctionCallError,
    ) -> ResponseItem {
        let (kind, message) = match error {
            FunctionCallError::Structured(failure) => ("failed", failure.message.as_str()),
            FunctionCallError::RespondToModel(message) => ("failed", message.as_str()),
            FunctionCallError::DeniedToModel(message)
            | FunctionCallError::RequiredOperationBlocked(message) => ("denied", message.as_str()),
            FunctionCallError::Fatal(_) => (
                "internal",
                TOOL_SEARCH_INTERNAL_FAILURE,
            ),
        };
        let end = message.floor_char_boundary(1_024.min(message.len()));
        let mut failure = error.failure();
        // Preserve discovery's bounded diagnostic and internal-error redaction
        // in the structured channel as well as in the legacy message field.
        failure.message = message[..end].to_string();
        // Reuse the untrusted contextual envelope so discovery diagnostics do
        // not become a new user turn in history projection or compaction.
        crate::context::ContextualUserFragment::into(
            crate::context::AdditionalContextUserFragment::new(
                "tool_search_failure".to_string(),
                serde_json::json!({
                "tool_search_failure": {"call_id":call_id,"kind":kind,"message":&message[..end],"truncated":end < message.len(),"tool_failure":failure}
                }).to_string(),
            ),
        )
    }

    pub(in crate::tools::parallel) fn failure_response(call: ToolCall, err: FunctionCallError) -> ResponseInputItem {
        Self::failure_response_for_message(&call, err.model_message())
    }

    pub(crate) fn failure_response_for_message(
        call: &ToolCall,
        message: String,
    ) -> ResponseInputItem {
        let failed_output = |message| FunctionCallOutputPayload {
            body: codex_protocol::models::FunctionCallOutputBody::Text(message),
            success: Some(false),
        };
        match &call.payload {
            ToolPayload::ToolSearch { .. } => {
                warn!(target: "codex_core::tools::parallel", call_id = call.call_id, %message, "tool search failed");
                codex_tools::CodeModeToolSearchStatus::Incomplete
                    .response_item(call.call_id.clone(), Vec::new(), None)
            }
            ToolPayload::Custom { .. } => ResponseInputItem::CustomToolCallOutput {
                call_id: call.call_id.clone(),
                name: None,
                output: failed_output(message),
            },
            _ => ResponseInputItem::FunctionCallOutput {
                call_id: call.call_id.clone(),
                output: failed_output(message),
            },
        }
    }
}
