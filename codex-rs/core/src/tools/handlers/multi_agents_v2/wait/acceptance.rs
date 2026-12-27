//! Owns waiting for the acceptance criteria a caller selects.

use codex_agent_task_store::AcceptanceReadiness;
use codex_agent_task_store::AcceptanceTarget;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::LocalAgentTaskStore;
use codex_agent_task_store::StoreError;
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

const CRITERIA_SATISFIED: &str =
    "The selected criteria are satisfied at this observation; this is not whole-task acceptance.";
const CRITERIA_WAITING: &str = concat!(
    "The selected criteria are not yet satisfied. Review typed_deltas[0].acceptance_readiness.observations. ",
    "Reuse the same selection and pass that readiness cursor as acceptance_cursor only to wait for evidence still pending or restorable. This does not resume a terminal worker.",
);
const CRITERIA_TERMINAL: &str = concat!(
    "Acceptance is blocked: selected criteria are unmet on a terminal attempt. Read typed_deltas[0].acceptance_readiness.observations ",
    "for exact attempt IDs and criterion reasons. Inspect unmet targets with agent_task/get using both IDs, or report the blocker. ",
    "Do not wait for more work on a terminal attempt or silently select its successor.",
);
const UNRELATED_ACCEPTANCE_TARGET: &str = concat!(
    "Acceptance target unavailable: each selection must name an eligible caller, descendant or declared dependency attempt. ",
    "Check authorized task state before making a new selection; do not silently retarget this wait.",
);

const STALE_ACCEPTANCE_ATTEMPT: &str =
    "Check the original selection and authorized current task state with agent_task/get before making a new selection; do not silently retarget this wait.";

fn acceptance_observation_error(error: StoreError) -> FunctionCallError {
    if matches!(&error, StoreError::AttemptNotActive(_)) {
        return FunctionCallError::RespondToModel(format!(
            "acceptance status unavailable: {error}. {STALE_ACCEPTANCE_ATTEMPT}"
        ));
    }
    task_store_context_error("wait_agent", "acceptance status unavailable", error)
}

/// Resolve each selection from durable authority, never the process cache:
/// a correction may have replaced an attempt or removed its binding.
pub(super) async fn authorize_target(
    store: &LocalAgentTaskStore,
    root: &str,
    caller: &str,
    dependencies: &[AssignmentId],
    target: &AcceptanceTarget,
) -> Result<(), FunctionCallError> {
    match store.get_agent_task_binding(target.assignment_id).await {
        Ok(Some(binding)) if binding.attempt_id == target.attempt_id
            && binding.root_session_id == root
            && (is_self_or_descendant(&binding.agent_path, caller)
                || dependencies.contains(&binding.assignment_id)) => Ok(()),
        Ok(_) | Err(StoreError::AssignmentNotFound(_)) => {
            Err(FunctionCallError::RespondToModel(UNRELATED_ACCEPTANCE_TARGET.into()))
        }
        Err(error) => Err(acceptance_observation_error(error)),
    }
}
pub(super) async fn wait_for_acceptance(
    open: &mut OpenWait<'_>,
    targets: &[AcceptanceTarget],
    acceptance_cursor: Option<&str>,
    parsed_cursor: Option<WakeEventId>,
) -> Result<WaitAgentResult, EndedWait> {
    let coordinator = open.session.services.agent_control.task_coordinator();
    let root = coordinator.root_session_id().ok_or_else(||
        FunctionCallError::RespondToModel("acceptance wait requires durable coordination".into()))?;
    let store = coordinator.store().ok_or_else(||
        FunctionCallError::RespondToModel("acceptance store unavailable".into()))?;
    let caller = open.turn.session_source.get_agent_path().unwrap_or_else(AgentPath::root);
    let caller_binding = bound_attempt(open.session, open.turn);
    if open.turn.session_source.is_non_root_agent() && caller_binding.is_none() {
        return Err(FunctionCallError::RespondToModel("acceptance wait requires the worker's bound attempt".into()).into());
    }
    let dependencies = match caller_binding.as_ref() {
        Some(binding) => open.before_delivery(coordinator.get_agent_task_authorization(
            binding.assignment_id), parsed_cursor).await?
            .map_err(|error| task_store_context_error("wait_agent", "caller dependency lookup failed", error))?
            .assignment.dependencies,
        None => Vec::new(),
    };
    for target in targets {
        open.before_delivery(
            authorize_target(&store, &root, caller.as_str(), &dependencies, target),
            parsed_cursor,
        ).await??;
    }
    let mut subscription = open.before_delivery(store.subscribe_acceptance(
        root, caller_binding.map(|binding| (binding.assignment_id, binding.attempt_id)),
        targets.to_vec()), parsed_cursor).await?
        .map_err(|error| task_store_context_error("wait_agent", "acceptance subscription failed", error))?;
    let readiness = open.before_delivery(subscription.next(acceptance_cursor), parsed_cursor).await?
        .map_err(acceptance_observation_error)?;
    Ok(acceptance_result(readiness))
}

pub(super) fn acceptance_result(readiness: AcceptanceReadiness) -> WaitAgentResult {
    let message = if readiness.satisfied {
        CRITERIA_SATISFIED
    } else if readiness.has_fixed_terminal_gap() {
        CRITERIA_TERMINAL
    } else {
        CRITERIA_WAITING
    };
    WaitAgentResult {
        message: message.into(),
        typed_deltas: vec![WaitDelta::new(json!({"acceptance_readiness": readiness}), None)],
        ..Default::default()
    }
}
