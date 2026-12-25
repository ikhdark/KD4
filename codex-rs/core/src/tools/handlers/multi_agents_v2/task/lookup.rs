//! Owns reading one typed task back to a caller.

use std::sync::Arc;

use codex_agent_task_store::AgentTask;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::DEFAULT_OBSERVATION_LIMIT;
use codex_agent_task_store::MAX_OBSERVATION_LIMIT;
use serde_json::json;

use crate::agent::attempt_result::AgentAttemptResult;
use super::GET_AGENT_TASK_TOOL;
use super::assignment_refusal;
use super::parse_assignment_id;
use super::projection::bounded_task_projection_metadata;
use super::projection::canonical_task_json;
use super::projection::task_projection;
use super::projection::task_projection_json_pointers;
use super::super::*;
use super::task_store_error;

pub(super) async fn load_authorized_task(
    coordinator: &crate::agent::task_coordinator::AgentTaskCoordinator,
    _turn: &crate::session::turn_context::TurnContext,
    assignment_id: AssignmentId,
    observation_limit: usize,
    tool_name: &'static str,
) -> Result<AgentTask, FunctionCallError> {
    coordinator
        .get_agent_task(assignment_id, Some(observation_limit))
        .await
        .map_err(|error| task_store_error(tool_name, error))
}

pub(super) async fn handle_get_agent_task(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolInvocation {
        session,
        step_context,
        payload,
        call_id,
        ..
    } = invocation;
    let turn = Arc::clone(&step_context.turn);
    let arguments = function_arguments(payload)?;
    let args: GetAgentTaskArgs = parse_arguments(&arguments)?;
    let assignment_id = parse_assignment_id(GET_AGENT_TASK_TOOL, &args.assignment_id)?;
    let observation_limit = args
        .observation_limit
        .unwrap_or(DEFAULT_OBSERVATION_LIMIT)
        .min(MAX_OBSERVATION_LIMIT);

    let coordinator = session.services.agent_control.task_coordinator();
    let caller_binding = coordinator.binding_for_turn(&turn);
    if let Some(attempt_id) = args.attempt_id {
        let attempt_id = AttemptId::parse(&attempt_id)
            .map_err(|error| task_store_error(GET_AGENT_TASK_TOOL, error))?;
        coordinator.get_agent_task_authorization(assignment_id).await
            .map_err(|error| task_store_error(GET_AGENT_TASK_TOOL, error))?;
        let store = coordinator.store().ok_or_else(|| FunctionCallError::RespondToModel(
            "get_agent_task: task store is unavailable".into()))?;
        let (attempt, receipt) = store.get_agent_attempt(assignment_id, attempt_id).await
            .map_err(|error| assignment_refusal(GET_AGENT_TASK_TOOL, "get_agent_task_lookup", error))?;
        return Ok(boxed_tool_output(AgentAttemptResult::new(attempt, receipt)));
    }
    let task = load_authorized_task(
        coordinator, &turn, assignment_id, observation_limit, GET_AGENT_TASK_TOOL,
    ).await?;
    let reads_own_task = caller_binding
        .as_ref()
        .is_some_and(|binding| binding.assignment_id == assignment_id);
    coordinator
        .emit_terminal_metrics_from_snapshot(&task, &turn.session_telemetry);
    let mut result = GetAgentTaskResult {
        task,
        bootstrap_recovery: None,
    };
    if reads_own_task
        && let Some(capsule) = result.task.assignment.task_capsule.as_ref()
    {
        // The current contract and attempt are already returned in structured
        // fields. Keep the original bootstrap available without resending its
        // contract as an escaped JSON string on every worker lookup.
        let canonical = codex_tools::CanonicalToolResult::json(json!({ "task_capsule": capsule }));
        let artifact = crate::tools::command_output_artifact::create_canonical_output_artifact(
            &turn.config.codex_home, &session.thread_id.to_string(), &canonical,
        ).await;
        if let Some(artifact_id) = complete_snapshot_id(&artifact, &canonical)
            && session
                .try_register_tool_artifact_origin(
                    artifact_id.clone(),
                    call_id,
                    canonical.exact_bytes,
                    canonical.sha256.clone(),
                )
                .await
                .is_ok()
        {
            result.bootstrap_recovery = Some(json!({
                "artifact_id": artifact_id,
                "canonical_sha256": canonical.sha256,
                "canonical_bytes": canonical.exact_bytes,
                "json_pointer": "/task_capsule",
                "tool": "read_tool_output",
                "arguments": { "artifact_id": artifact_id,
                    "selectors": [{"kind":"json_pointer", "pointer":"/task_capsule"}] },
            }));
            result.task.assignment.task_capsule = None;
        }
        // If exact recovery could not be retained, preserve the inline result.
    }
    Ok(boxed_tool_output(result))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetAgentTaskArgs {
    assignment_id: String,
    attempt_id: Option<String>,
    observation_limit: Option<usize>,
}

#[derive(Debug, Serialize)]
pub(super) struct GetAgentTaskResult {
    pub(super) task: AgentTask,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) bootstrap_recovery: Option<JsonValue>,
}

impl ToolOutput for GetAgentTaskResult {
    fn log_preview(&self) -> String {
        tool_output_json_text(self, GET_AGENT_TASK_TOOL)
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        bounded_task_projection_metadata(
            self,
            task_projection(self),
            task_projection_json_pointers(self),
        )
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<codex_tools::CanonicalToolResult> {
        canonical_task_json(self)
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        let view = display::task(tool_output_code_mode_result(self, GET_AGENT_TASK_TOOL));
        tool_output_response_item(call_id, payload, &view, Some(true), GET_AGENT_TASK_TOOL)
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        tool_output_code_mode_result(self, GET_AGENT_TASK_TOOL)
    }
}

impl_json_output!(AgentAttemptResult, GET_AGENT_TASK_TOOL);
