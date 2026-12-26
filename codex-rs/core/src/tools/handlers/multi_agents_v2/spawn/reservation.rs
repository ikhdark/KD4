//! Owns reserving capacity and identity for a worker before it has an assignment.

use codex_agent_task_store::AssignmentKind;
use codex_protocol::error::CodexErr;
use codex_protocol::protocol::SessionSource;

use crate::FunctionCallError;
use crate::agent::control::PreparedTypedSpawn;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::handlers::multi_agents_v2::control_errors::collab_spawn_error;

use super::admission_metrics::ReservationOutcome;
use super::admission_metrics::SpawnLifecycle;
use super::admission_metrics::SpawnReservationObservation;
use super::admission_metrics::TypedSpawnReservationMetric;
use super::refusals::not_admitted;

const CAPACITY_REFUSAL_NEXT_ACTION: &str = concat!(
    "No assignment or child was admitted. Continue independent work. ",
    "Use agent_team/wait for already-outstanding child work if waiting is useful; request fresh admission only after a real capacity change. ",
    "Existing admission checks still apply.",
);

/// Both reserving and consuming the reservation precede durable admission.
/// A path conflict says nothing about the state of the existing worker.
pub(super) fn reservation_refusal(error: CodexErr) -> FunctionCallError {
    let action = match &error {
        CodexErr::AgentLimitReached { .. } => Some(CAPACITY_REFUSAL_NEXT_ACTION),
        _ => None,
    };
    match collab_spawn_error(error) {
        FunctionCallError::RespondToModel(message) => not_admitted(message, action),
        other => other,
    }
}

/// Reserved capacity, and the metric that reports its release unless a worker
/// keeps it.
pub(super) struct SpawnReservation {
    pub(super) prepared: PreparedTypedSpawn,
    pub(super) metric: TypedSpawnReservationMetric,
}

/// Reject known execution saturation, then reserve registry identity and V2
/// residency before durable assignment preparation. Acquire the execution
/// permit only when the prepared runtime is about to receive initial input.
pub(super) async fn reserve_spawn(
    session: &Session,
    turn: &TurnContext,
    call_id: &str,
    spawn_source: &SessionSource,
    assignment_kind: AssignmentKind,
) -> Result<SpawnReservation, FunctionCallError> {
    SpawnLifecycle::Attempted.record(&turn.session_telemetry, assignment_kind);
    let reservation = {
        let mut observation = SpawnReservationObservation::new(turn, call_id);
        let result = session
            .services
            .agent_control
            .prepare_typed_spawn(spawn_source.clone(), Some(session.thread_id))
            .await;
        observation.outcome = if result.is_ok() {
            ReservationOutcome::Reserved
        } else {
            ReservationOutcome::Rejected
        };
        result
    };
    let prepared_typed_spawn = match reservation {
        Ok(prepared) => {
            SpawnLifecycle::Reserved.record(&turn.session_telemetry, assignment_kind);
            prepared
        }
        Err(error) => {
            SpawnLifecycle::ReservationRejected.record(&turn.session_telemetry, assignment_kind);
            return Err(reservation_refusal(error));
        }
    };
    let typed_reservation_metric = TypedSpawnReservationMetric::new(
        turn.session_telemetry.clone(),
        assignment_kind,
    );
    Ok(SpawnReservation { prepared: prepared_typed_spawn, metric: typed_reservation_metric })
}
