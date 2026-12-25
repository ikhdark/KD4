//! Owns reserving capacity and identity for a worker before it has an assignment.

use codex_agent_task_store::AssignmentKind;
use codex_protocol::error::CodexErr;
use codex_protocol::protocol::SessionSource;
use codex_protocol::tool_failure::ToolDispatchState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;

use crate::FunctionCallError;
use crate::agent::control::PreparedTypedSpawn;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::handlers::multi_agents_v2::control_errors::collab_spawn_error;

use super::admission_metrics::ReservationOutcome;
use super::admission_metrics::SpawnLifecycle;
use super::admission_metrics::SpawnReservationObservation;
use super::admission_metrics::TypedSpawnReservationMetric;

const CAPACITY_REFUSAL_NEXT_ACTION: &str =
    "No assignment or child was admitted. Continue independent work or wait for a real capacity change before requesting fresh admission; existing checks still apply.";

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
            let capacity_refused = matches!(&error, CodexErr::AgentLimitReached { .. });
            let error = match collab_spawn_error(error) {
                FunctionCallError::RespondToModel(message) if capacity_refused => {
                    // Reservation can perform residency housekeeping, but it
                    // precedes assignment admission. Fresh admission after a
                    // capacity change cannot repeat a previously admitted child.
                    let mut failure = ToolFailure::new(ToolFailureCode::Failed, message)
                        .with_completed_execution();
                    failure.dispatch_state = Some(ToolDispatchState::NotAdmitted);
                    failure.safe_next_actions = vec![CAPACITY_REFUSAL_NEXT_ACTION.to_string()];
                    FunctionCallError::structured(failure)
                }
                other => other,
            };
            return Err(error);
        }
    };
    let typed_reservation_metric = TypedSpawnReservationMetric::new(
        turn.session_telemetry.clone(),
        assignment_kind,
    );
    Ok(SpawnReservation { prepared: prepared_typed_spawn, metric: typed_reservation_metric })
}
