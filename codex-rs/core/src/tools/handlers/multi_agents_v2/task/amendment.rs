//! Owns creating the corrected attempt of a task and starting its worker on it.

use codex_agent_task_store::Attempt;
use codex_agent_task_store::AttemptAmendment;
use codex_agent_task_store::StoreError;

use crate::agent::attempt_result::omit_host_evidence;
use super::AMEND_AGENT_TASK_TOOL;
use super::parse_assignment_id;
use super::super::*;
use super::super::criteria::CriterionArgs;
use super::refusal;
use super::task_store_error;

const CORRECTION: &str = "Correct your task in a new attempt.";
const NOT_STARTED: &str =
    "The correction attempt exists, but its worker was not started on it. Once the cause is gone, send followup_task with the new attempt_id.";

pub(super) async fn handle_amend_agent_task(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let session = std::sync::Arc::clone(&invocation.session);
    let arguments = function_arguments(invocation.payload.clone())?;
    let args: AmendAgentTaskArgs = parse_arguments(&arguments)?;
    let assignment_id = parse_assignment_id(AMEND_AGENT_TASK_TOOL, &args.assignment_id)?;
    let message = correction_message(&arguments);
    let coordinator = session.services.agent_control.task_coordinator();
    let mut attempt = coordinator
        .amend_agent_task(assignment_id, args.into_amendment())
        .await
        .map_err(|error| match error {
            // The store decides these before it writes anything.
            StoreError::InvalidAssignment(_)
            | StoreError::AmendmentLimitReached(_)
            | StoreError::CorrectionNeedsWriteScope(_) =>
                argument_refusal(refusal(AMEND_AGENT_TASK_TOOL, error), "amend_agent_task"),
            error => task_store_error(AMEND_AGENT_TASK_TOOL, error),
        })?;

    let left_out = omit_host_evidence(&mut attempt, None);
    let corrected = crate::agent::task_coordinator::TypedFollowupAttempt { assignment_id, attempt_id: attempt.attempt_id };
    // The amendment stands either way, so that a failed start is a part of the result.
    let worker = match super::super::message_tool::start_attempt(invocation, corrected, message).await {
        Ok(acknowledgment) => serde_json::json!({"started": true, "acknowledgment": acknowledgment}),
        Err(error) => serde_json::json!({"started": false, "note": NOT_STARTED, "tool_failure": error.failure()}),
    };
    Ok(boxed_tool_output(AmendAgentTaskResult { left_out, attempt, worker }))
}

/// What the root wrote for the correction, for the worker that makes it.
fn correction_message(arguments: &str) -> String {
    let mut changed = serde_json::from_str::<JsonValue>(arguments).unwrap_or_default();
    if let Some(fields) = changed.as_object_mut() {
        fields.retain(|key, value| key != "assignment_id" && !value.is_null());
    }
    format!("{CORRECTION}\n{changed}")
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AmendAgentTaskArgs {
    assignment_id: String,
    reason: String,
    objective: Option<String>,
    acceptance_criteria: Option<Vec<CriterionArgs>>,
    stop_condition: Option<String>,
}

impl AmendAgentTaskArgs {
    fn into_amendment(self) -> AttemptAmendment {
        AttemptAmendment {
            source_manifest: None,
            reason: self.reason,
            objective: self.objective,
            acceptance_criteria: self.acceptance_criteria
                .map(|criteria| criteria.into_iter().map(Into::into).collect()),
            stop_condition: self.stop_condition,
        }
    }
}

#[derive(Debug, Serialize)]
struct AmendAgentTaskResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    left_out: Option<&'static str>,
    attempt: Attempt,
    /// Whether the worker was sent the correction.
    worker: JsonValue,
}

impl_json_output!(AmendAgentTaskResult, AMEND_AGENT_TASK_TOOL);
