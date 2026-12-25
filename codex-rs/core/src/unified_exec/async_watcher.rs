//! Observing the exit of one registered process and settling its bookkeeping in order.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::process::UnifiedExecProcess;
use super::process_manager::BackgroundTerminalAppend;
use crate::session::session::Session;
use crate::session::turn::reconcile_turn_progress_event_async;
use crate::session::turn_context::TurnContext;
use crate::tools::command_execution::CommandExecutionId;
use crate::tools::command_execution::CommandExecutionLedger;
use crate::tools::command_execution::CompletionApplyResult;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolCallSource;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;
use codex_protocol::protocol::ToolExecutionId;
use codex_protocol::protocol::ToolLifecycleTimerWait;
use codex_protocol::protocol::ToolLifecycleWakeReason;
use codex_utils_path_uri::PathUri;

mod streaming;

pub(crate) use streaming::start_streaming_output;
use crate::unified_exec::command_end::emit_process_terminal_event;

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
