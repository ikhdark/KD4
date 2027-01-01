//! Owns turning a reservation into one durable assignment with its capsule.

use std::sync::Arc;

use codex_agent_task_store::Assignment;
use codex_agent_task_store::AssignmentKind;
use codex_agent_task_store::Attempt;
use codex_agent_task_store::StoreError;
use codex_agent_task_store::TaskOverlapWarning;
use codex_git_utils::get_git_repo_root;
use codex_protocol::AgentPath;
use codex_protocol::protocol::SessionSource;
use codex_utils_absolute_path::AbsolutePathBuf;
use tokio_util::sync::CancellationToken;

use crate::FunctionCallError;
use crate::agent::control::ConsumedTypedSpawn;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::handlers::multi_agents_v2::task_store_errors::task_store_error_detail;

use super::admission_metrics::TypedSpawnReservationMetric;
use super::admission_metrics::emit_admission_overlap_metrics;
use super::admission_metrics::emit_admission_rejection_metric;
use super::arguments::SpawnAgentArgs;
use super::capsule::capsule_with_launch_pins;
use super::capsule::construct_and_attach_task_capsule;
use super::capsule::model_capsule_payload;
use super::launch::await_spawn_read_only;
use super::launch::spawn_cancelled;
use super::refusals::not_admitted;
use super::refusals::spawn_error_text;
use super::refusals::typed_task_store_error;
use super::refusals::unconfirmed_admission_error;
use super::reservation::SpawnReservation;
use super::reservation::reservation_refusal;
use super::rollback::AdmittedLaunchGuard;
use super::rollback::roll_back_capsule;

const DEPENDENCY_REFUSAL_NEXT_ACTION: &str = concat!(
    "No downstream assignment or child was admitted. ",
    "For prerequisites retrievable by this team, call agent_task/get with assignment_id and no attempt_id to read the current attempt, receipt and gates. ",
    "For an unavailable reference, resolve the prerequisite through an authorized same-team assignment without widening access. ",
    "Request fresh admission only after the prerequisites are accepted; existing permissions and admission checks still apply. ",
    "Store initialization or residency housekeeping may have occurred.",
);

/// Where a worker is admitted and under which identity.
pub(super) struct AdmissionTarget<'a> {
    pub(super) cwd: &'a AbsolutePathBuf,
    pub(super) spawn_source: &'a SessionSource,
    pub(super) agent_path: &'a AgentPath,
    pub(super) assignment_kind: AssignmentKind,
}

/// A caller that binds these in field order releases them as `admit_assignment`
/// does: launch guard, consumed slot, metric.
pub(super) struct AdmittedSpawn {
    pub(super) reservation_metric: TypedSpawnReservationMetric,
    pub(super) consumed: ConsumedTypedSpawn,
    pub(super) launch_guard: AdmittedLaunchGuard,
    pub(super) overlap_warnings: Vec<TaskOverlapWarning>,
    pub(super) assignment: Assignment,
    pub(super) attempt: Attempt,
    pub(super) launch_payload: String,
}

pub(super) async fn admit_assignment(
    session: &Arc<Session>,
    turn: &TurnContext,
    args: SpawnAgentArgs,
    target: AdmissionTarget<'_>,
    reservation: SpawnReservation,
    slot: crate::agent::control::AgentExecutionGuard,
    cancellation_token: &CancellationToken,
) -> Result<AdmittedSpawn, FunctionCallError> {
    // Declared before everything else: an early return then releases the launch
    // guard, the consumed slot, the metric and the reservation, in that order.
    let prepared_typed_spawn = reservation.prepared;
    let typed_reservation_metric = reservation.metric;
    let consumed_typed_spawn;
    let mut admitted_launch_guard;
    let assignment_kind = target.assignment_kind;
    let coordinator = session.services.agent_control.task_coordinator();
    let store = coordinator.store().ok_or_else(|| {
        FunctionCallError::RespondToModel(
            "agent_control/spawn: durable typed assignment store became unavailable".to_string(),
        )
    })?;
    let root_session_id = coordinator.root_session_id().ok_or_else(|| {
        FunctionCallError::RespondToModel(
            "agent_control/spawn: durable typed assignments require persistent local session state"
                .to_string(),
        )
    })?;
    session
        .services
        .agent_control
        .reconcile_live_typed_actor_heartbeats()
        .await
        .map_err(typed_task_store_error)?;
    // Resolve again at the durable stage rather than reusing the advisory
    // probe's root.
    let cwd = target.cwd.to_path_buf();
    let repo_root = await_spawn_read_only(session, cancellation_token, move || {
        get_git_repo_root(&cwd).unwrap_or(cwd)
    })
    .await?
    .map_err(|error| {
        FunctionCallError::RespondToModel(format!(
            "agent_control/spawn: repository root discovery failed: {error}"
        ))
    })?;
    let draft = args.assignment.into_draft(root_session_id, assignment_kind);
    if cancellation_token.is_cancelled() {
        return Err(spawn_cancelled());
    }
    consumed_typed_spawn = session
        .services
        .agent_control
        .consume_prepared_typed_spawn(
            prepared_typed_spawn,
            target.spawn_source,
            Some(session.thread_id),
            slot,
        )
        .map_err(reservation_refusal)?;
    let (admitted, launch_lease) = match coordinator
        .create_admitted_assignment(
            &repo_root,
            draft,
            target.agent_path.to_string(),
            args.task_name,
        )
        .await
    {
        Ok(task) => task,
        Err(error) => {
            emit_admission_rejection_metric(&turn.session_telemetry);
            let action = match &error {
                StoreError::DependencyBlocked { .. } => Some(DEPENDENCY_REFUSAL_NEXT_ACTION),
                StoreError::InvalidAssignment(_) | StoreError::InvalidScope(_) => None,
                // A storage error, including failed rollback, cannot certify nonadmission.
                _ => return Err(unconfirmed_admission_error(error, target.agent_path)),
            };
            return Err(not_admitted(
                spawn_error_text(task_store_error_detail("spawn_agent", error)),
                action,
            ));
        }
    };
    emit_admission_overlap_metrics(&turn.session_telemetry, &admitted.overlaps);
    let overlap_warnings = admitted.overlaps.warnings;
    let assignment = admitted.assignment;
    let attempt = admitted.attempt;
    admitted_launch_guard = AdmittedLaunchGuard {
        session: Arc::clone(session),
        telemetry: turn.session_telemetry.clone(),
        assignment_id: assignment.assignment_id,
        attempt_id: attempt.attempt_id,
        launch_lease: Some(launch_lease),
    };
    let canonical_capsule = match construct_and_attach_task_capsule(
        store.as_ref(),
        &repo_root,
        &assignment,
        &attempt,
    )
    .await
    {
        Ok(payload) => payload,
        Err(error) => {
            return Err(roll_back_capsule(
                error, coordinator, &assignment, &attempt, &turn.session_telemetry, &mut admitted_launch_guard,
            ).await);
        }
    };
    let launch_payload = capsule_with_launch_pins(&canonical_capsule, &admitted.dependency_admissions)
        .unwrap_or_else(|| model_capsule_payload(canonical_capsule));
    Ok(AdmittedSpawn {
        reservation_metric: typed_reservation_metric,
        consumed: consumed_typed_spawn,
        launch_guard: admitted_launch_guard,
        overlap_warnings,
        assignment,
        attempt,
        launch_payload,
    })
}
