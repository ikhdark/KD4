//! Owns the output of a call that was cancelled.

use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolExecutionState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_protocol::tool_failure::ToolOperationHandle;
use codex_tools::CodeModeToolSearchStatus;
use codex_tools::ToolOutput;
use codex_tools::ToolOutputDiagnosticClass;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputProjectionFragment;
use codex_tools::ToolOutputProjectionFragmentKind;
use codex_tools::ToolOutputProjectionMetadata;
use codex_tools::ToolPayload;
use codex_tools::code_mode_tool_search_result;
use codex_tools::telemetry_preview;
use serde::Serialize;
use serde_json::Value as JsonValue;

use super::function_output::function_tool_response;

/// How the handler of a stopped call ended.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HandlerDisposition {
    SettledSuccess,
    SettledFailure,
    Unresolved,
}

/// What the owner of a cancellation established about the stopped call.
pub(crate) struct CancellationRecovery {
    pub(crate) execution_state: ToolExecutionState,
    pub(crate) effects: ToolEffectsState,
    /// The call only reads or checks, so it can run again although its effects are not known.
    pub(crate) repeatable: bool,
    pub(crate) next_action: &'static str,
    pub(crate) live_operations: Vec<ToolOperationHandle>,
    /// The result that still arrived, and what the cleanup left open.
    pub(crate) details: serde_json::Map<String, JsonValue>,
}

pub(crate) struct AbortedToolOutput {
    pub(crate) message: String,
    pub(crate) recovery: CancellationRecovery,
}

impl AbortedToolOutput {
    pub(crate) const STATUS: &'static str = "aborted";

    pub(super) fn failure(&self) -> ToolFailure {
        let recovery = &self.recovery;
        ToolFailure {
            code: ToolFailureCode::Cancelled,
            message: self.message.clone(),
            execution_state: recovery.execution_state,
            dispatch_state: None,
            effects: recovery.effects,
            // A completed handler can decline a transition without permitting a replay.
            retry_safe: recovery.repeatable || (recovery.effects == ToolEffectsState::None
                && recovery.execution_state != ToolExecutionState::Completed),
            safe_next_actions: vec![recovery.next_action.to_string()],
            live_operations: recovery.live_operations.clone(),
            field_errors: Vec::new(),
            details: (!recovery.details.is_empty()).then(|| recovery.details.clone().into()),
        }
    }

    pub(super) fn rendered(&self) -> String {
        self.failure().model_message()
    }
}

impl ToolOutput for AbortedToolOutput {
    fn tool_failure(&self) -> Option<codex_protocol::tool_failure::ToolFailure> {
        Some(self.failure())
    }

    fn log_preview(&self) -> String {
        telemetry_preview(&self.rendered())
    }

    fn success_for_logging(&self) -> bool {
        false
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        Some(ToolOutputProjectionMetadata {
            outcome: ToolOutputOutcome::Failure,
            diagnostic_class: ToolOutputDiagnosticClass::Normal,
            fragments: vec![ToolOutputProjectionFragment::new(
                ToolOutputProjectionFragmentKind::ErrorOrDiagnostic,
                // Recovery remains complete in essential_inline and in the
                // canonical spillable body, not duplicated in the text fragment.
                self.message.clone(),
            )],
            spillable_text: vec![self.rendered().into()],
            // tool_failure.details carries the recovery; do not repeat it.
            essential_inline: serde_json::json!({ "state": Self::STATUS, "tool_failure": self.failure() }),
            requested_limit: None,
            predetermined_ranges: Vec::new(),
            predetermined_json_pointers: Vec::new(),
        })
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        Some(serde_json::json!({
            "outcome": crate::session::turn_execution::SamplingToolOutcomeKind::RecoverableCancellation.as_str(),
            "tool_failure": self.failure(),
        }))
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        match payload {
            ToolPayload::ToolSearch { .. } => CodeModeToolSearchStatus::Aborted
                .response_item(call_id.to_string(), Vec::new(), None),
            _ => function_tool_response(
                call_id,
                payload,
                vec![FunctionCallOutputContentItem::InputText {
                    text: self.rendered(),
                }],
                /*success*/ None,
            ),
        }
    }

    fn code_mode_result(&self, payload: &ToolPayload) -> JsonValue {
        match payload {
            ToolPayload::ToolSearch { .. } => {
                code_mode_tool_search_result(CodeModeToolSearchStatus::Aborted, Vec::new(), None)
            }
            _ => serde_json::json!({ "status": Self::STATUS, "message": self.message, "tool_failure": self.failure() }),
        }
    }
}
