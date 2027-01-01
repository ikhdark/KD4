//! Owns the wait of a worker: it ends on a message, a change to its prerequisites, or when the root can no longer answer.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::DependencyReadiness;
use codex_agent_task_store::StoreResult;

use crate::FunctionCallError;
use crate::session::InputQueueActivity;

use super::open_wait::OpenWait;
use super::open_wait::wait_until_deadline;
use super::result::WaitAgentResult;
use super::result::wait_cancelled;

/// Two looks in a row leave a turn of the root that is about to start the time to do so.
const ROOT_CHECK_INTERVAL: Duration = Duration::from_secs(2);
const ROOT_ENDED: &str = concat!(
    "The root's turn has ended, so nobody can answer now. ",
    "Finish what you can without an answer, then submit your report with status needs_main and name in blockers what you need.",
);
const PREREQUISITES_ACCEPTED: &str =
    "Your prerequisites are accepted at this moment.";
const PREREQUISITES_BLOCKED: &str =
    "Do not use your prerequisites now: dependency_readiness.blockers names each one and why.";

/// The state of its prerequisites that a worker was last told, by its cursor.
#[derive(Default)]
struct ToldReadiness(Mutex<HashMap<AttemptId, String>>);

pub(super) async fn wait_for_root(open: &mut OpenWait<'_>) -> Result<WaitAgentResult, FunctionCallError> {
    let coordinator = open.session.services.agent_control.task_coordinator();
    // The attempt that this turn was started for, never one that replaced it meanwhile.
    let binding = coordinator.binding_for_turn(open.turn)
        .filter(|binding| binding.thread_id.as_deref() == Some(open.session.thread_id.to_string().as_str()));
    // A message that is already here ends the wait before the worker counts as waiting.
    if open.session.input_queue.pending_agent_activity(open.input.turn_state).await.is_none()
        && let Some(binding) = &binding
    {
        let parked = coordinator.park_worker(binding.clone(), open.session.thread_id);
        // Queued workers can use the slot meanwhile.
        let released = open.session.release_execution_slot(&open.turn.sub_id).await;
        let result = next_event(open, Some(binding)).await;
        // It has its answer. What it may wait for now is a slot, which the root cannot give.
        drop(parked);
        if released {
            tokio::select! {
                biased;
                _ = open.cancellation_token.cancelled() => return Err(wait_cancelled()),
                _ = open.session.reclaim_execution_slot(&open.turn.sub_id) => {}
            }
        }
        return result;
    }
    next_event(open, binding.as_ref()).await
}

async fn next_event(
    open: &mut OpenWait<'_>,
    binding: Option<&AgentTaskBinding>,
) -> Result<WaitAgentResult, FunctionCallError> {
    let session = open.session;
    tokio::select! {
        biased;
        _ = open.cancellation_token.cancelled() => Err(wait_cancelled()),
        activity = open.input.next() => Ok(match activity {
            InputQueueActivity::Mailbox => WaitAgentResult::mail(),
            InputQueueActivity::Steer => WaitAgentResult::steered(),
        }),
        Some(readiness) = prerequisite_change(session, binding) => Ok(WaitAgentResult {
            message: if readiness.ready { PREREQUISITES_ACCEPTED } else { PREREQUISITES_BLOCKED }.into(),
            dependency_readiness: Some(readiness),
            ..Default::default()
        }),
        _ = root_ended(session) => Ok(WaitAgentResult { message: ROOT_ENDED.into(), ..Default::default() }),
        _ = wait_until_deadline(open.deadline) => Ok(WaitAgentResult::timed_out()),
    }
}

async fn root_ended(session: &crate::session::session::Session) {
    let mut ended_before = false;
    loop {
        let ended = !session.services.agent_control.root_turn_runs().await;
        if ended && ended_before {
            return;
        }
        ended_before = ended;
        tokio::time::sleep(ROOT_CHECK_INTERVAL).await;
    }
}

/// The next state of the caller's prerequisites that it has not been told. Accepted ones are
/// what it was started with, so they are no news. A watch that cannot be read drops out: it must
/// not end the wait.
async fn prerequisite_change(
    session: &crate::session::session::Session,
    binding: Option<&AgentTaskBinding>,
) -> Option<DependencyReadiness> {
    let binding = binding?;
    match watch_prerequisites(session, binding).await {
        Ok(Some(readiness)) => Some(readiness),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(target: super::WAIT_TRACE_TARGET, %error, "the prerequisites of a waiting worker cannot be watched");
            None
        }
    }
}

async fn watch_prerequisites(
    session: &crate::session::session::Session,
    binding: &AgentTaskBinding,
) -> StoreResult<Option<DependencyReadiness>> {
    let coordinator = session.services.agent_control.task_coordinator();
    let Some(store) = coordinator.store() else { return Ok(None) };
    if coordinator.get_agent_task_authorization(binding.assignment_id).await?.assignment.dependencies.is_empty() {
        return Ok(None);
    }
    let told = session.services.session_extension_data.get_or_init(ToldReadiness::default);
    let mut subscription = store.subscribe_dependency_readiness(binding.assignment_id, binding.attempt_id).await?;
    let known = told.0.lock().unwrap_or_else(PoisonError::into_inner).get(&binding.attempt_id).cloned();
    let known = match known {
        Some(known) => Some(known),
        None => {
            let now = subscription.observe().await?;
            now.ready.then_some(now.cursor)
        }
    };
    let change = subscription.next(known.as_deref()).await?;
    told.0.lock().unwrap_or_else(PoisonError::into_inner).insert(binding.attempt_id, change.cursor.clone());
    Ok(Some(change))
}
