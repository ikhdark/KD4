//! Owns waiting for the acceptance criteria a caller selects.

use codex_agent_task_store::AcceptanceTarget;
use codex_agent_task_store::WakeEventId;
use codex_protocol::AgentPath;
use serde_json::json;

use crate::FunctionCallError;
use crate::agent::control::is_self_or_descendant;

use super::super::task_store_errors::task_store_context_error;
use super::consumer::bound_attempt;
use super::open_wait::EndedWait;
use super::open_wait::OpenWait;
use super::result::WaitAgentResult;
use super::result::WaitDelta;

const CRITERIA_OBSERVED: &str = "Selected criteria observed; the task itself may be unfinished.";
const UNRELATED_ACCEPTANCE_TARGET: &str =
    "acceptance targets must name current caller, descendant or declared dependency attempts";

pub(super) async fn wait_for_acceptance(
    open: &mut OpenWait<'_>,
    targets: &[AcceptanceTarget],
    acceptance_cursor: Option<&str>,
    parsed_cursor: Option<WakeEventId>,
) -> Result<WaitAgentResult, EndedWait> {
    let coordinator = open.session.services.agent_control.task_coordinator();
    let store = coordinator.store();
    let root = coordinator.root_session_id().ok_or_else(||
        FunctionCallError::RespondToModel("acceptance wait requires durable coordination".into()))?;
    let caller = open.turn.session_source.get_agent_path().unwrap_or_else(AgentPath::root);
    let bindings = coordinator.bindings_for_recovery();
    let caller_binding = bound_attempt(open.session, open.turn);
    if open.turn.session_source.is_non_root_agent() && caller_binding.is_none() {
        return Err(FunctionCallError::RespondToModel("acceptance wait requires the worker's bound attempt".into()).into());
    }
    let dependencies = match caller_binding.as_ref() {
        Some(binding) => open.before_delivery(coordinator.get_agent_task(
            binding.assignment_id, Some(0)), parsed_cursor).await?
            .map_err(|error| task_store_context_error("wait_agent", "caller dependency lookup failed", error))?
            .assignment.dependencies,
        None => Vec::new(),
    };
    for target in targets {
        if !bindings.iter().any(|binding| binding.assignment_id == target.assignment_id
            && binding.attempt_id == target.attempt_id && binding.root_session_id == root
            && (is_self_or_descendant(&binding.agent_path, caller.as_str())
                || dependencies.contains(&binding.assignment_id)))
        {
            return Err(FunctionCallError::RespondToModel(UNRELATED_ACCEPTANCE_TARGET.into()).into());
        }
    }
    let store = store.as_ref().ok_or_else(||
        FunctionCallError::RespondToModel("acceptance store unavailable".into()))?;
    let mut subscription = open.before_delivery(store.subscribe_acceptance(
        root, caller_binding.map(|binding| (binding.assignment_id, binding.attempt_id)),
        targets.to_vec()), parsed_cursor).await?
        .map_err(|error| task_store_context_error("wait_agent", "acceptance subscription failed", error))?;
    let readiness = open.before_delivery(subscription.next(acceptance_cursor), parsed_cursor).await?
        .map_err(|error| task_store_context_error("wait_agent", "acceptance observation failed", error))?;
    Ok(WaitAgentResult {
        message: CRITERIA_OBSERVED.into(),
        typed_deltas: vec![WaitDelta::new(json!({"acceptance_readiness": readiness}), None)],
        ..Default::default()
    })
}
