use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::time::Duration;
use std::time::Instant;



use futures::FutureExt;
use tokio::sync::OwnedRwLockReadGuard;
use tokio::sync::OwnedRwLockWriteGuard;
use tokio::sync::RwLock;
use tokio::task::JoinError;
use tokio::time::Instant as TokioInstant;
use tokio_util::either::Either;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;
use tracing::info;
use tracing::trace_span;
use tracing::warn;

use crate::FunctionCallError;
use crate::agent::task_capabilities::TypedToolClass;
use crate::scoped_workspace_gate::WORKSPACE_GATE_CALL;
use crate::scoped_workspace_gate::WorkspaceGateCall;
use crate::scoped_workspace_gate::WorkspaceGateHolder;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::CodeModeToolResult;
use crate::session::turn_execution::SamplingRequestSignalCollector;
use crate::tools::context::AbortedToolOutput;
use crate::tools::context::RequiredToolTerminal;
use crate::tools::context::RequiredToolTerminalCause;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolDispatchAbort;
use crate::tools::context::ToolDispatchSettlement;
use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::lifecycle::notify_tool_aborted;
use crate::tools::registry::AnyToolResult;
use crate::tools::registry::install_synthetic_terminal_projection;
use crate::tools::registry::record_synthetic_terminal_attempt;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolCallSource;
use crate::tools::router::ToolRouter;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;
use crate::tools::tool_dispatch_trace::scope_tool_dispatch_timing;
use crate::turn_timing::ToolCallTimingLineage;
use crate::turn_timing::TurnTimingState;
use codex_code_mode::CancellationCause;
use codex_protocol::error::CodexErr;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ToolLifecycleBoundary;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnTimingToolCallSource;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolExecutionState;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputOutcomeContext;
use codex_tools::ToolOutputSkipDisposition;

pub(crate) const TOOL_RUNTIME_CLEANUP_DEADLINE: Duration = Duration::from_secs(30);

tokio::task_local! {
    static WORKSPACE_BASELINE_READY: CancellationToken;
}

pub(crate) async fn wait_for_workspace_baseline() {
    if let Ok(ready) = WORKSPACE_BASELINE_READY.try_with(Clone::clone) {
        ready.cancelled().await;
    }
}


#[derive(Debug)]
pub(crate) struct ToolCallCompletion {
    pub(crate) response: ResponseInputItem,
    pub(crate) required_terminal: Option<RequiredToolTerminal>,
    pub(crate) failure_detail: Option<ResponseItem>,
    /// This dispatch owns a settled result that can be relayed after a stream interruption.
    pub(crate) settled_for_interruption: bool,
    pub(crate) pending_continuation_ack: Option<crate::tools::code_mode::PendingContinuationAcknowledgment>,
}

impl ToolCallCompletion {
    pub(crate) fn nonterminal(response: ResponseInputItem) -> Self {
        Self {
            response,
            required_terminal: None,
            failure_detail: None,
            settled_for_interruption: false,
            pending_continuation_ack: None,
        }
    }
}

/// Use registry-owned settlement for this exact invocation, never the model-facing
/// response or a synthetic cancellation. A successful carrier is only the cell
/// observer's outcome; it does not attest to every nested execution or effect.
fn settles_interrupted_tool_call(
    call: &ToolCall,
    settlement: Option<&ToolDispatchSettlement>,
    outcome: ToolOutputOutcome,
    nested_effects_settled: bool,
) -> bool {
    if outcome == ToolOutputOutcome::Yielded || !nested_effects_settled {
        return false;
    }
    let Some(settlement) = settlement.filter(|settlement| {
        settlement.operation_history(&call.call_id).is_some()
    }) else {
        return false;
    };
    match settlement.failure() {
        Some(failure) => {
            failure.live_operations.is_empty()
                && matches!(
                    (failure.execution_state, failure.effects),
                    (ToolExecutionState::NotStarted, ToolEffectsState::None)
                        | (ToolExecutionState::Completed, ToolEffectsState::None | ToolEffectsState::Reported)
                )
        }
        None => outcome == ToolOutputOutcome::Success,
    }
}

fn required_tool_terminal(
    call: &ToolCall,
    outcome_context: ToolOutputOutcomeContext,
    signal: Option<&serde_json::Value>,
) -> Option<RequiredToolTerminal> {
    let cause = required_tool_terminal_cause(outcome_context, signal)?;
    let label = match cause {
        RequiredToolTerminalCause::Blocked => "blocked",
        RequiredToolTerminalCause::Failure => "failed",
    };
    let message = format!("required tool `{}` {label}", call.tool_name);
    // A cell stopped by a nested tool names that tool and its reason. The cell's
    // own name would tell the recipient nothing about what actually blocked it.
    let message = match signal
        .and_then(|signal| signal.get("nested_terminal_reason"))
        .and_then(serde_json::Value::as_str)
    {
        Some(reason) => format!("{message}: {reason}"),
        None => message,
    };
    Some(RequiredToolTerminal {
        call_id: call.call_id.clone(),
        cause,
        message,
    })
}

pub(crate) fn required_tool_terminal_cause(
    outcome_context: ToolOutputOutcomeContext,
    signal: Option<&serde_json::Value>,
) -> Option<RequiredToolTerminalCause> {
    if outcome_context.outcome == ToolOutputOutcome::Yielded {
        return None;
    }
    let signalled = signal
        .and_then(|value| value.get("outcome"))
        .and_then(serde_json::Value::as_str);
    match signalled {
        Some("blocked") => Some(RequiredToolTerminalCause::Blocked),
        _ => match outcome_context.outcome {
            ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut => None,
            ToolOutputOutcome::Skipped
                if outcome_context.skip_disposition
                    == Some(ToolOutputSkipDisposition::BlockingRequiredOperation) =>
            {
                Some(RequiredToolTerminalCause::Blocked)
            }
            ToolOutputOutcome::Success
            | ToolOutputOutcome::Yielded
            | ToolOutputOutcome::Skipped => None,
        },
    }
}

pub(crate) fn required_tool_error_terminal_cause(
    error: &FunctionCallError,
) -> Option<RequiredToolTerminalCause> {
    match error {
        // Refusal applies to this operation. Required-operation outcomes and
        // turn cancellation have their own explicit terminal paths.
        FunctionCallError::Structured(failure)
            if failure.code == codex_protocol::tool_failure::ToolFailureCode::RequiredOperationBlocked =>
        {
            Some(RequiredToolTerminalCause::Blocked)
        }
        FunctionCallError::Structured(_) | FunctionCallError::DeniedToModel(_)
        | FunctionCallError::RespondToModel(_) => None,
        FunctionCallError::RequiredOperationBlocked(_) => Some(RequiredToolTerminalCause::Blocked),
        FunctionCallError::Fatal(_) => Some(RequiredToolTerminalCause::Failure),
    }
}

fn reused_failure_diagnosis(
    tool_name: &codex_tools::ToolName,
    failure_fingerprint: &str,
) -> String {
    serde_json::json!({
        "kind": "reused_failure_diagnosis",
        "tool_name": tool_name.to_string(),
        "failure_fingerprint": failure_fingerprint,
        "executed": false,
        "outcome": "skipped",
        "retry_condition": "changed_action_or_relevant_state",
        "required_action": "change_route_or_state",
        "reason": "Execution was suppressed because this action previously produced the same failure fingerprint against the observed unchanged state. This is reused failure evidence, not a new execution or a determination that the underlying failure is permanent.",
        "next_action": "Do not repeat this call with unchanged arguments; change the action or relevant state before the next call.",
    })
    .to_string()
}

fn reused_failure_completion(call: &ToolCall, failure_fingerprint: &str) -> ToolCallCompletion {
    let output = FunctionCallOutputPayload::from_text(reused_failure_diagnosis(
        &call.tool_name,
        failure_fingerprint,
    ));
    ToolCallCompletion::nonterminal(ResponseInputItem::FunctionCallOutput {
        call_id: call.call_id.clone(),
        output,
    })
}

struct ToolCallTimingGuard {
    timing: Arc<ToolDispatchTiming>,
    turn_timing_state: Option<Arc<TurnTimingState>>,
    conversation_id: String,
    turn_id: String,
    call_id: String,
    tool_name: codex_tools::ToolName,
    tool_source: &'static str,
    parent_cell_id: String,
    parent_model_call_id: Option<String>,
    runtime_tool_call_id: String,
    emit_log: bool,
}

struct ModelToolGateTimingGuard {
    turn_timing_state: Option<Arc<TurnTimingState>>,
}

enum LifecycleCounter {
    ParallelGateWaiter,
    ActiveTool,
}

struct LifecycleCounterGuard {
    turn_timing_state: Arc<TurnTimingState>,
    counter: LifecycleCounter,
}

impl LifecycleCounterGuard {
    fn increment(turn_timing_state: &Arc<TurnTimingState>, counter: LifecycleCounter) -> Self {
        match counter {
            LifecycleCounter::ParallelGateWaiter => {
                turn_timing_state.adjust_parallel_gate_waiters(1);
            }
            LifecycleCounter::ActiveTool => turn_timing_state.adjust_active_tools(1),
        }
        Self {
            turn_timing_state: Arc::clone(turn_timing_state),
            counter,
        }
    }
}

impl Drop for LifecycleCounterGuard {
    fn drop(&mut self) {
        match self.counter {
            LifecycleCounter::ParallelGateWaiter => {
                self.turn_timing_state.adjust_parallel_gate_waiters(-1);
            }
            LifecycleCounter::ActiveTool => self.turn_timing_state.adjust_active_tools(-1),
        }
    }
}

impl ModelToolGateTimingGuard {
    fn admitted(turn_timing_state: &Arc<TurnTimingState>, model_issued: bool) -> Self {
        let turn_timing_state = model_issued.then(|| {
            turn_timing_state.record_model_tool_gate_admitted();
            Arc::clone(turn_timing_state)
        });
        Self { turn_timing_state }
    }
}

impl Drop for ModelToolGateTimingGuard {
    fn drop(&mut self) {
        if let Some(turn_timing_state) = self.turn_timing_state.as_ref() {
            turn_timing_state.record_model_tool_gate_released();
        }
    }
}

pub(super) fn is_ordinary_turn_interruption(cause: Option<CancellationCause>) -> bool {
    matches!(
        cause,
        Some(CancellationCause::TurnAborted {
            reason: TurnAbortReason::Interrupted,
        })
    )
}

fn tool_dispatch_outcome_label(result: &Result<AnyToolResult, FunctionCallError>) -> &'static str {
    match result {
        Ok(result) => match result.outcome_for_logging() {
            codex_tools::ToolOutputOutcome::Success => "success",
            codex_tools::ToolOutputOutcome::Failure => "failure",
            codex_tools::ToolOutputOutcome::TimedOut => "timed_out",
            codex_tools::ToolOutputOutcome::Yielded => "yielded",
            codex_tools::ToolOutputOutcome::Skipped => "skipped",
        },
        Err(
            FunctionCallError::DeniedToModel(_) | FunctionCallError::RequiredOperationBlocked(_),
        ) => "blocked",
        Err(FunctionCallError::Structured(failure)) => match failure.code {
            codex_protocol::tool_failure::ToolFailureCode::PermissionDenied
            | codex_protocol::tool_failure::ToolFailureCode::RequiredOperationBlocked => "blocked",
            codex_protocol::tool_failure::ToolFailureCode::Cancelled => "cancelled",
            _ => "failure",
        },
        Err(FunctionCallError::RespondToModel(_)) => "failure",
        Err(FunctionCallError::Fatal(_)) => "fatal",
    }
}

/// Refusal text for a tool call the model emitted during a tool-free terminal
/// generation. The sampling loop recognizes it to retry with the provider
/// enforcing the ban.
pub(crate) const TERMINAL_ONLY_TOOL_CALL_REFUSAL: &str =
    "tool execution is prohibited during a terminal-only generation";

#[derive(Clone)]
pub(crate) struct ToolCallRuntime {
    session: Arc<Session>,
    // Tool calls may run later, so retain the step whose tool list advertised them.
    step_context: Arc<StepContext>,
    tracker: SharedTurnDiffTracker,
    parallel_execution: Arc<RwLock<()>>,
    global_gate_holders: WorkspaceGlobalHolders,
    workspace_execution: Arc<
        Mutex<
            std::collections::HashMap<
                std::path::PathBuf,
                Weak<crate::scoped_workspace_gate::ScopedWorkspaceGate>,
            >,
        >,
    >,
    canonical_workspace_resources: Arc<crate::git_workspace::WorkspaceRootCache>,
    sampling_request_signals: Option<SamplingRequestSignalCollector>,
    terminal_completion_only: bool,
    code_mode_user_intent: Option<(String, u64)>,
}

tokio::task_local! {
    static HOOK_USER_INTENT: Option<(String, u64)>;
}

fn admit_code_mode_user_intent<T>(
    session: &Session,
    intent: Option<&(String, u64)>,
    admit: impl FnOnce() -> T,
) -> Result<T, FunctionCallError> {
    let Some((cell_id, epoch)) = intent else {
        return Ok(admit());
    };
    session
        .input_queue
        .admit_code_mode_tool(*epoch, admit)
        .map_err(|current_epoch| {
            FunctionCallError::RespondToModel(serde_json::json!({
            "type": "input_changed_decision_required", "started": false,
            "cell_id": cell_id, "authoring_epoch": epoch, "current_epoch": current_epoch,
            "message": "Accepted user input changed before effect admission. Preserve completed results; author a new cell after considering the changed input. Do not replay effects with unknown outcomes."
            }).to_string())
        })
}

/// Shared by every direct and nested runtime in a turn.
#[derive(Debug, Default)]
pub(crate) struct WorkspaceExecutionCoordinator {
    parallel_execution: Arc<RwLock<()>>,
    global_gate_holders: WorkspaceGlobalHolders,
    workspace_execution: Arc<
        Mutex<
            std::collections::HashMap<
                std::path::PathBuf,
                Weak<crate::scoped_workspace_gate::ScopedWorkspaceGate>,
            >,
        >,
    >,
}



tokio::task_local! {
    static HOOK_WORKSPACE_LEASE: Option<Arc<OwnedRwLockWriteGuard<()>>>;
    static TOOL_HOOK_EFFECTS: Arc<std::sync::atomic::AtomicU8>;
    static PRE_HOOK_DISPATCH: ();
}

/// Arbitrary command hooks have unknown effects. Keep their lease and mutation
/// accounting alive even if their caller is cancelled; hook timeouts still apply.
// Poll entry and cancellation close the same admission state. Once entry
// wins, the retained hook owner may finish, but replay is not certified.
const TOOL_HOOK_ENTERED: u8 = 1;
const TOOL_HOOK_CLOSED: u8 = 2;

pub(crate) async fn run_workspace_hook<T: Send + 'static>(
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    tracker: SharedTurnDiffTracker,
    cancellation: CancellationToken,
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<T, FunctionCallError> {
    run_workspace_hook_with_receipt(session, turn, tracker, cancellation, work)
        .await
        .map(|(value, _)| value)
}

/// Identifies only the hook owner's own conservative mutation accounting.
/// It does not certify the command's effects or make earlier validation current.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WorkspaceHookMutationReceipt {
    before_revision: u64,
    after_revision: u64,
}

impl WorkspaceHookMutationReceipt {
    pub(crate) fn covers_only_hook_effect(&self, candidate: u64, current: u64) -> bool {
        self.before_revision == candidate
            && self.after_revision == current
            && self.before_revision.checked_add(1) == Some(self.after_revision)
    }
}

pub(crate) async fn run_workspace_hook_with_receipt<T: Send + 'static>(
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    tracker: SharedTurnDiffTracker,
    cancellation: CancellationToken,
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<(T, Option<WorkspaceHookMutationReceipt>), FunctionCallError> {
    let inherited = HOOK_WORKSPACE_LEASE.try_with(Clone::clone).ok().flatten();
    let pre_hook_dispatch = PRE_HOOK_DISPATCH.try_with(|_| ()).is_ok();
    let dispatch_hook_effects = TOOL_HOOK_EFFECTS.try_with(Clone::clone).ok();
    let user_intent = HOOK_USER_INTENT.try_with(Clone::clone).ok().flatten();
    let commit = session.retain_tool_dispatch_commit();
    let terminal_tasks = session.terminal_tasks.clone();
    // Tool hooks cross a task boundary. Carry only blocking attribution into
    // their retained owner; hook subprocesses are not tool process evidence.
    let blocking_timing = crate::tools::tool_dispatch_trace::active_tool_dispatch_timing();
    let run_hook = Box::pin(async move {
        let _commit = commit;
        let coordinator = &turn.workspace_execution_coordinator;
        let mut permit = None;
        let _lease = match inherited {
            Some(lease) => lease,
            None => {
                let acquire = async {
                    let acquire = || acquire_non_cohort_workspace_gate(
                        Arc::clone(&coordinator.parallel_execution).write_owned(),
                        &turn.turn_timing_state,
                        &coordinator.global_gate_holders,
                    );
                    if pre_hook_dispatch {
                        session.services.elicitations.acquire_while_dispatch_clear(
                            &mut permit, acquire,
                        ).await
                    } else {
                        acquire().await
                    }
                };
                tokio::select! {
                    lease = acquire => Arc::new(lease),
                    _ = cancellation.cancelled() => return Err(FunctionCallError::RespondToModel("hook cancelled before execution".into())),
                }
            },
        };
        if cancellation.is_cancelled() {
            return Err(FunctionCallError::RespondToModel("hook cancelled before execution".into()));
        }
        // The hook may have waited for a writer since its parent was checked.
        // Linearize its own effects against successful steering, without holding
        // the synchronous input fence across execution or storage work.
        admit_code_mode_user_intent(&session, user_intent.as_ref(), || ())?;
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut hook = Box::pin(futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
            codex_hooks::observe_command_effects(Arc::clone(&entered), work),
        )));
        // Like handler admission, hook entry is its first poll, not future
        // construction. Keep the reservation until that boundary so a hold
        // cannot acknowledge between workspace acquisition and hook entry.
        let first_poll = std::future::poll_fn(|cx| {
            if let Some(effects) = dispatch_hook_effects.as_ref() {
                use std::sync::atomic::Ordering;
                if effects.try_update(Ordering::AcqRel, Ordering::Acquire,
                    |state| (state & TOOL_HOOK_CLOSED == 0).then_some(state | TOOL_HOOK_ENTERED))
                    .is_err()
                {
                    return std::task::Poll::Ready(Err(FunctionCallError::RespondToModel(
                        "hook cancelled before execution".into(),
                    )));
                }
            }
            let result = std::future::Future::poll(hook.as_mut(), cx);
            drop(permit.take());
            std::task::Poll::Ready(Ok(result))
        }).await?;
        let result = match first_poll {
            std::task::Poll::Ready(result) => result,
            std::task::Poll::Pending => hook.await,
        };
        let mutation_receipt = if entered.load(std::sync::atomic::Ordering::Acquire) {
            let receipt = {
                let mut tracker = crate::tools::tool_dispatch_trace::observe_resource_wait(
                    "resource:diff_tracker",
                    tracker.lock(),
                ).await;
                let before_revision = tracker.current_mutation_revision();
                tracker.record_unknown_mutation();
                Some(WorkspaceHookMutationReceipt {
                    before_revision,
                    after_revision: tracker.current_mutation_revision(),
                })
            };
            session.invalidate_tool_history_sources(None, None).await;
            receipt
        } else {
            None
        };
        match result {
            Ok(value) => Ok((value, mutation_receipt)),
            Err(_) => {
                tracing::warn!("workspace hook owner panicked");
                Err(FunctionCallError::Fatal("workspace hook owner panicked".into()))
            }
        }
    });
    let owned_hook = if let Some(timing) = blocking_timing {
        Either::Left(crate::tools::tool_dispatch_trace::scope_tool_blocking_timing(timing, run_hook))
    } else {
        Either::Right(run_hook)
    };
    terminal_tasks.spawn(owned_hook).await
        .map_err(|error| FunctionCallError::Fatal(format!("hook owner failed: {error}")))?
}

fn workspace_tool_may_use_parallel_gate(supports_parallel: bool, workspace_capable: bool) -> bool {
    supports_parallel && !workspace_capable
}


/// Native dependency expansion may read Cargo/configuration files. Use only the
/// frozen selected executor whose filesystem and complete read policy authorize
/// host-native reads; matching path syntax alone does not prove local custody.
pub(crate) fn native_workspace_analysis_cwd(
    step: &StepContext,
    payload: &ToolPayload,
) -> Option<codex_utils_absolute_path::AbsolutePathBuf> {
    if !step.turn.file_system_sandbox_policy().has_full_disk_read_access() {
        return None;
    }
    let ToolPayload::Function { arguments } = payload else {
        return None;
    };
    let arguments = serde_json::from_str::<serde_json::Value>(arguments).ok()?;
    let arguments = arguments.as_object()?;
    if arguments.contains_key("environment_id") {
        // Stale selectors are rejected by the native decoder. Do not inspect
        // a workspace on behalf of an invalid native request.
        return None;
    }
    let environment = step.environments.primary()?;
    environment.environment.get_filesystem().uses_host_native_paths()
        .then(|| environment.native_cwd().clone())
}

/// A freeform payload cannot name an executor, so the analysis above never
/// certifies it and an owner-declared native footprint could only take the
/// global exclusive gate. The frozen primary executor owns such a call; require
/// the same host-native filesystem and complete read policy before probing
/// repository markers for it. This admits root discovery only: every endpoint
/// must still be proven by `NativeAdditions`, or admission stays exclusive.
fn native_footprint_custody(step: &StepContext, payload: &ToolPayload) -> bool {
    matches!(payload, ToolPayload::Custom { .. })
        && step.turn.file_system_sandbox_policy().has_full_disk_read_access()
        && step.environments.primary().is_some_and(|environment| {
            environment.environment.get_filesystem().uses_host_native_paths()
        })
}

async fn classify_workspace_call_at_admission(
    tool_identity: String,
    payload: ToolPayload,
    step: &StepContext,
) -> Result<(crate::tool_history::WorkspaceCallClassification, bool), tokio::task::JoinError> {
    classify_workspace_call_at_admission_with_scope(tool_identity, payload, step, true).await
}

async fn classify_workspace_call_at_admission_with_scope(
    tool_identity: String,
    payload: ToolPayload,
    step: &StepContext,
    expand_native: bool,
) -> Result<(crate::tool_history::WorkspaceCallClassification, bool), tokio::task::JoinError> {
    let native_cwd = native_workspace_analysis_cwd(step, &payload);
    crate::tool_history::classify_workspace_tool_call_at_admission(
        tool_identity,
        payload,
        native_cwd.as_ref().unwrap_or(&step.turn.config.cwd).to_path_buf(),
        expand_native && native_cwd.is_some(),
    ).await
}

fn refreshes_native_command_dependencies(tool: &str) -> bool {
    tool == "exec_command"
}

/// Resolve native file dependencies using the same ready environment as the
/// handler. Starting or unavailable environments have no host-watcher proof.
async fn native_file_classification(
    original: crate::tool_history::WorkspaceCallClassification,
    tool_identity: &str,
    payload: &ToolPayload,
    step: &StepContext,
    reused_admission_hint: bool,
) -> Result<crate::tool_history::WorkspaceCallClassification, FunctionCallError> {
    if !matches!(tool_identity, "read_file" | "list_files")
        && !refreshes_native_command_dependencies(tool_identity)
    {
        return Ok(original);
    }
    let Some(cwd) = native_workspace_analysis_cwd(step, payload) else {
        let mut conservative = original;
        conservative.source_dependencies.clear();
        conservative.source_scope_complete = false;
        return Ok(conservative);
    };
    if !matches!(tool_identity, "read_file" | "list_files") {
        if !reused_admission_hint {
            // Already analyzed on the blocking lane for this invocation.
            return Ok(original);
        }
        // A streamed direct call can wait between analysis and dispatch.
        // Preserve its dependency refresh without blocking the async worker.
        let tool_identity = tool_identity.to_string();
        let payload = payload.clone();
        return codex_command_analysis::run_blocking_command_analysis(move || {
            crate::tool_history::classify_workspace_tool_call(
                &tool_identity,
                &payload,
                cwd.as_path(),
                true,
            )
        })
        .await
        .map_err(|error| {
            FunctionCallError::Fatal(format!("workspace dependency refresh failed: {error}"))
        });
    }
    Ok(original)
}

fn workspace_tool_call_classifications_for_dispatch(
    source: &ToolCallSource,
    tool_identity: &str,
    payload: &ToolPayload,
    step: &StepContext,
    admission_hint: Option<crate::tool_history::WorkspaceCallClassification>,
) -> (
    crate::tool_history::WorkspaceCallClassification,
    Option<crate::tool_history::WorkspaceCallClassification>,
) {
    let admission = admission_hint.unwrap_or_else(|| {
        let native_cwd = native_workspace_analysis_cwd(step, payload);
        crate::tool_history::classify_workspace_tool_call(
            tool_identity, payload,
            native_cwd.as_ref().unwrap_or(&step.turn.config.cwd).as_path(),
            native_cwd.is_some(),
        )
    });
    let inner_evidence = (!matches!(source, ToolCallSource::Direct)).then(|| admission.clone());
    (admission, inner_evidence)
}

fn workspace_evidence_baseline_is_compatible(
    original: &crate::tool_history::WorkspaceCallClassification,
    executed: &crate::tool_history::WorkspaceCallClassification,
) -> bool {
    original == executed
}

async fn executed_workspace_classification(
    original: &crate::tool_history::WorkspaceCallClassification,
    tool_identity: &str,
    executed_payload: Option<&ToolPayload>,
    step: &StepContext,
) -> Result<crate::tool_history::WorkspaceCallClassification, FunctionCallError> {
    let Some(payload) = executed_payload else {
        return Ok(original.clone());
    };
    let (classification, _) = classify_workspace_call_at_admission(
        tool_identity.to_string(),
        payload.clone(),
        step,
    )
    .await
    .map_err(|error| FunctionCallError::Fatal(format!("executed payload analysis failed: {error}")))?;
    native_file_classification(classification, tool_identity, payload, step, false).await
}

fn canonical_workspace_resource_key(
    classification: Option<&crate::tool_history::WorkspaceCallClassification>,
    cache: &crate::git_workspace::WorkspaceRootCache,
) -> Option<std::path::PathBuf> {
    let classification = classification?;
    cache.resolve(&classification.workspace_cwd).ok().flatten()
}

async fn workspace_resource_key_for_admission(
    classification: &crate::tool_history::WorkspaceCallClassification,
    cache: &Arc<crate::git_workspace::WorkspaceRootCache>,
    supports_parallel: bool,
    workspace_capable: bool,
    allow_native_filesystem_reads: bool,
) -> Option<std::path::PathBuf> {
    if !supports_parallel || !workspace_capable || !allow_native_filesystem_reads {
        return None;
    }
    // Root validation touches .git markers, so cache hits also run off-runtime.
    let classification = classification.clone();
    let cache = Arc::clone(cache);
    tokio::task::spawn_blocking(move || {
        canonical_workspace_resource_key(Some(&classification), cache.as_ref())
    })
    .await
    .unwrap_or_else(|error| {
        // Failed discovery retains conservative global workspace serialization.
        warn!(%error, "workspace resource discovery worker failed");
        None
    })
}

#[derive(Debug)]
struct WorkspaceAdmissionPlan {
    native_additions: Option<crate::scoped_workspace_gate::NativeAdditions>,
    native_read_cohort: bool,
    bypass_outer_gate: bool,
    resource_key: Option<std::path::PathBuf>,
    shared_resource: bool,
    supports_parallel: bool,
    workspace_capable: bool,
}

fn workspace_admission_plan(
    delegates_workspace_admission: bool,
    permits_shared_observation: bool,
    classification: &crate::tool_history::WorkspaceCallClassification,
    resource_key: Option<std::path::PathBuf>,
    supports_parallel: bool,
    workspace_capable: bool,
) -> WorkspaceAdmissionPlan {
    WorkspaceAdmissionPlan {
        native_additions: None,
        native_read_cohort: false,
        bypass_outer_gate: delegates_workspace_admission,
        resource_key,
        shared_resource: classification.observes_workspace && permits_shared_observation,
        supports_parallel,
        workspace_capable,
    }
}

fn workspace_resource_gate(
    workspace_execution: &Mutex<
        std::collections::HashMap<
            std::path::PathBuf,
            Weak<crate::scoped_workspace_gate::ScopedWorkspaceGate>,
        >,
    >,
    resource_key: std::path::PathBuf,
) -> Arc<crate::scoped_workspace_gate::ScopedWorkspaceGate> {
    let mut gates = workspace_execution
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(gate) = gates.get(&resource_key).and_then(Weak::upgrade) {
        return gate;
    }
    gates.retain(|_, gate| gate.strong_count() > 0);
    let gate = Arc::new(crate::scoped_workspace_gate::ScopedWorkspaceGate::default());
    gates.insert(resource_key, Arc::downgrade(&gate));
    gate
}

/// Records baseline admission without claiming a Git/source snapshot.
/// Presence remains distinct from no baseline for dependency selection.
#[derive(Clone)]
pub(crate) struct WorkspaceEvidenceBaseline;

fn is_passive_workspace_poll(router: &ToolRouter, call: &ToolCall) -> bool {
    router.semantic_tool_name(&call.tool_name) == codex_tools::ToolName::plain("write_stdin")
        && router.permits_shared_workspace_observation(call)
}

pub(crate) type WorkspaceEvidenceBaselineSlot =
    Arc<Mutex<Option<(WorkspaceEvidenceBaseline, u64)>>>;



type DirectWorkspaceClassifications = Arc<Mutex<Option<(
    crate::tool_history::WorkspaceCallClassification,
    Option<crate::tool_history::WorkspaceCallClassification>,
)>>>;

#[derive(Default)]
struct ToolCallWorkspaceEvidenceContext {

    projection_source_dependencies:
        Option<std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>>,
    workspace_admission_hint: Option<(crate::tool_history::WorkspaceCallClassification, bool)>,
    direct_workspace_classifications: Option<DirectWorkspaceClassifications>,
    baseline_slot: Option<WorkspaceEvidenceBaselineSlot>,
    history_gate_slot: Option<Arc<Mutex<Option<WorkspaceGateGuard>>>>,
    admitted_revision: Option<Arc<Mutex<Option<u64>>>>,
    dispatch_state: Option<Arc<ToolDispatchState>>,
}

struct WorkspaceEvidenceAfterCall<'a> {
    response: &'a ResponseInputItem,
    captured_current: bool,
    baseline: Option<WorkspaceEvidenceBaseline>,
    source_dependencies_override:
        Option<std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>>,
    classification: &'a crate::tool_history::WorkspaceCallClassification,
    workspace_gate_guard: Option<WorkspaceGateGuard>,
}

struct WorkspaceEvidenceObservation<'a> {
    response: &'a ResponseInputItem,
    captured_current: bool,
    source_scope_complete: bool,
    source_dependencies: std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
    workspace_gate_guard: Option<WorkspaceGateGuard>,
}

enum WorkspaceResourceGateGuard {
    Shared {
        _guard: crate::scoped_workspace_gate::WorkspaceLease,
    },
    Exclusive {
        _guard: crate::scoped_workspace_gate::WorkspaceLease,
    },
    Scoped {
        _guard: crate::scoped_workspace_gate::WorkspaceLease,
    },
}

enum WorkspaceGateGuard {
    NestedDeadline {
        _guard: Arc<WorkspaceGateGuard>,
    },
    ReadCohort {
        _guard: Arc<WorkspaceReadCohort>,
    },
    HookExclusive {
        _guard: Arc<OwnedRwLockWriteGuard<()>>,
    },
    Attributed {
        guard: Box<WorkspaceGateGuard>,
        holder: WorkspaceGlobalHolder,
    },
    Shared {
        _guard: OwnedRwLockReadGuard<()>,
    },
    Exclusive {
        _guard: OwnedRwLockWriteGuard<()>,
    },
    ResourceScoped {
        _resource: WorkspaceResourceGateGuard,
        _global: OwnedRwLockReadGuard<()>,
    },
}

impl WorkspaceGateGuard {
    fn is_globally_exclusive(&self) -> bool {
        match self {
            Self::HookExclusive { .. } | Self::Exclusive { .. } => true,
            Self::Attributed { guard, .. } => guard.is_globally_exclusive(),
            _ => false,
        }
    }

    /// An owner-declared native footprint is still a writer's claim. It is kept
    /// wherever the opaque exclusive lease it narrows would have been kept.
    fn holds_native_footprint(&self) -> bool {
        match self {
            Self::ResourceScoped {
                _resource: WorkspaceResourceGateGuard::Scoped { .. },
                ..
            } => true,
            Self::Attributed { guard, .. } => guard.holds_native_footprint(),
            _ => false,
        }
    }

    fn attributed(self, holders: &WorkspaceGlobalHolders, shared: bool) -> Self {
        let Ok(holder) = WORKSPACE_GATE_CALL.try_with(|call| Arc::new(call.admitted(shared)))
        else {
            return self;
        };
        holders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .holders
            .push(Arc::clone(&holder));
        Self::Attributed {
            guard: Box::new(self),
            holder: WorkspaceGlobalHolder {
                holders: Arc::clone(holders),
                holder,
            },
        }
    }

    fn downgrade_for_observation(self) -> Self {
        match self {
            Self::Attributed { guard, holder } => Self::Attributed {
                guard: Box::new(guard.downgrade_for_observation()),
                holder,
            },
            Self::ResourceScoped {
                _resource: WorkspaceResourceGateGuard::Exclusive { _guard },
                _global,
            } => Self::ResourceScoped {
                _resource: WorkspaceResourceGateGuard::Shared {
                    _guard: _guard.downgrade(),
                },
                _global,
            },
            // Resource-scoped writers hold a shared global guard. Downgrading
            // an unknown-resource exclusive guard would admit those writers,
            // so retain that barrier until the workspace identity is captured.
            other => other,
        }
    }
}

type WorkspaceGlobalHolders = Arc<Mutex<WorkspaceGlobalState>>;

#[derive(Debug, Default)]
struct WorkspaceGlobalState {
    holders: Vec<Arc<WorkspaceGateHolder>>,
    read_cohort: Weak<WorkspaceReadCohort>,
    cohort_closed: bool,
    cohort_arrivals: usize,
}

struct WorkspaceReadCohort {
    admission: futures::future::Shared<
        futures::future::BoxFuture<'static, Arc<OwnedRwLockWriteGuard<()>>>,
    >,
}

fn close_read_cohort(holders: &WorkspaceGlobalHolders) {
    let mut state = holders
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.cohort_closed = true;
}

async fn acquire_read_cohort(
    gate: Arc<RwLock<()>>,
    timing: &Arc<TurnTimingState>,
    holders: &WorkspaceGlobalHolders,
) -> Arc<WorkspaceReadCohort> {
    let mut active_admission = None;
    let mut selected_cohort = None;
    observe_global_workspace_wait(timing, std::future::poll_fn(|cx| {
        if let Some(admission) = active_admission.as_mut() {
            return std::future::Future::poll(std::pin::Pin::new(admission), cx);
        }
        let mut state = holders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A finite cohort cannot be extended indefinitely by a read stream.
        let cohort = if !state.cohort_closed
            && state.cohort_arrivals < 16
            && let Some(cohort) = state.read_cohort.upgrade()
        {
            state.cohort_arrivals += 1;
            drop(state);
            cohort
        } else {
            // Readers queued behind a writer (or a full cohort) share the
            // next lease. Use an exclusive barrier because known-root writers
            // take a shared global lease after their scoped lease.
            let gate = Arc::clone(&gate);
            let cohort = Arc::new(WorkspaceReadCohort {
                admission: async move { Arc::new(gate.write_owned().await) }
                    .boxed()
                    .shared(),
            });
            // Register the acquisition under the admission mutex before any
            // writer can close the cohort. Keep this caller's real waker, and
            // let the resulting Pending reach the wait observer after unlock.
            let admission = active_admission.insert(cohort.admission.clone());
            let outcome = std::future::Future::poll(std::pin::Pin::new(admission), cx);
            state.read_cohort = Arc::downgrade(&cohort);
            state.cohort_closed = false;
            state.cohort_arrivals = 1;
            selected_cohort = Some(cohort);
            return outcome;
        };
        let admission = active_admission.insert(cohort.admission.clone());
        selected_cohort = Some(cohort);
        std::future::Future::poll(std::pin::Pin::new(admission), cx)
    })).await;
    selected_cohort.unwrap_or_else(|| unreachable!("completed admission must have a selected cohort"))
}

struct WorkspaceGlobalHolder {
    holders: WorkspaceGlobalHolders,
    holder: Arc<WorkspaceGateHolder>,
}

impl Drop for WorkspaceGlobalHolder {
    fn drop(&mut self) {
        self.holders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .holders
            .retain(|holder| !Arc::ptr_eq(holder, &self.holder));
    }
}

#[derive(Debug)]
struct WorkspaceGateTimeout(String);

// Admission is not execution. A long observation budget must not hide minutes
// of waiting before a handler runs, and admission must leave the admitted call
// time to run, so a nested call waits at most half of its remaining budget,
// within these bounds. A sibling's exclusive hold usually ends with its yield
// window; a fixed one-second grace refused calls a moment before admission.
// This only bounds nested gate acquisition; the admitted operation and
// explicit process ownership are unchanged.
const NESTED_WORKSPACE_GATE_MIN_GRACE: Duration = Duration::from_secs(1);
const NESTED_WORKSPACE_GATE_MAX_GRACE: Duration = Duration::from_secs(30);

fn nested_workspace_gate_grace(started: TokioInstant, return_bound: TokioInstant) -> Duration {
    (return_bound.saturating_duration_since(started) / 2).clamp(
        NESTED_WORKSPACE_GATE_MIN_GRACE,
        NESTED_WORKSPACE_GATE_MAX_GRACE,
    )
}

async fn acquire_non_cohort_workspace_gate<T>(
    acquire: impl std::future::Future<Output = T>,
    turn_timing_state: &Arc<TurnTimingState>,
    holders: &WorkspaceGlobalHolders,
) -> T {
    let mut acquire = std::pin::pin!(acquire);
    let mut first = true;
    observe_global_workspace_wait(turn_timing_state, std::future::poll_fn(|cx| {
        if !std::mem::take(&mut first) {
            return std::future::Future::poll(acquire.as_mut(), cx);
        }
        let mut state = holders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.cohort_closed = true;
        // Close the old cohort and register with Tokio under the same guard
        // that publishes new cohorts. Return Pending, rather than re-polling
        // here, so even a one-poll suspension reaches the wait observer.
        std::future::Future::poll(acquire.as_mut(), cx)
    })).await
}

async fn observe_global_workspace_wait<T>(
    timing: &Arc<TurnTimingState>,
    acquire: impl std::future::Future<Output = T>,
) -> T {
    let mut acquire = std::pin::pin!(acquire);
    let mut waiter = None;
    crate::tools::tool_dispatch_trace::observe_resource_wait(
        "resource:workspace_global",
        std::future::poll_fn(|cx| {
            let outcome = std::future::Future::poll(acquire.as_mut(), cx);
            if outcome.is_pending() && waiter.is_none() {
                waiter = Some(LifecycleCounterGuard::increment(
                    timing,
                    LifecycleCounter::ParallelGateWaiter,
                ));
            }
            outcome
        }),
    ).await
}


async fn acquire_workspace_gate_for_call(
    parallel_execution: Arc<RwLock<()>>,
    workspace_execution: Arc<
        Mutex<
            std::collections::HashMap<
                std::path::PathBuf,
                Weak<crate::scoped_workspace_gate::ScopedWorkspaceGate>,
            >,
        >,
    >,
    mut admission: WorkspaceAdmissionPlan,
    turn_timing_state: &Arc<TurnTimingState>,
    global_holders: &WorkspaceGlobalHolders,
    call: &ToolCall,
    source: &ToolCallSource,
) -> Result<WorkspaceGateGuard, WorkspaceGateTimeout> {
    let started = TokioInstant::now();
    let additions = admission.native_additions.take();
    let mut waiting_resource = None;
    let owner = WorkspaceGateCall {
        tool_name: call.tool_name.to_string(),
        call_id: call.call_id.clone(),
    };
    let acquire = WORKSPACE_GATE_CALL.scope(
        owner,
        acquire_workspace_gate_with_additions(
            parallel_execution,
            workspace_execution,
            admission,
            turn_timing_state,
            additions,
            global_holders,
            &mut waiting_resource,
        ),
    );
    let reason = if let Some(return_bound) =
        crate::unified_exec::nested_poll_bound(source.nested_deadline())
    {
        let grace = nested_workspace_gate_grace(started, return_bound);
        let admission_bound = started + grace;
        let bound = return_bound.min(admission_bound);
        // Drop the entire acquisition on expiry, including any partial resource
        // lease and queued native-addition claim, before taking the snapshot.
        if let Ok(guard) = tokio::time::timeout_at(bound, acquire).await {
            return Ok(guard);
        }
        if admission_bound < return_bound {
            format!(
                "the {} ms workspace admission grace was exhausted (execution was not started)",
                grace.as_millis()
            )
        } else {
            "the nested deadline's return margin was reached".to_string()
        }
    } else if matches!(source, ToolCallSource::Direct) {
        // Direct calls retain their existing cancellation-only policy.
        return Ok(acquire.await);
    } else {
        // Without a wrapper budget, a nested call may acquire immediately but
        // must not start an unbounded wait. Do not manufacture a new deadline.
        if let Some(guard) = acquire.now_or_never() {
            return Ok(guard);
        }
        "no nested deadline was supplied; refusing an unbounded wait".to_string()
    };
    const HOLDER_LIMIT: usize = 8;
    let (count, holders) = if let Some(resource) = waiting_resource {
        resource.holders(HOLDER_LIMIT)
    } else {
        let holders = global_holders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            holders.holders.len(),
            holders
                .holders
                .iter()
                .take(HOLDER_LIMIT)
                .map(|holder| (**holder).clone())
                .collect(),
        )
    };
    let mut message = format!(
        "Tool `{}` (call {}) did not run: workspace gate wait ended after {} ms because {reason}. Gate holders: {count}.",
        call.tool_name,
        call.call_id,
        started.elapsed().as_millis(),
    );
    for holder in &holders {
        let mode = if holder.shared { "shared" } else { "exclusive" };
        message.push_str(&format!(
            "\n- `{}` (call {}): {mode}, held for {} ms",
            holder.call.tool_name,
            holder.call.call_id,
            holder.admitted_at.elapsed().as_millis()
        ));
    }
    if count > holders.len() {
        message.push_str(&format!(
            "\n- {} additional holders omitted",
            count - holders.len()
        ));
    } else if count == 0 {
        message.push_str(" No holder remained at the expiry snapshot (admission may also queue behind an earlier waiter).");
    }
    Err(WorkspaceGateTimeout(message))
}

async fn acquire_workspace_gate_with_additions(
    parallel_execution: Arc<RwLock<()>>,
    workspace_execution: Arc<
        Mutex<
            std::collections::HashMap<
                std::path::PathBuf,
                Weak<crate::scoped_workspace_gate::ScopedWorkspaceGate>,
            >,
        >,
    >,
    admission: WorkspaceAdmissionPlan,
    turn_timing_state: &Arc<TurnTimingState>,
    additions: Option<crate::scoped_workspace_gate::NativeAdditions>,
    global_holders: &WorkspaceGlobalHolders,
    waiting_resource: &mut Option<Arc<crate::scoped_workspace_gate::ScopedWorkspaceGate>>,
) -> WorkspaceGateGuard {
    let WorkspaceAdmissionPlan {
        resource_key,
        native_read_cohort,
        shared_resource,
        supports_parallel,
        workspace_capable,
        ..
    } = admission;
    if native_read_cohort
        && resource_key.is_none()
        && shared_resource
        && supports_parallel
        && workspace_capable
    {
        return WorkspaceGateGuard::ReadCohort {
            _guard: acquire_read_cohort(parallel_execution, turn_timing_state, global_holders)
                .await,
        }
        .attributed(global_holders, false);
    }
    if workspace_tool_may_use_parallel_gate(supports_parallel, workspace_capable) {
        return WorkspaceGateGuard::Shared {
            _guard: acquire_non_cohort_workspace_gate(
                parallel_execution.read_owned(), turn_timing_state, global_holders,
            ).await,
        }
        .attributed(global_holders, true);
    }
    let Some(resource_key) = resource_key.filter(|_| supports_parallel && workspace_capable) else {
        return WorkspaceGateGuard::Exclusive {
            _guard: acquire_non_cohort_workspace_gate(
                parallel_execution.write_owned(), turn_timing_state, global_holders,
            ).await,
        }
        .attributed(global_holders, false);
    };

    // Stop extending the current cohort while the scoped claimant waits for
    // its resource. Its global queue boundary is established after that wait.
    close_read_cohort(global_holders);
    let resource_gate = workspace_resource_gate(workspace_execution.as_ref(), resource_key);
    *waiting_resource = Some(Arc::clone(&resource_gate));
    let resource = if let Some(additions) = additions {
        let _waiter = LifecycleCounterGuard::increment(
            turn_timing_state,
            LifecycleCounter::ParallelGateWaiter,
        );
        WorkspaceResourceGateGuard::Scoped {
            _guard: crate::tools::tool_dispatch_trace::observe_resource_wait(
                "resource:workspace_scoped", additions.acquire(resource_gate),
            ).await,
        }
    } else if shared_resource {
        WorkspaceResourceGateGuard::Shared {
            _guard: match Arc::clone(&resource_gate).try_read_owned() {
                Ok(guard) => guard,
                Err(()) => {
                    let _waiter = LifecycleCounterGuard::increment(
                        turn_timing_state,
                        LifecycleCounter::ParallelGateWaiter,
                    );
                    crate::tools::tool_dispatch_trace::observe_resource_wait(
                        "resource:workspace_scoped", resource_gate.read_owned(),
                    ).await
                }
            },
        }
    } else {
        WorkspaceResourceGateGuard::Exclusive {
            _guard: match Arc::clone(&resource_gate).try_write_owned() {
                Ok(guard) => guard,
                Err(()) => {
                    let _waiter = LifecycleCounterGuard::increment(
                        turn_timing_state,
                        LifecycleCounter::ParallelGateWaiter,
                    );
                    crate::tools::tool_dispatch_trace::observe_resource_wait(
                        "resource:workspace_scoped", resource_gate.write_owned(),
                    ).await
                }
            },
        }
    };
    // Acquire the resource first. If an unknown-resource writer is already
    // queued on the global barrier, Tokio's writer preference lets it run
    // before another same-resource waiter extends the read phase.
    *waiting_resource = None;
    // Resource acquisition may itself have waited while a new cohort started.
    let global = acquire_non_cohort_workspace_gate(
        parallel_execution.read_owned(), turn_timing_state, global_holders,
    ).await;
    WorkspaceGateGuard::ResourceScoped {
        _resource: resource,
        _global: global,
    }
    .attributed(global_holders, true)
}

fn workspace_evidence_source_dependencies(
    baseline: Option<&WorkspaceEvidenceBaseline>,
    source_dependencies_override: Option<
        &std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
    >,
    classification: &crate::tool_history::WorkspaceCallClassification,
) -> std::collections::BTreeSet<crate::tool_history::SourceDependencyV1> {
    source_dependencies_override.cloned().unwrap_or_else(|| {
        baseline.map_or_else(
            || classification.source_dependencies.clone(),
            |_| Default::default(),
        )
    })
}

impl ToolCallRuntime {
    pub(crate) fn native_workspace_analysis_cwd(
        &self,
        payload: &ToolPayload,
    ) -> Option<codex_utils_absolute_path::AbsolutePathBuf> {
        native_workspace_analysis_cwd(&self.step_context, payload)
    }

    pub(crate) fn new(
        session: Arc<Session>,
        step_context: Arc<StepContext>,
        tracker: SharedTurnDiffTracker,
    ) -> Self {
        let coordinator = &step_context.turn.workspace_execution_coordinator;
        Self {
            parallel_execution: Arc::clone(&coordinator.parallel_execution),
            global_gate_holders: Arc::clone(&coordinator.global_gate_holders),
            workspace_execution: Arc::clone(&coordinator.workspace_execution),
            canonical_workspace_resources: Arc::clone(&session.services.git_workspace.roots),
            session,
            step_context,
            tracker,
            sampling_request_signals: None,
            terminal_completion_only: false,
            code_mode_user_intent: None,
        }
    }

    pub(crate) fn with_code_mode_user_intent(mut self, cell_id: &str, epoch: u64) -> Self {
        self.code_mode_user_intent = Some((cell_id.to_string(), epoch));
        self
    }

    /// A cell that outlives its authoring step keeps this step's plan
    /// observation but not its identity, so it cannot inherit the allowance
    /// this step earns from its own status updates.
    pub(crate) fn with_code_mode_plan_sampling(
        mut self,
        authoring: Option<&crate::plan_store::PlanSamplingRevision>,
    ) -> Self {
        if let Some(current) = self.step_context.plan_sampling_revision.as_ref()
            && !authoring.is_some_and(|authoring| authoring.same_step(current))
        {
            let detached = current.without_step();
            Arc::make_mut(&mut self.step_context).plan_sampling_revision = Some(detached);
        }
        self
    }

    pub(crate) fn with_terminal_completion_only(mut self, terminal_only: bool) -> Self {
        self.terminal_completion_only = terminal_only;
        self
    }

    /// Reuse must not bypass either phase of a configured tool hook.
    fn pre_tool_use_hook_may_run(&self, call: &ToolCall) -> bool {
        let hooks = self.session.hooks();
        match self.step_context.tool_router() {
            Some(router) => {
                router.pre_tool_use_hook_may_run(&hooks, call)
                    || router.post_tool_use_hook_may_run(&ToolInvocation {
                        session: Arc::clone(&self.session),
                        step_context: Arc::clone(&self.step_context),
                        cancellation_token: CancellationToken::new(),
                        tracker: Arc::clone(&self.tracker),
                        call_id: call.call_id.clone(),
                        tool_name: call.tool_name.clone(),
                        source: ToolCallSource::Direct,
                        payload: call.payload.clone(),
                    })
            }
            None => {
                hooks.has_handler_for(codex_protocol::protocol::HookEventName::PreToolUse)
                    || hooks.has_handler_for(codex_protocol::protocol::HookEventName::PostToolUse)
            }
        }
    }

    pub(crate) fn ensure_execution_allowed(&self) -> Result<(), FunctionCallError> {
        if self.terminal_completion_only {
            Err(FunctionCallError::Fatal(
                TERMINAL_ONLY_TOOL_CALL_REFUSAL.to_string(),
            ))
        } else {
            Ok(())
        }
    }

    pub(crate) fn with_sampling_request_signals(
        mut self,
        collector: SamplingRequestSignalCollector,
    ) -> Self {
        self.sampling_request_signals = Some(collector);
        self
    }

    /// Classification identity for the turn signal collector, so a namespaced
    /// or wrapped registration is classified like the handler it exposes.
    fn semantic_tool_name(&self, tool_name: &codex_tools::ToolName) -> codex_tools::ToolName {
        self.step_context.tool_router().map_or_else(
            || tool_name.clone(),
            |router| router.semantic_tool_name(tool_name),
        )
    }

    /// These handlers already consume steering without aborting their owner.
    /// Resolve registrations first so configured namespaces keep that behavior.
    pub(crate) fn tool_yields_on_steering(&self, tool_name: &codex_tools::ToolName) -> bool {
        let semantic = self.semantic_tool_name(tool_name);
        crate::tools::code_mode::is_orchestration_tool_name(&semantic)
            || semantic == codex_tools::ToolName::plain("sleep")
            || semantic == codex_tools::ToolName::plain("wait_agent")
    }

    pub(crate) fn command_semantic_name(
        &self,
        tool_name: &codex_tools::ToolName,
    ) -> Option<codex_tools::ToolName> {
        let router = self.step_context.tool_router()?;
        let semantic = router.semantic_tool_name(tool_name);
        (router.semantic_capabilities(tool_name).native_command
            || semantic == codex_tools::ToolName::plain("write_stdin"))
        .then_some(semantic)
    }

    pub(crate) fn record_rejected_tool_call(
        &self,
        tool_name: &codex_tools::ToolName,
        payload: &ToolPayload,
        call_id: &str,
        message: &str,
    ) {
        if let Some(collector) = &self.sampling_request_signals {
            let registration = collector.register_deterministic_tool_call_with_reuse(
                &self.semantic_tool_name(tool_name),
                payload,
                call_id,
                crate::tools::registry::TerminalFailureReuse::Never,
            );
            // A parse rejection is diagnostic evidence, not task termination
            // and not permission to suppress future potentially effectful work.
            collector.record_failure(
                registration.ordinal,
                &format!("argument-parse:{message}"),
                false,
                None,
                None,
            );
        }
    }


    async fn register_passive_poll_evidence(
        session: &Session,
        turn: &TurnContext,
        response: &ResponseInputItem,
        _baseline: Option<WorkspaceEvidenceBaseline>,
    ) -> bool {
        // Process bytes have no proven workspace observation interval. A live
        // writer can change files without a terminal mutation revision, and a
        // completed process can return bytes produced before admission. Never
        // refresh or batch-reassociate these bytes with a post-call identity.
        // History records unknown freshness without suppressing the result or handle.
        Self::register_workspace_evidence_observation(
            session,
            turn,
            WorkspaceEvidenceObservation {
                response,
                captured_current: false,
                source_scope_complete: false,
                source_dependencies: Default::default(),
                workspace_gate_guard: None,
            },
        )
        .await;
        false
    }

    async fn register_workspace_evidence_for_response(
        &self,
        response: &ResponseInputItem,
        baseline: Option<WorkspaceEvidenceBaseline>,
        (mutation_advanced, captured_current): (bool, bool),
        history_gate: Option<WorkspaceGateGuard>,
        source_dependencies_override: Option<
            std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
        >,
        classification: &crate::tool_history::WorkspaceCallClassification,
    ) -> bool {
        if !classification.observes_workspace {
            return false;
        }
        // Preserve admission ordering without a compatible baseline or after
        // an instrumented mutation.
        let gate_guard = if history_gate.is_some() {
            history_gate
        } else if baseline.is_none() || mutation_advanced {
            Some(
                WorkspaceGateGuard::Shared {
                    _guard: acquire_non_cohort_workspace_gate(
                        Arc::clone(&self.parallel_execution).read_owned(),
                        &self.step_context.turn.turn_timing_state,
                        &self.global_gate_holders,
                    ).await,
                }
                .attributed(&self.global_gate_holders, true),
            )
        } else {
            None
        };
        Self::register_workspace_evidence_after_call(
            self.session.as_ref(),
            self.step_context.turn.as_ref(),
            WorkspaceEvidenceAfterCall {
                response,
                captured_current,
                baseline,
                source_dependencies_override,
                classification,
                workspace_gate_guard: gate_guard,
            },
        )
        .await
    }

    async fn register_workspace_evidence_after_call(
        session: &Session,
        turn: &TurnContext,
        input: WorkspaceEvidenceAfterCall<'_>,
    ) -> bool {
        let WorkspaceEvidenceAfterCall {
            response,
            captured_current,
            baseline,
            source_dependencies_override,
            classification,
            workspace_gate_guard,
        } = input;
        if !classification.observes_workspace {
            return false;
        }
        let source_dependencies = workspace_evidence_source_dependencies(
            baseline.as_ref(),
            source_dependencies_override.as_ref(),
            classification,
        );
        let workspace_gate_guard =
            workspace_gate_guard.map(WorkspaceGateGuard::downgrade_for_observation);
        Self::register_workspace_evidence_observation(
            session,
            turn,
            WorkspaceEvidenceObservation {
                response,
                captured_current,
                source_scope_complete: classification.source_scope_complete,
                source_dependencies,
                workspace_gate_guard,
            },
        )
        .await;
        false
    }

    async fn register_workspace_evidence_observation(
        session: &Session,
        turn: &TurnContext,
        input: WorkspaceEvidenceObservation<'_>,
    ) {
        // Record only already-acquired, scoped source output. Do not revive
        // command freshness tracking or perform another source read.
        if input.source_dependencies.is_empty() {
            return;
        }
        let response = session.prepare_workspace_evidence_item(
            &ResponseItem::from(input.response.clone()),
            turn.model_info.truncation_policy.into(),
        ).await;
        if let Some(observation) = crate::tool_history::WorkspaceEvidenceObservation::from_response_item_with_freshness(
            None, &response, input.source_dependencies, input.captured_current,
        ) {
            session.register_workspace_evidence(
                observation.with_source_scope_complete(input.source_scope_complete),
                input.workspace_gate_guard,
            ).await;
        }
    }


    pub(crate) fn record_code_mode_result(
        &self,
        call_id: &str,
        result: CodeModeToolResult<'_>,
        receipts: &[codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt],
    ) {
        let Some(collector) = &self.sampling_request_signals else {
            return;
        };
        // Dispatch already attached scoped evidence using the executed payload.
        // In particular, None is not an unscoped workspace observation.
        let parent = self
            .session
            .services
            .code_mode_service
            .cell_parent_call_id(&codex_code_mode::CellId::new(result.cell_id.to_string()));
        collector.record_code_mode_parent(result.cell_id, parent.as_deref());
        let semantic_tool_name = self.semantic_tool_name(result.tool_name);
        if let Some(router) = self.step_context.tool_router() {
            collector.register_runtime_semantics(
                &semantic_tool_name,
                router.semantic_capabilities(result.tool_name),
            );
        }
        let signal = self
            .step_context
            .environments
            .primary()
            .and_then(|environment| {
                crate::session::turn_execution::validation_scope_signal(
                    &semantic_tool_name,
                    result.payload,
                    result.signal.cloned(),
                    result.source_dependencies.as_ref(),
                    self.step_context.turn.config.cwd.as_path(),
                    &environment.environment_id,
                )
            })
            .or_else(|| result.signal.cloned());
        collector.record_code_mode_result_for_call(
            Some(call_id),
            CodeModeToolResult {
                tool_name: &semantic_tool_name,
                signal: signal.as_ref(),
                ..result
            },
        );
        collector.record_accepted_deterministic_continuation_receipts(receipts);
    }

    pub(crate) async fn record_code_mode_failure(
        &self,
        (cell_id, call_id): (&str, &str),
        tool_name: &codex_tools::ToolName,
        payload: Option<&ToolPayload>,
        settlement: Option<&ToolDispatchSettlement>,
        failure_message: &str,
        failure: Option<&codex_protocol::tool_failure::ToolFailure>,
    ) {
        let Some(collector) = &self.sampling_request_signals else {
            return;
        };
        let parent = self
            .session
            .services
            .code_mode_service
            .cell_parent_call_id(&codex_code_mode::CellId::new(cell_id.to_string()));
        collector.record_code_mode_parent(cell_id, parent.as_deref());
        // A rejected payload never reached dispatch and cannot add a workspace
        // observation. For dispatched failures, use the same command-aware
        // classification as successful results (including known writers).
        let source_dependencies = match payload {
            None => None,
            Some(payload) => match classify_workspace_call_at_admission(
                tool_name.name.to_string(),
                payload.clone(),
                &self.step_context,
            )
            .await
            {
                Ok((classification, _)) => classification
                    .observes_workspace
                    .then_some(classification.source_dependencies),
                Err(_) => Some(Default::default()),
            },
        };
        let semantic_tool_name = self.semantic_tool_name(tool_name);
        if let Some(router) = self.step_context.tool_router() {
            collector.register_runtime_semantics(
                &semantic_tool_name,
                router.semantic_capabilities(tool_name),
            );
        }
        collector.record_code_mode_failure(
            cell_id,
            call_id,
            &semantic_tool_name,
            payload,
            source_dependencies,
            settlement,
            failure_message,
            failure,
        );
    }

    pub(super) fn is_native_file_read(&self, name: &codex_tools::ToolName) -> bool {
        name.namespace.is_none()
            && matches!(name.name.as_str(), "read_file" | "read_tool_output")
            && self.step_context.tool_router().is_some_and(|router| {
                router.classify_tool_name(&self.step_context.turn, name) == TypedToolClass::ReadSearch
            })
    }

    pub(crate) fn resolve_tool_call(&self, call: ToolCall) -> Result<ToolCall, FunctionCallError> {
        match self.step_context.tool_router() {
            Some(router) => router.resolve_tool_call(call).map(|resolved| resolved.into_parts().0),
            None => Ok(call),
        }
    }



    pub(crate) fn take_eager_read_eligibility_with_proof(
        &self,
        call: &ToolCall,
        earlier_calls_eligible: &mut bool,
        read_only: bool,
    ) -> bool {
        let typed_read = self.step_context.tool_router().is_some_and(|router| {
            matches!(
                router.classify_tool_name(self.step_context.turn.as_ref(), &call.tool_name),
                TypedToolClass::ReadSearch
            )
        });
        // Hooks can change a read into a writer. Such commands must wait for
        // ordinary dispatch, where the rewritten input is classified again.
        let safe_read = typed_read
            || (read_only
                && call.tool_name.namespace.is_none()
                && call.tool_name.name.as_str() == crate::tools::EXEC_COMMAND_TOOL_NAME
                && !self.pre_tool_use_hook_may_run(call));
        let parallel_read = safe_read
            && self
                .step_context
                .tool_router()
                .is_some_and(|router| router.tool_supports_parallel(call));
        let eligible = *earlier_calls_eligible && safe_read;
        // A serial read is still safe to overlap with the provider response.
        // Close the prefix after admitting it so later calls cannot overtake
        // the serial handler.
        *earlier_calls_eligible = eligible && parallel_read;
        eligible
    }



    pub(crate) fn create_tool_dispatch_timing(
        &self,
        item_accepted_at: TokioInstant,
        eager: bool,
    ) -> Arc<ToolDispatchTiming> {
        Arc::new(ToolDispatchTiming::new_with_turn_clock(
            Arc::clone(&self.step_context.turn.turn_timing_state),
            item_accepted_at,
            eager,
        ))
    }



    fn reject_unresolved_model_tool_call(
        &self,
        call: ToolCall,
        error: FunctionCallError,
        timing: Arc<ToolDispatchTiming>,
    ) -> ToolCallCompletion {
        use codex_protocol::tool_failure::ToolFailure;
        use codex_protocol::tool_failure::ToolFailureCode;

        let failure = match error {
            FunctionCallError::RespondToModel(message) => {
                ToolFailure::no_effects(ToolFailureCode::InvalidInput, message)
            }
            error => error.failure(),
        };
        self.reject_model_tool_call_before_dispatch(call, failure, "native_group_resolution", timing)
    }

    /// Code Mode is the only route to ordinary tools. The model may call only
    /// the core-owned top-level controls registered `DirectModelOnly` (`exec`,
    /// `wait`, user interaction and agent coordination). Any other model-origin
    /// call is refused here, before hooks, workspace admission or dispatch,
    /// and is never rerouted; its paired result says how to run it in `exec`.
    fn refuse_model_tool_call_outside_code_mode(
        &self,
        call: ToolCall,
        exposure: Option<crate::tools::registry::ToolExposure>,
        timing: Arc<ToolDispatchTiming>,
    ) -> ToolCallCompletion {
        use crate::tools::registry::ToolExposure;
        use codex_protocol::tool_failure::ToolFailure;
        use codex_protocol::tool_failure::ToolFailureCode;

        let name = call.tool_name.to_string();
        let nested = matches!(
            exposure,
            Some(ToolExposure::Direct | ToolExposure::Deferred)
        );
        let (message, next_action) = if nested {
            (
                format!(
                    "`{name}` is not a top-level tool, so nothing ran. Ordinary tools run only inside Code Mode: call `exec` and invoke it in the cell."
                ),
                format!(
                    "Call `exec` with `text(await resolve_tool({name:?})(args))`, passing the same arguments; use `resolve_tool({name:?}).description` there for its contract."
                ),
            )
        } else {
            (
                format!(
                    "`{name}` is not a top-level tool, so nothing ran. The model can call only `exec`, `wait` and the other tools listed in this request; ordinary tools run only inside Code Mode."
                ),
                "Call `exec` and use `ALL_TOOL_NAMES` or `resolve_tool(name)` in the cell to find the nested tool you need.".to_string(),
            )
        };
        let mut failure = ToolFailure::no_effects(ToolFailureCode::InvalidInput, message);
        failure.safe_next_actions = vec![next_action];
        failure.details = Some(serde_json::json!({
            "tool": name,
            "route": codex_code_mode::PUBLIC_TOOL_NAME,
            "registered_nested": nested,
        }));
        self.reject_model_tool_call_before_dispatch(call, failure, "code_mode_admission", timing)
    }

    /// Settles a model-origin call that was refused before admission: nothing
    /// started, the call keeps its paired result, and timing and repeated-call
    /// signals record the refusal like any other failed call.
    fn reject_model_tool_call_before_dispatch(
        &self,
        call: ToolCall,
        mut failure: codex_protocol::tool_failure::ToolFailure,
        phase: &'static str,
        timing: Arc<ToolDispatchTiming>,
    ) -> ToolCallCompletion {
        use codex_protocol::tool_failure::ToolDispatchState as FailureDispatchState;

        let _timing_guard = ToolCallTimingGuard::capture_for_turn(
            Arc::clone(&timing),
            Arc::clone(&self.step_context.turn.turn_timing_state),
            &self.session.thread_id,
            &self.step_context.turn.sub_id,
            &call,
            &ToolCallSource::Direct,
        );
        timing.mark_first_poll();

        failure.dispatch_state = Some(FailureDispatchState::NotAdmitted);
        if let Some(details) = failure
            .details
            .get_or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
        {
            details.insert("phase".into(), serde_json::json!(phase));
        }
        if let Some(collector) = &self.sampling_request_signals {
            // Key the rejected envelope separately from executable arguments.
            // An invalid top-level field (including `force_fresh`) is part of
            // the rejection, not a dispatch instruction. Preserve raw syntax
            // errors while canonically comparing JSON envelopes.
            let rejected_payload = match &call.payload {
                ToolPayload::Function { arguments } => {
                    let identity = match serde_json::from_str::<serde_json::Value>(arguments) {
                        Ok(envelope) => serde_json::json!([phase, envelope]),
                        Err(_) => serde_json::json!([format!("{phase}_invalid_json"), arguments]),
                    };
                    ToolPayload::Function {
                        arguments: identity.to_string(),
                    }
                }
                payload => payload.clone(),
            };
            // Record unchanged repeats without suppressing routing.
            let registration = collector.register_deterministic_tool_call_with_reuse(
                &call.tool_name,
                &rejected_payload,
                &call.call_id,
                crate::tools::registry::TerminalFailureReuse::Never,
            );
            collector.record_failure(
                registration.ordinal,
                &failure.message,
                false,
                None,
                Some(&failure),
            );
        }

        // A client `tool_search` output carries no message; the structured
        // refusal reaches the model as its bounded discovery diagnostic.
        let failure_detail = Self::search_failure_detail(
            &call,
            &FunctionCallError::Structured(Box::new(failure.clone())),
        );
        let response = Self::failure_response_for_message(&call, failure.model_message());
        timing.record_outcome("failure");
        timing.mark_output_collected();
        ToolCallCompletion {
            failure_detail,
            ..ToolCallCompletion::nonterminal(response)
        }
    }

    pub(crate) fn handle_model_tool_call_with_admission(
        self,
        call: ToolCall,
        cancellation_token: CancellationToken,
        timing: Arc<ToolDispatchTiming>,
        admission_hint: Option<(crate::tool_history::WorkspaceCallClassification, bool)>,
    ) -> impl std::future::Future<Output = Result<ToolCallCompletion, CodexErr>> {
        // Admit the exact registered outer control before resolving its operation.
        // A grouped control may select a private member; naming that member
        // directly does not confer the group's authority.
        let router = self.step_context.tool_router();
        let exposure = router.and_then(|router| router.tool_exposure(&call.tool_name));
        let Some(router) = router.filter(|_| {
            exposure == Some(crate::tools::registry::ToolExposure::DirectModelOnly)
        }) else {
            return Either::Left(std::future::ready(Ok(
                self.refuse_model_tool_call_outside_code_mode(call, exposure, timing),
            )));
        };
        let resolved = router.resolve_tool_call(call.clone());
        let resolved = match resolved {
            Ok(resolved) => resolved,
            Err(error) => {
                return Either::Left(std::future::ready(Ok(
                    self.reject_unresolved_model_tool_call(call, error, timing),
                )));
            }
        };
        // An eager classification of the group envelope is not evidence for
        // the selected operation. Reclassify its original argument contract.
        let admission_hint = if resolved.call() == &call { admission_hint } else { None };
        let call = resolved.call().clone();
        let tool_call_timing_guard = ToolCallTimingGuard::capture_for_turn(
            Arc::clone(&timing),
            Arc::clone(&self.step_context.turn.turn_timing_state),
            &self.session.thread_id,
            &self.step_context.turn.sub_id,
            &call,
            &ToolCallSource::Direct,
        );
        let tool_class = self
            .step_context
            .tool_router()
            .map_or(TypedToolClass::Unknown, |router| {
                router.classify_tool_name(self.step_context.turn.as_ref(), &call.tool_name)
            });
        let authoritative_direct_wait = matches!(&tool_class, TypedToolClass::AgentCommunication);
        let semantic_tool_name = self.semantic_tool_name(&call.tool_name);
        let passive_poll = self
            .step_context
            .tool_router()
            .is_some_and(|router| is_passive_workspace_poll(router, &call));
        let failure_reuse = self.step_context.tool_router().map_or(
            crate::tools::registry::TerminalFailureReuse::Never,
            |router| router.terminal_failure_reuse(&call.tool_name),
        );
        let signal_registration = self.sampling_request_signals.as_ref().map(|collector| {
            if let Some(router) = self.step_context.tool_router() {
                collector.register_runtime_semantics(
                    &semantic_tool_name,
                    router.semantic_capabilities(&call.tool_name),
                );
            }
            collector.register_deterministic_tool_call_with_reuse(
                &semantic_tool_name,
                &call.payload,
                &call.call_id,
                failure_reuse,
            )
        });
        let signal_collector = self.sampling_request_signals.clone();
        let gate_call = WorkspaceGateCall {
            tool_name: call.tool_name.to_string(),
            call_id: call.call_id.clone(),
        };
        Either::Right(WORKSPACE_GATE_CALL.scope(gate_call, crate::tools::tool_dispatch_trace::scope_tool_blocking_timing(Arc::clone(&timing), async move {
            self.ensure_execution_allowed().map_err(|error| CodexErr::Fatal(error.to_string()))?;
            timing.mark_first_poll();
            let _tool_call_timing_guard = tool_call_timing_guard;
            let command_dependencies_at_dispatch =
                refreshes_native_command_dependencies(semantic_tool_name.name.as_str());
            let (workspace_call_classification, read_only) = match admission_hint {
                Some(classification) => classification,
                None => classify_workspace_call_at_admission_with_scope(
                    call.tool_name.name.to_string(),
                    call.payload.clone(),
                    &self.step_context,
                    !command_dependencies_at_dispatch,
                ).await.map_err(|error| CodexErr::Fatal(format!(
                    "workspace admission analysis failed: {error}"
                )))?,
            };
            let workspace_call_classification = native_file_classification(
                workspace_call_classification, call.tool_name.name.as_str(), &call.payload,
                // Dispatch owns the one late native dependency refresh.
                &self.step_context, false,
            ).await.map_err(|error| CodexErr::Fatal(error.to_string()))?;
            let pre_tool_use_hook_may_run = self.pre_tool_use_hook_may_run(&call);
            if !pre_tool_use_hook_may_run
                && let Some(registration) = signal_registration.as_ref()
                && let Some(guard) = registration.suppressed_failure.as_ref()
            {
                let completion =
                    reused_failure_completion(&call, &guard.failure_fingerprint);
                timing.record_outcome("skipped");
                timing.mark_output_collected();
                if let Some(signal_collector) = signal_collector.as_ref() {
                    signal_collector.record_suppressed_failure(
                        registration.ordinal,
                        &guard.failure_fingerprint,
                    );
                }
                return Ok(completion);
            }

            if let Some(registration) = signal_registration.as_ref()
                && let Some(guard) = registration.blocked_wait_guard.as_ref()
                && let Some(snapshot) = crate::tools::handlers::multi_agents_v2::wait::inspect_authoritative_wait_snapshot(
                        self.session.as_ref(),
                        self.step_context.turn.as_ref(),
                        &guard.assignment_ids,
                    )
                    .await
            {
                if snapshot.owner == guard.owner
                    && snapshot.state_revision == guard.state_revision
                {
                    let response = suppressed_function_response(
                        &call.call_id,
                        serde_json::json!({
                            "kind": "authoritative_wait_suppression",
                            "disposition": "blocked",
                            "owner": guard.owner,
                            "state_revision": guard.state_revision,
                            "reason": "the exact authoritative wait remains blocked at the same owner revision; act on the blocker or report it",
                        })
                        .to_string(),
                    );
                    timing.record_outcome("skipped");
                    timing.mark_output_collected();
                    if let Some(signal_collector) = signal_collector.as_ref() {
                        signal_collector
                            .record_suppressed_result(registration.ordinal, &response);
                    }
                    return Ok(ToolCallCompletion {
                        failure_detail: None,
                        settled_for_interruption: false,
                        pending_continuation_ack: None,
                        // The owner revision proves this retry is redundant;
                        // it cannot terminate the caller or its other work.
                        required_terminal: None,
                        response,
                    });
                }
                if let Some(signal_collector) = signal_collector.as_ref() {
                    signal_collector
                        .clear_blocked_wait_guard(&guard.owner, &guard.state_revision);
                }
            }
            let signal_ordinal = signal_registration
                .as_ref()
                .map(|registration| registration.ordinal);
            let observes_workspace = workspace_call_classification.observes_workspace;
            // The dispatch lane fills this slot only after it owns the
            // repository lease. The outer direct-call path then retains
            // evidence registration without observing a pre-admission state.
            let workspace_evidence_baseline_slot = (observes_workspace || pre_tool_use_hook_may_run).then(|| {
                Arc::new(Mutex::new(None))
            });
            let history_gate_slot = (observes_workspace && !passive_poll)
                .then(|| Arc::new(Mutex::new(None)));
            let mutation_tracker = Arc::clone(&self.tracker);
            let error_call = call.clone();
            let owner_tool_name = call.tool_name.clone();
            let owner_payload = call.payload.clone();
            let direct_workspace_classifications =
                command_dependencies_at_dispatch.then(|| Arc::new(Mutex::new(None)));
            let evidence_timing = Arc::clone(&timing);
            let dispatch_state = Arc::new(ToolDispatchState::new());
            let future = self.clone().handle_tool_call_with_source_and_timing(
                Ok(resolved),
                ToolCallSource::Direct,
                cancellation_token,
                timing,
                ToolCallWorkspaceEvidenceContext {

                    projection_source_dependencies: None,
                    workspace_admission_hint: Some((workspace_call_classification.clone(), read_only)),
                    direct_workspace_classifications: direct_workspace_classifications.clone(),
                    baseline_slot: workspace_evidence_baseline_slot.clone(),
                    history_gate_slot: history_gate_slot.clone(),
                    admitted_revision: None,
                    dispatch_state: Some(Arc::clone(&dispatch_state)),
                },
            );
            let result = future.await;
            let (workspace_call_classification, rewritten_classification) =
                direct_workspace_classifications
                    .and_then(|slot| {
                        slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
                    })
                    .unwrap_or((workspace_call_classification, None));
            let mut history_gate = history_gate_slot.and_then(|slot| {
                slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
            });
            let captured_workspace_baseline = workspace_evidence_baseline_slot.and_then(|slot| {
                let mut slot = slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                slot.take()
            });
            let (workspace_revision_before, mutation_revision_before) =
                captured_workspace_baseline.unzip();
            evidence_timing.record_outcome(tool_dispatch_outcome_label(&result));
            evidence_timing.mark_output_collected();
            match result {
                Ok(mut response) => {
                    let captured_current = !response.workspace_source_invalidated;
                    let mutation_advanced = if let Some(before) = mutation_revision_before {
                        crate::tools::tool_dispatch_trace::observe_resource_wait(
                            "resource:diff_tracker",
                            mutation_tracker.lock(),
                        ).await.current_mutation_revision() > before
                    } else {
                        false
                    };
                    let outcome_context = response.outcome_context();
                    let mut original_signal = response.sampling_request_signal();
                    if let Some(revision) = mutation_revision_before {
                        original_signal.get_or_insert_with(|| serde_json::json!({}))
                            ["validation_mutation_revision"] = serde_json::json!(revision);
                    }
                    let signal = self.step_context.environments.primary()
                        .and_then(|environment| crate::session::turn_execution::validation_scope_signal(
                            &semantic_tool_name, &response.payload, original_signal.clone(),
                            response.source_dependencies.as_ref(),
                            self.step_context.turn.config.cwd.as_path(),
                            &environment.environment_id,
                        )).or(original_signal);
                    let required_terminal =
                        required_tool_terminal(&error_call, outcome_context, signal.as_ref());
                    let owner_key = response.deterministic_continuation_owner_key();
                    let mut pending_receipts = Vec::new();
                    let carried_identities = response.deterministic_continuation_receipts()
                        .iter()
                        .filter_map(codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt::runtime_identity)
                        .collect::<std::collections::HashSet<_>>();
                    if let Some(owner_key) = owner_key.as_deref() {
                        let mut continuations = self
                            .session
                            .services
                            .code_mode_service
                            .owner_drained_continuation_snapshot(owner_key);
                        // A clean cell already consumed these pages into its
                        // computed answer. Retain custody until admission, but
                        // do not reattach their raw pages to that same carrier.
                        continuations.retain(|continuation| continuation.receipt.runtime_identity()
                            .is_none_or(|identity| !carried_identities.contains(&identity)));
                        let accepted = response.merge_owner_drained_continuations(continuations);
                        if let Some(collector) = &signal_collector {
                            collector
                                .record_accepted_deterministic_continuation_receipts(&accepted);
                        }
                        pending_receipts.extend(accepted);
                    }
                    let receipts = response.deterministic_continuation_receipts();
                    if let Some(collector) = &signal_collector {
                        collector.record_accepted_deterministic_continuation_receipts(&receipts);
                    }
                    pending_receipts.extend(receipts);
                    let pending_continuation_ack = owner_key.as_ref()
                        .filter(|_| !pending_receipts.is_empty())
                        .map(|owner_key| crate::tools::code_mode::PendingContinuationAcknowledgment {
                            owner_key: owner_key.clone(),
                            receipts: pending_receipts,
                        });
                    let canonical_artifact_required = response.requires_canonical_artifact();
                    let rewritten = Some(&response.payload)
                        .filter(|payload| *payload != &owner_payload);
                    let executed_workspace_call_classification =
                        if let Some(classification) = rewritten_classification.filter(|_| rewritten.is_some()) {
                            classification
                        } else {
                            executed_workspace_classification(
                                &workspace_call_classification,
                                owner_tool_name.name.as_str(),
                                rewritten,
                                &self.step_context,
                            ).await.map_err(|error| CodexErr::Fatal(error.to_string()))?
                        };
                    let code_mode_exec = crate::tools::code_mode::is_exec_tool_name(&owner_tool_name);
                    let source_dependencies_override = owner_key.as_deref().and_then(|owner_key| {
                        signal_collector.as_ref().and_then(|collector| {
                            collector.code_mode_source_dependencies(owner_key)
                        })
                    })
                    .or_else(|| {
                        // A completed cell's nested observations are authoritative.
                        // Generic projection of the carrier cannot distinguish
                        // no repository reads from an unscoped repository read.
                        if code_mode_exec && owner_key.is_some() && signal_collector.is_some() {
                            None
                        } else {
                            response.projected_source_dependencies().cloned()
                        }
                    });
                    // Ordinary tool results install their canonical projection in the
                    // registry, where this phase is already recorded. Cancellation
                    // owns a synthesized terminal result and intentionally bypasses
                    // the remaining registry pipeline, so materializing its raw
                    // model-visible response is the projection boundary. The timing
                    // slot is write-once, preserving the registry measurement for
                    // ordinary results while closing the abort path's attribution.
                    let projection_started = Instant::now();

                    let failure_detail = response.result.model_delivery_unavailable().then(|| {
                        crate::tools::registry::model_delivery_unavailable_receipt(&error_call.call_id)
                    });
                    let handler_started = dispatch_state.handler_started();
                    let result_settlement = dispatch_state.result_settlement();
                    let settled_for_interruption = handler_started
                        && required_terminal.is_none()
                        && failure_detail.is_none()
                        && signal.as_ref().is_none_or(|signal| {
                            signal.get("post_tool_context_error").is_none()
                                && signal.get("required_accounting_error").is_none()
                        })
                        && settles_interrupted_tool_call(
                            &error_call,
                            result_settlement,
                            outcome_context.outcome,
                            !crate::tools::code_mode::is_orchestration_tool_name(&owner_tool_name)
                                || signal.as_ref().is_some_and(|signal| {
                                    signal[crate::tools::code_mode::INTERRUPTION_CHECKPOINT_SIGNAL] == true
                                }),
                        );
                    response.reconcile_settled_history_candidate(&self.session).await;
                    let producer_response = (signal_collector.is_some()
                        && signal_ordinal.is_some()
                        && response.operation_history.is_some())
                    .then(|| response.response_before_operation_history());
                    let response = response.into_response();
                    evidence_timing.record_output_projection(projection_started.elapsed());
                    // Code-mode carriers capture their baseline after the handler.
                    // Include that wait, not just the following registration, in
                    // the post-handler workspace-evidence phase.
                    let evidence_capture_started = Instant::now();
                    let (workspace_revision_before, evidence_classification) =
                        if code_mode_exec {
                            match source_dependencies_override.as_ref() {
                                Some(source_dependencies) => {
                                    let classification =
                                        crate::tool_history::WorkspaceCallClassification {
                                            observes_workspace: true,
                                            // A union of paths carries no completeness proof:
                                            // failed or unretained children can be absent from
                                            // the nested ledger. Exact children stay independently current.
                                            source_scope_complete: false,
                                            workspace_cwd: self
                                                .step_context
                                                .turn
                                                .config
                                                .cwd
                                                .clone()
                                                .to_path_buf(),
                                            source_dependencies: source_dependencies.clone(),
                                        };
                                    let baseline = WorkspaceEvidenceBaseline;
                                    (Some(baseline), classification)
                                }
                                None => {
                                    self.session
                                        .register_non_workspace_code_mode_call(
                                            error_call.call_id.clone(),
                                        )
                                        .await;
                                    (None, workspace_call_classification.clone())
                                }
                            }
                        } else {
                            let workspace_revision_before = workspace_revision_before.filter(|_| {
                                workspace_evidence_baseline_is_compatible(
                                    &workspace_call_classification,
                                    &executed_workspace_call_classification,
                                )
                            });
                            (
                                workspace_revision_before,
                                executed_workspace_call_classification,
                            )
                        };

                    let workspace_evidence_deferred = handler_started && if passive_poll {
                        Self::register_passive_poll_evidence(
                            &self.session, &self.step_context.turn, &response, workspace_revision_before,
                        ).await
                    } else { self.register_workspace_evidence_for_response(
                        &response,
                        workspace_revision_before,
                        (mutation_advanced, captured_current),
                        history_gate.take(),
                        source_dependencies_override,
                        &evidence_classification,
                    )
                    .await };
                    if evidence_classification.observes_workspace && !workspace_evidence_deferred {
                        evidence_timing
                            .record_workspace_evidence_after(evidence_capture_started.elapsed());
                    }
                    if let (Some(collector), Some(ordinal)) = (&signal_collector, signal_ordinal) {
                        collector.record_direct_wait_owner_result(
                            authoritative_direct_wait,
                            &semantic_tool_name,
                            &owner_payload,
                            signal.as_ref(),
                            &response,
                        );
                        collector.record_response_result(
                            ordinal,
                            outcome_context,
                            signal,
                            producer_response.as_ref().unwrap_or(&response),
                            canonical_artifact_required,
                            result_settlement,
                        );
                    }
                    Ok(ToolCallCompletion {
                        response,
                        failure_detail,
                        required_terminal,
                        settled_for_interruption,
                        pending_continuation_ack,
                    })
                }
                Err(FunctionCallError::Fatal(message)) => {
                    if let (Some(collector), Some(ordinal)) = (&signal_collector, signal_ordinal) {
                        collector.record_failure(
                            ordinal, &format!("fatal:{message}"), true, None, None,
                        );
                    }
                    Err(CodexErr::Fatal(message))
                }
                Err(other) => {
                    let terminal_cause = required_tool_error_terminal_cause(&other);
                    let handler_started = dispatch_state.handler_started();
                    let error_settlement = dispatch_state.error_settlement();
                    let settled_for_interruption = handler_started
                        && terminal_cause.is_none()
                        && settles_interrupted_tool_call(
                            &error_call,
                            error_settlement,
                            ToolOutputOutcome::Failure,
                            !crate::tools::code_mode::is_orchestration_tool_name(&owner_tool_name),
                        );
                    let mutation_advanced = if let Some(before) = mutation_revision_before {
                        crate::tools::tool_dispatch_trace::observe_resource_wait(
                            "resource:diff_tracker",
                            mutation_tracker.lock(),
                        ).await.current_mutation_revision() > before
                    } else {
                        false
                    };
                    if let (Some(collector), Some(ordinal)) = (&signal_collector, signal_ordinal) {
                        let owner_failure = other.failure();
                        collector.record_failure(
                            ordinal,
                            &owner_failure.model_message(),
                            terminal_cause.is_some(),
                            error_settlement,
                            Some(&owner_failure),
                        );
                    }
                    let failure_detail = Self::search_failure_detail(&error_call, &other);
                    let terminal_reason = other.failure().message;
                    let response = Self::failure_response(error_call.clone(), other);
                    let evidence_capture_started = Instant::now();
                    let workspace_evidence_deferred = handler_started && if passive_poll {
                        Self::register_passive_poll_evidence(
                            &self.session, &self.step_context.turn, &response, workspace_revision_before,
                        ).await
                    } else { self.register_workspace_evidence_for_response(
                        &response,
                        workspace_revision_before,
                        (mutation_advanced, false),
                        history_gate.take(),
                        None,
                        &workspace_call_classification,
                    )
                    .await };
                    if observes_workspace && !workspace_evidence_deferred {
                        evidence_timing
                            .record_workspace_evidence_after(evidence_capture_started.elapsed());
                    }
                    Ok(ToolCallCompletion {
                        response,
                        failure_detail,
                        settled_for_interruption,
                        pending_continuation_ack: None,
                        required_terminal: terminal_cause.map(|cause| RequiredToolTerminal {
                            call_id: error_call.call_id,
                            cause,
                            message: format!(
                                "required tool `{}` {}: {terminal_reason}",
                                error_call.tool_name,
                                match cause {
                                    RequiredToolTerminalCause::Blocked => "blocked",
                                    RequiredToolTerminalCause::Failure => "failed",
                                                            }
                            ),
                        }),
                    })
                }
            }
        }))
        .in_current_span())
    }


    pub(crate) fn handle_tool_call_with_admitted_revision(
        self,
        call: ToolCall,
        source: ToolCallSource,
        cancellation_token: CancellationToken,
        admitted_revision: Option<Arc<Mutex<Option<u64>>>>,
        workspace_evidence_baseline_slot: Option<WorkspaceEvidenceBaselineSlot>,
        dispatch_state: Arc<ToolDispatchState>,
    ) -> impl std::future::Future<Output = Result<AnyToolResult, FunctionCallError>> {
        let timing = Arc::new(ToolDispatchTiming::new_with_turn_clock(
            Arc::clone(&self.step_context.turn.turn_timing_state),
            TokioInstant::now(),
            /*eager*/ false,
        ));
        let accepted = if let ToolCallSource::CodeMode { parent_call_id, .. } = &source {
            self.step_context.turn.tool_call_acceptance.try_accept(|| {
                self.step_context
                    .turn
                    .turn_timing_state
                    .try_record_accepted_tool_call(
                        &call.call_id,
                        timing.execution_id(),
                        TurnTimingToolCallSource::CodeMode,
                        parent_call_id.as_deref(),
                        call.tool_name.name.as_str(),
                    )
            })
        } else {
            self.step_context.turn.tool_call_acceptance.try_accept(|| {
                self.step_context
                    .turn
                    .turn_timing_state
                    .try_record_accepted_tool_call(
                        &call.call_id,
                        timing.execution_id(),
                        TurnTimingToolCallSource::Direct,
                        None,
                        call.tool_name.name.as_str(),
                    )
            })
        };
        async move {
            if !accepted {
                return Err(FunctionCallError::Fatal(format!(
                    "refusing nested tool call `{}` after terminal acceptance was sealed or tool-call capacity was exhausted",
                    call.call_id
                )));
            }
            let tool_call_timing_guard = ToolCallTimingGuard::capture_for_turn(
                Arc::clone(&timing),
                Arc::clone(&self.step_context.turn.turn_timing_state),
                &self.session.thread_id,
                &self.step_context.turn.sub_id,
                &call,
                &source,
            );
            timing.mark_first_poll();
            let _tool_call_timing_guard = tool_call_timing_guard;
            let resolved = self.step_context.tool_router().ok_or_else(|| {
                FunctionCallError::Fatal("step tool router was not finalized before tool execution".into())
            }).and_then(|router| router.resolve_tool_call(call));
            let result = self
                .handle_tool_call_with_source_and_timing(
                    resolved,
                    source,
                    cancellation_token,
                    Arc::clone(&timing),
                    ToolCallWorkspaceEvidenceContext {
                        admitted_revision,
                        baseline_slot: workspace_evidence_baseline_slot,
                        dispatch_state: Some(dispatch_state),
                        ..Default::default()
                    },
                )
                .await;
            timing.record_outcome(tool_dispatch_outcome_label(&result));
            // Own the returned-result boundary here. Inner dispatch marks the
            // ordinary handler path, but cancellation and future early-return
            // paths must record collection before this lifecycle guard drops.
            timing.mark_output_collected();
            result
        }
    }

    fn handle_tool_call_with_source_and_timing(
        self,
        call: Result<crate::tools::router::ResolvedToolCall, FunctionCallError>,
        source: ToolCallSource,
        cancellation_token: CancellationToken,
        timing: Arc<ToolDispatchTiming>,
        workspace_evidence: ToolCallWorkspaceEvidenceContext,
    ) -> impl std::future::Future<Output = Result<AnyToolResult, FunctionCallError>> {
        let ToolCallWorkspaceEvidenceContext {

            projection_source_dependencies,
            workspace_admission_hint,
            direct_workspace_classifications,
            baseline_slot: workspace_evidence_baseline_slot,
            history_gate_slot,
            admitted_revision,
            dispatch_state,
        } = workspace_evidence;
        if let Err(error) = self.ensure_execution_allowed() {
            return Either::Left(std::future::ready(Err(error)));
        }
        let Some(router) = self.step_context.tool_router() else {
            return Either::Left(std::future::ready(Err(FunctionCallError::Fatal(
                "step tool router was not finalized before tool execution".to_string(),
            ))));
        };
        let (call, deferred_name) = match call {
            Ok(call) => call.into_parts(),
            Err(error) => return Either::Left(std::future::ready(Err(error))),
        };
        let supports_parallel = router.tool_supports_parallel(&call);
        let wait_for_runtime_cancellation = router.tool_waits_for_runtime_cancellation(&call);
        let cleanup_deadline = router.tool_cancellation_cleanup_deadline(&call);
        let owns_unified_exec_processes = router.tool_owns_unified_exec_processes(&call);
        let requires_commit_barrier = router.tool_cancellation_requires_commit_barrier(&call);
        // A runtime that guarantees this payload observational leaves nothing to
        // roll back when cancelled. Process owners and state commits keep their
        // own recovery facts.
        let observational_call = router.permits_shared_workspace_observation(&call)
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
        let router = Arc::clone(router);
        let session = Arc::clone(&self.session);
        let step_context = Arc::clone(&self.step_context);
        let turn = Arc::clone(&step_context.turn);
        let tracker = Arc::clone(&self.tracker);
        let lock = Arc::clone(&self.parallel_execution);
        let global_gate_holders = Arc::clone(&self.global_gate_holders);
        let workspace_execution = Arc::clone(&self.workspace_execution);
        // The caller-facing token selects terminal ownership here. Handlers
        // receive a separate token so they cannot observe cancellation and
        // publish a competing terminal result before this boundary claims the
        // abort. Runtimes that need cooperative cleanup are notified only
        // after the abort owns the terminal outcome.
        let runtime_cancellation_token = CancellationToken::new();
        let invocation_cancellation_token = runtime_cancellation_token.clone();
        let started = TokioInstant::now();
        let abort_session = Arc::clone(&session);
        let abort_source = source.clone();
        // Direct calls own evidence registration in the outer response path,
        // where code-mode dependency overrides are also available. Nested
        // code-mode calls have no such outer layer and register here.
        let model_issued = matches!(&source, ToolCallSource::Direct);
        let abort_turn = Arc::clone(&turn);
        let dispatch_state = dispatch_state.unwrap_or_else(|| Arc::new(ToolDispatchState::new()));
        let deadline_gate = source.nested_deadline().is_some()
            .then(|| Arc::new(OnceLock::<Arc<WorkspaceGateGuard>>::new()));
        // Shared calls also need exact effective-input identity for timeout recovery.
        // A guaranteed observational read has separate evidence of retry safety.
        if deadline_gate.is_some() && !observational_call {
            dispatch_state.retain_nested_deadline_attempt();
        }
        let dispatch_deadline_gate = deadline_gate.clone();
        let admission_dispatch_state = Arc::clone(&dispatch_state);
        let router_dispatch_state = Arc::clone(&dispatch_state);
        let post_dispatch_state = Arc::clone(&dispatch_state);
        let dispatch_call = call.clone();
        let dispatch_tool_name = call.tool_name.name.clone();
        let evidence_call = call.clone();
        let native_additions = router.native_addition_paths(&evidence_call);
        let workspace_capable = crate::tool_history::tool_observes_workspace(
            router
                .semantic_tool_name(&evidence_call.tool_name)
                .name
                .as_str(),
        ) || native_additions.is_some();
        let canonical_workspace_resources = Arc::clone(&self.canonical_workspace_resources);
        let code_mode_user_intent = self.code_mode_user_intent.clone();
        let tracks_workspace = workspace_capable
            || !supports_parallel
            || router.delegates_workspace_admission(&evidence_call);
        let evidence_tracker = Arc::clone(&tracker);

        let dispatch_span = trace_span!(
            "dispatch_tool_call_with_terminal_outcome",
            otel.name = %call.tool_name,
            tool_name = %call.tool_name,
            call_id = call.call_id.as_str(),
            aborted = false,
        );
        let abort_dispatch_span = dispatch_span.clone();
        let cancellation_timing = Arc::clone(&timing);
        let abort_invocation = ToolInvocation {
            session: Arc::clone(&abort_session),
            step_context: Arc::clone(&step_context),
            cancellation_token: cancellation_token.clone(),
            tracker: Arc::clone(&tracker),
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            source: abort_source.clone(),
            payload: call.payload.clone(),
        };

        // Dropping the response waiter must enter the same supervised cancellation
        // path as explicit cancellation. A child token isolates it from sibling calls.
        let cancellation_token = cancellation_token.child_token();
        let caller_drop = cancellation_token.clone().drop_guard();
        let admission_cancellation_token = cancellation_token.clone();
        let mut commit_guard = (owns_unified_exec_processes
            || requires_commit_barrier
            || retains_cancelled_cell_output)
            .then(|| self.session.retain_tool_dispatch_commit());
        let terminal_tasks = self.session.terminal_tasks.clone();

        let measurement_timing = Arc::clone(&timing);
        let measurement_turn = Arc::clone(&turn);
        let measurement_call_id = call.call_id.clone();
        let measurement_tool_name = call.tool_name.to_string();
        let hook_effects = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let dispatch_hook_effects = Arc::clone(&hook_effects);
        let mut dispatch_handle: AbortOnDropHandle<Result<AnyToolResult, FunctionCallError>> =
            AbortOnDropHandle::new(tokio::spawn(TOOL_HOOK_EFFECTS.scope(dispatch_hook_effects, crate::tools::tool_dispatch_trace::scope_tool_blocking_timing(Arc::clone(&timing), Box::pin(async move {
                // Reserve before hooks or any workspace gate; cancellation drops the permit.
                drop(session.services.elicitations.reserve_dispatch().await);
                let admission_tool_name = router.semantic_tool_name(&dispatch_call.tool_name);
                let reused_admission_hint = workspace_admission_hint.is_some();
                let (admission, mut read_only) = match workspace_admission_hint {
                    Some(classification) => classification,
                    None => classify_workspace_call_at_admission(
                        admission_tool_name.name.to_string(),
                        dispatch_call.payload.clone(),
                        &step_context,
                    )
                    .await
                    .map_err(|error| {
                        FunctionCallError::Fatal(format!(
                            "workspace admission analysis failed: {error}"
                        ))
                    })?,
                };
                let admission = native_file_classification(
                    admission,
                    admission_tool_name.name.as_str(),
                    &dispatch_call.payload,
                    &step_context,
                    reused_admission_hint,
                ).await?;
                let (workspace_admission_classification, workspace_call_classification) =
                    workspace_tool_call_classifications_for_dispatch(
                        &source,
                        admission_tool_name.name.as_str(),
                        &dispatch_call.payload,
                        &step_context,
                        Some(admission),
                    );
                if let Some(slot) = &direct_workspace_classifications {
                    *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some((workspace_admission_classification.clone(), None));
                }
                let projection_source_dependencies = projection_source_dependencies.or_else(|| {
                    workspace_admission_classification.observes_workspace.then(|| {
                        workspace_admission_classification.source_dependencies.clone()
                    })
                });
                let (dispatch_call, hook_notice) = PRE_HOOK_DISPATCH.scope((), HOOK_USER_INTENT
                    .scope(
                        code_mode_user_intent.clone(),
                        scope_tool_dispatch_timing(
                            Arc::clone(&timing),
                            router.prepare_hook_input(ToolInvocation {
                                session: Arc::clone(&session),
                                step_context: Arc::clone(&step_context),
                                // Queued hooks belong to pre-admission caller lifetime.
                                // Once entered, run_workspace_hook retains their effects.
                                cancellation_token: admission_cancellation_token.clone(),
                                tracker: Arc::clone(&tracker),
                                call_id: dispatch_call.call_id,
                                tool_name: dispatch_call.tool_name,
                                source: source.clone(),
                                payload: dispatch_call.payload,
                            }),
                        ),
                    ))
                    .await?;
                let mut pending_dispatch = Some(session.services.elicitations.reserve_dispatch().await);
                let hook_rewrote_input = hook_notice.is_some();
                let evidence_call = dispatch_call.clone();
                let admission_tool_name = router.semantic_tool_name(&dispatch_call.tool_name);
                let (workspace_admission_classification, workspace_call_classification) =
                    if hook_rewrote_input {
                        let (classification, rewritten_read_only) =
                            classify_workspace_call_at_admission(
                                admission_tool_name.name.to_string(),
                                dispatch_call.payload.clone(),
                                &step_context,
                            )
                            .await
                            .map_err(|error| {
                                FunctionCallError::Fatal(format!(
                                    "rewritten workspace admission analysis failed: {error}"
                                ))
                            })?;
                        // A hook may turn a read into a writer. Never retain
                        // the original payload's admission proof after rewriting.
                        read_only = rewritten_read_only;
                        let classification = native_file_classification(
                            classification,
                            admission_tool_name.name.as_str(),
                            &dispatch_call.payload,
                            &step_context,
                            false,
                        ).await?;
                        workspace_tool_call_classifications_for_dispatch(
                            &source,
                            admission_tool_name.name.as_str(),
                            &dispatch_call.payload,
                            &step_context,
                            Some(classification),
                        )
                    } else {
                        (
                            workspace_admission_classification,
                            workspace_call_classification,
                        )
                    };
                let projection_source_dependencies = if hook_rewrote_input {
                    if let Some(slot) = &direct_workspace_classifications
                        && let Some((_, rewritten)) =
                            slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_mut()
                    {
                        *rewritten = Some(workspace_admission_classification.clone());
                    }
                    workspace_admission_classification.observes_workspace.then(|| {
                        workspace_admission_classification.source_dependencies.clone()
                    })
                } else {
                    projection_source_dependencies
                };
                let native_additions = if hook_rewrote_input {
                    router.native_addition_paths(&evidence_call)
                } else {
                    native_additions
                };
                timing.record_boundary(ToolLifecycleBoundary::ResourceResolutionStart);
                let resource_key = workspace_resource_key_for_admission(
                    &workspace_admission_classification,
                    &canonical_workspace_resources,
                    supports_parallel,
                    workspace_capable,
                    native_workspace_analysis_cwd(&step_context, &dispatch_call.payload).is_some()
                        || (native_additions.as_ref().is_some_and(|paths| !paths.is_empty())
                            && native_footprint_custody(&step_context, &dispatch_call.payload)),
                )
                .await;
                let additions = if let (Some(root), Some(paths), Some(environment)) = (
                    resource_key.as_ref(),
                    native_additions.as_ref(),
                    step_context.environments.primary(),
                ) {
                    if environment.native_cwd().as_path() == turn.config.cwd.as_path()
                    {
                        crate::scoped_workspace_gate::NativeAdditions::resolve(
                            root,
                            turn.config.cwd.as_path(),
                            paths,
                        )
                        .await
                    } else {
                        None
                    }
                } else {
                    None
                };
                let supports_parallel =
                    supports_parallel && (native_additions.is_none() || additions.is_some());
                timing.record_boundary(ToolLifecycleBoundary::ResourceResolutionEnd);
                let passive_poll = is_passive_workspace_poll(&router, &evidence_call);
                let post_hook_may_run = router.post_tool_use_hook_may_run(&ToolInvocation {
                    session: Arc::clone(&session),
                    step_context: Arc::clone(&step_context),
                    cancellation_token: invocation_cancellation_token.clone(),
                    tracker: Arc::clone(&tracker),
                    call_id: dispatch_call.call_id.clone(),
                    tool_name: dispatch_call.tool_name.clone(),
                    source: source.clone(),
                    payload: dispatch_call.payload.clone(),
                });
                let hook_lease = if post_hook_may_run
                    && !passive_poll
                    && !router.delegates_workspace_admission(&evidence_call)
                {
                    Some(Arc::new(session.services.elicitations.acquire_while_dispatch_clear(
                        &mut pending_dispatch,
                        || acquire_non_cohort_workspace_gate(
                            Arc::clone(&lock).write_owned(),
                            &turn.turn_timing_state,
                            &global_gate_holders,
                        ),
                    ).await))
                } else {
                    None
                };
                let mut workspace_admission = workspace_admission_plan(
                    router.delegates_workspace_admission(&evidence_call)
                        || router.is_workspace_independent(&evidence_call),
                    router.permits_shared_workspace_observation(&evidence_call)
                        // Reuse the shell-aware proof already needed for eager
                        // dispatch. A public name alone cannot opt a custom
                        // handler into shared execution.
                        || (read_only
                            && router.semantic_capabilities(&evidence_call.tool_name).native_command),
                    &workspace_admission_classification,
                    resource_key,
                    supports_parallel,
                    workspace_capable,
                );
                workspace_admission.native_additions = additions;
                // Passive process observations serialize at the handle's interaction lock.
                // Share only with readers; a possible completion hook still needs exclusion.
                // The same shell-aware read-only proof that grants shared
                // known-root admission also joins the unknown-root read cohort,
                // so read-only commands outside a repository no longer take the
                // global exclusive gate one at a time. Writers still exclude them.
                workspace_admission.native_read_cohort = !post_hook_may_run
                    && (passive_poll || (matches!(
                        evidence_call.tool_name.name.as_str(),
                        "read_file" | "list_files"
                    )
                    && router.permits_shared_workspace_observation(&evidence_call)
                    && workspace_admission_classification.source_scope_complete
                    && !workspace_admission_classification.source_dependencies.is_empty())
                    || (read_only
                        && router.semantic_capabilities(&evidence_call.tool_name).native_command));
                if tracks_workspace {
                    // Like the gates: an uncontended acquisition is not
                    // contention, even when Tokio's coop budget defers lock().
                    let immediate = tracker.try_lock();
                    let waits = immediate.is_err();
                    timing.record_boundary_with_live_gate(ToolLifecycleBoundary::DiffTrackerWaitStart, waits);
                    let mut guard = if let Ok(guard) = immediate {
                        guard
                    } else {
                        crate::tools::tool_dispatch_trace::observe_resource_wait(
                            "resource:diff_tracker", tracker.lock(),
                        ).await
                    };
                    if read_only
                        && router
                            .semantic_capabilities(&evidence_call.tool_name)
                            .native_command
                    {
                        guard.record_read_only_command_call(&evidence_call.call_id);
                    }
                    drop(guard);
                    timing.record_boundary_with_live_gate(ToolLifecycleBoundary::DiffTrackerWaitEnd, waits);
                }
                let enters_workspace_gate = hook_lease.is_none() && !workspace_admission.bypass_outer_gate;
                timing.record_boundary_with_live_gate(ToolLifecycleBoundary::WorkspaceGateWaitStart, enters_workspace_gate);
                let mut gate_guard = if let Some(lease) = &hook_lease {
                    Some(WorkspaceGateGuard::HookExclusive {
                        _guard: Arc::clone(lease),
                    })
                } else if workspace_admission.bypass_outer_gate {
                    None
                } else {
                    // If a hold interrupts a queued scoped acquisition, retry
                    // conservatively under the global gate after release. The
                    // hook has already run and must never be replayed.
                    let fallback_admission = WorkspaceAdmissionPlan {
                        native_additions: None,
                        native_read_cohort: false,
                        bypass_outer_gate: false,
                        resource_key: None,
                        shared_resource: false,
                        supports_parallel: false,
                        workspace_capable: true,
                    };
                    let mut first_admission = Some(workspace_admission);
                    Some(
                        match session.services.elicitations.acquire_while_dispatch_clear(
                            &mut pending_dispatch,
                            || acquire_workspace_gate_for_call(
                                Arc::clone(&lock),
                                Arc::clone(&workspace_execution),
                                first_admission.take().unwrap_or(WorkspaceAdmissionPlan {
                                    native_additions: None,
                                    native_read_cohort: fallback_admission.native_read_cohort,
                                    bypass_outer_gate: fallback_admission.bypass_outer_gate,
                                    resource_key: None,
                                    shared_resource: fallback_admission.shared_resource,
                                    supports_parallel: fallback_admission.supports_parallel,
                                    workspace_capable: fallback_admission.workspace_capable,
                                }),
                                &turn.turn_timing_state,
                                &global_gate_holders,
                                &dispatch_call,
                                &source,
                            ),
                        )
                            .await
                        {
                            Ok(guard) => guard,
                            Err(result) => {
                                timing.record_boundary(ToolLifecycleBoundary::WorkspaceGateWaitEnd);
                                timing.mark_output_collected();
                                // Complete without entering the handler or invoking
                                // storage/hooks that could consume the relay margin.
                                if !admission_dispatch_state.try_admit() {
                                    return std::future::pending().await;
                                }
                                admission_dispatch_state.try_complete();
                                return Ok(AnyToolResult {
                                    workspace_source_invalidated: false,
                                    call_id: dispatch_call.call_id,
                                    payload: dispatch_call.payload,
                                    operation_history: None,
                                    // Return failure as data, never a rejected JS
                                    // promise that could cancel sibling calls.
                                    result: crate::tools::context::boxed_tool_output(
                                        codex_tools::JsonToolOutput::with_success(
                                            serde_json::json!({
                                                "kind": "workspace_gate_timeout",
                                                "did_run": false,
                                                "execution_state": "not_started",
                                                "process_exited": false,
                                                "exit_code": null,
                                                "output_complete": false,
                                                "output_reduced": false,
                                                "raw_output_artifact_retention_limit_hit": false,
                                                "output": result.0,
                                            }),
                                            Some(false),
                                        )
                                        .with_code_mode_failure_as_data(),
                                    ),
                                    model_projection: None,
                                    source_dependencies: None,
                                    code_mode_feedback: Vec::new(),
                                    provider_read_offer_eligible: false,
                                });
                            }
                        },
                    )
                };
                timing.record_boundary_with_live_gate(ToolLifecycleBoundary::WorkspaceGateWaitEnd, enters_workspace_gate);
                if admission_cancellation_token.is_cancelled()
                    || !admit_code_mode_user_intent(
                        &session,
                        code_mode_user_intent.as_ref(),
                        || admission_dispatch_state.try_admit(),
                    )?
                {
                    // The cancellation owner won the admission race. Release
                    // any newly acquired guard without entering the handler;
                    // the outer task immediately aborts this pending future and
                    // emits the single terminal lifecycle result.
                    drop(gate_guard);
                    return std::future::pending().await;
                }
                // Retain the existing exclusive lease through a nested
                // deadline's journal write, even if cleanup releases the
                // handler task first. Do not change shared/bypassed admission.
                if let Some(slot) = dispatch_deadline_gate
                    && gate_guard.as_ref().is_some_and(|guard| {
                        guard.is_globally_exclusive() || guard.holds_native_footprint()
                    })
                {
                    let guard = Arc::new(gate_guard.take().unwrap_or_else(|| unreachable!("exclusive gate missing")));
                    let _ = slot.set(Arc::clone(&guard));
                    gate_guard = Some(WorkspaceGateGuard::NestedDeadline { _guard: guard });
                }
                // Gate admission is distinct from authorization and actual
                // handler entry; keep each boundary independently observable.
                timing.mark_parallel_gate_admitted();
                turn.turn_timing_state
                    .record_tool_gate_admitted(dispatch_tool_name.as_str());
                crate::session::turn::reconcile_turn_progress_event(
                    &turn.turn_timing_state,
                    1,
                    "tool request admitted",
                );
                let _model_tool_gate_timing_guard =
                    ModelToolGateTimingGuard::admitted(&turn.turn_timing_state, model_issued);
                let _active_tool_guard = LifecycleCounterGuard::increment(
                    &turn.turn_timing_state,
                    LifecycleCounter::ActiveTool,
                );

                let evidence_capture_classification = workspace_call_classification
                    .as_ref()
                    .or_else(|| {
                        workspace_evidence_baseline_slot
                            .as_ref()
                            .map(|_| &workspace_admission_classification)
                    })
                    .filter(|classification| classification.observes_workspace);
                let baseline_ready = CancellationToken::new();
                let overlap_baseline = router.prepares_during_workspace_baseline(&dispatch_call);
                let baseline_capture = async {
                    let prefetched_workspace_evidence =
                        if evidence_capture_classification.is_some() {
                            // The repository lease must precede baseline work. A queued
                            // call must neither spend Git/disk resources nor carry an
                            // observation made before its execution boundary.
                            let immediate = evidence_tracker.try_lock();
                            let waits = immediate.is_err();
                            timing.record_boundary_with_live_gate(ToolLifecycleBoundary::EvidenceTrackerWaitStart, waits);
                            let admitted_mutation_revision =
                                if let Ok(guard) = immediate {
                                    guard.current_mutation_revision()
                                } else {
                                    crate::tools::tool_dispatch_trace::observe_resource_wait(
                                        "resource:evidence_tracker", evidence_tracker.lock(),
                                    ).await.current_mutation_revision()
                                };
                            if let Some(slot) = admitted_revision.as_ref() {
                                *slot
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Some(admitted_mutation_revision);
                            }
                            timing.record_boundary_with_live_gate(ToolLifecycleBoundary::EvidenceTrackerWaitEnd, waits);
                            let evidence_capture_started = Instant::now();
                            let baseline = WorkspaceEvidenceBaseline;
                            let capture_duration = evidence_capture_started.elapsed();
                            timing.record_workspace_evidence_before(capture_duration);
                            timing.record_workspace_evidence_before_attribution(false, Vec::new());
                            if let Some(slot) = workspace_evidence_baseline_slot.as_ref() {
                                // Nested dispatch still owns history evidence. Exporting
                                // replay proof must not consume its pre-read baseline.
                                let nested_baseline = (!model_issued)
                                    .then(|| (baseline.clone(), admitted_mutation_revision));
                                *slot
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Some((baseline, admitted_mutation_revision));
                                nested_baseline
                            } else {
                                Some((baseline, admitted_mutation_revision))
                            }
                        } else {
                            None
                        };
                    baseline_ready.cancel();
                    prefetched_workspace_evidence
                };

                let projection_source_dependencies = projection_source_dependencies
                    .or_else(|| {
                        workspace_call_classification
                            .as_ref()
                            .filter(|classification| classification.observes_workspace)
                            .map(|classification| classification.source_dependencies.clone())
                    })
                    .or_else(|| {
                        evidence_capture_classification
                            .map(|classification| classification.source_dependencies.clone())
                    });

                // Keep the handler future out of every task-local/join wrapper's
                // inline state; large handler variants otherwise exhaust a worker stack.
                let Some(pending_dispatch) = pending_dispatch else {
                    unreachable!("dispatch reservation missing");
                };
                let dispatch = Box::pin(crate::elicitation::scope_pending_dispatch(
                    pending_dispatch,
                    router.dispatch_tool_call_with_terminal_outcome(
                        Arc::clone(&session),
                        Arc::clone(&step_context),
                        invocation_cancellation_token,
                        tracker,
                        dispatch_call,
                        deferred_name,
                        source,
                        router_dispatch_state,
                    ),
                ))
                .instrument(dispatch_span.clone());
                let dispatch =
                    crate::tools::registry::with_prepared_hook_input(hook_notice, dispatch);

                let dispatch = HOOK_WORKSPACE_LEASE.scope(hook_lease, dispatch);
                let dispatch = WORKSPACE_BASELINE_READY.scope(
                    baseline_ready.clone(),
                    scope_tool_dispatch_timing(
                        Arc::clone(&timing),
                        crate::tools::registry::with_precomputed_projection_source_dependencies(
                            projection_source_dependencies,
                            dispatch,
                        ),
                    ),
                );
                // Both futures stay owned by the supervised dispatch. The
                // repository lease still precedes capture, and opted-in handlers
                // wait at their read/effect boundary, not before pure preparation.
                let (prefetched_workspace_evidence, mut result) =
                    if overlap_baseline && !passive_poll {
                        tokio::join!(baseline_capture, dispatch)
                    } else {
                        let baseline = baseline_capture.await;
                        if passive_poll {
                            // Retain admission ordering, not a claim that later process
                            // output observes this epoch. Its evidence stays unverified.
                            drop(gate_guard.take());
                        }
                        (baseline, dispatch.await)
                    };
                let evidence_revision_before =
                    prefetched_workspace_evidence.map(|(baseline, _)| baseline);
                timing.mark_output_collected();
                if post_dispatch_state.is_aborted() {
                    return result;
                }
                let successful = result.as_ref().is_ok_and(|result| {
                    result.outcome_for_logging() == codex_tools::ToolOutputOutcome::Success
                });
                turn.turn_timing_state
                    .record_tool_completion(dispatch_tool_name.as_str(), successful);
                let evidence_classification = match workspace_call_classification.as_ref() {
                    Some(classification) => Some(
                        executed_workspace_classification(
                            classification,
                            admission_tool_name.name.as_str(),
                            result
                                .as_ref()
                                .ok()
                                .map(|result| &result.payload)
                                .filter(|payload| *payload != &evidence_call.payload),
                            &step_context,
                        )
                        .await?,
                    ),
                    None => None,
                };
                if let (Some(classification), Ok(result)) =
                    (evidence_classification.as_ref(), result.as_mut())
                {
                    result.source_dependencies = classification.observes_workspace.then(|| {
                        result
                            .projected_source_dependencies()
                            .cloned()
                            .unwrap_or_else(|| classification.source_dependencies.clone())
                    });
                }
                let source_dependencies_override = result
                    .as_ref()
                    .ok()
                    .and_then(|result| result.projected_source_dependencies().cloned());
                let captured_current = result.as_ref().is_ok_and(|result| !result.workspace_source_invalidated);
                let evidence_revision_before = evidence_revision_before.filter(|_| {
                    workspace_call_classification
                        .as_ref()
                        .zip(evidence_classification.as_ref())
                        .is_some_and(|(original, executed)| {
                            workspace_evidence_baseline_is_compatible(original, executed)
                        })
                });
                if post_dispatch_state.handler_started()
                    && let Some(classification) = evidence_classification
                        .as_ref()
                        .filter(|classification| classification.observes_workspace)
                {
                    // Direct calls register in their outer response owner, and
                    // non-workspace calls have no evidence consumer at all.
                    let evidence_response = match result.as_ref() {
                        Ok(result) => Some(result.response()),
                        Err(FunctionCallError::Fatal(_)) => None,
                        Err(err) => Some(Self::failure_response_for_message(
                            &evidence_call,
                            err.to_string(),
                        )),
                    };
                    let Some(response) = evidence_response.as_ref() else {
                        drop(gate_guard);
                        return result;
                    };
                    let evidence_capture_started = Instant::now();
                    let workspace_evidence_deferred = if passive_poll {
                        drop(gate_guard);
                        Self::register_passive_poll_evidence(
                            &session,
                            &turn,
                            response,
                            evidence_revision_before,
                        )
                        .await
                    } else {
                        Self::register_workspace_evidence_after_call(
                            session.as_ref(),
                            turn.as_ref(),
                            WorkspaceEvidenceAfterCall {
                                response,
                                captured_current,
                                baseline: evidence_revision_before,
                                source_dependencies_override,
                                classification,
                                workspace_gate_guard: gate_guard,
                            },
                        )
                        .await
                    };
                    if !workspace_evidence_deferred {
                        timing.record_workspace_evidence_after(evidence_capture_started.elapsed());
                    }
                } else {
                    if let Some(slot) = history_gate_slot {
                        *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = gate_guard;
                    } else {
                        drop(gate_guard);
                    }
                }
                result
            })))));

        let cancellation_owner = terminal_tasks.spawn(
            async move {
                let mut deadline_gate = deadline_gate;
                let result = async {
                tokio::select! {
                res = &mut dispatch_handle => Self::joined_tool_result(res, &dispatch_state).await,
                _ = cancellation_token.cancelled() => {
                    if dispatch_state.is_terminal() || dispatch_handle.is_finished() {
                        Self::joined_tool_result(dispatch_handle.await, &dispatch_state).await
                    } else {
                        let cancelled_before_admission = match dispatch_state.try_abort() {
                            ToolDispatchAbort::BeforeAdmission => true,
                            ToolDispatchAbort::AfterAdmission => false,
                            ToolDispatchAbort::AlreadyTerminal => {
                                return Self::joined_tool_result(dispatch_handle.await, &dispatch_state).await;
                            }
                        };
                        let hook_entered = hook_effects.fetch_or(
                            TOOL_HOOK_CLOSED, std::sync::atomic::Ordering::AcqRel,
                        ) & TOOL_HOOK_ENTERED != 0;
                        let interrupted =
                            is_ordinary_turn_interruption(abort_source.cancellation_cause());
                        let journal_nested_cancellation = dispatch_state
                            .cancelled_nested_attempt(abort_source.cancellation_cause()).is_some();
                        if !journal_nested_cancellation {
                            drop(deadline_gate.take());
                        }
                        let mut cancellation_recovery: Option<serde_json::Value>;
                        let secs = started.elapsed().as_secs_f32();
                        abort_dispatch_span.record("aborted", true);
                        if cancelled_before_admission {
                            cancellation_recovery = Some(serde_json::json!({
                                "kind":"cancellation_recovery", "effects_state":"none",
                                "retry_safe":false,
                                "required_action":"This call did not reach admission; preserve effects of earlier calls and retry only if still authorized.",
                            }));
                            dispatch_handle.abort();
                            match dispatch_handle.await {
                                Ok(result) => return result,
                                Err(err) if err.is_cancelled() => {}
                                Err(err) => return Err(Self::tool_task_join_error(err)),
                            }
                            cancellation_timing.mark_handler_exit_if_entered();
                        } else {
                            if wait_for_runtime_cancellation {
                                runtime_cancellation_token.cancel();
                            }
                            let cleanup = supervise_cancelled_dispatch_cleanup(
                                dispatch_handle,
                                CancelledDispatchCleanupPolicy {
                                    wait_for_runtime_cancellation,
                                    owns_unified_exec_processes,
                                    requires_commit_barrier,
                                    cleanup_deadline,
                                },
                                abort_invocation.clone(),
                                Arc::clone(&cancellation_timing),
                            );
                            if owns_unified_exec_processes || requires_commit_barrier
                                || retains_cancelled_cell_output || journal_nested_cancellation
                            {
                                // A retained exec process is part of the turn's terminal
                                // ownership barrier. Observe the handler and process
                                // retirement before publishing TurnAborted, within the
                                // supervised cleanup budget.
                                // State commits likewise publish their update before the response.
                                // A cancelled finite nested call
                                // must account for that invocation before releasing it.
                                cancellation_recovery = cleanup.await;
                            } else {
                                // Other runtimes retain their owned dispatch future in a
                                // supervised task so user-visible cancellation does not wait
                                // for teardown beyond the terminal result they already own.
                                cancellation_recovery = Some(serde_json::json!({
                                    "kind": "cancellation_recovery",
                                    "cleanup_state": "pending",
                                    "effects": crate::tools::context::ToolEffectRecovery::unknown(
                                        None,
                                        Some("Runtime cleanup is still supervised in the background; cancellation does not establish that effects stopped."),
                                    ),
                                }));
                                abort_session.terminal_tasks.spawn(cleanup);
                            }
                        }
                        // An admitted observational call (a native read) reports the
                        // generic unknown-effects recovery above only because its
                        // handler was dropped mid-read. State what its runtime
                        // guarantees instead, so a cancelled read is not presented as
                        // an effect to inspect.
                        if hook_entered {
                            let recovery = cancellation_recovery.get_or_insert_with(|| serde_json::json!({}));
                            recovery["effects_state"] = "unknown".into();
                            recovery["retry_safe"] = false.into();
                            recovery["required_action"] = "A tool hook entered and its effects are not proven absent; inspect owned completion before considering a retry.".into();
                        } else if !cancelled_before_admission
                            && observational_call
                            && let Some(recovery) = cancellation_recovery.as_mut()
                            && recovery["live_operations"].as_array().is_none_or(Vec::is_empty)
                        {
                            recovery["effects_state"] = "none".into();
                            recovery["retry_safe"] = true.into();
                            recovery["effects"] = serde_json::json!({"safe_next_actions": [
                                "Reissue this read if its result is still needed."]});
                            recovery["required_action"] = "This read-only call was cancelled before it returned and changed nothing. Reissue it if its result is still needed.".into();
                        }
                        // Required state/process cleanup has joined. Lifecycle observers
                        // do not extend the turn's durable-commit barrier.
                        drop(commit_guard.take());
                        // Hook rewrites can happen before admission. The patch
                        // owner retains the amended code until its single-use
                        // receipt is consumed under the mutation gate.
                        let patch_retry = abort_session.services.retained_patches.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .recovery_for_call(&call.call_id);
                        if let Some(retry) = patch_retry {
                            let receipt = serde_json::json!({"kind": "retained_patch_recovery", "retry": retry});
                            let recovery = cancellation_recovery.get_or_insert_with(|| serde_json::json!({}));
                            recovery["retained_patch_recovery"] = receipt;
                        }
                        let mut response = Self::aborted_response(&call, secs, &abort_invocation);
                        if let Some(recovery) = cancellation_recovery {
                            response.result = Box::new(AbortedToolOutput {
                                message: Self::abort_message_for(&abort_invocation, &call, secs),
                                recovery: Some(recovery),
                            });
                        }
                        record_synthetic_terminal_attempt(
                            &abort_invocation, &mut response, &dispatch_state,
                        ).await;
                        drop(deadline_gate.take());
                        scope_tool_dispatch_timing(
                            Arc::clone(&cancellation_timing),
                            install_synthetic_terminal_projection(
                                &abort_invocation,
                                &mut response,
                            ),
                        )
                        .await;
                        notify_tool_aborted(
                            abort_session.as_ref(),
                            abort_turn.as_ref(),
                            call.call_id.as_str(),
                            &call.tool_name,
                            abort_source,
                        )
                        .await;
                        // Only the abort owner, not a failed tool result or a
                        // late enclosing turn terminal, can mark this outcome.
                        if interrupted {
                            cancellation_timing.record_outcome("interrupted");
                        }
                        Ok(response)
                    }
                },
                }
                }.await;
                crate::tools::registry::record_tool_result_measurement(
                    &measurement_turn,
                    measurement_timing.execution_id().0.as_str(),
                    &measurement_call_id,
                    &measurement_tool_name,
                    dispatch_state.settled_history(&measurement_call_id),
                    &result,
                );
                result
        }
            .in_current_span(),
        );
        Either::Right(async move {
            let result = cancellation_owner
                .await
                .map_err(Self::tool_task_join_error)?;
            caller_drop.disarm();
            result
        })
    }
}

struct CancelledDispatchCleanupPolicy {
    wait_for_runtime_cancellation: bool,
    owns_unified_exec_processes: bool,
    requires_commit_barrier: bool,
    cleanup_deadline: Duration,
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

async fn supervise_cancelled_dispatch_cleanup(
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
                live_operations.extend(failure.live_operations.iter().map(|handle| serde_json::json!(handle)));
                settlement = CancelledHandlerSettlement::SettledFailure {
                    call_id: call_id.clone(), result: Some(serde_json::json!({"tool_failure":failure})), error: Some(error.to_string()),
                };
                effects = recovery_for(None, Some(&error.to_string()));
                // Only the process owner's typed settlement establishes that
                // nothing was launched; elapsed time does not.
                let file_search_cancelled_before_launch = step_context.tool_router().is_some_and(|router| {
                    router.semantic_tool_name(&tool_name) == codex_tools::ToolName::plain("file_search")
                }) && failure.code == codex_protocol::tool_failure::ToolFailureCode::Cancelled
                    && failure.details.as_ref().is_some_and(|details| {
                        details["file_search_launch"] == "not_attempted"
                            && details["call_id"].as_str() == Some(call_id.as_str())
                    });
                launch_refused_by_owner = (owns_unified_exec_processes || file_search_cancelled_before_launch)
                    && failure.execution_state
                        == codex_protocol::tool_failure::ToolExecutionState::NotStarted
                    && failure.effects == codex_protocol::tool_failure::ToolEffectsState::None
                    && failure.live_operations.is_empty();
                if launch_refused_by_owner {
                    effects.uncertain_effects.clear();
                }
                recovery.push(
                    serde_json::json!({"kind":"handler_recovery","tool_failure":failure,"detail":error.to_string()}),
                );
            }
            Ok(Ok(Ok(result))) => {
                output_reference = result.result.projection_metadata()
                    .and_then(|metadata| metadata.essential_inline.get("output_reference").cloned());
                let value = result.cancellation_result();
                effects = recovery_for(Some(&value), None);
                settlement = if result.success_for_logging() {
                    CancelledHandlerSettlement::SettledSuccess { call_id: result.call_id, result: value }
                } else {
                    CancelledHandlerSettlement::SettledFailure { call_id: result.call_id, result: Some(value), error: None }
                };
                recovery.push(serde_json::json!({
                    "kind": "handler_result",
                    "result_pointer": "/handler_settlement/result",
                }));
            }
            Ok(Err(err)) if err.is_cancelled() => {}
            Ok(Err(err)) => {
                recovery.push(
                    serde_json::json!({"kind":"cleanup_join_failed","detail":err.to_string()}),
                );
                warn!(
                    tool_name = %tool_name,
                    call_id,
                    error = ?err,
                    "cancelled tool cleanup task failed"
                );
            }
            Err(_) => {
                recovery.push(serde_json::json!({"kind":"cleanup_deadline_exceeded","deadline_ms":cleanup_deadline.as_millis()}));
                warn!(
                    tool_name = %tool_name,
                    call_id,
                    deadline_ms = cleanup_deadline.as_millis(),
                    "tool runtime cleanup exceeded its supervised deadline; aborting dispatch task"
                );
                dispatch_handle.abort();
                if let Err(err) = dispatch_handle.await
                    && !err.is_cancelled()
                {
                    warn!(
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
            recovery
                .push(serde_json::json!({"kind":"cleanup_join_failed","detail":err.to_string()}));
            warn!(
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
                            recovery.push(serde_json::json!({
                                "kind": "process_cleanup_accounting_failed",
                                "detail": detail,
                                "call_id": call_id,
                            }));
                        }
                        Err(_) => recovery.push(serde_json::json!({
                            "kind": "process_cleanup_accounting_pending",
                            "confirmed_terminations": confirmed,
                            "call_id": call_id,
                        })),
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
                            manager.process_incarnation(process_id),
                        )
                        .await
                        {
                            Some(Some(incarnation)) => {
                                live_operations.push(serde_json::json!(
                                    codex_protocol::tool_failure::ToolOperationHandle::process_collection(process_id, incarnation)
                                ));
                            }
                            Some(None) => {}
                            None => break,
                        }
                    }
                }
                recovery.push(serde_json::json!({
                    "kind": "process_cleanup_failed",
                    "detail": error,
                    "processes_may_be_running": true,
                    "potentially_surviving_process_ids": surviving,
                    "call_id": call_id,
                }));
                warn!(
                    tool_name = %tool_name,
                    call_id,
                    %error,
                    "failed to terminate unpublished retained process for cancelled tool"
                );
            }
        }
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
            matches!(
                entry["kind"].as_str(),
                Some("handler_result" | "handler_recovery")
            )
        });
    // A process owner that settled before its launch boundary, with no
    // unpublished process to retire and no cleanup doubt, ran nothing. Like a
    // call refused before admission, it is not an effect to recover first.
    let not_launched = launch_refused_by_owner
        && !unpublished_process_seen
        && effects.uncertain_effects.is_empty()
        && live_operations.is_empty()
        && recovery.iter().all(|entry| entry["kind"] == "handler_recovery");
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
    Some(serde_json::json!({
        "kind": "cancellation_recovery",
        "output_reference": output_reference,
        "call_id": call_id,
        "effects_state": if effects_reported { "reported" } else if not_launched { "none" } else { "unknown" },
        "retry_safe": false,
        "effects": effects,
        "live_operations":live_operations,
        "handler_settlement": settlement,
        "required_action": if effects_reported {
            "The handler finished; its details state the committed effects. Retry only work those details show was not committed."
        } else if not_launched {
            "This command was cancelled before launch and did not run; preserve effects of earlier calls and reissue it only if still needed and authorized."
        } else {
            "Inspect committed effects and retained process state before retrying."
        },
        "details": recovery,
    }))
}

fn suppressed_function_response(call_id: &str, message: String) -> ResponseInputItem {
    let mut output = FunctionCallOutputPayload::from_text(message);
    output.success = Some(false);
    ResponseInputItem::FunctionCallOutput {
        call_id: call_id.to_string(),
        output,
    }
}

impl ToolCallRuntime {
    async fn joined_tool_result(
        result: Result<Result<AnyToolResult, FunctionCallError>, JoinError>,
        dispatch_state: &ToolDispatchState,
    ) -> Result<AnyToolResult, FunctionCallError> {
        match result {
            Ok(result) => result,
            Err(error) => {
                let error = Self::tool_task_join_error(error);
                // A joined panic cannot execute the registry's terminal branch;
                // it must still obey the same completion/cancellation election.
                dispatch_state.try_complete();
                Err(error)
            }
        }
    }

    fn tool_task_join_error(err: JoinError) -> FunctionCallError {
        FunctionCallError::Fatal(format!("tool task failed to receive: {err:?}"))
    }

    pub(crate) fn search_failure_detail(
        call: &ToolCall,
        error: &FunctionCallError,
    ) -> Option<ResponseItem> {
        if !matches!(call.payload, ToolPayload::ToolSearch { .. }) {
            return None;
        }
        Some(Self::search_failure_detail_for_call_id(
            &call.call_id,
            error,
        ))
    }

    pub(crate) fn search_failure_detail_for_call_id(
        call_id: &str,
        error: &FunctionCallError,
    ) -> ResponseItem {
        let (kind, message) = match error {
            FunctionCallError::Structured(failure) => ("failed", failure.message.as_str()),
            FunctionCallError::RespondToModel(message) => ("failed", message.as_str()),
            FunctionCallError::DeniedToModel(message)
            | FunctionCallError::RequiredOperationBlocked(message) => ("denied", message.as_str()),
            FunctionCallError::Fatal(_) => (
                "internal",
                "Tool search could not complete because of an internal failure.",
            ),
        };
        let end = message.floor_char_boundary(1_024.min(message.len()));
        let mut failure = error.failure();
        // Preserve discovery's bounded diagnostic and internal-error redaction
        // in the structured channel as well as in the legacy message field.
        failure.message = message[..end].to_string();
        // Reuse the untrusted contextual envelope so discovery diagnostics do
        // not become a new user turn in history projection or compaction.
        crate::context::ContextualUserFragment::into(
            crate::context::AdditionalContextUserFragment::new(
                "tool_search_failure".to_string(),
                serde_json::json!({
                "tool_search_failure": {"call_id":call_id,"kind":kind,"message":&message[..end],"truncated":end < message.len(),"tool_failure":failure}
                }).to_string(),
            ),
        )
    }

    fn failure_response(call: ToolCall, err: FunctionCallError) -> ResponseInputItem {
        Self::failure_response_for_message(&call, err.model_message())
    }

    pub(crate) fn failure_response_for_message(
        call: &ToolCall,
        message: String,
    ) -> ResponseInputItem {
        match &call.payload {
            ToolPayload::ToolSearch { .. } => {
                warn!(call_id = call.call_id, %message, "tool search failed");
                ResponseInputItem::ToolSearchOutput {
                    call_id: call.call_id.clone(),
                    status: "incomplete".to_string(),
                    execution: "client".to_string(),
                    tools: Vec::new(),
                    omitted_result_count: None,
                }
            }
            ToolPayload::Custom { .. } => ResponseInputItem::CustomToolCallOutput {
                call_id: call.call_id.clone(),
                name: None,
                output: codex_protocol::models::FunctionCallOutputPayload {
                    body: codex_protocol::models::FunctionCallOutputBody::Text(message),
                    success: Some(false),
                },
            },
            _ => ResponseInputItem::FunctionCallOutput {
                call_id: call.call_id.clone(),
                output: codex_protocol::models::FunctionCallOutputPayload {
                    body: codex_protocol::models::FunctionCallOutputBody::Text(message),
                    success: Some(false),
                },
            },
        }
    }

    fn aborted_response(call: &ToolCall, secs: f32, invocation: &ToolInvocation) -> AnyToolResult {
        AnyToolResult {
            workspace_source_invalidated: false,
            call_id: call.call_id.clone(),
            payload: call.payload.clone(),
            operation_history: None,
            result: Box::new(AbortedToolOutput {
                message: Self::abort_message_for(invocation, call, secs),
                recovery: None,
            }),
            model_projection: None,
            source_dependencies: None,
            code_mode_feedback: Vec::new(),
            provider_read_offer_eligible: false,
        }
    }

    /// Renders a cancelled call from whatever origin recorded itself.
    ///
    /// The call's own cause wins over the turn's: a nested runtime deadline is
    /// more specific than the turn tearing down around it. Only a cancellation
    /// no origin recorded falls back to the historical user wording.
    fn abort_message_for(invocation: &ToolInvocation, call: &ToolCall, secs: f32) -> String {
        let cause = invocation.source.cancellation_cause().or_else(|| {
            invocation
                .step_context
                .turn
                .cancellation_cause
                .get()
                .cloned()
        });
        match cause {
            Some(cause) => Self::abort_message_with_reason(call, secs, &cause.describe()),
            None => Self::abort_message(call, secs),
        }
    }

    fn abort_message(call: &ToolCall, secs: f32) -> String {
        Self::abort_message_with_reason(call, secs, "aborted by user")
    }

    fn abort_message_with_reason(call: &ToolCall, secs: f32, reason: &str) -> String {
        if call.tool_name == codex_tools::ToolName::plain(crate::tools::EXEC_COMMAND_TOOL_NAME) {
            format!("Wall time: {secs:.1} seconds\n{reason}")
        } else {
            format!("{reason} after {secs:.1}s")
        }
    }
}

impl ToolCallTimingGuard {
    fn capture_for_turn(
        timing: Arc<ToolDispatchTiming>,
        turn_timing_state: Arc<TurnTimingState>,
        conversation_id: &impl std::fmt::Display,
        turn_id: &str,
        call: &ToolCall,
        source: &ToolCallSource,
    ) -> Self {
        Self::new(
            timing,
            Some(turn_timing_state),
            conversation_id,
            turn_id,
            call,
            source,
            tracing::enabled!(tracing::Level::INFO),
        )
    }

    fn new(
        timing: Arc<ToolDispatchTiming>,
        turn_timing_state: Option<Arc<TurnTimingState>>,
        conversation_id: &impl std::fmt::Display,
        turn_id: &str,
        call: &ToolCall,
        source: &ToolCallSource,
        emit_log: bool,
    ) -> Self {
        let (tool_source, parent_cell_id, parent_model_call_id, runtime_tool_call_id) = match source
        {
            ToolCallSource::Direct => ("direct", String::new(), None, String::new()),
            ToolCallSource::CodeMode {
                cell_id,
                parent_call_id,
                runtime_tool_call_id,
                ..
            } => (
                "code_mode",
                cell_id.clone(),
                parent_call_id.clone(),
                runtime_tool_call_id.clone(),
            ),
        };

        Self {
            timing,
            turn_timing_state,
            conversation_id: conversation_id.to_string(),
            turn_id: turn_id.to_string(),
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            tool_source,
            parent_cell_id,
            parent_model_call_id,
            runtime_tool_call_id,
            emit_log,
        }
    }
}

impl Drop for ToolCallTimingGuard {
    fn drop(&mut self) {
        // This is also the fallback for a dropped future. Update timing here,
        // but only queue overflow events; never wait for the archive writer.
        let completed_at = TokioInstant::now();
        // Snapshot once so concurrent boundary updates cannot make one event
        // internally inconsistent. Keep the legacy dispatch field as a
        // compatibility alias for parallel-gate wait.
        let snapshot = if self.tool_source == "direct" {
            self.timing.snapshot(completed_at)
        } else {
            self.timing.snapshot_for_nested_result(completed_at)
        };
        if let Some(turn_timing_state) = self.turn_timing_state.as_ref() {
            turn_timing_state.record_tool_dispatch_timing(
                &self.call_id,
                &self.tool_name.to_string(),
                match self.tool_source {
                    "direct" => TurnTimingToolCallSource::Direct,
                    _ => TurnTimingToolCallSource::CodeMode,
                },
                ToolCallTimingLineage {
                    parent_call_id: self.parent_model_call_id.as_deref(),
                    parent_cell_id: (!self.parent_cell_id.is_empty())
                        .then_some(self.parent_cell_id.as_str()),
                    runtime_tool_call_id: (!self.runtime_tool_call_id.is_empty())
                        .then_some(self.runtime_tool_call_id.as_str()),
                },
                snapshot.clone(),
            );
            crate::session::turn::reconcile_turn_progress_event(
                turn_timing_state,
                1,
                "tool lifecycle completion",
            );
        }
        if !self.emit_log {
            return;
        }
        info!(
            event.name = "codex.tool_call",
            trace_id = %codex_otel::current_span_trace_id().unwrap_or_default(),
            conversation.id = %self.conversation_id,
            turn_id = %self.turn_id,
            tool_name = %self.tool_name,
            call_id = %self.call_id,
            tool_source = self.tool_source,
            parent_cell_id = %self.parent_cell_id,
            parent_model_call_id = self.parent_model_call_id.as_deref().unwrap_or_default(),
            runtime_tool_call_id = %self.runtime_tool_call_id,
            eager = snapshot.eager,
            outcome = snapshot.outcome.unwrap_or("unknown"),
            timing_log_version = 2,
            parallel_gate_admitted = snapshot.parallel_gate_admitted,
            execution_started = snapshot.handler_duration_ms.is_some(),
            item_to_first_poll_ms = snapshot.item_to_first_poll_ms,
            parallel_gate_wait_ms = snapshot.parallel_gate_wait_ms,
            authorization_state_coordination_ms = snapshot
                .authorization_state_coordination_ms
                ,
            first_poll_to_handler_entry_ms = snapshot
                .first_poll_to_handler_entry_ms
                ,
            dispatch_duration_ms = snapshot.parallel_gate_wait_ms,
            handler_duration_ms = snapshot.handler_duration_ms,
            workspace_evidence_before_ms = snapshot.workspace_evidence_before_ms,
            workspace_evidence_before_cache_hit = snapshot
                .workspace_evidence_before_cache_hit
                ,
            workspace_evidence_before_timed_out_git_dependencies =
                ?snapshot.workspace_evidence_before_timed_out_git_dependencies,
            workspace_evidence_after_ms = snapshot.workspace_evidence_after_ms,
            pre_tool_hook_ms = snapshot.pre_tool_hook_ms,
            post_tool_hook_ms = snapshot.post_tool_hook_ms,
            output_projection_ms = snapshot.output_projection_ms,
            history_persistence_ms = snapshot.history_persistence_ms,
            first_poll_to_output_collected_ms = snapshot
                .first_poll_to_output_collected_ms
                ,
            exec_request_to_spawn_ms = snapshot.exec_request_to_spawn_ms,
            exec_spawn_to_exit_ms = snapshot.exec_spawn_to_exit_ms,
            exec_exit_to_delivery_ms = snapshot.exec_exit_to_delivery_ms,
            exec_spawn_to_delivery_ms = snapshot.exec_spawn_to_delivery_ms,
            exec_process_alive_at_delivery = snapshot.exec_process_alive_at_delivery,
            exec_cleanup_state_observed = snapshot.exec_cleanup_state_observed,
            exec_background_process_expected = snapshot.exec_background_process_expected,
            exec_running_process_after_cleanup = snapshot.exec_running_process_after_cleanup,
            exec_running_process_stale = snapshot.exec_running_process_after_cleanup
                && !snapshot.exec_background_process_expected,
            post_handler_ms = snapshot.post_handler_ms,
            total_duration_ms = snapshot.total_duration_ms,
            "tool call completed"
        );
    }
}

