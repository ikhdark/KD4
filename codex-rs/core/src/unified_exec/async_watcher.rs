use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use tokio::sync::Notify;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::process::UnifiedExecProcess;
use super::process_manager::BackgroundTerminalAppend;
use crate::session::BackgroundCommandAppendReceipt;
use crate::session::session::Session;
use crate::session::turn::reconcile_turn_progress_event_async;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::SamplingToolOutcomeKind;
use crate::tools::command_execution::CommandExecutionId;
use crate::tools::command_execution::CommandExecutionLedger;
use crate::tools::command_execution::CompletionApplyResult;
use crate::tools::context::CommandExitEvidence;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolCallSource;
use crate::tools::events::ToolEmitter;
use crate::tools::events::ToolEventCtx;
use crate::tools::events::ToolEventStage;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;
use codex_code_mode::command_outcome::{CommandExit, CommandOutcome};
use codex_protocol::error::Result as CodexResult;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::exec_output::StreamOutput;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandSource;
use codex_protocol::protocol::ToolExecutionId;
use codex_protocol::protocol::ToolLifecycleTimerWait;
use codex_protocol::protocol::ToolLifecycleWakeReason;
use codex_utils_path_uri::PathUri;

pub(crate) const TRAILING_OUTPUT_GRACE: Duration = Duration::from_millis(100);
mod streaming;

pub(crate) use streaming::start_streaming_output;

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
        process.as_ref(),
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
/// single ExecCommandEnd event using process-owned output.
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
                .record_validation_exit(
                    Some(&call_id),
                    exit_observed_at.saturating_duration_since(validation_started_at),
                    process.exit_code(),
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
                .update_running_artifact(process_id, process.incarnation(), finalized_artifact)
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
        if terminal_result.is_ok() {
            process.settle_interrupted_check(&session_ref, &turn_ref, &call_id).await;
        }
        // Terminal publication does not own unread output. Preserve the
        // registered incarnation until its final response is acknowledged.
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
                        &session_ref, &turn_ref, &call_id, environment, &output,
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

/// Emit a unified exec completion using the process-owned output snapshot.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn emit_exec_end_for_unified_exec(
    session_ref: Arc<Session>,
    turn_ref: Arc<TurnContext>,
    call_id: String,
    command: Vec<String>,
    cwd: PathUri,
    process_id: Option<String>,
    process: &UnifiedExecProcess,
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
    let lifetime = process.observed_lifetime();
    let duration = lifetime.unwrap_or(duration);
    let owner = process_id.as_deref().and_then(|id| id.parse::<u32>().ok())
        .map(|id| (id, process.observe_shutdown(&session_ref, id)))
        .zip(execution_id)
        .map(|((id, receipt), parent)| (id, parent, receipt));
    process.settle_shutdown().await;
    let snapshot = process.snapshot_completion_output().await;
    let exit_code = process.exit_code();
    let process_exited = process.has_exited();
    // The delta relay can finish its grace window before the pipe reader reaches EOF.
    // Only the process-owned reader can attest that capture has drained.
    let output_drained = process.output_is_closed();
    let failure_cause = failure_cause.or_else(|| process.failure_message());
    let streams_are_exact = snapshot.streams_are_exact && !tty;
    let shutdown = process.shutdown_status();
    // One producer for direct and yielded commands. Polls, cached receipts and
    // unconfirmed termination must not create additional slow-command signals.
    if !tty && process_exited && shutdown.is_none() && let Some(elapsed) = lifetime {
        turn_ref.interventions.observe_command(process.launch_observed_at, elapsed);
    }
    let failure = failure_cause.is_some() || timed_out;
    let eligible = process_exited && output_drained && !tty && !failure && shutdown.is_none();
    let evidence = CommandExitEvidence {
        code: exit_code,
        classified_search,
        snapshot: eligible.then_some(&snapshot),
    };
    let result = evidence.result(process.result_scope.get().map(Arc::as_ref));
    let facts = CommandOutcome {
        exit: evidence.classify(result),
        result,
        exited: process_exited,
        has_handle: false,
        drained: Some(output_drained),
        failure,
        shutdown,
        pending: false,
    };
    // A drained terminal result must not lose its recovery locator to a busy
    // artifact mutex or an unfinished EOF publication. Reuse the process owner's
    // bounded readiness wait; events that precede drain remain nonblocking.
    let raw_output_artifact = if output_drained {
        process.raw_output_artifact().await
    } else {
        process.try_raw_output_artifact()
    };
    let observed = match &source {
        ToolCallSource::CodeMode { cell_id, .. } => turn_ref.extension_data
            .get::<codex_verification::ledger::Ledger>()
            .is_some_and(|ledger| ledger.capture(cell_id, &call_id, process.launch_observed_at, || {
                if !eligible {
                    return Err("unsettled, interrupted or terminal capture unavailable".into());
                }
                let [out, err] = snapshot.stream_digests.ok_or("native stream digests unavailable")?;
                Ok(codex_verification::workload::Observation {
                    call_id: call_id.clone(),
                    exit_code: exit_code.ok_or("unknown exit")?,
                    elapsed_ms: lifetime.ok_or("unknown duration")?.as_secs_f64() * 1000.0,
                    cpu_time_ms: snapshot.process_resources.and_then(|r| r.cpu_time_ms),
                    peak_working_set_bytes: snapshot.process_resources.and_then(|r| r.peak_working_set_bytes),
                    stdout_sha256: hex::encode(out.sha256),
                    stderr_sha256: hex::encode(err.sha256),
                    stdout_bytes: out.bytes,
                    stderr_bytes: err.bytes,
                    stdout: streams_are_exact.then(|| snapshot.stdout.clone()),
                    artifact: crate::tools::command_output_artifact::RawOutputArtifact::output_reference(
                        raw_output_artifact.as_ref(),
                    )["artifact_id"].as_str().map(str::to_owned),
                })
            })),
        _ => false,
    };
    if !observed && eligible && streams_are_exact && exit_code == Some(0) {
        turn_ref.interventions.inspect_report(&command, &snapshot.stdout);
    }
    crate::tools::reruns::finished(
        &session_ref,
        &call_id,
        exit_code.zip(lifetime).filter(|_| eligible && streams_are_exact),
        &snapshot,
    ).await;
    let mut metadata = codex_protocol::items::CommandExecutionOutputMetadata {
        incarnation: Some(process.incarnation().to_string()),
        process_exited,
        output_drained,
        shutdown,
        aggregated_output_is_exact: snapshot.aggregated_output_is_exact,
        streams_are_exact,
        decoding_lossy: false,
        display_reduced: false,
        search_no_match: facts.exit == CommandExit::SearchMiss,
        outcome: facts.result.map(|result| result.as_str().to_owned()),
        sandbox_denied: None,
        failure_cause,
        // Preserve a readable partial command-log locator too. Recovery
        // still reports incomplete capture; the id is not a completeness claim.
        raw_output_artifact_id: raw_output_artifact
            .and_then(|artifact| artifact.model_projection().0)
            .map(|id| id.to_string()),
    };
    if let Some((process_id, parent, shutdown_receipt)) = owner {
        // The mixed log cannot authenticate the original stream routing.
        // Retain only the terminal owner's exact bounded separate snapshot.
        let exact_streams = if process_exited && output_drained && !tty && snapshot.output_closed {
            snapshot.stream_chunks(Some(&[
                0..snapshot.stdout.len() as u64,
                0..snapshot.stderr.len() as u64,
            ]))
        } else {
            None
        };
        session_ref
            .services
            .command_execution
            .record_terminal_facts(
                (process_id, parent, process.session_capabilities(tty).incarnation),
                facts,
                shutdown_receipt,
                &metadata,
                exact_streams,
            )
            .await;
        if process_exited && output_drained {
            let outcome = SamplingToolOutcomeKind::from_control_success(facts.control_succeeded());
            let mut signal = serde_json::json!({"outcome": outcome.as_str()});
            if let Some(passed) = facts.validation_passed() {
                signal["collected_command_passed"] = passed.into();
            }
            let validation = process.validation();
            crate::tools::context::attach_command_validation(&mut signal,
                snapshot.aggregated_output.as_slice(),
                validation.as_ref(), exit_code, true);
            session_ref.services.command_execution.retain_terminal_validation_signal(
                process_id, parent, process.session_capabilities(tty).incarnation, signal).await;
        }
    }
    let display = snapshot.display_output();
    let raw = [&snapshot.aggregated_output, &snapshot.stdout, &snapshot.stderr];
    metadata.decoding_lossy = display.iter().zip(raw).any(|(bytes, raw)| {
        bytes.as_ref() != raw.as_slice() || std::str::from_utf8(bytes).is_err()
    });
    let [aggregated_output, stdout, stderr] =
        display.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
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
    let mut event_ctx = ToolEventCtx::new(
        session_ref.as_ref(),
        turn_ref.as_ref(),
        &call_id,
        tracker.as_ref(),
    )
    .with_call_source(&source);
    if process_exited && let Some(trace) = process.take_cargo() {
        session_ref.record_diagnostic("cargo_execution", serde_json::json!({
            "turn_id": turn_ref.sub_id, "call_id": call_id, "process_id": process_id,
            "parent_call_id": event_ctx.parent_call_id, "cell_id": event_ctx.parent_cell_id,
            "runtime_tool_call_id": event_ctx.runtime_tool_call_id,
            "exit_code": exit_code, "timed_out": timed_out, "output_drained": output_drained,
            "process_us": process.observed_lifetime().map(|t| t.as_micros() as u64),
            "trace": trace,
        })).await;
    }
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
    if let Some(environment) = process.environment.get() {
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

fn append_failure_message(mut output: String, message: &str) -> String {
    if output.is_empty() {
        return message.to_string();
    }
    output.push('\n');
    output.push_str(message);
    output
}

