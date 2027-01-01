//! Owns reporting per-recipient outcomes of one message.

use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;

use super::Acknowledgment;
use super::FailedAdmission;
use super::MessageDeliveryFailure;
use super::recipient_state::ATTEMPT_ENDED_NOTE;
use super::super::*;

const BATCH_RETRY: &str =
    "Do not resend accepted recipients. Recover uncertain admissions through their original owner; retry only otherwise authorized, confirmed no-effect refusals.";
const BATCH_UNACKNOWLEDGED: &str =
    "One or more recipients were not acknowledged; inspect per-recipient admissions.";

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RecipientStatus {
    Queued,
    Failed,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum BatchStatus {
    Success,
    PartialSuccess,
    Failed,
}

pub(super) fn batch_message_output(
    deliveries: Vec<(String, Result<Acknowledgment, MessageDeliveryFailure>)>,
) -> Box<dyn ToolOutput> {
    let mut accepted = Vec::new();
    let mut ended = Vec::new();
    let mut failed = Vec::new();
    let mut uncertain = Vec::new();
    let mut effects_unknown = false;
    let mut outcomes = Vec::with_capacity(deliveries.len());
    for (target, delivery) in deliveries {
        match delivery {
            Ok(acknowledgment) => {
                if acknowledgment.ended.is_some() {
                    ended.push(target.clone());
                }
                outcomes.push(serde_json::json!({
                    "target": target, "status": RecipientStatus::Queued, "acknowledgment": acknowledgment,
                }));
                accepted.push(target);
            }
            Err(MessageDeliveryFailure { error, admission }) => {
                let failure = error.failure();
                effects_unknown |= failure.effects != ToolEffectsState::None;
                if admission == FailedAdmission::Uncertain {
                    uncertain.push(target.clone());
                }
                outcomes.push(serde_json::json!({
                    "target": target, "status": RecipientStatus::Failed, "error": error.to_string(),
                    "admission": admission, "tool_failure": failure,
                }));
                failed.push(target);
            }
        }
    }
    let status = if failed.is_empty() {
        BatchStatus::Success
    } else if accepted.is_empty() {
        BatchStatus::Failed
    } else {
        BatchStatus::PartialSuccess
    };
    let mut value = serde_json::json!({
        "status": status,
        "accepted_targets": accepted, "failed_targets": failed,
        "uncertain_targets": uncertain, "recipients": outcomes,
        "retry": BATCH_RETRY,
    });
    if !ended.is_empty() {
        value["ended_targets"] = serde_json::json!(ended);
        value["ended_note"] = ATTEMPT_ENDED_NOTE.into();
    }
    let success = matches!(status, BatchStatus::Success);
    if !success {
        let mut failure = ToolFailure::new(
            ToolFailureCode::Failed,
            BATCH_UNACKNOWLEDGED,
        ).with_completed_execution();
        failure.effects = if effects_unknown {
            ToolEffectsState::Unknown
        } else if !accepted.is_empty() {
            ToolEffectsState::Reported
        } else {
            ToolEffectsState::None
        };
        failure.details = Some(serde_json::json!({
            "accepted_targets": accepted, "failed_targets": failed,
            "uncertain_targets": uncertain, "per_recipient_outcomes": "/recipients",
        }));
        value["tool_failure"] = serde_json::json!(failure);
    }
    boxed_tool_output(codex_tools::JsonToolOutput::with_success(
        value, Some(success),
    ).with_code_mode_failure_as_data())
}
