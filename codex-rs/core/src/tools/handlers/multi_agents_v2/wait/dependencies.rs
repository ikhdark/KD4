//! Owns waiting until the caller's declared prerequisites are accepted.

use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::DependencyReadiness;
use serde_json::json;

use crate::FunctionCallError;

use super::super::task_store_errors::task_store_context_error;
use super::consumer::WaitConsumer;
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
) -> Result<WaitAgentResult, EndedWait> {
    let store = open.session.services.agent_control.task_coordinator().store();
    let binding = bound_attempt(open.session, open.turn)
        .ok_or_else(|| FunctionCallError::RespondToModel("dependency readiness requires the caller's bound task attempt".into()))?;
    let store = store.as_ref().ok_or_else(|| FunctionCallError::RespondToModel("dependency readiness store unavailable".into()))?;
    let mut subscription = open.before_delivery(store.subscribe_dependency_readiness(
        binding.assignment_id, binding.attempt_id), None).await?
        .map_err(|error| task_store_context_error("wait_agent", "dependency subscription failed", error))?;
    let readiness = open.before_delivery(subscription.next(dependency_cursor), None).await?
        .map_err(|error| task_store_context_error("wait_agent", "dependency authority observation failed", error))?;
    Ok(dependency_result(readiness))
}

/// Whether the caller's active attempt was given prerequisites.
pub(super) async fn has_dependencies(
    consumer: &WaitConsumer<'_>,
    caller: Option<AgentTaskBinding>,
) -> bool {
    let Some(binding) = caller else {
        return false;
    };
    consumer.coordinator.get_agent_task_authorization(binding.assignment_id).await
        .is_ok_and(|task| {
            task.current_attempt.attempt_id == binding.attempt_id
                && task.current_attempt.state == AttemptState::Active
                && !task.assignment.dependencies.is_empty()
        })
}

/// The next change to a worker's own prerequisites, watched alongside its ordinary wait.
/// No baseline is a change. A stale or unavailable watch drops out of the race; it cannot
/// settle work, retarget it or fail progress.
pub(super) async fn next_dependency_change(
    consumer: &WaitConsumer<'_>,
    caller: Option<AgentTaskBinding>,
) -> Option<WaitAgentResult> {
    let store = consumer.store.as_deref()?;
    let binding = caller?;
    let task = consumer.coordinator.get_agent_task_authorization(binding.assignment_id).await.ok()?;
    if consumer.root_session_id.as_deref() != Some(binding.root_session_id.as_str())
        || task.current_attempt.attempt_id != binding.attempt_id
        || task.current_attempt.state != AttemptState::Active
        || task.assignment.dependencies.is_empty()
    {
        return None;
    }
    let mut subscription = store.subscribe_dependency_readiness(
        binding.assignment_id, binding.attempt_id,
    ).await.ok()?;
    let initial = subscription.observe().await.ok()?;
    subscription.next(Some(&initial.cursor)).await.ok().map(dependency_result)
}

fn dependency_result(readiness: DependencyReadiness) -> WaitAgentResult {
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
