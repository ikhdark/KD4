//! Watch pending readiness alongside an ordinary wait, never instead of progress.

use codex_agent_task_store::AcceptanceTarget;
use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::LocalAgentTaskStore;
use futures::StreamExt;
use futures::stream::FuturesUnordered;

use super::acceptance::acceptance_result;
use super::acceptance::authorize_target;
use super::authority::HydratedAssignments;
use super::consumer::WaitConsumer;
use super::dependencies::dependency_result;
use super::result::WaitAgentResult;

/// No baseline is a change. A stale or unavailable optional watch drops
/// out of the race; it cannot settle work, retarget it or fail progress.
pub(super) async fn next_readiness(
    consumer: &WaitConsumer<'_>,
    owners: HydratedAssignments,
    worker: bool,
    caller: Option<AgentTaskBinding>,
) -> Option<WaitAgentResult> {
    let store = consumer.store.as_deref()?;
    let root = consumer.root_session_id.as_deref()?;
    if worker {
        let binding = caller?;
        let task = consumer.coordinator.get_agent_task_authorization(binding.assignment_id).await.ok()?;
        if binding.root_session_id != root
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
        return subscription.next(Some(&initial.cursor)).await.ok().map(dependency_result);
    }
    if caller.is_some() {
        return None;
    }

    // Task reads assess native policies under the effective contract.
    // Report-only claims require a sealed receipt, already a durable wake.
    let mut watches = FuturesUnordered::new();
    for (assignment_id, task) in owners.tasks {
        if task.current_attempt.state != AttemptState::Active {
            continue;
        }
        let criterion_ids = task.criterion_assessments.into_iter()
            .filter(|assessment| !assessment.satisfied)
            .map(|assessment| assessment.criterion_id)
            .collect::<Vec<_>>();
        if !criterion_ids.is_empty() {
            let target = AcceptanceTarget {
                assignment_id,
                attempt_id: task.current_attempt.attempt_id,
                criterion_ids,
            };
            watches.push(watch_criteria(store, root, &consumer.agent_path, target));
        }
    }
    while let Some(result) = watches.next().await {
        if result.is_some() {
            return result;
        }
    }
    None
}

async fn watch_criteria(
    store: &LocalAgentTaskStore,
    root: &str,
    caller: &str,
    target: AcceptanceTarget,
) -> Option<WaitAgentResult> {
    authorize_target(store, root, caller, &[], &target).await.ok()?;
    let mut subscription = store.subscribe_acceptance(root.to_owned(), None, vec![target]).await.ok()?;
    let initial = subscription.observe().await.ok()?;
    if initial.satisfied || initial.has_fixed_terminal_gap() {
        return None;
    }
    let changed = subscription.next(Some(&initial.cursor)).await.ok()?;
    // Terminal blockers belong to the ordinary completion and recovery paths.
    changed.satisfied.then(|| acceptance_result(changed))
}
