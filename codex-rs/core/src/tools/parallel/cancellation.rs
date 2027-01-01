//! The cleanup policy with its supervised deadline.

mod live_operations;

use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant as TokioInstant;
use tokio_util::task::AbortOnDropHandle;
use tracing::warn;
use crate::FunctionCallError;
use codex_command_analysis::command_mutation::CommandWorkspaceAccess;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolExecutionState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolOperationHandle;
use serde::Deserialize;
use serde_json::Value;
use crate::tools::context::CancellationRecovery;
use crate::tools::context::HandlerDisposition;
use crate::tools::context::ToolInvocation;
use crate::tools::registry::AnyToolResult;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolRouter;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;
use crate::unified_exec::process_manager::UNPUBLISHED_ACCOUNTING_FAILED;
use live_operations::command_operations;
use live_operations::observe_cancelled_process_before_deadline;
use live_operations::outstanding_operations;

const HOOK_EFFECTS_UNPROVEN: &str =
    "A hook of this call ran and may have changed something: check the current state before repeating the call.";
const READ_CANCELLED: &str =
    "This read-only call changed nothing. Repeat it if its result is still needed and is not in details.";
const CHECK_CANCELLED: &str =
    "This call only reads, builds, tests or checks. It did not finish, so it proves nothing: run it again if its result is still needed.";
pub(super) const NEVER_STARTED: &str =
    "This call never started. Calls before it keep their effects; repeat this one only if it is still needed.";
const SETTLED_WITHOUT_EFFECTS: &str =
    "The handler finished without effects. Use its failure details; preserve earlier calls.";
pub(crate) const REUSE_COMMITTED_RESULT: &str =
    "The result in details states what was committed. Use it; repeat only work it shows as not committed.";
const EFFECTS_UNKNOWN: &str =
    "It may have taken effect: check the current state and the retained results before anything else; do not replay the request.";

/// Freeze handler capabilities before admission. The same policy reserves
/// the commit guard and determines which cleanup the abort owner must join.
#[derive(Clone, Copy)]
pub(super) struct CancelledDispatchCleanupPolicy {
    pub(super) wait_for_runtime_cancellation: bool,
    pub(super) owns_unified_exec_processes: bool,
    pub(super) requires_commit_barrier: bool,
    pub(super) cleanup_deadline: Duration,
    retains_cancelled_cell_output: bool,
}

impl CancelledDispatchCleanupPolicy {
    pub(super) fn for_call(router: &ToolRouter, call: &ToolCall) -> Self {
        let wait_for_runtime_cancellation = router.tool_waits_for_runtime_cancellation(call);
        let cleanup_deadline = router.tool_cancellation_cleanup_deadline(call);
        let owns_unified_exec_processes = router.tool_owns_unified_exec_processes(call);
        let requires_commit_barrier = router.tool_cancellation_requires_commit_barrier(call);
        // Native command sinks must finalize before publishing cancellation,
        // just like resumable exec and cells. Reuse the registered identity and
        // existing bounded cleanup owner; do not start another waiter/process.
        let retains_cancelled_cell_output =
            crate::tools::code_mode::is_orchestration_tool_name(&call.tool_name)
                || (wait_for_runtime_cancellation
                    && matches!(router.semantic_tool_name(&call.tool_name).name.as_str(),
                        "exec_command" | "write_stdin" | "file_search"));
        Self {
            wait_for_runtime_cancellation,
            owns_unified_exec_processes,
            requires_commit_barrier,
            cleanup_deadline,
            retains_cancelled_cell_output,
        }
    }

    pub(super) fn requires_terminal_cleanup(&self) -> bool {
        self.owns_unified_exec_processes
            || self.requires_commit_barrier
            || self.retains_cancelled_cell_output
    }

}

/// Adds what the cleanup cannot know: whether a hook ran, and what the call could change at all.
pub(super) fn reconcile_effects(
    recovery: &mut CancellationRecovery,
    access: CommandWorkspaceAccess,
    hook_entered: bool,
) {
    // A hook can have effects even before admission.
    if hook_entered {
        recovery.effects = ToolEffectsState::Unknown;
        recovery.next_action = HOOK_EFFECTS_UNPROVEN;
        return;
    }
    if recovery.effects != ToolEffectsState::Unknown || !recovery.live_operations.is_empty() {
        return;
    }
    match access {
        CommandWorkspaceAccess::ReadOnly => {
            recovery.effects = ToolEffectsState::None;
            recovery.repeatable = true;
            recovery.next_action = READ_CANCELLED;
        }
        CommandWorkspaceAccess::Observes => {
            recovery.repeatable = true;
            recovery.next_action = CHECK_CANCELLED;
        }
        CommandWorkspaceAccess::Unproven => {}
    }
}

/// What the handler still answered after the cancellation. It does not settle its effects.
#[derive(serde::Serialize)]
struct HandlerSettlement {
    disposition: HandlerDisposition,
    result: Value,
}

/// What the cleanup of the cancelled call left open.
#[derive(serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum CleanupProblem {
    JoinFailed { detail: String },
    DeadlineExceeded { deadline_ms: u128 },
    ProcessAccountingFailed { detail: String },
    ProcessAccountingPending { confirmed_terminations: usize },
    ProcessTerminationFailed { detail: String, potentially_surviving_process_ids: Option<Vec<String>> },
}

pub(super) async fn supervise_cancelled_dispatch_cleanup(
    mut dispatch_handle: AbortOnDropHandle<Result<AnyToolResult, FunctionCallError>>,
    policy: CancelledDispatchCleanupPolicy,
    invocation: ToolInvocation,
    timing: Arc<ToolDispatchTiming>,
) -> CancellationRecovery {
    let CancelledDispatchCleanupPolicy {
        wait_for_runtime_cancellation,
        owns_unified_exec_processes,
        cleanup_deadline,
        ..
    } = policy;
    let ToolInvocation {
        session,
        call_id,
        tool_name,
        step_context,
        ..
    } = invocation;
    let mut problems = Vec::new();
    let mut live_operations = Vec::new();
    let mut output_reference = None;
    let mut settlement = None;
    let mut execution_state = ToolExecutionState::Unknown;
    let mut reported_effects = None;
    let mut effect_free_failure = false;
    let mut unpublished_process_seen = false;
    let cleanup_until = tokio::time::Instant::now() + cleanup_deadline;
    if wait_for_runtime_cancellation {
        match tokio::time::timeout_at(cleanup_until, &mut dispatch_handle).await {
            Ok(Ok(Err(error))) => {
                let failure = error.failure();
                output_reference = failure.details.as_ref().and_then(|details| details.get("output_reference")).cloned();
                live_operations.extend_from_slice(&failure.live_operations);
                execution_state = failure.execution_state;
                effect_free_failure = failure.effects == ToolEffectsState::None;
                settlement = Some(HandlerSettlement {
                    disposition: HandlerDisposition::SettledFailure,
                    result: serde_json::json!({"tool_failure": failure}),
                });
            }
            Ok(Ok(Ok(result))) => {
                let mut inline = result.result.projection_metadata()
                    .map(|metadata| metadata.essential_inline)
                    .unwrap_or_default();
                output_reference = inline.get_mut("output_reference").map(Value::take);
                let router = step_context.tool_router();
                if crate::tools::code_mode::is_orchestration_tool_name(&tool_name) {
                    // Native failure identities survive spill and earlier packet
                    // drains. They are candidates, not proof of current ownership.
                    if let Some(handles) = inline.get(crate::tools::code_mode::CodeModeService::NESTED_PROCESS_IDENTITIES)
                        && let Ok(handles) = Vec::<(u32, uuid::Uuid)>::deserialize(handles)
                    {
                        live_operations.extend(handles.into_iter().map(|(id, incarnation)| {
                            ToolOperationHandle::process_collection(id, incarnation)
                        }));
                    }
                    // An interrupted callback may have only a recovery row.
                    if let Some(states) = inline["nested_commands"].as_array() {
                        for state in states {
                            command_operations(state, &mut live_operations);
                        }
                    }
                    if let Some(calls) = inline.pointer("/cancelled_nested_calls/calls").and_then(Value::as_array) {
                        for call in calls {
                            if let Some(name) = call["tool_name"].as_str()
                                && router.and_then(|router| router.native_name(&codex_tools::ToolName::plain(name)))
                                    .is_some_and(codex_code_mode::is_command_name)
                                && let Some(state) = call.pointer("/outcome/result")
                            {
                                command_operations(state, &mut live_operations);
                            }
                        }
                    }
                    live_operations = outstanding_operations(
                        &session.services.unified_exec_manager, cleanup_until, live_operations,
                    ).await;
                    // A failed interaction may carry its only handle in a
                    // typed failure, without a command state in the display.
                    if let Some(recovery) = inline.get_mut("cell_failure_recovery")
                        && recovery.get("inspect").is_some()
                    {
                        crate::session::resume_inventory::include_session_inspections(
                            recovery,
                            live_operations.iter().filter_map(|operation| {
                                let arguments = operation.process_interaction_arguments()?;
                                Some(crate::tools::operation_history::process_handle(arguments)?.0)
                            }),
                        );
                    }
                }
                let value = result.cancellation_result(&mut inline);
                // The unpublished launch owner below controls retirement and survivors.
                if !owns_unified_exec_processes
                    && router.and_then(|router| router.native_name(&tool_name))
                        .is_some_and(codex_code_mode::is_command_name)
                {
                    command_operations(&value, &mut live_operations);
                    live_operations = outstanding_operations(
                        &session.services.unified_exec_manager, cleanup_until, live_operations,
                    ).await;
                }
                reported_effects = router.and_then(|router| router.reported_effects_action(&tool_name, &value));
                let disposition = if result.success_for_logging() {
                    execution_state = ToolExecutionState::Completed;
                    HandlerDisposition::SettledSuccess
                } else {
                    let failure = result.result.tool_failure();
                    effect_free_failure = router.and_then(|router| router.native_name(&tool_name)).is_some()
                        && failure.as_ref().is_some_and(|failure|
                            failure.execution_state == ToolExecutionState::Completed
                                && failure.effects == ToolEffectsState::None
                                && failure.live_operations.is_empty());
                    execution_state = failure.or_else(|| value.get("tool_failure")
                        .and_then(|failure| ToolFailure::deserialize(failure).ok()))
                        .map_or(ToolExecutionState::Completed, |failure| failure.execution_state);
                    HandlerDisposition::SettledFailure
                };
                settlement = Some(HandlerSettlement { disposition, result: value });
            }
            Ok(Err(err)) if err.is_cancelled() => {}
            Ok(Err(err)) => {
                problems.push(CleanupProblem::JoinFailed { detail: err.to_string() });
                warn!(target: "codex_core::tools::parallel",
                    tool_name = %tool_name,
                    call_id,
                    error = ?err,
                    "cancelled tool cleanup task failed"
                );
            }
            Err(_) => {
                problems.push(CleanupProblem::DeadlineExceeded { deadline_ms: cleanup_deadline.as_millis() });
                warn!(target: "codex_core::tools::parallel",
                    tool_name = %tool_name,
                    call_id,
                    deadline_ms = cleanup_deadline.as_millis(),
                    "tool runtime cleanup exceeded its supervised deadline; aborting dispatch task"
                );
                dispatch_handle.abort();
                if let Err(err) = dispatch_handle.await
                    && !err.is_cancelled()
                {
                    warn!(target: "codex_core::tools::parallel",
                        tool_name = %tool_name,
                        call_id,
                        error = ?err,
                        "aborted tool cleanup task failed to join"
                    );
                }
            }
        }
    } else {
        dispatch_handle.abort();
        if let Err(err) = dispatch_handle.await
            && !err.is_cancelled()
        {
            problems.push(CleanupProblem::JoinFailed { detail: err.to_string() });
            warn!(target: "codex_core::tools::parallel",
                tool_name = %tool_name,
                call_id,
                error = ?err,
                "aborted tool dispatch failed to join during cleanup"
            );
        }
    }

    if owns_unified_exec_processes {
        let manager = &session.services.unified_exec_manager;
        let timeout_error =
            "process termination exceeded the runtime cleanup deadline; processes may survive";
        let result = if TokioInstant::now() < cleanup_until {
            let cleanup =
                manager.begin_unpublished_process_retirement(std::slice::from_ref(&call_id));
            tokio::time::timeout_at(cleanup_until, cleanup)
                .await
                .unwrap_or_else(|_| Err(timeout_error.into()))
        } else {
            Err(timeout_error.into())
        };
        match result {
            Ok(retirement) => {
                if let Some((confirmed, accounting)) = retirement {
                    unpublished_process_seen = true;
                    if confirmed > 0 {
                        timing.mark_exec_process_exited();
                    }
                    // The owner already holds all confirmed entries. Timing
                    // out here cannot drop their retirement or accounting.
                    match tokio::time::timeout_at(cleanup_until, accounting).await {
                        Ok(Ok(_)) => {}
                        Ok(Err(error)) => problems.push(CleanupProblem::ProcessAccountingFailed {
                            detail: format!("{UNPUBLISHED_ACCOUNTING_FAILED}: {error}"),
                        }),
                        Err(_) => problems.push(CleanupProblem::ProcessAccountingPending {
                            confirmed_terminations: confirmed,
                        }),
                    }
                }
                timing.record_exec_cleanup_state(
                    /*background_process_expected*/ false,
                    /*running_process_after_cleanup*/ false,
                );
            }
            Err(error) => {
                timing.record_exec_cleanup_state(false, true);
                // Distinguish an unavailable snapshot from an observed empty one.
                let surviving =
                    observe_cancelled_process_before_deadline(cleanup_until, manager.list_processes())
                        .await
                        .map(|processes| {
                            processes
                                .into_iter()
                                .filter(|process| process.item_id == call_id)
                                .map(|process| process.process_id)
                                .collect::<Vec<_>>()
                        });
                if let Some(surviving) = &surviving {
                    for process_id in surviving {
                        let Ok(process_id) = process_id.parse::<u32>() else {
                            continue;
                        };
                        match observe_cancelled_process_before_deadline(
                            cleanup_until,
                            manager.process_identity(process_id),
                        )
                        .await
                        {
                            Some(Some((incarnation, Some(_)))) => {
                                live_operations.push(ToolOperationHandle::process_collection(process_id, incarnation));
                            }
                            Some(_) => {}
                            None => break,
                        }
                    }
                }
                warn!(target: "codex_core::tools::parallel",
                    tool_name = %tool_name,
                    call_id,
                    %error,
                    "failed to terminate unpublished retained process for cancelled tool"
                );
                problems.push(CleanupProblem::ProcessTerminationFailed {
                    detail: error,
                    potentially_surviving_process_ids: surviving,
                });
            }
        }
    }
    // Explicit error and cleanup-survivor grants can name the same owner.
    if owns_unified_exec_processes {
        let mut seen = std::collections::HashSet::new();
        live_operations.retain(|operation| operation.process_interaction_arguments()
            .and_then(crate::tools::operation_history::process_handle)
            .is_none_or(|identity| seen.insert(identity)));
    }
    // The ordinary handler marker is dropped with an aborted dispatch. Close
    // it only after the supervised process cleanup has reached a terminal
    // disposition so a confirmed ProcessExit remains ordered before HandlerReturn.
    timing.mark_handler_exit_if_entered();
    // The handler has joined and required cleanup has either settled or reached its observation cutoff.
    // A joined refusal can prove no publication even after handler entry.
    // This never settles hook effects, a launch, a live child or incomplete cleanup.
    let no_effects = effect_free_failure && !unpublished_process_seen
        && live_operations.is_empty() && problems.is_empty();
    let (effects, next_action) = match (reported_effects, execution_state) {
        (Some(action), _) if problems.is_empty() => (ToolEffectsState::Reported, action),
        (None, ToolExecutionState::NotStarted) if no_effects => (ToolEffectsState::None, NEVER_STARTED),
        (None, ToolExecutionState::Completed) if no_effects => (ToolEffectsState::None, SETTLED_WITHOUT_EFFECTS),
        _ => (ToolEffectsState::Unknown, EFFECTS_UNKNOWN),
    };
    let mut details = serde_json::Map::new();
    if let Some(reference) = output_reference.filter(|reference| !reference.is_null()) {
        details.insert("output_reference".into(), reference);
    }
    // A refusal before the start adds nothing to the state beside it.
    if let Some(settlement) = settlement.filter(|_| effects != ToolEffectsState::None
        || execution_state != ToolExecutionState::NotStarted) {
        details.insert("handler_settlement".into(), serde_json::json!(settlement));
    }
    if !problems.is_empty() {
        details.insert("cleanup_problems".into(), serde_json::json!(problems));
    }
    CancellationRecovery { execution_state, effects, repeatable: false, next_action, live_operations, details }
}
