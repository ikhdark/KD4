//! Owns starting a corrected attempt of a task.

use codex_agent_task_store::AcceptanceCriterion;
use codex_agent_task_store::Attempt;
use codex_agent_task_store::AttemptAmendment;

use super::AMEND_AGENT_TASK_TOOL;
use super::parse_assignment_id;
use super::super::*;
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
    let attempt = coordinator
        .amend_agent_task(assignment_id, args.into_amendment())
        .await
        .map_err(|error| task_store_error(AMEND_AGENT_TASK_TOOL, error))?;

    Ok(boxed_tool_output(AmendAgentTaskResult { attempt }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AmendAgentTaskArgs {
    assignment_id: String,
    reason: String,
    objective: Option<String>,
    acceptance_criteria: Option<Vec<AcceptanceCriterion>>,
    stop_condition: Option<String>,
}

impl AmendAgentTaskArgs {
    fn into_amendment(self) -> AttemptAmendment {
        AttemptAmendment {
            source_manifest: None,
            reason: self.reason,
            objective: self.objective,
            acceptance_criteria: self.acceptance_criteria,
            stop_condition: self.stop_condition,
        }
    }
}

#[derive(Debug, Serialize)]
struct AmendAgentTaskResult {
    attempt: Attempt,
}

impl_json_output!(AmendAgentTaskResult, AMEND_AGENT_TASK_TOOL);
