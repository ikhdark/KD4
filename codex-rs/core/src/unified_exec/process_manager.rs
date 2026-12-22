use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::ExecCommandToolOutput;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolCallSource;
use crate::tools::events::ToolEmitter;
use crate::tools::events::ToolEventCtx;

use crate::tools::tool_dispatch_trace::ToolDispatchTiming;
use crate::tools::tool_dispatch_trace::active_tool_dispatch_timing;
use crate::tools::tool_dispatch_trace::mark_exec_process_exited;
use crate::unified_exec::ExecCommandRequest;
use crate::unified_exec::PendingSpawnRegistration;
use crate::unified_exec::ProcessEntry;
use crate::unified_exec::ProcessIdReservation;
use crate::unified_exec::ProcessStore;
use crate::unified_exec::UnifiedExecContext;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::async_watcher::start_streaming_output;
use crate::unified_exec::clamp_initial_yield_time;
use crate::unified_exec::cold_start_yield_allowance;
use crate::unified_exec::generate_chunk_id;
use crate::unified_exec::process::OutputHandles;
use crate::unified_exec::process::UnifiedExecProcess;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandSource;
use codex_protocol::protocol::ToolLifecycleWakeReason;

use codex_utils_output_truncation::approx_token_count;
use codex_utils_path_uri::PathUri;

mod cleanup;
mod completion;
mod interaction;
mod launch;
mod observation;
mod registration;
mod startup_delivery;

use startup_delivery::start_direct_completion;
use startup_delivery::wait_for_direct_completion;

use cleanup::cleanup_pending_process_registration;
use cleanup::enqueue_pending_process_cleanup;
use cleanup::run_pending_process_cleanup;
use completion::finish_exited_process_result;

const INITIAL_OUTPUT_QUIET_PERIOD: Duration = Duration::from_millis(250);
// Keep snapshot, terminal bookkeeping and acknowledgement inside the manager's
// budget, separate from both the observation window and transport headroom.
const OUTPUT_FINALIZATION_RESERVE: Duration = Duration::from_millis(250);
// Failure confirmation can take longer than a foreground tool can wait. The
// session terminal tracker keeps that work owned after a structured handback.
const FAILURE_HANDBACK_GRACE: Duration = Duration::from_secs(2);
/// Headroom reserved inside a nested call's budget for returning the result
/// through dispatch and transport to the runtime wrapper.
///
/// Observation stops this early so the wrapper receives a yielded process
/// handle instead of dropping the call at its own hard deadline.
pub(crate) const NESTED_POLL_MARGIN: Duration = Duration::from_millis(2_000);

/// Latest instant this call may still be observing output, given the runtime
/// wrapper's hard deadline. `None` when no wrapper bounds the call.
///
/// Never earlier than `now`: an already-exhausted budget yields immediately
/// rather than producing a deadline in the past that reads as an error.
pub(crate) fn nested_poll_bound(nested_deadline: Option<std::time::Instant>) -> Option<Instant> {
    let nested_deadline = Instant::from_std(nested_deadline?);
    let now = Instant::now();
    Some(
        nested_deadline
            .checked_sub(NESTED_POLL_MARGIN)
            .unwrap_or(now)
            .max(now),
    )
}

fn output_observation_bound(finalization_bound: Option<Instant>) -> Option<Instant> {
    finalization_bound.map(|bound| {
        let now = Instant::now();
        bound.checked_sub(OUTPUT_FINALIZATION_RESERVE).unwrap_or(now).max(now)
    })
}

struct CollectedOutput {
    bytes: Vec<u8>,
    collector_complete: Option<bool>,
    stream_ranges: Option<[std::ops::Range<u64>; 2]>,
    ranges: Option<crate::unified_exec::head_tail_buffer::OutputChunkRanges>,
    wake_reason: ToolLifecycleWakeReason,
    finalization_deadline: Instant,
    observed: bool,
}

struct FailureOutputContext {
    call_id: String,
    hook_command: String,
    hook_cwd: Option<PathUri>,
    tty: bool,
    truncation_policy: codex_utils_output_truncation::TruncationPolicy,
    max_output_tokens: Option<usize>,
    executor_cancelled: bool,
}

impl FailureOutputContext {
    fn for_exec(context: &UnifiedExecContext, request: &ExecCommandRequest) -> Self {
        Self {
            call_id: context.call_id.clone(),
            hook_command: request.hook_command.clone(),
            hook_cwd: Some(request.cwd.clone()),
            tty: request.tty,
            truncation_policy: context.turn.model_info.truncation_policy.into(),
            max_output_tokens: request.max_output_tokens,
            executor_cancelled: false,
        }
    }
}

struct InitialExecCommandGuard {
    active: Arc<AtomicBool>,
}

impl Drop for InitialExecCommandGuard {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
    }
}

pub(super) struct PendingProcessRegistration {
    process_store: Arc<tokio::sync::Mutex<ProcessStore>>,
    session: Arc<crate::session::session::Session>,
    attempt_key: crate::tools::command_execution::CommandAttemptKey,
    process_id: u32,
    pending_spawns: PendingSpawnRegistration,
    cleanup_owners: Arc<PendingProcessCleanupOwners>,
    primary_process: Option<Arc<UnifiedExecProcess>>,
    initial_exec_command_active: Option<Arc<AtomicBool>>,
    pending_startup_completion: Option<PendingStartupCompletion>,
    runtime: tokio::runtime::Handle,
    observation_deadline: Option<Instant>,
    committed: bool,
}

type StartupDispatch =
    std::pin::Pin<Box<dyn std::future::Future<Output = std::thread::Result<()>> + Send>>;

enum StartupBegin {
    LiveOnly,
    Appending(tokio::task::JoinHandle<std::io::Result<()>>),
    Persisted,
    Dispatching {
        dispatch: StartupDispatch,
        accepted: Arc<AtomicBool>,
    },
    Accepted,
    Unconfirmed { kind: AppendFailureKind, message: String },
}

struct PendingStartupCompletion {
    begin: StartupBegin,
    event: Option<EventMsg>,
    turn: Arc<TurnContext>,
    call_id: String,
    command: Vec<String>,
    cwd: PathUri,
    started_at: Instant,
    tty: bool,
    source: ToolCallSource,
    tracker: Option<SharedTurnDiffTracker>,
    timing: Option<Arc<ToolDispatchTiming>>,
}

pub(super) type PendingProcessCleanupOwners = std::sync::Mutex<Vec<PendingProcessOwner>>;

pub(super) enum PendingProcessOwner {
    Startup(Arc<PendingProcessCleanup>),
    BackgroundAppend(BackgroundAppendPending),
    BackgroundAppendFailure {
        owner: TerminalAppendOwner,
        kind: AppendFailureKind,
        message: String,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AppendFailureKind {
    Failed,
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TerminalAppendOwner {
    ExitWatcher,
    AbandonedStartup,
    ShutdownCorrection,
}

pub(super) struct BackgroundAppendPending {
    process_id: u32,
    incarnation: Uuid,
    owner: TerminalAppendOwner,
    native_termination_confirmed: Option<tokio::sync::oneshot::Sender<()>>,
    settled: CancellationToken,
}

/// Owns the exact watched terminal even after its poll/termination entry is removed.
pub(super) struct BackgroundTerminalAppend {
    owners: std::sync::Weak<PendingProcessCleanupOwners>,
    process_id: u32,
    incarnation: Uuid,
    owner: TerminalAppendOwner,
    native_termination: tokio::sync::oneshot::Receiver<()>,
    settled: CancellationToken,
}

#[derive(Clone)]
pub(super) struct PendingProcessCleanup {
    process_store: std::sync::Weak<tokio::sync::Mutex<ProcessStore>>,
    session: std::sync::Weak<crate::session::session::Session>,
    cleanup_owners: std::sync::Weak<PendingProcessCleanupOwners>,
    reconciliation_started: Arc<AtomicBool>,
    attempt_key: crate::tools::command_execution::CommandAttemptKey,
    process_id: u32,
    processes: Vec<PendingProcessToTerminate>,
    primary_process: Option<Arc<UnifiedExecProcess>>,
}

#[derive(Clone)]
struct PendingProcessToTerminate {
    process: Arc<UnifiedExecProcess>,
    requires_confirmed_termination: bool,
}

fn failure_handback_bound(nested_deadline: Option<std::time::Instant>) -> Instant {
    let local = Instant::now() + FAILURE_HANDBACK_GRACE;
    nested_poll_bound(nested_deadline).map_or(local, |bound| bound.min(local))
}

impl UnifiedExecProcessManager {
    /// A passive wait must not re-enter during the finalization reserve:
    /// the next observation would already be out of time.
    pub(crate) fn nested_output_wait_exhausted(deadline: Option<std::time::Instant>) -> bool {
        output_observation_bound(nested_poll_bound(deadline))
            .is_some_and(|bound| Instant::now() >= bound)
    }

    pub(crate) async fn exec_command(
        &self,
        mut request: ExecCommandRequest,
        mut process_id_reservation: ProcessIdReservation,
        context: &UnifiedExecContext,
        cancellation_token: &CancellationToken,
        validation_owner: &mut crate::validation_task::ExecValidationOwner,
    ) -> Result<ExecCommandToolOutput, UnifiedExecError> {
        debug_assert_eq!(request.process_id, process_id_reservation.process_id());
        let mut registration = PendingProcessRegistration::new(
            Arc::clone(&self.process_store),
            context,
            request.attempt_key.clone(),
            request.process_id,
        );
        // Transfer the existing reservation to provisional custody before the
        // first await. Cleanup, commit, or a confirmed exit now releases it.
        process_id_reservation.transfer_to_store();
        let request_started_at = Instant::now();
        let mut cancelled = false;
        let launch = registration.pending_spawns();
        let mut result = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => {
                cancelled = true;
                if !launch.launch_attempted() {
                    // The launch owner never reached its spawn boundary, so
                    // this request ran nothing. Say so instead of the generic
                    // failure, whose unknown effects refuse an unchanged reissue.
                    Err(UnifiedExecError::CancelledBeforeLaunch)
                } else {
                    Err(UnifiedExecError::process_failed(
                        "unified exec cancelled".to_string(),
                    ))
                }
            }
            result = self.exec_command_inner(
                &mut request,
                &mut process_id_reservation,
                context,
                &mut registration,
                validation_owner,
            ) => result,
        };
        let failure_bound = failure_handback_bound(context.source.nested_deadline());
        let startup_delivery_pending = registration
            .pending_startup_completion
            .as_ref()
            .is_some_and(|startup| !matches!(startup.begin, StartupBegin::Accepted));
        // If delivery is still pending, Drop transfers the pending Begin,
        // unique End and cleanup without joining a backpressured live send.
        if !startup_delivery_pending
            && let Err(error) = &result
            && let Some(startup) = registration.pending_startup_completion.take()
        {
            // Begin was accepted, but registration never assigned an exit
            // watcher. Hand its unique End and cleanup to the session tracker.
            let completion = start_direct_completion(
                &mut registration,
                context,
                &request,
                startup.cwd,
                false,
                Some(error.to_string()),
                startup.started_at.elapsed(),
                false,
            );
            if let Some(Err(persistence_error)) = wait_for_direct_completion(completion, failure_bound).await {
                result = Err(UnifiedExecError::process_failed(format!(
                    "{error}; failed to persist command completion: {persistence_error}"
                )));
            }
        } else if cancelled && registration.committed {
            if let Some(process) = registration.primary_process.as_ref() {
                result = Err(self
                    .fail_process_with_message(
                        request.process_id,
                        process,
                        "unified exec cancelled".into(),
                        FailureOutputContext {
                            executor_cancelled: request.validation_launch,
                            ..FailureOutputContext::for_exec(context, &request)
                        },
                        Some(&context.session.terminal_tasks),
                        failure_bound,
                    )
                    .await);
                if process.has_exited() {
                    mark_exec_process_exited();
                }
            }
        } else if !startup_delivery_pending && !registration.committed {
            // No Begin obligation remains. If provisional shutdown or its
            // bookkeeping cannot finish soon, Drop hands it to its tracked owner.
            let cleanup = tokio::time::timeout_at(failure_bound, registration.cleanup()).await;
            let cleanup_error = match cleanup {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(format!("unified exec startup cleanup failed: {error}")),
                Err(_) => Some("unified exec startup cleanup remains pending; do not rerun automatically".into()),
            };
            if let Some(cleanup_error) = cleanup_error {
                match &mut result {
                    Err(UnifiedExecError::ToolHistoryPersistence { message, .. }) => {
                        message.push_str(&format!("; {cleanup_error}"));
                    }
                    _ => {
                        let message = result
                            .as_ref()
                            .err()
                            .map_or_else(|| cleanup_error.clone(), |error| format!("{error}; {cleanup_error}"));
                        result = Err(UnifiedExecError::process_failed(message));
                    }
                }
            }
            if cancelled
                && registration.primary_process.as_ref().is_some_and(|process| process.has_exited())
            {
                mark_exec_process_exited();
            }
        }
        let result = if startup_delivery_pending || result.is_ok() {
            result
        } else {
            finish_exited_process_result(
                registration.primary_process.as_ref(),
                result,
                Instant::now().saturating_duration_since(request_started_at),
                registration
                    .observation_deadline
                    .or_else(|| nested_poll_bound(context.source.nested_deadline())),
            )
            .await
        };
        tracing::info!(event.name = "codex.exec.handler_completed",
            operation = "exec_command", call_id = %context.call_id,
            handler_elapsed_ms = u64::try_from(request_started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
            success = result.is_ok(),
            "handler elapsed includes launch, observation and result finalization");
        result
    }

    async fn exec_command_inner(
        &self,
        request: &mut ExecCommandRequest,
        process_id_reservation: &mut ProcessIdReservation,
        context: &UnifiedExecContext,
        registration: &mut PendingProcessRegistration,
        validation_owner: &mut crate::validation_task::ExecValidationOwner,
    ) -> Result<ExecCommandToolOutput, UnifiedExecError> {
        let cwd = request.cwd.clone();
        let hook_cwd = Some(cwd.clone());
        let mut tool_history_error = None;
        self.reserve_process_capacity(process_id_reservation)
            .await?;
        let executor_started_at = Instant::now();
        let tool_execution_timing_guard = context.turn.turn_timing_state.begin_tool_execution();
        let launch = self
            .open_session_with_sandbox(request, cwd.clone(), context, registration.pending_spawns())
            .await;

        let (process, search_scope) = launch?;
        process.set_stdin_enabled(request.tty || request.pipe_stdin);
        process.set_validation(request.validation.clone());
        let _ = process.environment.set(request.turn_environment.clone());
        let mut stall_handoff = Some(Box::pin(process.interaction_requested().notified_owned()));
        if let Some(notified) = stall_handoff.as_mut() {
            notified.as_mut().enable();
        }
        process.start_stall_watchdog(request.stall_timeout_ms);
        let validation_process = request.validation_launch || request.validation.is_some();
        registration.attach_process(Arc::clone(&process));
        let executor_was_ready = self.mark_executor_ready(&request.turn_environment.environment_id);

        let event_ctx = ToolEventCtx::new(
            context.session.as_ref(),
            context.turn.as_ref(),
            &context.call_id,
            context.tracker.as_ref(),
        )
        .with_call_source(&context.source);
        let emitter = ToolEmitter::unified_exec(
            &request.command_for_safety,
            cwd.clone(),
            ExecCommandSource::UnifiedExecStartup,
            Some(request.process_id.to_string()),
        )
        .with_captured_environment(&request.turn_environment);
        let item = emitter.unified_exec_startup_item(event_ctx);
        let (event, append) = context
            .session
            .prepare_unified_exec_command_start(&context.turn, item);
        // Install custody before the first await. Dropping this call can no
        // longer drop the exact ordered receipt, even before it is observed.
        let startup = registration.pending_startup_completion.insert(PendingStartupCompletion {
            begin: append.map_or(StartupBegin::LiveOnly, StartupBegin::Appending),
            event: Some(event),
            turn: Arc::clone(&context.turn),
            call_id: context.call_id.clone(),
            command: request.command_for_safety.clone(),
            cwd: cwd.clone(),
            started_at: Instant::now(),
            tty: request.tty,
            source: context.source.clone(),
            tracker: context.tracker.clone(),
            timing: active_tool_dispatch_timing(),
        });
        startup.deliver_begin(&context.session).await;
        if let StartupBegin::Unconfirmed { kind, message } = &startup.begin {
            let kind = *kind;
            let message = message.clone();
            let append = {
                let mut owners = registration
                    .cleanup_owners
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                registration.register_startup_append(&mut owners, &process)
            };
            append.settle(Some((kind, message.clone())));
            registration.pending_startup_completion = None;
            return Err(UnifiedExecError::process_failed(message));
        }
        let start = Instant::now();
        startup.started_at = start;
        start_streaming_output(&process, context)?;
        // Persist live sessions before the initial yield wait so handler cancellation cannot
        // orphan the process. Mutating sessions are explicitly terminated when their owning turn
        // reaches a terminal state; non-mutating sessions remain resumable across turns.
        let finalization_bound = nested_poll_bound(context.source.nested_deadline());
        let observation_bound = output_observation_bound(finalization_bound);
        // A nested direct return must have exact terminal custody already
        // available without a further poll. Otherwise retain the managed path.
        let nested_direct_output = observation_bound
            .filter(|bound| Instant::now() < *bound)
            .and_then(|_| process.try_terminal_output(request.tty));
        let process_started_alive = (!process.has_exited() && process.exit_code().is_none())
            || !process.output_is_closed()
            || (finalization_bound.is_some() && nested_direct_output.is_none());
        // Reserve output custody before publishing the handle. Writers
        // queued behind this guard still wake the collector through handoff.
        let _initial_interaction = if process_started_alive {
            Some(process.interaction_lock().lock_owned().await)
        } else {
            None
        };
        // A command's eligibility must not change when it yields. The receipt
        // and End event still need a real exit 1 and exact terminal evidence.
        let classified_search = request.attempt_key.is_search_no_match(Some(1))
            || (!validation_process
                && crate::tools::shell_output_summary::ends_with_native_search(&request.hook_command));
        let _initial_exec_command_guard = if process_started_alive {
            let initial_exec_command_active = Arc::new(AtomicBool::new(true));
            registration.set_initial_exec_command_active(Arc::clone(&initial_exec_command_active));
            let initial_exec_command_guard = InitialExecCommandGuard {
                active: Arc::clone(&initial_exec_command_active),
            };
            let store_result = self
                .store_process(
                    Arc::clone(&process),
                    context,
                    &request.command_for_safety,
                    search_scope.clone(),
                    request.hook_command.clone(),
                    hook_cwd.clone(),
                    cwd.clone(),
                    start,
                    request.process_id,
                    process_id_reservation,
                    request.tty,
                    request.attempt_key.clone(),
                    request.managed_build_wait_key.take(),
                    request.raw_output_artifact.clone(),
                    Arc::clone(&initial_exec_command_active),
                    registration,
                    classified_search,
                    !request.tty && request.validation_launch,
                    validation_process.then_some(executor_started_at),
                    validation_owner,
                )
                .await;
            store_result?;
            Some(initial_exec_command_guard)
        } else {
            None
        };

        let yield_time_ms = clamp_initial_yield_time(request.yield_time_ms);
        let cold_start_allowance = cold_start_yield_allowance(yield_time_ms, executor_was_ready);
        // A launch that still needs a continuation was registered above, so
        // reaching the nested observation budget here cannot orphan it.
        // For the initial exec_command call, we both stream output to events
        // (via start_streaming_output above) and collect a snapshot here for
        // the tool response body.
        let OutputHandles {
            output_buffer,
            output_notify,
            output_closed,
            output_closed_notify,
            cancellation_token,
            ..
        } = process.output_handles();
        let deadline = start + Duration::from_millis(yield_time_ms);
        // A burst from a noninteractive command is progress, not completion.
        // Keep its existing observation window attached across quiet periods;
        // interactive terminals still yield promptly when a prompt is ready.
        let quiet_period = request.tty.then_some(INITIAL_OUTPUT_QUIET_PERIOD);
        let collected = Self::collect_output_until_deadline_with_quiet_yield(
            &output_buffer,
            &output_notify,
            &output_closed,
            &output_closed_notify,
            &cancellation_token,
            Some(context.session.subscribe_elicitation_pause_state()),
            deadline,
            observation_bound,
            finalization_bound,
            quiet_period,
            cold_start_allowance,
            &mut stall_handoff,
            matches!(context.source, ToolCallSource::CodeMode { .. })
                .then(|| context.turn.tool_call_acceptance.process_handoff()),
        )
        .await;
        let deadline = collected.finalization_deadline;
        registration.observation_deadline = Some(deadline);
        let output_ranges = collected.ranges;
        let collector_complete = collected.collector_complete;
        let stream_ranges = collected.stream_ranges;
        let observed = collected.observed;
        let collected = collected.bytes;
        // Observer shutdown wakes the collector but is not an exit receipt.
        // The independent watcher records a later confirmed termination.
        if process.has_exited() {
            mark_exec_process_exited();
        }
        if !process_started_alive && validation_process {
            context
                .turn
                .turn_timing_state
                .record_validation_exit(
                    Some(&context.call_id),
                    executor_started_at.elapsed(),
                    process.exit_code(),
                );
        }
        drop(tool_execution_timing_guard);
        let wall_time = Instant::now().saturating_duration_since(start);

        let text = String::from_utf8_lossy(&collected).into_owned();
        let chunk_id = generate_chunk_id();
        let failure = process.failure_message();
        if process_started_alive && let Some(message) = failure.as_ref() {
            return Err(self
                .fail_process_with_message(
                    request.process_id,
                    &process,
                    message.clone(),
                    FailureOutputContext::for_exec(context, request),
                    Some(&context.session.terminal_tasks),
                    failure_handback_bound(context.source.nested_deadline()),
                )
                .await);
        }
        let mut completion_pending = false;
        let process_id = request.process_id;
        let (response_process_id, exit_code, process_exited) = if process_started_alive {
            let (exit_code, exited) = self
                .refresh_process_state(process_id, &process)
                .await
                .observed_exit()
                .ok_or(UnifiedExecError::UnknownProcessId { process_id })?;
            (Some(process_id), exit_code, exited)
        } else {
            let exit_code = process.exit_code();
            let startup = registration
                .pending_startup_completion
                .take()
                .unwrap_or_else(|| unreachable!("a direct process still owns its accepted Begin"));
            let completion = start_direct_completion(
                registration,
                context,
                request,
                startup.cwd,
                failure.is_none() && classified_search,
                failure.clone(),
                wall_time,
                true,
            );
            match wait_for_direct_completion(completion, deadline).await {
                Some(result) => tool_history_error = result.err(),
                None => completion_pending = true,
            }

            (None, exit_code, true)
        };

        let original_token_count = approx_token_count(&text);
        let response = ExecCommandToolOutput {
            stream_chunks: if !process_started_alive {
                if let Some((snapshot, _)) = &nested_direct_output {
                    snapshot.stream_chunks(stream_ranges.as_ref())
                } else {
                    tokio::time::timeout_at(deadline, process.stream_chunks(stream_ranges.as_ref(), request.tty))
                        .await
                        .ok()
                        .flatten()
                }
            } else {
                None
            },
            process_output: if !process_started_alive {
                if let Some((snapshot, _)) = &nested_direct_output {
                    Some(Arc::clone(snapshot))
                } else {
                    tokio::time::timeout_at(deadline, process.snapshot_tool_output(request.tty))
                        .await
                        .ok()
                }
            } else {
                None
            },
            error: failure.clone(),
            sandbox_denied: false,
            validation: process.validation(),
            environment_receipt: process.environment_receipt(),
            event_call_id: context.call_id.clone(),
            chunk_id,
            wall_time: start.elapsed(),
            raw_output: collected,
            output_ranges,
            collector_complete,
            stream_ranges,
            truncation_policy: context.turn.model_info.truncation_policy.into(),
            max_output_tokens: request.max_output_tokens,
            quiet_on_success: false,
            process_id: response_process_id,
            session_capabilities: response_process_id
                .map(|_| process.session_capabilities(request.tty)),
            exit_code,
            process_exited,
            search_no_match: classified_search && exit_code == Some(1),
            original_token_count: Some(original_token_count),
            search_scope,
            hook_command: Some(request.hook_command.clone()),
            tool_cwd: hook_cwd,
            raw_output_artifact: if let Some((_, artifact)) = nested_direct_output {
                artifact
            } else {
                let artifact_bound = if process_started_alive {
                    deadline - OUTPUT_FINALIZATION_RESERVE / 2
                } else {
                    deadline
                };
                tokio::time::timeout_at(artifact_bound, process.raw_output_artifact())
                    .await
                    .ok()
                    .flatten()
                    .or_else(|| process.try_raw_output_artifact())
            },
            repair_notice: completion_pending.then(|| {
                "Process exited; command completion is still being recorded. Do not rerun the command.".into()
            }),
            validation_receipt_id: None,
            criterion_evidence: None,
            pending_deferred_completions: Vec::new(),
        };

        if process_started_alive
            && let Some(finalized_artifact) = response.raw_output_artifact.clone()
        {
            let update = context
                .session
                .services
                .command_execution
                .update_running_artifact(process_id, process.incarnation(), finalized_artifact);
            let _ = tokio::time::timeout_at(deadline - OUTPUT_FINALIZATION_RESERVE / 2, update).await;
        }

        if let Some(error) = tool_history_error {
            return Err(UnifiedExecError::ToolHistoryPersistence {
                message: error,
                exit_code: response.exit_code.unwrap_or(-1),
                duration: response.wall_time,
                event_call_id: Some(response.event_call_id.clone()),
                output: Some(Box::new(response)),
            });
        }
        // Direct output has no store consumer or replay cursor. Return the
        // captured response even when its tracked End has not persisted yet.
        if !process_started_alive {
            if failure.is_none() && !completion_pending {
                process.settle_cargo_reconciliation(&context.turn, request.tty).await;
            }
            return match failure {
                Some(message) => Err(UnifiedExecError::ProcessFailedWithOutput {
                    message,
                    output: Box::new(response),
                }),
                None => Ok(response),
            };
        }
        self.finish_and_acknowledge(
            &process, &output_buffer, request.tty, response, observed, start.elapsed(), deadline,
        ).await
    }

}

enum ProcessStatus {
    Running(Option<i32>),
    OutputPending(Option<i32>),
    Exited(Option<i32>),
    Unknown,
}

impl ProcessStatus {
    /// Output pending and fully drained both prove exit. Neither releases
    /// the registered handle; acknowledgement owns that transition.
    fn observed_exit(self) -> Option<(Option<i32>, bool)> {
        match self {
            Self::Running(code) => Some((code, false)),
            Self::OutputPending(code) | Self::Exited(code) => Some((code, true)),
            Self::Unknown => None,
        }
    }
}

