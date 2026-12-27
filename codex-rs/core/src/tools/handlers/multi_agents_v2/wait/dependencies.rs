//! Owns waiting until the caller's declared prerequisites are accepted.

use codex_agent_task_store::DependencyReadiness;
use codex_agent_task_store::WakeEventId;
use serde_json::json;

use crate::FunctionCallError;

use super::super::task_store_errors::task_store_context_error;
use super::consumer::bound_attempt;
use super::open_wait::EndedWait;
use super::open_wait::OpenWait;
use super::result::WaitAgentResult;
use super::result::WaitDelta;

const PREREQUISITES_ACCEPTED: &str =
    "Declared prerequisites are authoritatively accepted at this observation; revalidate authority before consuming them.";
const PREREQUISITES_BLOCKED: &str =
    "Do not consume these prerequisites. Read typed_deltas[0].dependency_readiness.blockers for the exact assignment IDs and reasons.";

pub(super) async fn wait_for_dependencies(
    open: &mut OpenWait<'_>,
    dependency_cursor: Option<&str>,
    parsed_cursor: Option<WakeEventId>,
) -> Result<WaitAgentResult, EndedWait> {
    let store = open.session.services.agent_control.task_coordinator().store();
    let binding = bound_attempt(open.session, open.turn)
        .ok_or_else(|| FunctionCallError::RespondToModel("dependency readiness requires the caller's bound task attempt".into()))?;
    let store = store.as_ref().ok_or_else(|| FunctionCallError::RespondToModel("dependency readiness store unavailable".into()))?;
    let mut subscription = open.before_delivery(store.subscribe_dependency_readiness(
        binding.assignment_id, binding.attempt_id), parsed_cursor).await?
        .map_err(|error| task_store_context_error("wait_agent", "dependency subscription failed", error))?;
    let readiness = open.before_delivery(subscription.next(dependency_cursor), parsed_cursor).await?
        .map_err(|error| task_store_context_error("wait_agent", "dependency authority observation failed", error))?;
    Ok(dependency_result(readiness))
}

pub(super) fn dependency_result(readiness: DependencyReadiness) -> WaitAgentResult {
    WaitAgentResult {
        message: if readiness.ready {
            PREREQUISITES_ACCEPTED
        } else {
            PREREQUISITES_BLOCKED
        }.into(),
        typed_deltas: vec![WaitDelta::new(json!({"dependency_readiness": readiness}), None)],
        ..Default::default()
    }
}
