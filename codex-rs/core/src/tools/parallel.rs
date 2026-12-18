mod completion;
mod workspace_hooks;

pub(crate) use completion::required_tool_error_terminal_cause;
pub(crate) use completion::required_tool_terminal_cause;
pub(crate) use completion::ToolCallCompletion;
use workspace_hooks::admit_code_mode_user_intent;
pub(crate) use workspace_hooks::run_workspace_hook_with_receipt;
pub(crate) use workspace_hooks::run_workspace_hook;
use workspace_hooks::TOOL_HOOK_CLOSED;
use workspace_hooks::TOOL_HOOK_ENTERED;
pub(crate) use workspace_hooks::WorkspaceHookMutationReceipt;

mod cancellation;
mod reporting;

mod model_admission;
mod timing;
mod workspace_evidence;
mod workspace_gate;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::OwnedRwLockWriteGuard;
use tokio::sync::RwLock;
use tokio::time::Instant as TokioInstant;
use tokio_util::either::Either;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::trace_span;
use crate::FunctionCallError;
use crate::agent::task_capabilities::TypedToolClass;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_execution::SamplingRequestSignalCollector;
use crate::tools::context::AbortedToolOutput;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolDispatchAbort;
use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::lifecycle::notify_tool_aborted;
use crate::tools::registry::AnyToolResult;
use crate::tools::registry::install_synthetic_terminal_projection;
use crate::tools::registry::record_synthetic_terminal_attempt;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolCallSource;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;
use crate::tools::tool_dispatch_trace::scope_tool_dispatch_timing;
use codex_code_mode::CancellationCause;
use codex_protocol::protocol::ToolLifecycleBoundary;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnTimingToolCallSource;
use tracing::Instrument;

use cancellation::CancelledDispatchCleanupPolicy;
use cancellation::supervise_cancelled_dispatch_cleanup;
use timing::LifecycleCounter;
use timing::LifecycleCounterGuard;
use timing::ModelToolGateTimingGuard;
use timing::ToolCallTimingGuard;
use workspace_evidence::classify_workspace_call_at_admission;
use workspace_evidence::executed_workspace_classification;
use workspace_evidence::is_passive_workspace_poll;
use workspace_evidence::native_file_classification;
use workspace_evidence::native_footprint_custody;
pub(crate) use workspace_evidence::native_workspace_analysis_cwd;
use workspace_evidence::workspace_evidence_baseline_is_compatible;
use workspace_evidence::workspace_tool_call_classifications_for_dispatch;
use workspace_evidence::WorkspaceEvidenceAfterCall;
pub(crate) use workspace_evidence::WorkspaceEvidenceBaseline;
pub(crate) use workspace_evidence::WorkspaceEvidenceBaselineSlot;
use workspace_gate::acquire_non_cohort_workspace_gate;
use workspace_gate::acquire_workspace_gate_for_call;
use workspace_gate::workspace_admission_plan;
use workspace_gate::workspace_resource_key_for_admission;
use workspace_gate::WorkspaceAdmissionPlan;
use workspace_gate::WorkspaceGateGuard;
use workspace_gate::WorkspaceGlobalHolders;

pub(crate) const TOOL_RUNTIME_CLEANUP_DEADLINE: Duration = Duration::from_secs(30);

tokio::task_local! {
    static WORKSPACE_BASELINE_READY: CancellationToken;
}

pub(crate) async fn wait_for_workspace_baseline() {
    if let Ok(ready) = WORKSPACE_BASELINE_READY.try_with(Clone::clone) {
        ready.cancelled().await;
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

