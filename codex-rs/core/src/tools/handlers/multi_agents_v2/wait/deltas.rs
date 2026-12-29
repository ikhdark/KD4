//! Owns the rows a wait returns for each assignment and unavailable descendant.

use codex_protocol::ThreadId;
use serde_json::json;

use crate::FunctionCallError;
use crate::agent::task_coordinator::AgentTaskCoordinator;
use crate::session::turn_context::TurnContext;

use super::super::task_store_errors::TaskHealth;
use super::authority::HydratedAssignments;
use super::progress::Progress;
use super::progress_metrics::record_progress;
use super::result::DeltaReceiver;
use super::result::DurableReceiptObservation;
use super::result::WaitDelta;
use super::result::durable_receipt_pointer;

pub(super) fn assignment_deltas(
    coordinator: &AgentTaskCoordinator,
    turn: &TurnContext,
    progress: &Progress,
    owner_assignments: &HydratedAssignments,
) -> Result<Vec<WaitDelta>, FunctionCallError> {
    let Progress { wake_read, hydrated_assignments, .. } = progress;
    let mut typed_deltas = Vec::with_capacity(wake_read.updated_agents.len());
    for event in &wake_read.updated_agents {
        let Some(task) = hydrated_assignments.tasks.get(&event.assignment_id) else {
            if hydrated_assignments.failures.contains_key(&event.assignment_id) {
                continue;
            }
            return Err(
                FunctionCallError::RespondToModel(format!(
                    "agent_team/wait lost hydrated assignment {}",
                    event.assignment_id
                ))
            );
        };
        record_progress(coordinator, turn, event, task);
        let mut delta = json!(event);
        if task.current_attempt.attempt_id != event.attempt_id {
            delta["historical"] = true.into();
            delta["receipt"] = durable_receipt_pointer(
                event.assignment_id,
                DurableReceiptObservation::Historical(event.attempt_id),
            );
        } else {
            if task.receipt.is_some() {
                coordinator.record_root_receipt_hydration_once(event.attempt_id, &turn.session_telemetry);
            }
            delta["gates"] = json!(task.gates);
            delta["receipt"] = durable_receipt_pointer(
                event.assignment_id,
                DurableReceiptObservation::Current {
                    attempt_id: event.attempt_id,
                    state: task.current_attempt.state,
                    available: task.receipt.is_some(),
                },
            );
            let status = &task.workspace_status;
            delta["last_progress_at"] = json!(status.last_progress_at);
            delta["lease_state"] = json!(status.lease_state);
            delta["stale_reason"] = json!(status.stale_reason);
            delta["next_required_action"] = json!(status.next_required_action);
            if let Some(recovery) = super::super::task::current_action_recovery(task) {
                delta["current_task_recovery"] = recovery;
            }
            delta["nudge_sent_at"] = json!(status.nudge_sent_at);
        }
        typed_deltas.push(WaitDelta::new(delta, Some(DeltaReceiver::Assignment(event.assignment_id))));
    }
    let mut failures = hydrated_assignments.failures.clone();
    failures.extend(owner_assignments.failures.clone());
    for (assignment_id, error) in failures {
        typed_deltas.push(WaitDelta::new(json!({
            "assignment_id": assignment_id, "health": TaskHealth::Unavailable,
            "obligation_resolved": false, "receipt": durable_receipt_pointer(assignment_id, DurableReceiptObservation::Unavailable),
            "error": error,
        }), Some(DeltaReceiver::Assignment(assignment_id))));
    }
    Ok(typed_deltas)
}

pub(super) fn unavailable_descendant_deltas(
    unresolved_descendants: &[(ThreadId, String)],
) -> impl Iterator<Item = WaitDelta> {
    unresolved_descendants.iter().map(|(thread_id, error)| {
        WaitDelta::new(json!({
            "thread_id": thread_id, "health": TaskHealth::Unavailable,
            "obligation_resolved": false, "error": error,
        }), Some(DeltaReceiver::Thread(*thread_id)))
    })
}
