//! Bound pre-admission waits and retain launch custody until the caller commits or rolls back.
//! Read-only probes can race cancellation; a reserved attempt stays fenced during cleanup.
use crate::FunctionCallError;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AssignmentKind;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::repository_workspace_id;
use codex_git_utils::get_git_repo_root;
use codex_otel::SessionTelemetry;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::protocol::AgentStatus;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

pub(super) struct AdmittedLaunchGuard {
    pub(super) session: Arc<crate::session::session::Session>,
    pub(super) telemetry: SessionTelemetry,
    pub(super) assignment_id: AssignmentId,
    pub(super) attempt_id: codex_agent_task_store::AttemptId,
    pub(super) launch_lease: Option<crate::agent::task_coordinator::TaskLaunchLease>,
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
                    tracing::warn!(target: super::SPAWN_TRACE_TARGET, %error, %assignment_id, "failed to settle cancelled agent launch");
                }
                if let Err(error) = coordinator.remove_agent_task_binding(assignment_id, attempt_id).await {
                    tracing::warn!(target: super::SPAWN_TRACE_TARGET, %error, %assignment_id, "failed to remove cancelled agent launch binding");
                }
                coordinator
                    .maybe_emit_terminal_metrics(assignment_id, &telemetry)
                    .await;
            }
        });
    }
}

pub(super) fn spawn_cancelled() -> FunctionCallError {
    FunctionCallError::RespondToModel("spawn_agent cancelled".to_string())
}

// Park only an already authorized request, before reserving a slot or
// creating an assignment. No deferred job survives its caller.
const LIVE_SPAWN_DEPENDENCY_WAIT: Duration = Duration::from_secs(3);

pub(super) async fn wait_for_live_spawn_dependency(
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

pub(super) enum SpawnLifecycle {
    Attempted,
    Reserved,
    ReservationRejected,
    Retained,
    ReservationReleased,
}

impl SpawnLifecycle {
    pub(super) fn record(self, telemetry: &SessionTelemetry, kind: AssignmentKind) {
        let outcome = match self {
            Self::Attempted => "attempted",
            Self::Reserved => "reserved",
            Self::ReservationRejected => "reservation_rejected",
            Self::Retained => "retained",
            Self::ReservationReleased => "reservation_released",
        };
        telemetry.counter(
            "codex.multi_agent.typed_spawn_lifecycle",
            1,
            &[("outcome", outcome), ("assignment_kind", kind.as_str())],
        );
    }
}

pub(super) struct TypedSpawnReservationMetric {
    session_telemetry: SessionTelemetry,
    assignment_kind: AssignmentKind,
    retained: bool,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ReservationOutcome {
    FutureDropped,
    Reserved,
    Rejected,
}

pub(super) struct SpawnReservationObservation<'a> {
    turn: &'a crate::TurnContext,
    call_id: &'a str,
    started: Option<Instant>,
    pub(super) outcome: ReservationOutcome,
}

impl<'a> SpawnReservationObservation<'a> {
    pub(super) fn new(turn: &'a crate::TurnContext, call_id: &'a str) -> Self {
        Self {
            turn,
            call_id,
            started: turn.turn_timing_state.runtime_async_observations_enabled().then(Instant::now),
            outcome: ReservationOutcome::FutureDropped,
        }
    }
}

impl Drop for SpawnReservationObservation<'_> {
    fn drop(&mut self) {
        let Some(started) = self.started else { return };
        self.turn.turn_timing_state.observe_runtime_queued(
            "agent_spawn_reservation",
            self.call_id,
            serde_json::json!({
                "elapsed_ns": u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                "outcome": self.outcome,
            }),
        );
    }
}

impl TypedSpawnReservationMetric {
    pub(super) fn new(session_telemetry: SessionTelemetry, assignment_kind: AssignmentKind) -> Self {
        Self {
            session_telemetry,
            assignment_kind,
            retained: false,
        }
    }

    pub(super) fn mark_retained(&mut self) {
        self.retained = true;
        SpawnLifecycle::Retained.record(&self.session_telemetry, self.assignment_kind);
    }
}

impl Drop for TypedSpawnReservationMetric {
    fn drop(&mut self) {
        if !self.retained {
            SpawnLifecycle::ReservationReleased.record(&self.session_telemetry, self.assignment_kind);
        }
    }
}

pub(super) fn emit_admission_overlap_metrics(
    session_telemetry: &SessionTelemetry,
    overlaps: &codex_agent_task_store::AdmissionOverlapSummary,
) {
    let count = overlaps.benign_read_overlap_count;
    if count > 0 {
        session_telemetry.counter(
            "codex.multi_agent.admission_overlap",
            i64::from(count),
            &[("kind", "benign_read_read"), ("outcome", "admitted")],
        );
    }
}

pub(super) fn emit_admission_rejection_metric(session_telemetry: &SessionTelemetry) {
    session_telemetry.counter(
        "codex.multi_agent.admission",
        1,
        &[("outcome", "rejected"), ("reason", "other")],
    );
}

// Race only read-only pre-admission work, never reservation consumption or
// durable admission. Abort queued work on drop; an already-running blocking
// probe has no commit authority and stays tracked until it actually returns.
pub(super) async fn await_spawn_read_only<T: Send + 'static>(
    session: &crate::session::session::Session,
    cancellation_token: &CancellationToken,
    probe: impl FnOnce() -> T + Send + 'static,
) -> Result<Result<T, tokio::task::JoinError>, FunctionCallError> {
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => Err(spawn_cancelled()),
        result = async {
            AbortOnDropHandle::new(session.terminal_tasks.spawn_blocking(probe)).await
        } => Ok(result),
    }
}

pub(super) async fn await_spawn_or_cancel<T, E: From<CodexErr>>(
    cancellation_token: &CancellationToken,
    spawn: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, E> {
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => Err(CodexErr::TurnAborted.into()),
        result = spawn => result,
    }
}
