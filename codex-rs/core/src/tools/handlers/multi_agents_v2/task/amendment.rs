//! Owns starting a corrected attempt of a task.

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

pub(super) async fn handle_amend_agent_task(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolInvocation {
        session,
        payload,
        ..
    } = invocation;
    let arguments = function_arguments(payload)?;
    let args: AmendAgentTaskArgs = parse_arguments(&arguments)?;
    let assignment_id = parse_assignment_id(AMEND_AGENT_TASK_TOOL, &args.assignment_id)?;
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
    Ok(boxed_tool_output(AmendAgentTaskResult { left_out, attempt }))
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
}

impl_json_output!(AmendAgentTaskResult, AMEND_AGENT_TASK_TOOL);
