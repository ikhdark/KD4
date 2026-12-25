//! Owns the failure a caller sees when a worker is not started.

use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::StoreError;

use super::super::*;

const ABANDONMENT_UNCONFIRMED: &str = "Assignment abandonment could not be confirmed.";
const ABANDONMENT_COMMITTED: &str = "Assignment abandonment committed.";
const DELEGATION_UNAVAILABLE: &str =
    "Report that delegation was unavailable. Continue locally only if the user's requirements permit solo work; required delegation remains an unmet obligation. Do not claim subagents were used or automatically replay the spawn.";

/// A session or environment capability refusal raised before the first
/// spawn effect. Different arguments cannot make the spawn available.
pub(super) fn pre_effect_capability_refusal(message: impl Into<String>) -> FunctionCallError {
    FunctionCallError::structured(codex_protocol::tool_failure::ToolFailure::no_effects(
        codex_protocol::tool_failure::ToolFailureCode::PermissionDenied,
        message,
    ))
}

/// Inherited settings and preflight failures are not argument errors; a typed
/// refusal passes unchanged. Nothing has been admitted yet.
pub(super) fn pre_effect_settings_refusal(error: FunctionCallError) -> FunctionCallError {
    let FunctionCallError::RespondToModel(message) = error else {
        return error;
    };
    FunctionCallError::structured(codex_protocol::tool_failure::ToolFailure::no_effects(
        codex_protocol::tool_failure::ToolFailureCode::Failed,
        message,
    ))
}

#[derive(Clone, Copy)]
pub(super) enum CapsuleCleanup {
    AbandonmentUnconfirmed,
    BindingUnconfirmed,
    Removed,
    AlreadyAbsent,
}

pub(super) fn prelaunch_capsule_failure(
    error: StoreError,
    assignment_id: AssignmentId,
    attempt_id: codex_agent_task_store::AttemptId,
    cleanup: CapsuleCleanup,
) -> FunctionCallError {
    use codex_protocol::tool_failure::{ToolFailure, ToolFailureCode};

    let binding_cleanup = match cleanup {
        CapsuleCleanup::AbandonmentUnconfirmed | CapsuleCleanup::BindingUnconfirmed => "unconfirmed",
        CapsuleCleanup::Removed => "removed",
        CapsuleCleanup::AlreadyAbsent => "already_absent",
    };
    let (assignment_cleanup, cleanup_message) = match cleanup {
        CapsuleCleanup::AbandonmentUnconfirmed =>
            ("unconfirmed", ABANDONMENT_UNCONFIRMED),
        CapsuleCleanup::BindingUnconfirmed | CapsuleCleanup::Removed | CapsuleCleanup::AlreadyAbsent =>
            ("abandoned", ABANDONMENT_COMMITTED),
    };
    let detail = typed_task_store_error_message(error);
    let mut failure = ToolFailure::new(
        ToolFailureCode::Failed,
        format!(
            "{detail}\nNo worker launched. The spawn reservation was released. {cleanup_message} Binding cleanup: {binding_cleanup}."
        ),
    )
    .with_completed_execution();
    // Admission and residency housekeeping have already run. Do not claim
    // no effects or mark the durable assignment as not admitted.
    failure.details = Some(serde_json::json!({
        "stage": "task_capsule",
        "worker_launched": false,
        "reservation_cleanup": "released",
        "assignment_id": assignment_id,
        "attempt_id": attempt_id,
        "assignment_cleanup": assignment_cleanup,
        "binding_cleanup": binding_cleanup,
    }));
    FunctionCallError::structured(failure)
}

pub(super) fn typed_task_store_error(error: StoreError) -> FunctionCallError {
    FunctionCallError::RespondToModel(typed_task_store_error_message(error))
}

pub(super) fn spawn_error_text(error: impl std::fmt::Display) -> String {
    format!("agent_control/spawn: {error}")
}

fn typed_task_store_error_message(error: StoreError) -> String {
    if let Some(detail) = task_store_failure_detail("spawn_agent", &error) {
        // Name the next action once: a vague failure cost a generation per
        // retry and per re-planned batch of spawns in the audited sessions.
        format!(
            "agent_control/spawn: no new agent was returned: {detail}. {DELEGATION_UNAVAILABLE}"
        )
    } else {
        spawn_error_text(error)
    }
}

/// A batch reports each item's durable identity next to its launch failure.
pub(super) fn batched_launch_failure(
    error: FunctionCallError,
    assignment_id: AssignmentId,
    attempt_id: codex_agent_task_store::AttemptId,
    coverage_id: &str,
) -> FunctionCallError {
    let mut failure = error.failure();
    failure.details = Some(serde_json::json!({
        "stage": "launch",
        "assignment_id": assignment_id,
        "attempt_id": attempt_id,
        "coverage_id": coverage_id,
    }));
    FunctionCallError::structured(failure)
}
