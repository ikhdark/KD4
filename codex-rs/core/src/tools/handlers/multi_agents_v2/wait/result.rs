//! Owns the result of a wait and the sentences that say why it ended.

use codex_agent_task_store::DependencyReadiness;
use codex_protocol::models::ResponseInputItem;
use serde::Serialize;
use serde_json::Value as JsonValue;

use crate::FunctionCallError;
use crate::agent::control::completion::ChildCompletionWait;
use crate::agent::control::completion::CompletionReason;
use crate::session::turn_execution::IDLE_WAIT_SIGNAL;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::multi_agents_v2::json_output::tool_output_code_mode_result;
use crate::tools::handlers::multi_agents_v2::json_output::tool_output_json_text;
use crate::tools::handlers::multi_agents_v2::json_output::tool_output_projection_metadata;
use crate::tools::handlers::multi_agents_v2::json_output::tool_output_response_item;

const RECEIPT_BATCH_NOTE: &str =
    " receipt_batch_recovery returns the receipts left out here; match them by attempt_id.";
pub(super) const STEERED_WAKE: &str = "Wait interrupted by new input.";
const SELECTED_WAIT_MESSAGE: &str = "Selected-child wait ended.";
const TIMED_OUT: &str = "Wait timed out.";
/// Mail is delivered with the next request, so this never says that agent work finished.
pub(super) const MAILBOX_WAKE_MESSAGE: &str =
    "Wait woke on mailbox activity: new agent messages arrive with your next request.";

#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub(crate) struct WaitAgentResult {
    pub(super) message: String,
    pub(super) timed_out: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) completion: Option<ChildCompletionWait>,
    /// Workers that ended and need something, when nothing is left to wait for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) blocked: Vec<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) dependency_readiness: Option<DependencyReadiness>,
    #[serde(skip)]
    pub(super) authoritative_wait_signal: Option<JsonValue>,
    /// Mail ended this wait; the handler names its authors before returning.
    #[serde(skip)]
    pub(super) mailbox_wake: bool,
    /// Nobody works on what this wait covered, and the caller had all of its result before.
    #[serde(skip)]
    pub(super) idle: bool,
}

pub(super) fn wait_cancelled() -> FunctionCallError {
    FunctionCallError::RespondToModel("agent_team/wait cancelled".to_string())
}

impl WaitAgentResult {
    pub(super) fn mail() -> Self {
        Self { message: MAILBOX_WAKE_MESSAGE.into(), mailbox_wake: true, ..Default::default() }
    }

    pub(super) fn steered() -> Self {
        Self { message: STEERED_WAKE.into(), ..Default::default() }
    }

    pub(super) fn timed_out() -> Self {
        Self { message: TIMED_OUT.into(), timed_out: true, ..Default::default() }
    }

    pub(super) fn selected(mut completion: ChildCompletionWait, recovery: Option<JsonValue>) -> Self {
        let mut message = SELECTED_WAIT_MESSAGE.to_string();
        if let Some(recovery) = recovery && completion.attach_batch_recovery(recovery) {
            message.push_str(RECEIPT_BATCH_NOTE);
        }
        Self {
            message,
            timed_out: completion.reason == CompletionReason::TimedOut,
            completion: Some(completion),
            ..Default::default()
        }
    }
}

impl ToolOutput for WaitAgentResult {
    json_output_methods!("wait_agent", None);

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        let mut signal = self.authoritative_wait_signal.clone();
        if self.idle {
            signal.get_or_insert_with(|| serde_json::json!({}))[IDLE_WAIT_SIGNAL] = true.into();
        }
        signal
    }

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        tool_output_projection_metadata(self, true)
    }
}
