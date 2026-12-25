//! Owns settling an admitted attempt whose worker did not launch.

use std::sync::Arc;

use codex_agent_task_store::Assignment;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::Attempt;
use codex_agent_task_store::StoreError;
use codex_agent_task_store::TaskActor;
use codex_otel::SessionTelemetry;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;

use crate::FunctionCallError;
use crate::agent::task_coordinator::AgentTaskCoordinator;
use crate::session::session::Session;
use crate::tools::handlers::multi_agents_v2::control_errors::collab_spawn_error;

use super::SPAWN_TRACE_TARGET;
use super::refusals::CapsuleCleanup;
use super::refusals::prelaunch_capsule_failure;

pub(in crate::tools::handlers::multi_agents_v2::spawn) struct AdmittedLaunchGuard {
    pub(in crate::tools::handlers::multi_agents_v2::spawn) session: Arc<crate::session::session::Session>,
    pub(in crate::tools::handlers::multi_agents_v2::spawn) telemetry: SessionTelemetry,
    pub(in crate::tools::handlers::multi_agents_v2::spawn) assignment_id: AssignmentId,
    pub(in crate::tools::handlers::multi_agents_v2::spawn) attempt_id: codex_agent_task_store::AttemptId,
    pub(in crate::tools::handlers::multi_agents_v2::spawn) launch_lease: Option<crate::agent::task_coordinator::TaskLaunchLease>,
}

impl Drop for AdmittedLaunchGuard {
    fn drop(&mut self) {
        let Some(launch_lease) = self.launch_lease.take() else {
            return;
        };
        let session = Arc::clone(&self.session);
        let assignment_id = self.assignment_id;
        let attempt_id = self.attempt_id;
        let telemetry = self.telemetry.clone();
        self.session.terminal_tasks.spawn(async move {
            // Keep the attempt fenced until rollback has settled or ownership is lost.
            let _launch_lease = launch_lease;
            let control = &session.services.agent_control;
            let coordinator = control.task_coordinator();
            if let Some(binding) = coordinator.binding_for_assignment(assignment_id)
                && binding.attempt_id == attempt_id
                && let Some(thread) = binding
                    .thread_id
                    .as_deref()
                    .and_then(|id| ThreadId::from_string(id).ok())
            {
                // The existing runtime construction guard owns shutdown. Do not
                // erase a binding while its original worker can still report.
                if control.wait_for_agent_termination(thread).await.is_err() {
                    return;
                }
            }
            if let Ok(actor) = coordinator.root_actor() {
                if let Err(error) = coordinator
                    .abandon_agent_task_checked(
                        actor,
                        assignment_id,
                        Some(attempt_id),
                        "spawn observer ended before launch committed; no work was replayed".into(),
                    )
                    .await
                {
                    tracing::warn!(target: crate::tools::handlers::multi_agents_v2::spawn::SPAWN_TRACE_TARGET, %error, %assignment_id, "failed to settle cancelled agent launch");
                }
                if let Err(error) = coordinator.remove_agent_task_binding(assignment_id, attempt_id).await {
                    tracing::warn!(target: crate::tools::handlers::multi_agents_v2::spawn::SPAWN_TRACE_TARGET, %error, %assignment_id, "failed to remove cancelled agent launch binding");
                }
                coordinator
                    .maybe_emit_terminal_metrics(assignment_id, &telemetry)
                    .await;
            }
        });
    }
}

/// Settles an attempt whose capsule could not be built. Nothing was launched.
pub(super) async fn roll_back_capsule(
    error: StoreError,
    coordinator: &AgentTaskCoordinator,
    assignment: &Assignment,
    attempt: &Attempt,
    telemetry: &SessionTelemetry,
    admitted_launch_guard: &mut AdmittedLaunchGuard,
) -> FunctionCallError {
    let assignment_abandoned = match coordinator
        .abandon_agent_task_checked(
            TaskActor::RootSession(assignment.root_session_id.clone()),
            assignment.assignment_id,
            Some(attempt.attempt_id),
            format!("TaskCapsule construction failed before launch: {error}"),
        )
        .await
    {
        Ok(_) => true,
        Err(rollback_error) => {
            tracing::warn!(
                target: SPAWN_TRACE_TARGET,
                assignment_id = %assignment.assignment_id,
                %rollback_error,
                "failed to abandon typed assignment after TaskCapsule failure"
            );
            false
        }
    };
    let cleanup = if assignment_abandoned {
        match coordinator
            .remove_agent_task_binding(assignment.assignment_id, attempt.attempt_id)
            .await
        {
            Ok(true) => CapsuleCleanup::Removed,
            Ok(false) => CapsuleCleanup::AlreadyAbsent,
            Err(cleanup_error) => {
                tracing::warn!(
                    target: SPAWN_TRACE_TARGET,
                    assignment_id = %assignment.assignment_id,
                    %cleanup_error,
                    "failed to remove binding after TaskCapsule failure"
                );
                CapsuleCleanup::BindingUnconfirmed
            }
        }
    } else {
        CapsuleCleanup::AbandonmentUnconfirmed
    };
    coordinator
        .maybe_emit_terminal_metrics(assignment.assignment_id, telemetry)
        .await;
    // Keep rollback armed only when settlement still needs recovery.
    if matches!(cleanup, CapsuleCleanup::Removed | CapsuleCleanup::AlreadyAbsent) {
        drop(admitted_launch_guard.launch_lease.take());
    }
    prelaunch_capsule_failure(
        error,
        assignment.assignment_id,
        attempt.attempt_id,
        cleanup,
    )
}

/// Settles an admitted attempt whose launch failed or was cancelled.
pub(super) async fn roll_back_launch(
    session: &Arc<Session>,
    error: CodexErr,
    telemetry: SessionTelemetry,
    admitted_launch_guard: AdmittedLaunchGuard,
) -> FunctionCallError {
    let assignment_id = admitted_launch_guard.assignment_id;
    let attempt_id = admitted_launch_guard.attempt_id;
    let control = session.services.agent_control.clone();
    let child_thread_id = control.task_coordinator().binding_for_assignment(assignment_id)
        .filter(|binding| binding.attempt_id == attempt_id)
        .and_then(|binding| binding.thread_id)
        .and_then(|id| ThreadId::from_string(&id).ok());
    let failure_reason = error.to_string();
    let cleanup = async move {
        // The tracked cleanup now owns the launch fence. A dropped caller must
        // not start a second rollback alongside it.
        let mut launch = admitted_launch_guard;
        if let Some(child_thread_id) = child_thread_id
            && let Err(error) = control.wait_for_agent_termination(child_thread_id).await
        {
            tracing::warn!(target: SPAWN_TRACE_TARGET, %child_thread_id, %error, "could not observe failed spawned child termination");
            return;
        }
        {
            let coordinator = control.task_coordinator();
            if coordinator.store().is_some() {
                if let Err(rollback_error) = coordinator
                    .abandon_agent_task_checked(
                        TaskActor::RootSession(control.session_id().to_string()),
                        assignment_id,
                        Some(attempt_id),
                        format!(
                            "spawn failed before the typed agent was returned: {failure_reason}"
                        ),
                    )
                    .await
                {
                    tracing::warn!(
                        target: SPAWN_TRACE_TARGET,
                        assignment_id = %assignment_id,
                        %rollback_error,
                        "failed to abandon typed assignment after spawn failure"
                    );
                }
                // The child may have sealed its own terminal receipt during shutdown.
                // Removal checks terminal state independently of explicit abandonment.
                if let Err(cleanup_error) =
                    coordinator.remove_agent_task_binding(assignment_id, attempt_id).await
                {
                    tracing::warn!(
                        target: SPAWN_TRACE_TARGET,
                        assignment_id = %assignment_id,
                        %cleanup_error,
                        "failed to remove typed task binding after spawn failure"
                    );
                } else {
                    // Terminal state and binding cleanup were confirmed. Keep the
                    // guard armed on errors for its normal recovery path.
                    drop(launch.launch_lease.take());
                }
                coordinator
                    .maybe_emit_terminal_metrics(assignment_id, &telemetry)
                    .await;
            }
        }
    };
    if child_thread_id.is_some() {
        // Dropping the spawn future queues rollback. Its child can still report
        // usage until shutdown completes, so keep binding and metrics alive.
        // Preserve the runtime's commit barrier. If its bounded cancellation
        // supervisor drops this waiter, the tracked cleanup still owns the work.
        if let Err(error) = session.terminal_tasks.spawn(cleanup).await {
            tracing::warn!(target: SPAWN_TRACE_TARGET, %error, "failed spawned child finalization task failed");
        }
    } else {
        cleanup.await;
    }
    collab_spawn_error(error)
}
