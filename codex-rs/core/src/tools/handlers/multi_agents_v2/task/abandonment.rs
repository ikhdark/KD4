//! Owns ending a task that will not be completed.

use std::sync::Arc;

use codex_agent_task_store::AgentReceipt;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_protocol::ThreadId;

use super::ABANDON_AGENT_TASK_TOOL;
use super::named_assignment;
use super::require_typed_store;
use super::super::*;
use super::task_store_error;

const ENDED_BY_ROOT: &str = "Delivered, not completed: the root abandoned it.";

pub(super) async fn handle_abandon_agent_task(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolInvocation {
        session,
        step_context,
        payload,
        ..
    } = invocation;
    let turn = Arc::clone(&step_context.turn);
    let arguments = function_arguments(payload)?;
    let args: AbandonAgentTaskArgs = parse_arguments(&arguments)?;
    let assignment_id = named_assignment(&session, &turn, ABANDON_AGENT_TASK_TOOL, &args.target)?;
    let expected_attempt_id = args.expected_attempt_id.as_deref().map(AttemptId::parse)
        .transpose().map_err(|error| task_store_error(ABANDON_AGENT_TASK_TOOL, error))?;
    let receipt = stop_and_abandon(&session, &turn, assignment_id, expected_attempt_id, args.reason).await?;
    session.settle_replaced_delegation(assignment_id, format!("{ENDED_BY_ROOT} {}", receipt.summary)).await;
    Ok(boxed_tool_output(AbandonAgentTaskResult { receipt }))
}

/// For work that left the plan. A worker that has already ended only has its row closed.
pub(crate) async fn end_withdrawn_worker(
    session: &Arc<crate::session::session::Session>,
    turn: &crate::session::turn_context::TurnContext,
    assignment_id: AssignmentId,
    reason: &str,
) {
    if let Err(error) = stop_and_abandon(session, turn, assignment_id, None, reason.to_string()).await {
        tracing::debug!(target: super::LOG_TARGET, %assignment_id, %error, "a withdrawn worker had nothing left to stop");
    }
    session.settle_replaced_delegation(assignment_id, format!("{ENDED_BY_ROOT} {reason}")).await;
}

/// Seals the attempt as abandoned, then interrupts its worker. The turn can end a little later.
pub(in crate::tools::handlers::multi_agents_v2) async fn stop_and_abandon(
    session: &Arc<crate::session::session::Session>,
    turn: &crate::session::turn_context::TurnContext,
    assignment_id: AssignmentId,
    expected_attempt_id: Option<AttemptId>,
    reason: String,
) -> Result<AgentReceipt, FunctionCallError> {
    let coordinator = session.services.agent_control.task_coordinator();
    require_typed_store(coordinator, ABANDON_AGENT_TASK_TOOL)?;
    let receipt = coordinator
        .abandon_agent_task_checked(
            coordinator
                .root_actor()
                .map_err(|error| task_store_error(ABANDON_AGENT_TASK_TOOL, error))?,
            assignment_id,
            expected_attempt_id,
            reason,
        )
        .await
        .map_err(|error| task_store_error(ABANDON_AGENT_TASK_TOOL, error))?;
    // Release only this attempt's occupancy now. A live usage owner will
    // retire the recorder after both worker exit and final accounting.
    coordinator.mark_attempt_abandoned(receipt.assignment_id, receipt.attempt_id);
    coordinator
        .maybe_emit_terminal_metrics(receipt.assignment_id, &turn.session_telemetry)
        .await;

    // Durable abandonment is authoritative. Every following step is best-effort so a missing or
    // already-dead runtime thread cannot turn a sealed result into a reported tool failure.
    let binding = match coordinator.binding_for_assignment(assignment_id) {
        Some(binding) => Some(binding),
        None => coordinator
            .get_agent_task_binding(assignment_id)
            .await
            .ok()
            .flatten(),
    };
    if let Some(binding) = binding.filter(|binding| binding.attempt_id == receipt.attempt_id) {
        let thread_id = binding
            .thread_id
            .as_deref()
            .and_then(|thread_id| ThreadId::from_string(thread_id).ok());
        let thread_id = match thread_id {
            Some(thread_id) => Some(thread_id),
            None => session
                .services
                .agent_control
                .resolve_agent_reference(
                    &turn.session_source,
                    &binding.agent_path,
                )
                .await
                .ok(),
        };
        if let Some(thread_id) = thread_id
            && coordinator
                .binding_for_assignment(receipt.assignment_id)
                .is_some_and(|current| {
                    current.attempt_id == receipt.attempt_id
                        && current.thread_id.as_deref().is_none_or(|bound| {
                            bound == thread_id.to_string()
                        })
                })
        {
            let _ = session
                .services
                .agent_control
                .interrupt_agent(thread_id)
                .await;
        }
    }
    Ok(receipt)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AbandonAgentTaskArgs {
    #[serde(alias = "assignment_id")]
    target: String,
    expected_attempt_id: Option<String>,
    reason: String,
}

#[derive(Debug, Serialize)]
struct AbandonAgentTaskResult {
    receipt: AgentReceipt,
}

impl_json_output!(AbandonAgentTaskResult, ABANDON_AGENT_TASK_TOOL);
