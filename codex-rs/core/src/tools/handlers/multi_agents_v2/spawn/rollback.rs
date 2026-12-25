//! Owns settling an admitted attempt whose worker did not launch.

use std::sync::Arc;

use codex_agent_task_store::AssignmentId;
use codex_otel::SessionTelemetry;
use codex_protocol::ThreadId;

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
