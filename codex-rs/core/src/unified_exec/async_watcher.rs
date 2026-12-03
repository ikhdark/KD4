use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio::time::Sleep;
use tokio_util::sync::CancellationToken;

use super::UnifiedExecContext;
use super::UnifiedExecError;
pub(super) use super::head_tail_buffer::omitted_output_marker;
use super::head_tail_buffer::split_valid_utf8_prefix_with_max;
use super::process::ProcessOutputChunk;
use super::process::ProcessOutputEvent;
use super::process::ProcessOutputGap;
use super::process::UnifiedExecProcess;
use super::process_manager::BackgroundTerminalAppend;
use crate::exec::EXEC_OUTPUT_DELTA_CAP_NOTICE;
use crate::exec::OutputDeltaDecision;
use crate::exec::OutputDeltaLimiter;
use crate::session::BackgroundCommandAppendReceipt;
use crate::session::session::Session;
use crate::session::turn::reconcile_turn_progress_event_async;
use crate::session::turn_context::TurnContext;
use crate::tools::command_execution::CommandExecutionId;
use crate::tools::command_execution::CommandExecutionLedger;
use crate::tools::command_execution::CompletionApplyResult;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolCallSource;
use crate::tools::events::ToolEmitter;
use crate::tools::events::ToolEventCtx;
use crate::tools::events::ToolEventStage;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;
use crate::unified_exec::head_tail_buffer::HeadTailBuffer;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::exec_output::StreamOutput;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandOutputDeltaEvent;
use codex_protocol::protocol::ExecCommandSource;
use codex_protocol::protocol::ExecOutputStream;
use codex_protocol::protocol::ToolExecutionId;
use codex_protocol::protocol::ToolLifecycleTimerWait;
use codex_protocol::protocol::ToolLifecycleWakeReason;
use codex_utils_path_uri::PathUri;

pub(crate) const TRAILING_OUTPUT_GRACE: Duration = Duration::from_millis(100);
const TRAILING_OUTPUT_QUIET: Duration = Duration::from_millis(20);

fn trailing_output_deadline(now: Instant, hard_deadline: Instant) -> Instant {
    (now + TRAILING_OUTPUT_QUIET).min(hard_deadline)
}

/// Upper bound for a single ExecCommandOutputDelta chunk emitted by unified exec.
///
/// The unified exec output buffer already caps *retained* output (see
/// `UNIFIED_EXEC_OUTPUT_MAX_BYTES`), but we also cap per-event payload size so
/// downstream event consumers (especially app-server JSON-RPC) don't have to
/// process arbitrarily large delta payloads.
const UNIFIED_EXEC_OUTPUT_DELTA_MAX_BYTES: usize = 8192;

struct OutputDrainedGuard {
    token: CancellationToken,
}

impl Drop for OutputDrainedGuard {
    fn drop(&mut self) {
        // Latch completion even when a waiter has not started yet. Multiple consumers wait for
        // output drain on fast commands, so this must wake all current and future waiters.
        self.token.cancel();
    }
}

/// Spawn a background task that continuously reads from the PTY, appends to the
/// shared transcript, and emits ExecCommandOutputDelta events on UTF-8
/// boundaries.
// Preserve the shared unified-exec error shape at this process boundary.
#[allow(clippy::result_large_err)]
pub(crate) fn start_streaming_output(
    process: &Arc<UnifiedExecProcess>,
    context: &UnifiedExecContext,
    transcript: Arc<Mutex<HeadTailBuffer>>,
) -> Result<(), UnifiedExecError> {
    let Some(mut receiver) = process.take_output_receiver() else {
        return Err(UnifiedExecError::process_failed(
            "unified exec streaming output receiver was already taken".to_string(),
        ));
    };
    let output_handles = process.output_handles();
    let output_closed = output_handles.output_closed;
    let output_closed_notify = output_handles.output_closed_notify;
    let exit_token = output_handles.cancellation_token;
    let output_drained = process.output_drained_token();
    let process_ref = Arc::clone(process);

    let session_ref = Arc::clone(&context.session);
    let turn_ref = Arc::clone(&context.turn);
    let call_id = context.call_id.clone();

    tokio::spawn(async move {
        use tokio::sync::broadcast::error::RecvError;

        let _output_drained_guard = OutputDrainedGuard {
            token: output_drained,
        };

        let mut pending = PendingOutput::default();
        let emitted_deltas = OutputDeltaLimiter::default();

        let mut grace_sleep: Option<Pin<Box<Sleep>>> = None;
        let mut finishing = false;
        let mut trailing_deadline = None;
        let output_closed_notification = output_closed_notify.notified();
        tokio::pin!(output_closed_notification);
        output_closed_notification.as_mut().enable();
        let output_already_closed = output_closed.load(Ordering::Acquire);

        if output_already_closed {
            drain_queued_output(
                &mut receiver,
                &mut pending,
                &transcript,
                &call_id,
                &session_ref,
                &turn_ref,
                &emitted_deltas,
            )
            .await;
        } else {
            loop {
                tokio::select! {
                        biased;

                        _ = &mut output_closed_notification => {
                            drain_queued_output(
                                &mut receiver,
                                &mut pending,
                                &transcript,
                                &call_id,
                                &session_ref,
                                &turn_ref,
                                &emitted_deltas,
                            ).await;
                            break;
                        }

                    _ = exit_token.cancelled(), if grace_sleep.is_none() && !finishing => {
                        let now = Instant::now();
                        let hard_deadline = now + TRAILING_OUTPUT_GRACE;
                        trailing_deadline = Some(hard_deadline);
                        let deadline = trailing_output_deadline(now, hard_deadline);
                        grace_sleep.replace(Box::pin(tokio::time::sleep_until(deadline)));
                    }

                    _ = async {
                        if let Some(sleep) = grace_sleep.as_mut() {
                            sleep.as_mut().await;
                        }
                    }, if grace_sleep.is_some() => {
                        process_ref.finish_termination();
                        finishing = true;
                        grace_sleep = None;
                        drain_queued_output(
                            &mut receiver,
                            &mut pending,
                            &transcript,
                            &call_id,
                            &session_ref,
                            &turn_ref,
                            &emitted_deltas,
                        ).await;
                        // finish releases the terminal but the native PTY
                        // producer still owns a bounded EOF drain. Consume its
                        // final chunks before publishing output-drained.
                    }

                    received = receiver.recv() => {
                        // Activity extends the quiet window, but a child holding
                        // the pipe cannot extend the existing hard drain bound.
                        if let (Some(sleep), Some(hard_deadline)) =
                            (grace_sleep.as_mut(), trailing_deadline)
                        {
                            sleep.as_mut().reset(trailing_output_deadline(
                                Instant::now(), hard_deadline,
                            ));
                        }
                        let chunk = match received {
                            Ok(chunk) => chunk,
                            Err(RecvError::Lagged(skipped)) => {
                                handle_lagged_output(
                                    skipped,
                                    &mut pending,
                                    &transcript,
                                    &call_id,
                                    &session_ref,
                                    &turn_ref,
                                    &emitted_deltas,
                                ).await;
                                continue;
                            },
                            Err(RecvError::Closed) => {
                                break;
                            }
                        };

                        process_output_event(
                            &mut pending,
                            &transcript,
                            &call_id,
                            &session_ref,
                            &turn_ref,
                            &emitted_deltas,
                            chunk,
                        ).await;
                    }
                }
            }
        }
        flush_pending(
            &mut pending,
            &call_id,
            &session_ref,
            &turn_ref,
            &emitted_deltas,
        )
        .await;
    });
    Ok(())
}

pub(super) fn lagged_output_marker(skipped: u64) -> Vec<u8> {
    format!("\n[output unavailable: streaming receiver lagged by {skipped} chunk(s)]\n")
        .into_bytes()
}

struct ProcessOutputWaiterGuard(Arc<crate::turn_timing::TurnTimingState>);

impl ProcessOutputWaiterGuard {
    fn new(turn_timing: &Arc<crate::turn_timing::TurnTimingState>) -> Self {
        turn_timing.adjust_process_output_waiters(1);
        Self(Arc::clone(turn_timing))
    }
}

async fn wait_for_sticky_lifecycle_signal(signal: &CancellationToken) {
    let cancelled = signal.cancelled();
    tokio::pin!(cancelled);
    if signal.is_cancelled() {
        return;
    }
    cancelled.await;
}

async fn observe_process_exit(
    signal: &CancellationToken,
    ledger: &CommandExecutionLedger,
    process_id: u32,
    command_execution_id: CommandExecutionId,
    parent_tool_execution_id: &ToolExecutionId,
    exit_code: impl Into<Option<i32>>,
) -> CompletionApplyResult {
    wait_for_sticky_lifecycle_signal(signal).await;
    ledger
        .mark_process_exited(
            process_id,
            command_execution_id,
            parent_tool_execution_id,
            exit_code,
        )
        .await
}

pub(super) async fn wait_for_process_output_drain(signal: &CancellationToken) {
    wait_for_sticky_lifecycle_signal(signal).await;
}

pub(super) async fn wait_for_process_output_finalization(
    output_drained: &CancellationToken,
    output_closed: &AtomicBool,
    output_closed_notify: &Notify,
) {
    wait_for_process_output_drain(output_drained).await;

    let closed = output_closed_notify.notified();
    tokio::pin!(closed);
    closed.as_mut().enable();
    if output_closed.load(Ordering::Acquire) {
        return;
    }
    closed.await;
}

#[allow(clippy::too_many_arguments)]
async fn emit_process_terminal_event(
    process: &Arc<UnifiedExecProcess>,
    session_ref: &Arc<Session>,
    turn_ref: &Arc<TurnContext>,
    call_id: &str,
    command: &[String],
    cwd: &PathUri,
    process_id: u32,
    transcript: &Arc<Mutex<HeadTailBuffer>>,
    failure_message: Option<&str>,
    tty: bool,
    classified_search: bool,
    timed_out: bool,
    duration: Duration,
    source: &ToolCallSource,
    tracker: Option<&SharedTurnDiffTracker>,
    execution_id: Option<&str>,
    append: &BackgroundTerminalAppend,
) -> Result<(), String> {
    let record_append = |receipt| append.record(receipt);
    let persistence_result = emit_exec_end_for_unified_exec(
        Arc::clone(session_ref),
        Arc::clone(turn_ref),
        call_id.to_string(),
        command.to_vec(),
        cwd.clone(),
        Some(process_id.to_string()),
        Arc::clone(transcript),
        String::new(),
        Some(process.as_ref()),
        tty,
        classified_search,
        failure_message.map(str::to_owned),
        timed_out,
        duration,
        source.clone(),
        tracker.cloned(),
        execution_id,
        Some(&record_append),
    )
    .await;
    if let Err(error) = &persistence_result {
        append.record_unknown(error.to_string());
        // Completion describes the process that actually ran. Report the failed
        // durability barrier separately, then let the watcher finish cleanup.
        // The session also rejects model dispatch while this failure is pending.
        session_ref
            .send_event(
                turn_ref,
                EventMsg::Error(ErrorEvent {
                    message: error.to_string(),
                    codex_error_info: Some(CodexErrorInfo::Other),
                }),
            )
            .await;
    }
    persistence_result.map_err(|error| error.to_string())
}

impl Drop for ProcessOutputWaiterGuard {
    fn drop(&mut self) {
        self.0.adjust_process_output_waiters(-1);
    }
}

/// Spawn a background watcher that waits for the PTY to exit and then emits a
/// single ExecCommandEnd event with the aggregated transcript.
#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_exit_watcher(
    process: Arc<UnifiedExecProcess>,
    session_ref: Arc<Session>,
    turn_ref: Arc<TurnContext>,
    call_id: String,
    command: Vec<String>,
    cwd: PathUri,
    process_id: u32,
    command_execution_id: CommandExecutionId,
    parent_tool_execution_id: ToolExecutionId,
    transcript: Arc<Mutex<HeadTailBuffer>>,
    started_at: Instant,
    source: ToolCallSource,
    tracker: Option<SharedTurnDiffTracker>,
    tool_dispatch_timing: Option<Arc<ToolDispatchTiming>>,
    tty: bool,
    classified_search: bool,
    validation_started_at: Option<Instant>,
    native_validation_targets: Option<Vec<crate::validation_task::NativeValidationTarget>>,
    mut append: BackgroundTerminalAppend,
) {
    let exit_token = process.cancellation_token();
    let output_drained = process.output_drained_token();
    let terminal_completion = process.register_terminal_completion();
    tokio::spawn(async move {
        turn_ref
            .turn_timing_state
            .record_tool_sample_block_reason_async(
                codex_protocol::protocol::NextSampleBlockReason::WaitingForProcessCleanup,
            )
            .await;
        wait_for_sticky_lifecycle_signal(&exit_token).await;
        // An observation-channel failure wakes cleanup but is not exit evidence.
        let (session_ref, memo_already_published) = if !process.has_exited()
            && let Err(error) = process.terminate_confirmed().await
        {
            terminal_completion.send_replace(Some(Err(format!(
                "process observation failed and termination was not confirmed: {error}"
            ))));
            // Keep the original caller memo and unique End producer, without
            // self-retaining the manager that owns native-cleanup retries.
            let weak_session = Arc::downgrade(&session_ref);
            drop(session_ref);
            if !append.wait_for_confirmed_termination().await {
                return;
            }
            let Some(session_ref) = weak_session.upgrade() else {
                return;
            };
            (session_ref, true)
        } else {
            (session_ref, false)
        };
        let exit_observed_at = Instant::now();
        let duration = process
            .observed_lifetime()
            .unwrap_or_else(|| exit_observed_at.saturating_duration_since(started_at));
        if let Some(validation_started_at) = validation_started_at {
            turn_ref
                .turn_timing_state
                .record_executed_validation_duration(
                    exit_observed_at.saturating_duration_since(validation_started_at),
                );
        }
        // Policy finalization can wait after exit. Keep both the lifecycle
        // marker and its wait receipt at the observed exit, before that wait.
        if let Some(timing) = tool_dispatch_timing.as_ref() {
            timing.mark_exec_process_exited();
            timing.record_timer_wait(ToolLifecycleTimerWait {
                wait_kind: "process_exit".to_string(),
                wake_reason: ToolLifecycleWakeReason::Completed,
                ..Default::default()
            });
            turn_ref
                .turn_timing_state
                .record_background_tool_process_exit_async(
                    &call_id,
                    timing.snapshot(exit_observed_at),
                )
                .await;
        }
        let failure_message = process.failure_message();
        let exit_code = process.exit_code();
        let completion = observe_process_exit(
            &exit_token,
            &session_ref.services.command_execution,
            process_id,
            command_execution_id,
            &parent_tool_execution_id,
            exit_code,
        )
        .await;
        let tracked = matches!(
            completion,
            CompletionApplyResult::Applied | CompletionApplyResult::AlreadyApplied
        );
        debug_assert!(
            !matches!(completion, CompletionApplyResult::Stale),
            "stale process completion cannot own live command state"
        );
        let output_waiter_guard = ProcessOutputWaiterGuard::new(&turn_ref.turn_timing_state);
        turn_ref
            .turn_timing_state
            .record_tool_sample_block_reason_async(
                codex_protocol::protocol::NextSampleBlockReason::WaitingForProcessCleanup,
            )
            .await;
        let output_wait_started_at_ms = turn_ref.turn_timing_state.monotonic_offset_ms();
        let output_handles = process.output_handles();
        wait_for_process_output_finalization(
            &output_drained,
            output_handles.output_closed.as_ref(),
            output_handles.output_closed_notify.as_ref(),
        )
        .await;
        drop(output_waiter_guard);
        if let Some(timing) = tool_dispatch_timing.as_ref() {
            timing.record_timer_wait(ToolLifecycleTimerWait {
                wait_kind: "output_drain".to_string(),
                effective_timeout_ms: Some(
                    turn_ref
                        .turn_timing_state
                        .monotonic_offset_ms()
                        .saturating_sub(output_wait_started_at_ms),
                ),
                wake_reason: ToolLifecycleWakeReason::Completed,
                ..Default::default()
            });
        }

        if !tracked {
            tracing::debug!(
                process_id,
                "background command bookkeeping was already released"
            );
        }

        if let Some(finalized_artifact) = process.raw_output_artifact().await {
            session_ref
                .services
                .command_execution
                .update_running_artifact(process_id, finalized_artifact)
                .await;
        }
        let terminal_result = emit_process_terminal_event(
            &process,
            &session_ref,
            &turn_ref,
            &call_id,
            &command,
            &cwd,
            process_id,
            &transcript,
            failure_message.as_deref(),
            tty,
            classified_search,
            false,
            duration,
            &source,
            tracker.as_ref(),
            Some(&parent_tool_execution_id.0),
            &append,
        )
        .await;
        let delivered_at = Instant::now();
        let finalization = session_ref
            .services
            .command_execution
            .retire_completed_process(command_execution_id, &parent_tool_execution_id)
            .await;
        reconcile_turn_progress_event_async(
            &turn_ref.turn_timing_state,
            0,
            "background process cleanup",
        )
        .await;
        if tracked
            && !matches!(
                finalization,
                CompletionApplyResult::Applied | CompletionApplyResult::AlreadyApplied
            )
        {
            tracing::debug!(
                process_id,
                "completed command bookkeeping was already released after delivery"
            );
        }

        if let Some(tracker) = tracker.as_ref() {
            let observed_mutation_revision = tracker.lock().await.current_mutation_revision();
            session_ref
                .services
                .command_execution
                .observe_repository_revision(&turn_ref.sub_id, observed_mutation_revision)
                .await;
        }
        if terminal_result.is_ok() && process.confirmed_validation_interruption().await {
            crate::validation_task::policy_attempt_interrupted(&session_ref, &turn_ref, &call_id).await;
        }
        if terminal_result.is_err() {
            // Fatal completion cannot return an output acknowledgement to the
            // caller. Release this exact exited owner before publishing failure.
            session_ref
                .services
                .unified_exec_manager
                .release_failed_completion(process_id, &process)
                .await;
        }
        if !memo_already_published {
            // Only the exact launch watcher sees native exit, drain and the
            // accepted terminal publication. An observer cannot construct
            // validation proof from its own call or turn.
            if terminal_result.is_ok() && tracked && process.native_validation_passed()
                && let Some(targets) = native_validation_targets
                && let Some(environment) = process.environment.get()
            {
                let output = process.snapshot_tool_output(tty).await;
                // End publication already waited for artifact readiness.
                let mut artifact = process.try_raw_output_artifact();
                if output.streams_are_exact
                    && let Some(proof) = crate::validation_task::retain_compilation_success(
                        &session_ref, &turn_ref, &call_id, environment, &cwd, &output,
                        &mut artifact, Some(process.incarnation()), duration, Some(targets),
                        || process.native_validation_passed(),
                    ).await
                {
                    process.retain_native_validation_proof(proof);
                }
            }
            let previous_completion = terminal_completion.send_replace(Some(terminal_result));
            debug_assert!(
                previous_completion.is_none(),
                "watcher completion is published once"
            );
        }
        let lifecycle = tool_dispatch_timing
            .as_ref()
            .map(|timing| timing.snapshot(delivered_at));
        tracing::info!(
            event.name = "codex.exec_command.background_lifecycle",
            declared_validation = ?process.validation(),
            validation_coverage_status = "unverified",
            conversation.id = %session_ref.thread_id,
            turn_id = %turn_ref.sub_id,
            call_id,
            process_id,
            // Publication helpers do not acknowledge channel acceptance or
            // client receipt. They do establish that emission was attempted.
            terminal_event_emission_attempted = true,
            request_to_spawn_ms = lifecycle
                .as_ref()
                .and_then(|snapshot| snapshot.exec_request_to_spawn_ms)
                .unwrap_or(0),
            spawn_to_exit_ms = lifecycle
                .as_ref()
                .and_then(|snapshot| snapshot.exec_spawn_to_exit_ms)
                .unwrap_or_else(|| u64::try_from(
                    exit_observed_at.saturating_duration_since(started_at).as_millis()
                ).unwrap_or(u64::MAX)),
            exit_to_emission_attempt_ms = u64::try_from(
                delivered_at.saturating_duration_since(exit_observed_at).as_millis()
            ).unwrap_or(u64::MAX),
            "background exec lifecycle finalized"
        );
    });
}

#[allow(clippy::too_many_arguments)]
async fn drain_queued_output(
    receiver: &mut tokio::sync::broadcast::Receiver<ProcessOutputEvent>,
    pending: &mut PendingOutput,
    transcript: &Arc<Mutex<HeadTailBuffer>>,
    call_id: &str,
    session_ref: &Arc<Session>,
    turn_ref: &Arc<TurnContext>,
    emitted_deltas: &OutputDeltaLimiter,
) {
    use tokio::sync::broadcast::error::TryRecvError;

    loop {
        match receiver.try_recv() {
            Ok(chunk) => {
                process_output_event(
                    pending,
                    transcript,
                    call_id,
                    session_ref,
                    turn_ref,
                    emitted_deltas,
                    chunk,
                )
                .await;
            }
            Err(TryRecvError::Lagged(skipped)) => {
                handle_lagged_output(
                    skipped,
                    pending,
                    transcript,
                    call_id,
                    session_ref,
                    turn_ref,
                    emitted_deltas,
                )
                .await;
            }
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_lagged_output(
    skipped: u64,
    pending: &mut PendingOutput,
    transcript: &Arc<Mutex<HeadTailBuffer>>,
    call_id: &str,
    session_ref: &Arc<Session>,
    turn_ref: &Arc<TurnContext>,
    emitted_deltas: &OutputDeltaLimiter,
) {
    // A lag creates a gap in the byte stream, so an incomplete code point cannot be completed by
    // a later received chunk.
    for stream in [ExecOutputStream::Stdout, ExecOutputStream::Stderr] {
        flush_gap_tail(
            pending,
            call_id,
            session_ref,
            turn_ref,
            emitted_deltas,
            stream,
        )
        .await;
    }
    {
        let mut guard = transcript.lock().await;
        guard.record_lagged_chunks(skipped);
    }
    emit_output_delta(
        call_id,
        session_ref,
        turn_ref,
        emitted_deltas,
        ExecOutputStream::Stdout,
        &lagged_output_marker(skipped),
    )
    .await;
}

async fn process_output_event(
    pending: &mut PendingOutput,
    transcript: &Arc<Mutex<HeadTailBuffer>>,
    call_id: &str,
    session_ref: &Arc<Session>,
    turn_ref: &Arc<TurnContext>,
    emitted_deltas: &OutputDeltaLimiter,
    event: ProcessOutputEvent,
) {
    match event {
        ProcessOutputEvent::Chunk(chunk) => {
            process_chunk(
                pending,
                transcript,
                call_id,
                session_ref,
                turn_ref,
                emitted_deltas,
                chunk,
            )
            .await;
        }
        ProcessOutputEvent::Gap(ProcessOutputGap::Evicted(skipped)) => {
            handle_lagged_output(
                skipped,
                pending,
                transcript,
                call_id,
                session_ref,
                turn_ref,
                emitted_deltas,
            )
            .await;
        }
        ProcessOutputEvent::Gap(ProcessOutputGap::Capture(stream)) => {
            // A producer capture loss affects only its tagged stream. Another
            // pipe may still complete a scalar split over its own chunks.
            let transcript_seam = pending.last_transcript_stream.as_ref() == Some(&stream);
            flush_gap_tail(
                pending,
                call_id,
                session_ref,
                turn_ref,
                emitted_deltas,
                stream,
            )
            .await;
            let mut guard = transcript.lock().await;
            if transcript_seam {
                guard.record_output_seam();
            }
            guard.record_incomplete_capture();
        }
    }
}

async fn flush_gap_tail(
    pending: &mut PendingOutput,
    call_id: &str,
    session_ref: &Arc<Session>,
    turn_ref: &Arc<TurnContext>,
    emitted_deltas: &OutputDeltaLimiter,
    stream: ExecOutputStream,
) {
    let tail = match &stream {
        ExecOutputStream::Stdout => &mut pending.stdout,
        ExecOutputStream::Stderr => &mut pending.stderr,
    };
    if !tail.is_empty() {
        // Only an incomplete scalar is retained. Publish its lossy form so
        // downstream streaming decoders cannot carry it across the same gap.
        let bytes = std::mem::take(tail);
        emit_output_delta(
            call_id,
            session_ref,
            turn_ref,
            emitted_deltas,
            stream,
            String::from_utf8_lossy(&bytes).as_bytes(),
        )
        .await;
    }
}

async fn process_chunk(
    pending: &mut PendingOutput,
    transcript: &Arc<Mutex<HeadTailBuffer>>,
    call_id: &str,
    session_ref: &Arc<Session>,
    turn_ref: &Arc<TurnContext>,
    emitted_deltas: &OutputDeltaLimiter,
    chunk: ProcessOutputChunk,
) {
    transcript.lock().await.push_chunk(&chunk.bytes);
    let stream = chunk.stream;
    if !chunk.bytes.is_empty() {
        pending.last_transcript_stream = Some(stream.clone());
    }
    let pending = match &stream {
        ExecOutputStream::Stdout => &mut pending.stdout,
        ExecOutputStream::Stderr => &mut pending.stderr,
    };
    if emitted_deltas.is_suppressed() {
        pending.clear();
        return;
    }
    pending.extend_from_slice(&chunk.bytes);
    emit_pending(
        pending,
        call_id,
        session_ref,
        turn_ref,
        emitted_deltas,
        stream.clone(),
        false,
    )
    .await;
}

async fn flush_pending(
    pending: &mut PendingOutput,
    call_id: &str,
    session_ref: &Arc<Session>,
    turn_ref: &Arc<TurnContext>,
    emitted_deltas: &OutputDeltaLimiter,
) {
    emit_pending(
        &mut pending.stdout,
        call_id,
        session_ref,
        turn_ref,
        emitted_deltas,
        ExecOutputStream::Stdout,
        true,
    )
    .await;
    emit_pending(
        &mut pending.stderr,
        call_id,
        session_ref,
        turn_ref,
        emitted_deltas,
        ExecOutputStream::Stderr,
        true,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn emit_pending(
    pending: &mut Vec<u8>,
    call_id: &str,
    session_ref: &Arc<Session>,
    turn_ref: &Arc<TurnContext>,
    emitted_deltas: &OutputDeltaLimiter,
    stream: ExecOutputStream,
    flush_incomplete: bool,
) {
    let mut remaining = pending.as_slice();
    while !emitted_deltas.is_suppressed() {
        let Some(prefix) = split_valid_utf8_prefix_with_max(
            &mut remaining,
            UNIFIED_EXEC_OUTPUT_DELTA_MAX_BYTES,
            flush_incomplete,
        ) else {
            break;
        };
        emit_output_delta(
            call_id,
            session_ref,
            turn_ref,
            emitted_deltas,
            stream.clone(),
            prefix,
        )
        .await;
    }
    let consumed = pending.len() - remaining.len();
    if emitted_deltas.is_suppressed() {
        pending.clear();
    } else {
        pending.drain(..consumed);
    }
}

async fn emit_output_delta(
    call_id: &str,
    session_ref: &Arc<Session>,
    turn_ref: &Arc<TurnContext>,
    emitted_deltas: &OutputDeltaLimiter,
    stream: ExecOutputStream,
    chunk: &[u8],
) {
    let chunk = match emitted_deltas.claim(chunk.len()) {
        OutputDeltaDecision::Emit => chunk.to_vec(),
        OutputDeltaDecision::EmitCapNotice => EXEC_OUTPUT_DELTA_CAP_NOTICE.to_vec(),
        OutputDeltaDecision::Suppress => return,
    };

    let event = ExecCommandOutputDeltaEvent {
        call_id: call_id.to_string(),
        stream,
        chunk,
    };
    session_ref.try_send_live_event(Event {
        id: turn_ref.sub_id.clone(),
        msg: EventMsg::ExecCommandOutputDelta(event),
    });
}

#[derive(Default)]
struct PendingOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    last_transcript_stream: Option<ExecOutputStream>,
}

/// Emit an ExecCommandEnd event for a unified exec session. When `process` is
/// present its completion snapshot supplies aggregated_output, stdout and stderr;
/// only without a process is the transcript used, falling back to the provided
/// text when the transcript is empty.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn emit_exec_end_for_unified_exec(
    session_ref: Arc<Session>,
    turn_ref: Arc<TurnContext>,
    call_id: String,
    command: Vec<String>,
    cwd: PathUri,
    process_id: Option<String>,
    transcript: Arc<Mutex<HeadTailBuffer>>,
    fallback_output: String,
    process: Option<&UnifiedExecProcess>,
    tty: bool,
    classified_search: bool,
    failure_cause: Option<String>,
    timed_out: bool,
    duration: Duration,
    source: ToolCallSource,
    tracker: Option<SharedTurnDiffTracker>,
    execution_id: Option<&str>,
    record_background_append: Option<&(dyn Fn(BackgroundCommandAppendReceipt) + Sync)>,
) -> CodexResult<()> {
    // Public command lifetime uses the same process-owned host observations for
    // quick and background completion, not collection/drain/publication time.
    // Without confirmed exit, retain the explicitly non-exited legacy interval.
    let duration = process
        .and_then(UnifiedExecProcess::observed_lifetime)
        .unwrap_or(duration);
    let snapshot = match process {
        Some(process) => Some(process.snapshot_completion_output().await),
        None => None,
    };
    let exit_code = process.and_then(UnifiedExecProcess::exit_code);
    let process_exited = process.is_some_and(UnifiedExecProcess::has_exited);
    // The delta relay can finish its grace window before the pipe reader reaches EOF.
    // Only the process-owned reader can attest that capture has drained.
    let output_drained = process.is_some_and(UnifiedExecProcess::output_is_closed);
    let sandbox_denied = process.is_some_and(UnifiedExecProcess::sandbox_denied);
    let failure_cause =
        failure_cause.or_else(|| process.and_then(UnifiedExecProcess::failure_message));
    let streams_are_exact = snapshot
        .as_ref()
        .is_some_and(|output| output.streams_are_exact)
        && !tty;
    let search_no_match = !sandbox_denied
        && crate::tools::context::ExecCommandToolOutput::classified_search_no_match_is_success(
            classified_search,
            exit_code,
            failure_cause.as_deref(),
            process_exited,
            output_drained && !tty,
            snapshot.as_ref(),
        );
    // A drained terminal result must not lose its recovery locator to a busy
    // artifact mutex or an unfinished EOF publication. Reuse the process owner's
    // bounded readiness wait; events that precede drain remain nonblocking.
    let raw_output_artifact = match process {
        Some(process) if output_drained => process.raw_output_artifact().await,
        Some(process) => process.try_raw_output_artifact(),
        None => None,
    };
    let mut metadata = codex_protocol::items::CommandExecutionOutputMetadata {
        incarnation: process.map(|process| process.incarnation().to_string()),
        process_exited,
        output_drained,
        aggregated_output_is_exact: snapshot
            .as_ref()
            .is_some_and(|output| output.aggregated_output_is_exact),
        streams_are_exact,
        decoding_lossy: false,
        display_reduced: false,
        search_no_match,
        sandbox_denied: sandbox_denied.then_some(true),
        failure_cause,
        // Preserve a readable partial command-log locator too. Recovery
        // still reports incomplete capture; the id is not a completeness claim.
        raw_output_artifact_id: raw_output_artifact
            .and_then(|artifact| artifact.model_projection().0)
            .map(|id| id.to_string()),
    };
    if let (Some(process_id), Some(parent), Some(process)) = (
        process_id.as_deref().and_then(|id| id.parse::<u32>().ok()),
        execution_id,
        process,
    ) {
        session_ref
            .services
            .command_execution
            .record_terminal_facts(
                process_id,
                parent,
                process.session_capabilities(tty).incarnation,
                exit_code,
                metadata.failure_cause.as_deref(),
                sandbox_denied,
                search_no_match,
                process_exited,
                output_drained,
            )
            .await;
        if process_exited && output_drained {
            let mut signal = serde_json::json!({"outcome": if !sandbox_denied
                && metadata.failure_cause.is_none()
                && (exit_code == Some(0) || search_no_match) { "success" } else { "failure" }});
            if !sandbox_denied {
                let validation = process.validation();
                crate::tools::context::attach_command_validation(&mut signal,
                    snapshot.as_ref().map(|output| output.aggregated_output.as_slice()).unwrap_or_default(),
                    validation.as_ref(), exit_code, true);
            }
            session_ref.services.command_execution.retain_terminal_validation_signal(
                process_id, parent, process.session_capabilities(tty).incarnation, signal).await;
        }
    }
    let (aggregated_output, stdout, stderr) = if let Some(output) = snapshot {
        let display = output.display_output();
        let raw = [&output.aggregated_output, &output.stdout, &output.stderr];
        metadata.decoding_lossy = display.iter().zip(raw).any(|(bytes, raw)| {
            bytes.as_ref() != raw.as_slice() || std::str::from_utf8(bytes).is_err()
        });
        let [aggregated, stdout, stderr] =
            display.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        (aggregated, stdout, stderr)
    } else {
        let output = resolve_aggregated_output(&transcript, fallback_output).await;
        (output.clone(), output, String::new())
    };
    // The legacy formatting helper requires a number. Never publish that sentinel
    // as process evidence: canonical items and their compatibility events are nullable.
    let output = ExecToolCallOutput {
        exit_code: exit_code.unwrap_or(-1),
        stdout: StreamOutput::new(stdout),
        stderr: StreamOutput::new(stderr),
        aggregated_output: StreamOutput::new(aggregated_output),
        duration,
        timed_out,
    };
    let projected = crate::tools::project_exec_output_for_model_with_budget(
        &output,
        turn_ref.model_info.truncation_policy.into(),
        None,
        None,
    );
    metadata.display_reduced = projected.reduced;
    let mut formatted_output = projected.text;
    if exit_code.is_none() {
        formatted_output = formatted_output.replacen("Exit code: -1", "Exit code: unavailable", 1);
    }
    if let Some(failure) = &metadata.failure_cause {
        formatted_output = append_failure_message(formatted_output, failure);
    }
    if sandbox_denied {
        formatted_output = append_failure_message(
            formatted_output, &crate::tools::context::executor_sandbox_denial_failure().message,
        );
    }
    let mut event_ctx = ToolEventCtx::new(
        session_ref.as_ref(),
        turn_ref.as_ref(),
        &call_id,
        tracker.as_ref(),
    )
    .with_call_source(&source);
    event_ctx.observed_exit_code = Some(exit_code);
    event_ctx.execution_id = execution_id;
    event_ctx.output_metadata = Some(&metadata);
    event_ctx.record_background_append = record_background_append;
    let mut emitter = ToolEmitter::unified_exec(
        &command,
        cwd,
        ExecCommandSource::UnifiedExecStartup,
        process_id,
    );
    if let Some(environment) = process.and_then(|process| process.environment.get()) {
        emitter = emitter.with_captured_environment(environment);
    }
    emitter
        .emit(
            event_ctx,
            ToolEventStage::Success {
                output,
                applied_patch_delta: None,
                formatted_output: Some(formatted_output),
            },
        )
        .await
}

pub(super) async fn resolve_aggregated_output(
    transcript: &Arc<Mutex<HeadTailBuffer>>,
    fallback: String,
) -> String {
    let guard = transcript.lock().await;
    let omitted_bytes = guard.omitted_bytes();
    let retained = guard.to_bytes_with_loss_notice(&[]);
    let lagged_chunks = guard.lagged_chunks();
    let layout = guard.stream_layout();
    drop(guard);

    let aggregated_output = if retained.is_empty() {
        fallback
    } else {
        String::from_utf8_lossy(&layout.display_bytes(&retained)).into_owned()
    };
    append_output_loss_markers(aggregated_output, omitted_bytes, lagged_chunks)
}

fn append_output_loss_markers(
    mut output: String,
    omitted_bytes: usize,
    lagged_chunks: u64,
) -> String {
    if omitted_bytes > 0 {
        let marker = String::from_utf8_lossy(&omitted_output_marker(omitted_bytes)).into_owned();
        if !output.contains(marker.as_str()) {
            output.push_str(&marker);
        }
    }
    if lagged_chunks > 0 {
        let marker = String::from_utf8_lossy(&lagged_output_marker(lagged_chunks)).into_owned();
        if !output.contains(marker.as_str()) {
            output.push_str(&marker);
        }
    }
    output
}

fn append_failure_message(mut output: String, message: &str) -> String {
    if output.is_empty() {
        return message.to_string();
    }
    output.push('\n');
    output.push_str(message);
    output
}

