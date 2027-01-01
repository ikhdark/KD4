//! Owns the failure a caller sees when a worker is not started.

use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::StoreError;
use codex_protocol::tool_failure::{ToolDispatchState, ToolFailure, ToolFailureCode};

use super::super::*;

const ABANDONMENT_UNCONFIRMED: &str = "Assignment abandonment could not be confirmed.";
const ABANDONMENT_COMMITTED: &str = "Assignment abandonment committed.";
const DELEGATION_UNAVAILABLE: &str = concat!(
    "Continue independent authorized work. ",
    "Use a permitted alternative only if it meets the original requirements and verification. ",
    "Report the unavailable spawn and keep any remaining required delegation open. ",
    "Do not claim this spawn produced a worker without evidence or automatically replay it.",
);
const CHECK_ADMITTED_ATTEMPT: &str = concat!(
    "Call agent_task/get with details.assignment_id and details.attempt_id to read the original attempt and any sealed receipt. ",
    "Check agent_team/list typed_tasks for a retained binding with those IDs; a missing row alone does not prove cleanup.",
);
const RECONCILE_CAPSULE_CLEANUP: &str = concat!(
    "Launch rollback owns cleanup. Do not request a replacement while abandonment or binding cleanup is unconfirmed. ",
    "Continue independent authorized work.",
);
const RECONCILE_LAUNCH: &str = concat!(
    "Do not replay this spawn. If the original worker still owns the work, continue through that worker. ",
    "Spawn again only after confirming the original launch no longer owns the work and an authorized replacement is still needed.",
);
const RECOVER_CAPSULE_LIMIT: &str = concat!(
    "If the capsule exceeded its context limit, shorten objective, acceptance_criteria text or stop_condition without changing their requirements. ",
    "If manifest capture exceeded a limit, use exact paths or narrower recursive scopes only for fresh, independently complete, authorized assignments. ",
    "The root retains the full original contract across all workstreams, including required work, criteria, stop condition, dependencies, write restrictions and evidence. ",
    "Keep any work, evidence or required delegation without a permitted path open and report the blocker.",
);

/// A session or environment capability refusal raised before the first
/// spawn effect. Different arguments cannot make the spawn available.
pub(super) fn pre_effect_capability_refusal(message: impl Into<String>) -> FunctionCallError {
    FunctionCallError::structured(ToolFailure::no_effects(
        ToolFailureCode::PermissionDenied,
        message,
    ))
}

/// Inherited settings and preflight failures are not argument errors; a typed
/// refusal passes unchanged. Nothing has been admitted yet.
pub(super) fn pre_effect_settings_refusal(error: FunctionCallError) -> FunctionCallError {
    let FunctionCallError::RespondToModel(message) = error else {
        return error;
    };
    FunctionCallError::structured(ToolFailure::no_effects(
        ToolFailureCode::Failed,
        message,
    ))
}

/// The name belongs to an existing agent. Nothing of this spawn has started.
pub(super) fn taken_task_name(error: codex_protocol::error::CodexErr) -> FunctionCallError {
    match collab_spawn_error(error) {
        FunctionCallError::RespondToModel(message) => argument_refusal(message, super::SPAWN_TASK_NAME),
        other => other,
    }
}

pub(super) fn coverage_not_retained(error: std::io::Error) -> FunctionCallError {
    FunctionCallError::RespondToModel(format!(
        "agent_control/spawn: parent coverage could not be retained; no worker was started: {error}"
    ))
}

const NO_ADMISSION: &str =
    "This request did not admit an assignment or start a worker. Do not duplicate existing work.";

/// Only for a confirmed refusal before admission, never a failed launch.
/// Residency or store housekeeping can still have effects.
pub(super) fn not_admitted(message: String, next_action: Option<&'static str>) -> FunctionCallError {
    let mut failure = ToolFailure::new(ToolFailureCode::Failed, message).with_completed_execution();
    failure.dispatch_state = Some(ToolDispatchState::NotAdmitted);
    failure.safe_next_actions.push(next_action.unwrap_or(NO_ADMISSION).to_string());
    FunctionCallError::structured(failure)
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
    let scope_or_capsule_error = matches!(&error, StoreError::InvalidScope(_) | StoreError::InvalidTaskCapsule(_));
    let detail = typed_task_store_error_message(error, None);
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
    match cleanup {
        CapsuleCleanup::AbandonmentUnconfirmed | CapsuleCleanup::BindingUnconfirmed => {
            failure.safe_next_actions.push(CHECK_ADMITTED_ATTEMPT.into());
            failure.safe_next_actions.push(RECONCILE_CAPSULE_CLEANUP.into());
        }
        CapsuleCleanup::Removed | CapsuleCleanup::AlreadyAbsent if scope_or_capsule_error => {
            failure.safe_next_actions.push(RECOVER_CAPSULE_LIMIT.into());
        }
        CapsuleCleanup::Removed | CapsuleCleanup::AlreadyAbsent => {}
    }
    FunctionCallError::structured(failure)
}

pub(super) fn typed_task_store_error(error: StoreError) -> FunctionCallError {
    FunctionCallError::RespondToModel(typed_task_store_error_message(error, None))
}

pub(super) fn unconfirmed_admission_error(
    error: StoreError,
    agent_path: &codex_protocol::AgentPath,
) -> FunctionCallError {
    FunctionCallError::RespondToModel(typed_task_store_error_message(error, Some(agent_path)))
}

pub(super) fn spawn_error_text(error: impl std::fmt::Display) -> String {
    format!("agent_control/spawn: {error}")
}

fn typed_task_store_error_message(
    error: StoreError,
    unconfirmed_path: Option<&codex_protocol::AgentPath>,
) -> String {
    if let Some(detail) = task_store_failure_detail("spawn_agent", &error) {
        // Name the next action once: a vague failure cost a generation per
        // retry and per re-planned batch of spawns in the audited sessions.
        let mut message = format!(
            "agent_control/spawn: no new agent was returned: {detail}. {DELEGATION_UNAVAILABLE}"
        );
        if let Some(path) = unconfirmed_path {
            message.push_str(&format!(
                " When the store is available, use agent_team/list with path_prefix={path}; check typed_tasks for the exact agent_path={path} and read any retained assignment with agent_task/get. Neither a path match nor a missing row alone proves this call's outcome."
            ));
        }
        message
    } else {
        spawn_error_text(error)
    }
}

/// Both single and batched failures keep the identity of an admitted launch.
pub(super) fn admitted_launch_failure(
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
    failure.safe_next_actions.push(CHECK_ADMITTED_ATTEMPT.into());
    failure.safe_next_actions.push(RECONCILE_LAUNCH.into());
    FunctionCallError::structured(failure)
}
