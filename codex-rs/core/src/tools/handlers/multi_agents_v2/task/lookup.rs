//! Owns reading one typed task back to a caller.

mod freshness;

use std::sync::Arc;

use freshness::SourceFreshness;

use codex_agent_task_store::AgentTask;
use codex_agent_task_store::AttemptId;
use serde_json::json;

use crate::agent::attempt_result::AgentAttemptResult;
use crate::agent::attempt_result::omit_host_evidence;
use crate::agent::attempt_result::stored_attempt_locator;
use super::GET_AGENT_TASK_TOOL;
use super::assignment_refusal;
use super::named_assignment;
use super::projection::bounded_task_projection_metadata;
use super::projection::canonical_task_json;
use super::projection::task_projection;
use super::projection::task_projection_json_pointers;
use super::super::*;
use super::task_store_error;
use super::task_store_unavailable;

const ASSIGNMENT_REQUIRED: &str = concat!(
    "Name the worker in assignment_id. ",
    "Only a bound worker reading its own active task may omit both assignment_id and attempt_id.",
);
/// Recorded lookups mostly asked for 0 to 5. The newest ones say where the worker stands.
const SHOWN_OBSERVATIONS: usize = 3;
/// The field of `GetAgentTaskResult` that says what a copy leaves out.
const LEFT_OUT: &str = "left_out";
const CAPSULE_IN_CONTEXT: &str =
    "Your task capsule is still in your context and still applies as it is. Nothing was added to it.";
const STALE_SELF_LOOKUP: &str =
    "agent_task/get: this turn's bound attempt is no longer current and active.";

/// The answer to a worker that looks up what it already has. What it says stands where
/// `GetAgentTaskResult` has it.
#[derive(Serialize)]
struct OwnActiveTask {
    task: JsonValue,
    full_record: JsonValue,
}

impl_json_output!(OwnActiveTask, GET_AGENT_TASK_TOOL);

/// The capsule of this very attempt, whole. A first attempt and a correction have one each.
async fn capsule_in_context(
    session: &crate::session::session::Session,
    binding: &codex_agent_task_store::AgentTaskBinding,
) -> bool {
    use codex_context_fragments::user_context::TASK_CAPSULE;
    use codex_protocol::models::ContentItem;
    use codex_protocol::models::ResponseItem;
    let attempt = binding.attempt_id.to_string();
    session.clone_history().await.raw_items().iter().any(|item| {
        let ResponseItem::Message { role, content, .. } = item else { return false };
        role == "user" && content.iter().any(|part| matches!(part, ContentItem::InputText { text }
            if text.starts_with(TASK_CAPSULE.0) && text.trim_end().ends_with(TASK_CAPSULE.1) && text.contains(&attempt)))
    })
}

/// Only the root owes its user what an ended attempt left.
fn note_result_looked_up(
    session: &crate::session::session::Session,
    turn: &crate::session::turn_context::TurnContext,
    attempt: &codex_agent_task_store::Attempt,
) {
    if attempt.state.is_terminal() && !turn.session_source.is_non_root_agent() {
        session.note_result_looked_up(attempt.attempt_id);
    }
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
    } = &invocation;
    let turn = Arc::clone(&step_context.turn);
    let arguments = function_arguments(payload.clone())?;
    let args: GetAgentTaskArgs = parse_arguments(&arguments)?;
    let coordinator = session.services.agent_control.task_coordinator();
    let caller_binding = coordinator.binding_for_turn(&turn);
    let assignment_id = match &args.assignment_id {
        Some(id) => named_assignment(session, &turn, GET_AGENT_TASK_TOOL, id)?,
        None => caller_binding
            .as_ref()
            .filter(|binding| {
                args.attempt_id.is_none()
                    && turn.session_source.is_non_root_agent()
                    && binding.thread_id.as_deref() == Some(session.thread_id.to_string().as_str())
            })
            .map(|binding| binding.assignment_id)
            .ok_or_else(|| argument_refusal(ASSIGNMENT_REQUIRED, "get_agent_task_lookup"))?,
    };
    if let Some(attempt_id) = args.attempt_id {
        let attempt_id = AttemptId::parse(&attempt_id)
            .map_err(|error| task_store_error(GET_AGENT_TASK_TOOL, error))?;
        let (Some(store), Some(root)) = (coordinator.store(), coordinator.root_session_id()) else {
            return Err(task_store_unavailable(GET_AGENT_TASK_TOOL));
        };
        let (attempt, receipt) = store.get_agent_attempt_in_root(&root, assignment_id, attempt_id).await
            .map_err(|error| assignment_refusal(GET_AGENT_TASK_TOOL, "get_agent_task_lookup", error))?;
        note_result_looked_up(session, &turn, &attempt);
        let source_freshness = SourceFreshness::observe(&invocation, receipt.as_ref()).await;
        return Ok(boxed_tool_output(ExactAttempt {
            result: AgentAttemptResult::new(attempt, receipt),
            source_freshness,
        }));
    }
    let mut task = coordinator.get_agent_task(assignment_id, Some(SHOWN_OBSERVATIONS)).await
        .map_err(|error| task_store_error(GET_AGENT_TASK_TOOL, error))?;
    // Authorization precedes this snapshot. An intervening amendment must not
    // silently substitute another attempt for a bound self lookup.
    if let (None, Some(binding)) = (&args.assignment_id, &caller_binding)
        && (binding.attempt_id != task.current_attempt.attempt_id
            || task.current_attempt.state != codex_agent_task_store::AttemptState::Active)
    {
        return Err(FunctionCallError::RequiredOperationBlocked(format!(
            "{STALE_SELF_LOOKUP} Read the original attempt and any receipt with agent_task/get, assignment_id={assignment_id}, attempt_id={}.",
            binding.attempt_id,
        )));
    }
    if args.assignment_id.is_none()
        && let Some(binding) = &caller_binding
        && capsule_in_context(session, binding).await
    {
        return Ok(boxed_tool_output(OwnActiveTask {
            task: json!({
                "contract": CAPSULE_IN_CONTEXT,
                "assignment": {"assignment_id": binding.assignment_id},
                "current_attempt": {"attempt_id": binding.attempt_id, "state": task.current_attempt.state},
            }),
            full_record: stored_attempt_locator(binding.assignment_id, Some(binding.attempt_id)),
        }));
    }
    note_result_looked_up(session, &turn, &task.current_attempt);
    let reads_own_task = caller_binding
        .as_ref()
        .is_some_and(|binding| binding.assignment_id == assignment_id);
    coordinator
        .emit_terminal_metrics_from_snapshot(&task, &turn.session_telemetry);
    let reviewed = codex_agent_task_store::AttemptRef {
        assignment_id, attempt_id: task.current_attempt.attempt_id,
    };
    let independent_reviews = match coordinator.store() {
        Some(store) => store.review_tally(reviewed).await
            .map_err(|error| task_store_error(GET_AGENT_TASK_TOOL, error))?,
        None => None,
    };
    let source_freshness = SourceFreshness::observe(&invocation, task.receipt.as_ref()).await;
    let left_out = omit_host_evidence(&mut task.current_attempt, task.receipt.as_mut());
    let mut result = GetAgentTaskResult {
        left_out,
        independent_reviews,
        source_freshness,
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
                    call_id.clone(),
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

/// The current task carries live gates and assessments; a pinned lookup reads
/// only the exact attempt and its receipt. Neither route changes the task.
pub(in crate::tools::handlers::multi_agents_v2) fn task_recovery(
    assignment_id: codex_agent_task_store::AssignmentId,
    attempt_id: Option<AttemptId>,
) -> JsonValue {
    stored_attempt_locator(assignment_id, attempt_id)
}

pub(in crate::tools::handlers::multi_agents_v2) fn current_action_recovery(
    task: &AgentTask,
) -> Option<JsonValue> {
    task.workspace_status
        .next_required_action
        .as_ref()
        .map(|_| task_recovery(task.assignment.assignment_id, None))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetAgentTaskArgs {
    #[serde(default, deserialize_with = "schema::present_string")]
    assignment_id: Option<String>,
    attempt_id: Option<String>,
    /// Earlier versions asked how many to show.
    #[serde(rename = "observation_limit")]
    _observation_limit: Option<serde::de::IgnoredAny>,
}

#[derive(Debug, Serialize)]
pub(super) struct GetAgentTaskResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    left_out: Option<&'static str>,
    pub(super) task: AgentTask,
    /// What reviewers say about the current attempt. Evidence for the root, not acceptance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) independent_reviews: Option<codex_agent_task_store::ReviewTally>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) source_freshness: Option<SourceFreshness>,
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
        // The display order applies to a view of the task alone, so the notice joins it afterwards.
        let mut view = tool_output_code_mode_result(self, GET_AGENT_TASK_TOOL);
        let left_out = view.as_object_mut().and_then(|fields| fields.shift_remove(LEFT_OUT));
        let mut view = display::task(view);
        if let (Some(fields), Some(left_out)) = (view.as_object_mut(), left_out) {
            fields.shift_insert(0, LEFT_OUT.to_owned(), left_out);
        }
        tool_output_response_item(call_id, payload, &view, Some(true), GET_AGENT_TASK_TOOL)
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        tool_output_code_mode_result(self, GET_AGENT_TASK_TOOL)
    }
}

/// Keep the live observation beside the immutable seal, never inside it.
#[derive(Serialize)]
struct ExactAttempt {
    #[serde(flatten)]
    result: AgentAttemptResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_freshness: Option<SourceFreshness>,
}

impl ToolOutput for ExactAttempt {
    json_output_methods!(GET_AGENT_TASK_TOOL, Some(true));

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        tool_output_projection_metadata(self, true)
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<codex_tools::CanonicalToolResult> {
        canonical_task_json(self)
    }
}
