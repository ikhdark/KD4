//! Shape selected and ordinary wait outcomes, including the no-delivery cursor contract.
use super::arguments::SelectedWait;
use super::arguments::WaitArgs;
use super::activity::WaitOutcome;
use crate::agent::control::completion::ChildCompletionWait;
use crate::agent::control::completion::CompletionReason;
use crate::FunctionCallError;
use crate::tools::context::{ToolOutput, ToolPayload};
use crate::tools::handlers::multi_agents_v2::json_output::{
    tool_output_code_mode_result, tool_output_json_text, tool_output_response_item,
};
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::WakeEventId;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use serde::Serialize;
use serde_json::Value as JsonValue;
use serde_json::json;
use tokio::time::Instant;

const RECEIPT_BATCH_NOTE: &str = " The first outcome with receipt_available but no inline receipt has receipt_batch_recovery for all omitted sealed receipts. \
    Match by assignment_id and attempt_id; \
    result_recovery remains the individual fallback.";
const DEFERRED_RESULT_WAKE: &str = "A deferred MCP result is waiting in your next response.";
const DURABLE_PROGRESS_WAKE: &str = "Durable typed-task progress is available.";
const MAINTENANCE_WAKE: &str = "Wait maintenance produced a state change.";
const STEERED_WAKE: &str = "Wait interrupted by new input.";
const BOUNDARY_WAKE: &str = "Wait maintenance boundary elapsed.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DeltaReceiver {
    Assignment(AssignmentId),
    Thread(codex_protocol::ThreadId),
}

// Heterogeneous progress payloads retain their existing wire shape. Attribute
// them at the producer instead of parsing dispatch identities back out of JSON.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(transparent)]
pub(super) struct WaitDelta {
    body: JsonValue,
    #[serde(skip)]
    pub(super) receiver: Option<DeltaReceiver>,
}

impl WaitDelta {
    pub(super) fn new(body: JsonValue, receiver: Option<DeltaReceiver>) -> Self {
        Self { body, receiver }
    }
}

#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub(crate) struct WaitAgentResult {
    pub(crate) message: String,
    pub(crate) timed_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) completion: Option<ChildCompletionWait>,
    pub(crate) cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) previous_delivery: Option<JsonValue>,
    pub(super) typed_deltas: Vec<WaitDelta>,
    pub(crate) truncated_count: u64,
    pub(crate) nudged_assignment_ids: Vec<String>,
    #[serde(skip)]
    pub(crate) deterministic_continuation_receipts: Vec<TurnTimingDeterministicContinuationReceipt>,
    #[serde(skip)]
    pub(crate) authoritative_wait_signal: Option<JsonValue>,
    /// Mail ended this wait; the handler names its authors before returning.
    #[serde(skip)]
    pub(crate) mailbox_wake: bool,
}

const SELECTED_WAIT_MESSAGE: &str = "Selected-child wait ended.";

pub(super) fn wait_cancelled() -> FunctionCallError {
    FunctionCallError::RespondToModel("wait_agent cancelled".to_string())
}

pub(super) fn decode_previous_delivery(
    delivery: Option<String>,
) -> Result<Option<JsonValue>, FunctionCallError> {
    delivery
        .map(|value| serde_json::from_str(&value))
        .transpose()
        .map_err(|error| FunctionCallError::RespondToModel(format!(
            "wait_agent prior delivery is invalid: {error}"
        )))
}

pub(super) fn unopened_wait_result(
    turn: &crate::session::turn_context::TurnContext,
    args: &WaitArgs,
    cursor: Option<WakeEventId>,
    started: Instant,
    reason: CompletionReason,
) -> Result<WaitAgentResult, FunctionCallError> {
    let selected = match args.selected() {
        Some(SelectedWait::New { targets, mode }) => Some(ChildCompletionWait::unopened(reason, mode, targets)),
        Some(SelectedWait::Resume(continuation)) => Some(ChildCompletionWait::unopened_resume(reason, continuation)),
        None => None,
    };
    if let Some(completion) = selected {
        return Ok(WaitAgentResult::selected(completion, None));
    }
    if reason == CompletionReason::Cancelled {
        return Err(wait_cancelled());
    }
    Ok(input_only_result(turn, WaitOutcome::TimedOut, cursor, started))
}

pub(super) fn record_delivered_wait(
    turn: &crate::session::turn_context::TurnContext,
    outcome: WaitOutcome,
    wait_started: Instant,
) {
    turn.session_telemetry.counter(
        "codex.multi_agent.root_wait",
        1,
        &[(
            "outcome",
            match outcome {
                WaitOutcome::MailboxActivity => "mailbox",
                WaitOutcome::DeferredCompletion => "deferred_completion",
                WaitOutcome::DurableActivity => "durable_progress",
                WaitOutcome::MaintenanceActivity => "maintenance_activity",
                WaitOutcome::Steered => "steered",
                WaitOutcome::BoundaryElapsed => "boundary_elapsed",
                WaitOutcome::TimedOut => "timed_out",
            },
        )],
    );
    turn.session_telemetry.histogram(
        "codex.multi_agent.root_wait_duration_ms",
        i64::try_from(wait_started.elapsed().as_millis()).unwrap_or(i64::MAX),
        &[],
    );
}

pub(super) enum DurableReceiptObservation {
    Current {
        attempt_id: AttemptId,
        state: AttemptState,
        available: bool,
    },
    Historical(AttemptId),
    Unavailable,
}

pub(super) fn durable_receipt_pointer(
    assignment_id: AssignmentId,
    observation: DurableReceiptObservation,
) -> JsonValue {
    use DurableReceiptObservation::*;
    let mut pointer = json!({"source": "agent_task/get", "assignment_id": assignment_id});
    let (attempt_id, recover) = match observation {
        Current { attempt_id, state, available } => {
            pointer["available"] = json!(available);
            (Some(attempt_id), available || state.is_terminal())
        }
        Historical(attempt_id) => {
            pointer["availability"] = json!("not_observed");
            (Some(attempt_id), true)
        }
        Unavailable => {
            pointer["available"] = json!(false);
            (None, false)
        }
    };
    pointer["attempt_id"] = json!(attempt_id);
    if let Some(attempt_id) = attempt_id.filter(|_| recover) {
        pointer["result_recovery"] = super::super::task::task_recovery(assignment_id, Some(attempt_id));
    }
    pointer
}

pub(super) fn input_only_result(
    turn: &crate::session::turn_context::TurnContext,
    outcome: WaitOutcome,
    cursor: Option<WakeEventId>,
    started: Instant,
) -> WaitAgentResult {
    record_delivered_wait(turn, outcome, started);
    // No durable page has been delivered. The cursor is unchanged (or
    // uninitialized), and no authoritative completion or delivery receipt exists.
    WaitAgentResult::from_outcome(
        outcome,
        cursor.map(|value| value.to_string()),
        Vec::new(),
        0,
        Vec::new(),
    )
}

/// Every message names its outcome kind. Mail is delivered with the next
/// request, so a mailbox wake is never a statement that agent work finished.
pub(super) const MAILBOX_WAKE_MESSAGE: &str =
    "Wait woke on mailbox activity: new agent messages arrive with your next request.";

pub(super) const SETTLED_OWNER_MESSAGE: &str = "Wait found no pending owned agent work: every assignment this wait owns has settled, so another wait returns immediately.";

pub(super) fn nudge_sentence(nudged_assignment_ids: &[String]) -> String {
    format!(
        " Sent the one allowed no-progress nudge to assignments [{}].",
        nudged_assignment_ids.join(", ")
    )
}

fn admission_fold_note(count: usize) -> String {
    format!(
        " Skipped {count} admission-only (accepted) event(s) without waking; admission is not progress."
    )
}

fn completion_fold_note(count: usize) -> String {
    format!(
        " Skipped {count} completion event(s) whose agent results were already delivered as messages."
    )
}

impl WaitAgentResult {
    pub(super) fn selected(
        mut completion: ChildCompletionWait,
        recovery: Option<JsonValue>,
    ) -> Self {
        let mut message = SELECTED_WAIT_MESSAGE.to_string();
        if let Some(recovery) = recovery
            && completion.attach_batch_recovery(recovery)
        {
            message.push_str(RECEIPT_BATCH_NOTE);
        }
        Self {
            message,
            timed_out: completion.reason == CompletionReason::TimedOut,
            completion: Some(completion),
            ..Default::default()
        }
    }

    pub(super) fn append_fold_notes(&mut self, admissions: usize, completions: usize) {
        if admissions > 0 {
            self.message.push_str(&admission_fold_note(admissions));
        }
        if completions > 0 {
            self.message.push_str(&completion_fold_note(completions));
        }
    }

    pub(super) fn from_outcome(
        outcome: WaitOutcome,
        cursor: Option<String>,
        typed_deltas: Vec<WaitDelta>,
        truncated_count: u64,
        nudged_assignment_ids: Vec<String>,
    ) -> Self {
        let mut message = match outcome {
            WaitOutcome::MailboxActivity => MAILBOX_WAKE_MESSAGE,
            WaitOutcome::DeferredCompletion => DEFERRED_RESULT_WAKE,
            WaitOutcome::DurableActivity => DURABLE_PROGRESS_WAKE,
            WaitOutcome::MaintenanceActivity => MAINTENANCE_WAKE,
            WaitOutcome::Steered => STEERED_WAKE,
            WaitOutcome::BoundaryElapsed => BOUNDARY_WAKE,
            WaitOutcome::TimedOut => "Wait timed out.",
        }
        .to_string();
        if !nudged_assignment_ids.is_empty() {
            message.push_str(&nudge_sentence(&nudged_assignment_ids));
        }
        Self {
            message,
            timed_out: outcome == WaitOutcome::TimedOut,
            completion: None,
            cursor,
            previous_delivery: None,
            typed_deltas,
            truncated_count,
            nudged_assignment_ids,
            deterministic_continuation_receipts: Vec::new(),
            authoritative_wait_signal: None,
            mailbox_wake: outcome == WaitOutcome::MailboxActivity,
        }
    }
}

impl ToolOutput for WaitAgentResult {
    json_output_methods!("wait_agent", None);

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        self.authoritative_wait_signal.clone()
    }

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        let mut metadata =
            crate::tools::handlers::multi_agents_v2::json_output::tool_output_projection_metadata(
                self, true,
            )?;
        if let Some(receipt) = &self.previous_delivery {
            metadata.essential_inline["previous_delivery"] = receipt.clone();
        }
        Some(metadata)
    }

    fn deterministic_continuation_receipts(
        &self,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        self.deterministic_continuation_receipts.clone()
    }
}
