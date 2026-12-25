//! Owns the output of a call that was cancelled.

use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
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

const REISSUE_READ_ONLY_CALL: &str =
    "This read-only call changed nothing; reissue it if its result is still needed.";

/// The shared disposition tag, independent of each owner's retained result shape.
#[derive(Clone, Copy, serde::Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HandlerDisposition {
    SettledSuccess,
    SettledFailure,
    Unresolved,
}

pub struct AbortedToolOutput {
    pub message: String,
    pub recovery: Option<JsonValue>,
}

impl AbortedToolOutput {
    pub(crate) const STATUS: &'static str = "aborted";

    pub(super) fn failure(&self) -> ToolFailure {
        use codex_protocol::tool_failure::ToolEffectsState;
        use codex_protocol::tool_failure::ToolExecutionState;
        use serde::Deserialize;

        let mut failure = ToolFailure::new(ToolFailureCode::Cancelled, &self.message);
        if let Some(recovery) = &self.recovery {
            let settlement = &recovery["handler_settlement"];
            // Only string tags are valid. Never promote a missing, unknown or
            // malformed disposition to evidence that execution finished.
            let disposition = settlement.get("disposition")
                .filter(|tag| tag.is_string())
                .and_then(|tag| HandlerDisposition::deserialize(tag).ok());
            failure.execution_state = match disposition {
                Some(HandlerDisposition::SettledSuccess) => ToolExecutionState::Completed,
                Some(HandlerDisposition::SettledFailure) if !settlement["result"].is_null() => {
                    settlement["result"].get("tool_failure")
                        .and_then(|value| ToolFailure::deserialize(value).ok())
                        .map(|failure| failure.execution_state)
                        .unwrap_or(ToolExecutionState::Completed)
                }
                Some(HandlerDisposition::SettledFailure | HandlerDisposition::Unresolved) | None => {
                    failure.execution_state
                }
            };
            failure.effects = match &recovery["effects_state"] {
                tag @ JsonValue::String(_) => ToolEffectsState::deserialize(tag).unwrap_or(ToolEffectsState::Unknown),
                _ => ToolEffectsState::Unknown,
            };
            // Only the cancellation owner certifies a no-effect call safe to
            // reissue; a call refused before admission keeps its explicit false.
            if failure.effects == ToolEffectsState::None && recovery["retry_safe"] == true {
                failure.retry_safe = true;
                failure.safe_next_actions = vec![
                    REISSUE_READ_ONLY_CALL.into(),
                ];
            }
            // Live operations belong to the typed field that callers inspect;
            // keep the remaining recovery in its original key order.
            let mut details = recovery.clone();
            failure.live_operations = details
                .as_object_mut()
                .and_then(|object| object.shift_remove("live_operations"))
                .and_then(|value| serde_json::from_value(value).ok())
                .unwrap_or_default();
            failure.details = Some(details);
        }
        failure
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
