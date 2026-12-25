//! Owns the progress metrics a wait records for the events it reads.

use std::collections::HashSet;

use codex_agent_task_store::AgentTask;
use codex_agent_task_store::WakeEvent;
use codex_agent_task_store::WakeEventId;
use codex_agent_task_store::WakeRead;

use crate::agent::task_coordinator::AgentTaskCoordinator;
use crate::session::turn_context::TurnContext;

use super::authority::HydratedAssignments;

pub(super) fn record_progress(
    coordinator: &AgentTaskCoordinator,
    turn: &TurnContext,
    event: &WakeEvent,
    task: &AgentTask,
) {
    coordinator.record_first_meaningful_progress_once(
        event.attempt_id, event.reason, &task.assignment.created_at,
        &event.created_at, &turn.session_telemetry,
    );
}

/// Record progress in the original order. Only folded rows with a
/// matching receipt count as hydrated here; delivery owns the rest.
pub(super) fn record_folded(
    coordinator: &AgentTaskCoordinator,
    turn: &TurnContext,
    read: &WakeRead,
    hydrated: &HydratedAssignments,
    consumed: Option<&HashSet<WakeEventId>>,
) {
    for event in &read.updated_agents {
        if let Some(task) = hydrated.tasks.get(&event.assignment_id) {
            record_progress(coordinator, turn, event, task);
            if consumed.is_none_or(|ids| ids.contains(&event.event_id))
                && task.receipt.as_ref().is_some_and(|r| r.attempt_id == event.attempt_id)
            {
                coordinator.record_root_receipt_hydration_once(
                    event.attempt_id, &turn.session_telemetry,
                );
            }
        }
    }
}
