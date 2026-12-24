use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant as TokioInstant;
use tokio_util::task::AbortOnDropHandle;
use tracing::warn;
use crate::FunctionCallError;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolOperationHandle;
use serde::Deserialize;
use serde_json::Value;
use crate::tools::context::ToolInvocation;
use crate::tools::registry::AnyToolResult;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolRouter;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;

/// Freeze handler capabilities before admission. The same policy reserves
/// the commit guard and determines which cleanup the abort owner must join.
#[derive(Clone, Copy)]
pub(super) struct CancelledDispatchCleanupPolicy {
    pub(super) wait_for_runtime_cancellation: bool,
    pub(super) owns_unified_exec_processes: bool,
    pub(super) requires_commit_barrier: bool,
    pub(super) cleanup_deadline: Duration,
    pub(super) observational_call: bool,
    retains_cancelled_cell_output: bool,
}

impl CancelledDispatchCleanupPolicy {
    pub(super) fn for_call(router: &ToolRouter, call: &ToolCall) -> Self {
        let wait_for_runtime_cancellation = router.tool_waits_for_runtime_cancellation(call);
        let cleanup_deadline = router.tool_cancellation_cleanup_deadline(call);
        let owns_unified_exec_processes = router.tool_owns_unified_exec_processes(call);
        let requires_commit_barrier = router.tool_cancellation_requires_commit_barrier(call);
        // A runtime that guarantees this payload observational leaves nothing to
        // roll back when cancelled. Process owners and state commits keep their
        // own recovery facts.
        let observational_call = router.permits_shared_workspace_observation(call)
            && !owns_unified_exec_processes
            && !requires_commit_barrier;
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
            observational_call,
            retains_cancelled_cell_output,
        }
    }

    pub(super) fn requires_terminal_cleanup(&self) -> bool {
        self.owns_unified_exec_processes
            || self.requires_commit_barrier
            || self.retains_cancelled_cell_output
    }

    pub(super) fn reconcile_effects(
        &self,
        cancellation_recovery: &mut Option<serde_json::Value>,
        hook_entered: bool,
        cancelled_before_admission: bool,
    ) {
        // A hook can have effects even before admission. Without one, an
        // admitted observational call with no live handles can report its
        // read-only guarantee instead of generic cleanup uncertainty.
        if hook_entered {
            let recovery = cancellation_recovery.get_or_insert_with(|| serde_json::json!({}));
            recovery["effects_state"] = serde_json::json!(ToolEffectsState::Unknown);
            recovery["retry_safe"] = false.into();
            recovery["required_action"] = "A tool hook entered and its effects are not proven absent; inspect owned completion before considering a retry.".into();
        } else if !cancelled_before_admission
            && self.observational_call
            && let Some(recovery) = cancellation_recovery.as_mut()
            && recovery["live_operations"].as_array().is_none_or(Vec::is_empty)
        {
            recovery["effects_state"] = serde_json::json!(ToolEffectsState::None);
            recovery["retry_safe"] = true.into();
            recovery["effects"] = serde_json::json!({"safe_next_actions": [
                "Reissue this read if its result is still needed."]});
            recovery["required_action"] = "This read-only call was cancelled before it returned and changed nothing. Reissue it if its result is still needed.".into();
        }
    }
}

// Handler settlement and external-effect certainty are independent facts.
// Keep values/recovery references native even when cancellation owns the call.
#[derive(serde::Serialize)]
#[serde(tag = "disposition", rename_all = "snake_case")]
enum CancelledHandlerSettlement {
    SettledSuccess { call_id: String, result: serde_json::Value },
    SettledFailure { call_id: String, result: Option<serde_json::Value>, error: Option<String> },
    Unresolved { call_id: String },
}

#[derive(serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum CleanupDetail<'a> {
    HandlerRecovery { tool_failure: Box<codex_protocol::tool_failure::ToolFailure>, detail: String },
    HandlerResult { result_pointer: &'static str },
    CleanupJoinFailed { detail: String },
    CleanupDeadlineExceeded { deadline_ms: u128 },
    ProcessCleanupAccountingFailed { detail: String, call_id: &'a str },
    ProcessCleanupAccountingPending { confirmed_terminations: usize, call_id: &'a str },
    ProcessCleanupFailed {
        detail: String,
        processes_may_be_running: bool,
        potentially_surviving_process_ids: Option<Vec<String>>,
        call_id: &'a str,
    },
}

async fn observe_cancelled_process_before_deadline<T>(
    deadline: TokioInstant,
    observation: impl std::future::Future<Output = T>,
) -> Option<T> {
    if TokioInstant::now() >= deadline {
        return None;
    }
    let observed = tokio::time::timeout_at(deadline, observation).await.ok()?;
    // A ready observation can win the timeout poll after the deadline.
    (TokioInstant::now() < deadline).then_some(observed)
}

// Use only native command receipts. The cell's printed text is untrusted and
// its recovery directory can already have replaced a result with a reference.
fn command_operations(state: &Value, operations: &mut Vec<ToolOperationHandle>) {
    if let Some(failure) = state.get("tool_failure")
        && let Ok(failure) = ToolFailure::deserialize(failure)
    {
        operations.extend(failure.live_operations);
    }
    if !crate::tools::code_mode::command_owns_work(state)
        || state["session_capabilities"]["polling"] != true
    {
        return;
    }
    let Some(id) = state["session_id"].as_u64().and_then(|id| u32::try_from(id).ok()) else {
        return;
    };
    let Some(incarnation) = state["session_capabilities"]["incarnation"].as_str()
        .and_then(|id| uuid::Uuid::parse_str(id).ok()) else {
        return;
    };
    let handle = ToolOperationHandle::process_collection(id, incarnation);
    if state["continuation"] == serde_json::json!(handle) {
        operations.push(handle);
    }
}

// A later poll or packet settlement can retire a prior handle. A finished
// cache entry has no launch turn and no unread output; an exited but still
// collectible process keeps its entry. Never poll or consume output here.
async fn outstanding_operations(
    manager: &crate::unified_exec::UnifiedExecProcessManager,
    deadline: TokioInstant,
    operations: Vec<ToolOperationHandle>,
) -> Vec<ToolOperationHandle> {
    let mut seen = std::collections::HashSet::new();
    let mut outstanding = Vec::new();
    for operation in operations {
        if let Some((id, incarnation)) = operation.process_interaction_arguments()
            .and_then(crate::tools::operation_history::process_handle)
        {
            if !seen.insert((id, incarnation)) {
                continue;
            }
            let identity = observe_cancelled_process_before_deadline(
                deadline, manager.process_identity(id),
            ).await;
            if !matches!(identity, Some(Some((current, Some(_)))) if current == incarnation) {
                continue;
            }
        }
        outstanding.push(operation);
    }
    outstanding
}

pub(super) async fn supervise_cancelled_dispatch_cleanup(
    mut dispatch_handle: AbortOnDropHandle<Result<AnyToolResult, FunctionCallError>>,
    policy: CancelledDispatchCleanupPolicy,
    invocation: ToolInvocation,
    timing: Arc<ToolDispatchTiming>,
) -> Option<serde_json::Value> {
    let CancelledDispatchCleanupPolicy {
        wait_for_runtime_cancellation,
        owns_unified_exec_processes,
        requires_commit_barrier,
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
    let mut recovery = Vec::new();
    let mut live_operations = Vec::new();
    let mut output_reference = None;
    let mut settlement = CancelledHandlerSettlement::Unresolved { call_id: call_id.clone() };
    let mut effects = crate::tools::context::ToolEffectRecovery::unknown(None, None);
    let mut launch_refused_by_owner = false;
    let mut unpublished_process_seen = false;
    let recovery_for = |result: Option<&serde_json::Value>, error: Option<&str>| {
        step_context.tool_router().map_or_else(
            || crate::tools::context::ToolEffectRecovery::unknown(result, error),
            |router| router.cancellation_recovery(&tool_name, result, error),
        )
    };
    let cleanup_until = tokio::time::Instant::now() + cleanup_deadline;
    if wait_for_runtime_cancellation {
        match tokio::time::timeout_at(cleanup_until, &mut dispatch_handle).await {
            Ok(Ok(Err(error))) => {
                let failure = error.failure();
                output_reference = failure.details.as_ref().and_then(|details| details.get("output_reference")).cloned();
                live_operations.extend_from_slice(&failure.live_operations);
                settlement = CancelledHandlerSettlement::SettledFailure {
                    call_id: call_id.clone(), result: Some(serde_json::json!({"tool_failure":failure})), error: Some(error.to_string()),
                };
                effects = recovery_for(None, Some(&error.to_string()));
                // Only the process owner's typed settlement establishes that
                // nothing was launched; elapsed time does not.
                let file_search_cancelled_before_launch = step_context.tool_router().is_some_and(|router| {
                    router.semantic_tool_name(&tool_name) == codex_tools::ToolName::plain("file_search")
                }) && crate::tools::handlers::FileSearchHandler::cancelled_before_launch_for(&failure, &call_id);
                launch_refused_by_owner = (owns_unified_exec_processes || file_search_cancelled_before_launch)
                    && failure.execution_state
                        == codex_protocol::tool_failure::ToolExecutionState::NotStarted
                    && failure.effects == ToolEffectsState::None
                    && failure.live_operations.is_empty();
                if launch_refused_by_owner {
                    effects.uncertain_effects.clear();
                }
                recovery.push(CleanupDetail::HandlerRecovery {
                    tool_failure: Box::new(failure),
                    detail: error.to_string(),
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
                effects = recovery_for(Some(&value), None);
                settlement = if result.success_for_logging() {
                    CancelledHandlerSettlement::SettledSuccess { call_id: result.call_id, result: value }
                } else {
                    CancelledHandlerSettlement::SettledFailure { call_id: result.call_id, result: Some(value), error: None }
                };
                recovery.push(CleanupDetail::HandlerResult {
                    result_pointer: "/handler_settlement/result",
                });
            }
            Ok(Err(err)) if err.is_cancelled() => {}
            Ok(Err(err)) => {
                recovery.push(CleanupDetail::CleanupJoinFailed { detail: err.to_string() });
                warn!(target: "codex_core::tools::parallel",
                    tool_name = %tool_name,
                    call_id,
                    error = ?err,
                    "cancelled tool cleanup task failed"
                );
            }
            Err(_) => {
                recovery.push(CleanupDetail::CleanupDeadlineExceeded { deadline_ms: cleanup_deadline.as_millis() });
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
            recovery.push(CleanupDetail::CleanupJoinFailed { detail: err.to_string() });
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
                        Ok(Err(error)) => {
                            let detail = format!("unpublished process accounting owner failed: {error}");
                            effects.uncertain_effects.push(detail.clone());
                            recovery.push(CleanupDetail::ProcessCleanupAccountingFailed {
                                detail, call_id: &call_id,
                            });
                        }
                        Err(_) => recovery.push(CleanupDetail::ProcessCleanupAccountingPending {
                            confirmed_terminations: confirmed,
                            call_id: &call_id,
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
                effects.uncertain_effects.push(error.clone());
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
                recovery.push(CleanupDetail::ProcessCleanupFailed {
                    detail: error.clone(),
                    processes_may_be_running: true,
                    potentially_surviving_process_ids: surviving,
                    call_id: &call_id,
                });
                warn!(target: "codex_core::tools::parallel",
                    tool_name = %tool_name,
                    call_id,
                    %error,
                    "failed to terminate unpublished retained process for cancelled tool"
                );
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
    // Commit-barrier handlers finish their state commit before answering, so a
    // joined result or error states the committed effects. Processes and
    // external calls can still have unreported effects.
    let effects_reported = effects.uncertain_effects.is_empty()
        && requires_commit_barrier
        && !owns_unified_exec_processes
        && recovery.iter().all(|entry| {
            matches!(entry, CleanupDetail::HandlerResult { .. } | CleanupDetail::HandlerRecovery { .. })
        });
    // A process owner that settled before its launch boundary, with no
    // unpublished process to retire and no cleanup doubt, ran nothing. Like a
    // call refused before admission, it is not an effect to recover first.
    let not_launched = launch_refused_by_owner
        && !unpublished_process_seen
        && effects.uncertain_effects.is_empty()
        && live_operations.is_empty()
        && recovery.iter().all(|entry| matches!(entry, CleanupDetail::HandlerRecovery { .. }));
    if not_launched {
        effects.safe_next_actions =
            vec!["Nothing was launched; reissue the command if its result is still needed.".into()];
    }
    // The settlement below carries this exact value. Point to it, as `details`
    // does, instead of delivering a second copy of the whole result.
    let settled_result = match &settlement {
        CancelledHandlerSettlement::SettledSuccess { result, .. } => Some(result),
        CancelledHandlerSettlement::SettledFailure { result, .. } => result.as_ref(),
        CancelledHandlerSettlement::Unresolved { .. } => None,
    };
    if settled_result.is_some() && effects.observed_result.as_ref() == settled_result {
        effects.observed_result =
            Some(serde_json::json!({"result_pointer": "/handler_settlement/result"}));
    }
    let effects_state = if effects_reported {
        ToolEffectsState::Reported
    } else if not_launched {
        ToolEffectsState::None
    } else {
        ToolEffectsState::Unknown
    };
    Some(serde_json::json!({
        "kind": "cancellation_recovery",
        "output_reference": output_reference,
        "call_id": call_id,
        "effects_state": effects_state,
        "retry_safe": false,
        "effects": effects,
        "live_operations":live_operations,
        "handler_settlement": settlement,
        "required_action": match effects_state {
            ToolEffectsState::Reported =>
                "The handler finished; its details state the committed effects. Retry only work those details show was not committed.",
            ToolEffectsState::None =>
                "This command was cancelled before launch and did not run; preserve effects of earlier calls and reissue it only if still needed and authorized.",
            ToolEffectsState::Unknown => "Inspect committed effects and retained process state before retrying.",
        },
        "details": recovery,
    }))
}
