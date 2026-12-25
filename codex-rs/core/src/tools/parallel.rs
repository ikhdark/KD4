//! Shared dispatch for model and nested calls. Their admission paths converge
//! here before hooks, workspace leases and the single terminal-outcome election.

mod completion;
mod workspace_hooks;

pub(crate) use crate::tools::parallel::required_terminal::required_tool_error_terminal_cause;
pub(crate) use crate::tools::parallel::required_terminal::required_tool_terminal_cause;
pub(crate) use completion::ToolCallCompletion;
pub(in crate::tools) use crate::tools::parallel::input_fence::input_change_refusal;
pub(crate) use workspace_hooks::run_workspace_hook_with_receipt;
pub(crate) use workspace_hooks::run_workspace_hook;
pub(crate) use workspace_hooks::WorkspaceHookMutationReceipt;

mod cancellation;
mod reporting;

mod model_admission;
mod nested_admission;
mod timing;
mod workspace_evidence;
mod workspace_gate;
mod workspace_baseline;
pub(crate) mod required_terminal;
mod repeat_suppression;
mod failure_response;
mod cancelled_outcome;
mod rejection;
mod nested_signals;
mod workspace_classification;
mod input_fence;
mod dispatch_task;
mod dispatch_input;
mod dispatch_supervisor;
mod handler_admission;
mod read_only_command;
mod workspace_lease_claim;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::RwLock;
use tokio::time::Instant as TokioInstant;
use tokio_util::either::Either;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::trace_span;
use crate::FunctionCallError;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_execution::SamplingRequestSignalCollector;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::registry::AnyToolResult;
use crate::tools::router::ToolCallSource;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;
use codex_code_mode::CancellationCause;
use codex_protocol::protocol::TurnAbortReason;
use tracing::Instrument;

use cancellation::CancelledDispatchCleanupPolicy;
use crate::tools::parallel::dispatch_supervisor::DispatchSupervisor;
use crate::tools::parallel::dispatch_task::AcceptedDispatch;
use crate::tools::parallel::dispatch_task::DispatchTask;
use crate::tools::parallel::workspace_classification::executed_workspace_classification;
use crate::tools::parallel::workspace_classification::is_passive_workspace_poll;
use crate::tools::parallel::workspace_classification::native_file_classification;
pub(crate) use crate::tools::parallel::workspace_classification::native_workspace_analysis_cwd;
use workspace_evidence::workspace_evidence_baseline_is_compatible;
pub(crate) use crate::tools::parallel::workspace_classification::WorkspaceAdmission;
use workspace_evidence::WorkspaceEvidenceAfterCall;
pub(crate) use workspace_evidence::WorkspaceEvidenceBaseline;
pub(crate) use workspace_evidence::WorkspaceEvidenceBaselineSlot;
pub(in crate::tools) use workspace_gate::WORKSPACE_GATE_TIMEOUT_KIND;
use workspace_gate::WorkspaceGateGuard;
use workspace_gate::WorkspaceGlobalHolders;
pub(crate) use workspace_baseline::wait_for_workspace_baseline;
pub(crate) use workspace_gate::WorkspaceExecutionCoordinator;
use workspace_evidence::ToolCallWorkspaceEvidenceContext;
use workspace_hooks::TOOL_HOOK_EFFECTS;

pub(crate) const TOOL_RUNTIME_CLEANUP_DEADLINE: Duration = Duration::from_secs(30);

pub(crate) fn workspace_admission_error(error: tokio::task::JoinError) -> String {
    format!("workspace admission analysis failed: {error}")
}

pub(super) fn is_ordinary_turn_interruption(cause: Option<CancellationCause>) -> bool {
    matches!(
        cause,
        Some(CancellationCause::TurnAborted {
            reason: TurnAbortReason::Interrupted,
        })
    )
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

    pub(crate) fn with_terminal_completion_only(mut self, terminal_only: bool) -> Self {
        self.terminal_completion_only = terminal_only;
        self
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

    /// Keep the dispatch task and its cancellation supervisor paired. Dropping
    /// the caller signals the supervisor instead of abandoning cleanup.
    fn handle_tool_call_with_source_and_timing(
        self,
        accepted_call_id: &str,
        call: Result<crate::tools::router::ResolvedToolCall, FunctionCallError>,
        source: ToolCallSource,
        cancellation_token: CancellationToken,
        timing: Arc<ToolDispatchTiming>,
        workspace_evidence: ToolCallWorkspaceEvidenceContext,
    ) -> impl std::future::Future<Output = Result<AnyToolResult, FunctionCallError>> {
        let ToolCallWorkspaceEvidenceContext {
            workspace_admission_hint,
            direct_workspace_classifications,
            baseline_slot: workspace_evidence_baseline_slot,
            history_gate_slot,
            admitted_revision,
            dispatch_state,
        } = workspace_evidence;
        let reject = |error| {
            let result = Err(error);
            self.measure_undispatched_result(accepted_call_id, &timing, &result);
            Either::Left(std::future::ready(result))
        };
        if let Err(error) = self.ensure_execution_allowed() {
            return reject(error);
        }
        let Some(router) = self.step_context.tool_router() else {
            return reject(FunctionCallError::Fatal(
                "step tool router was not finalized before tool execution".to_string(),
            ));
        };
        let (call, deferred_name) = match call {
            Ok(call) => call.into_parts(),
            Err(error) => return reject(error),
        };
        let supports_parallel = router.tool_supports_parallel(&call);
        let cleanup_policy = CancelledDispatchCleanupPolicy::for_call(router, &call);
        let router = Arc::clone(router);
        let session = Arc::clone(&self.session);
        let step_context = Arc::clone(&self.step_context);
        // The caller-facing token selects terminal ownership here. Handlers
        // receive a separate token so they cannot observe cancellation and
        // publish a competing terminal result before this boundary claims the
        // abort. Runtimes that need cooperative cleanup are notified only
        // after the abort owns the terminal outcome.
        let runtime_cancellation_token = CancellationToken::new();
        let invocation_cancellation_token = runtime_cancellation_token.clone();
        let started = TokioInstant::now();
        // Direct calls own evidence registration in the outer response path,
        // where code-mode dependency overrides are also available. Nested
        // code-mode calls have no such outer layer and register here.
        let model_issued = matches!(&source, ToolCallSource::Direct);
        let dispatch_state = dispatch_state.unwrap_or_else(|| Arc::new(ToolDispatchState::new()));
        let deadline_gate = source.nested_deadline().is_some()
            .then(|| Arc::new(OnceLock::<Arc<WorkspaceGateGuard>>::new()));
        // Shared calls also need exact effective-input identity for timeout recovery.
        // A guaranteed observational read has separate evidence of retry safety.
        if deadline_gate.is_some() && !cleanup_policy.observational_call {
            dispatch_state.retain_nested_deadline_attempt();
        }
        let native_additions = router.native_addition_paths(&call);
        let workspace_capable = crate::tool_history::tool_observes_workspace(
            router
                .semantic_tool_name(&call.tool_name)
                .name
                .as_str(),
        ) || native_additions.is_some();

        let dispatch_span = trace_span!(
            "dispatch_tool_call_with_terminal_outcome",
            otel.name = %call.tool_name,
            tool_name = %call.tool_name,
            call_id = call.call_id.as_str(),
            aborted = false,
        );
        let abort_invocation = ToolInvocation {
            session: Arc::clone(&session),
            step_context: Arc::clone(&step_context),
            cancellation_token: cancellation_token.clone(),
            tracker: Arc::clone(&self.tracker),
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            source: source.clone(),
            payload: call.payload.clone(),
        };

        // Dropping the response waiter must enter the same supervised cancellation
        // path as explicit cancellation. A child token isolates it from sibling calls.
        let cancellation_token = cancellation_token.child_token();
        let caller_drop = cancellation_token.clone().drop_guard();
        let commit_guard = cleanup_policy.requires_terminal_cleanup()
            .then(|| self.session.retain_tool_dispatch_commit());
        let terminal_tasks = self.session.terminal_tasks.clone();

        let measurement_tool_name = router.native_name(&call.tool_name).map(str::to_owned);
        let hook_effects = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let dispatch_task = DispatchTask {
            runtime: self,
            router,
            source,
            timing: Arc::clone(&timing),
            dispatch_state: Arc::clone(&dispatch_state),
            dispatch_span: dispatch_span.clone(),
            admission_cancellation_token: cancellation_token.clone(),
            invocation_cancellation_token,
            model_issued,
            direct_workspace_classifications,
            workspace_evidence_baseline_slot,
            admitted_revision,
        };
        let accepted = AcceptedDispatch {
            call: call.clone(),
            deferred_name,
            workspace_admission_hint,
            native_additions,
            supports_parallel,
            workspace_capable,
            deadline_gate: deadline_gate.clone(),
            history_gate_slot,
        };
        let dispatch_handle: AbortOnDropHandle<Result<AnyToolResult, FunctionCallError>> =
            AbortOnDropHandle::new(tokio::spawn(TOOL_HOOK_EFFECTS.scope(
                Arc::clone(&hook_effects),
                crate::tools::tool_dispatch_trace::scope_tool_blocking_timing(
                    Arc::clone(&timing),
                    Box::pin(dispatch_task.run(accepted)),
                ),
            )));

        let supervisor = DispatchSupervisor {
            call,
            abort_invocation,
            dispatch_state,
            cancellation_token,
            runtime_cancellation_token,
            cleanup_policy,
            hook_effects,
            timing,
            started,
            abort_dispatch_span: dispatch_span,
            measurement_tool_name,
            deadline_gate,
            commit_guard,
        };
        let cancellation_owner =
            terminal_tasks.spawn(supervisor.supervise(dispatch_handle).in_current_span());
        Either::Right(async move {
            let result = cancellation_owner
                .await
                .map_err(Self::tool_task_join_error)?;
            caller_drop.disarm();
            result
        })
    }
}
