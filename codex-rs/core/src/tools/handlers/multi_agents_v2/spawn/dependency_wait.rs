//! Owns the short wait for a live prerequisite before admission.

use std::time::Duration;

use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::repository_workspace_id;
use codex_git_utils::get_git_repo_root;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AgentStatus;
use codex_utils_absolute_path::AbsolutePathBuf;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::FunctionCallError;
use crate::tools::handlers::multi_agents_v2::spawn::launch::spawn_cancelled;

// Park only an already authorized request, before reserving a slot or
// creating an assignment. No deferred job survives its caller.
const LIVE_SPAWN_DEPENDENCY_WAIT: Duration = Duration::from_secs(3);

pub(in crate::tools::handlers::multi_agents_v2::spawn) async fn wait_for_live_spawn_dependency(
    session: &crate::session::session::Session,
    cwd: &AbsolutePathBuf,
    dependency: AssignmentId,
    cancellation: &CancellationToken,
) -> Result<(), FunctionCallError> {
    let control = &session.services.agent_control;
    let coordinator = control.task_coordinator();
    let (Some(store), Some(root), Some(binding)) = (
        coordinator.store(),
        coordinator.root_session_id(),
        coordinator.binding_for_assignment(dependency),
    ) else {
        return Ok(());
    };
    let Some(thread) = binding.thread_id.as_deref().and_then(|id| ThreadId::from_string(id).ok()) else {
        return Ok(());
    };
    let cwd = cwd.to_path_buf();
    let ready = async {
        let workspace = AbortOnDropHandle::new(session.terminal_tasks.spawn_blocking(move || {
            let repo = get_git_repo_root(&cwd).unwrap_or(cwd);
            repository_workspace_id(&repo)
        }))
        .await
        .ok()?
        .ok()?;
        // Subscribe from a cursor observed before reading the attempt. A receipt
        // committed between the read and subscription is therefore not missed.
        let mut cursor = store.current_wake_cursor(&root).await.ok()?;
        let task = coordinator.get_agent_task_authorization(dependency).await.ok()?;
        let still_active = |attempt: &codex_agent_task_store::Attempt| {
            attempt.state == AttemptState::Active && attempt.attempt_id == binding.attempt_id
        };
        if workspace != task.assignment.workspace_id || !still_active(&task.current_attempt) {
            return Some(());
        }
        let mut status = control.subscribe_status(thread).await.ok()?;
        let stopped = |status: &AgentStatus| matches!(
            status, AgentStatus::Interrupted | AgentStatus::Shutdown | AgentStatus::NotFound
        );
        if stopped(&status.borrow()) {
            return Some(());
        }
        loop {
            let wake = tokio::select! {
                read = store.wait_for_wake_events(root.clone(), cursor) => read.ok()?,
                _ = status.wait_for(stopped) => return Some(()),
            };
            let current = coordinator.get_agent_task_authorization(dependency).await.ok()?;
            if !still_active(&current.current_attempt) {
                return Some(());
            }
            if wake.latest_event_id == cursor {
                break;
            }
            cursor = wake.latest_event_id;
        }
        Some(())
    };
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(spawn_cancelled()),
        // Every outcome flows through the existing admission oracle. A watch,
        // timeout or terminal state alone is never permission to launch.
        _ = tokio::time::timeout(LIVE_SPAWN_DEPENDENCY_WAIT, ready) => Ok(()),
    }
}
