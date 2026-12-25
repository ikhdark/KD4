//! Polling or writing to one retained process.

mod background_completions;
mod polling;

use codex_protocol::protocol::ToolLifecycleTimerWait;
use codex_protocol::protocol::ToolLifecycleWakeReason;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_path_uri::PathUri;
use crate::tools::context::BoundSearch;
use crate::tools::context::ExecCommandToolOutput;
use crate::tools::tool_dispatch_trace::active_tool_dispatch_timing;
use crate::unified_exec::MAX_YIELD_TIME_MS;
use crate::unified_exec::MIN_YIELD_TIME_MS;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::generate_chunk_id;
use crate::unified_exec::head_tail_buffer::HeadTailBuffer;
use crate::unified_exec::process::OutputBuffer;
use crate::unified_exec::process::UnifiedExecProcess;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use super::FailureOutputContext;
use super::INITIAL_OUTPUT_QUIET_PERIOD;
use super::OUTPUT_FINALIZATION_RESERVE;
use super::ProcessStatus;
use super::failure_handback_bound;
use super::finish_exited_process_result;
use super::nested_poll_bound;
use super::output_observation_bound;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use codex_utils_output_truncation::TruncationPolicy;

const INTERRUPT: &str = "\u{3}";

struct StdinMutation<'a> {
    cancellation: &'a CancellationToken,
    started: bool,
}

/// Tokio's timeout polls its inner future first. Keep its timer wakeup, but
/// check the absolute bound before each poll of an effect-bearing operation.
async fn poll_stdin_before<F: std::future::Future>(
    deadline: Option<Instant>,
    cancellation: Option<&CancellationToken>,
    operation: F,
) -> Option<F::Output> {
    let mut operation = std::pin::pin!(operation);
    let guarded = std::future::poll_fn(|cx| {
        if deadline.is_some_and(|bound| Instant::now() >= bound)
            || cancellation.is_some_and(CancellationToken::is_cancelled)
        {
            std::task::Poll::Ready(None)
        } else {
            operation.as_mut().poll(cx).map(Some)
        }
    });
    let wait = async {
        match deadline {
            Some(bound) => tokio::time::timeout_at(bound, guarded).await.ok().flatten(),
            None => guarded.await,
        }
    };
    if let Some(cancellation) = cancellation {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => None,
            result = wait => result,
        }
    } else {
        wait.await
    }
}

// Record the manager's actual deadline, including failures before collection.
struct WriteStdinWait(ToolLifecycleTimerWait);

impl Drop for WriteStdinWait {
    fn drop(&mut self) {
        if let Some(timing) = active_tool_dispatch_timing() {
            timing.record_timer_wait(self.0.clone());
        }
    }
}

/// Borrowed process state prepared for a `write_stdin` or poll operation.
pub(super) struct PreparedProcessHandles {
    search_scope: Option<Arc<BoundSearch>>,
    process: Arc<UnifiedExecProcess>,
    output_buffer: OutputBuffer,
    output_notify: Arc<Notify>,
    output_closed: Arc<AtomicBool>,
    output_closed_notify: Arc<Notify>,
    cancellation_token: CancellationToken,
    pause_state: Option<watch::Receiver<bool>>,
    pub(super) call_id: String,
    pub(super) hook_command: String,
    pub(super) hook_cwd: Option<PathUri>,
    process_id: u32,
    search_exit_one_is_no_match: bool,
    pub(super) tty: bool,
    validation_launch: bool,
    terminal_tasks: Option<tokio_util::task::TaskTracker>,
}

impl UnifiedExecProcessManager {
    pub(crate) async fn write_stdin(
        &self,
        request: WriteStdinRequest<'_>,
    ) -> Result<ExecCommandToolOutput, UnifiedExecError> {
        self.write_stdin_with_observation_mode(request, WriteStdinObservation::Poll, None)
            .await
    }

    /// Report whether the backend was polled, independently of the child result.
    pub(crate) async fn write_stdin_interaction(
        &self,
        request: WriteStdinRequest<'_>,
        cancellation: &CancellationToken,
    ) -> (Result<ExecCommandToolOutput, UnifiedExecError>, bool) {
        let mut mutation = StdinMutation {
            cancellation,
            started: false,
        };
        let result = self
            .write_stdin_with_observation_mode(
                request,
                WriteStdinObservation::Poll,
                Some(&mut mutation),
            )
            .await;
        (result, mutation.started)
    }

    pub(crate) async fn write_stdin_until_output(
        &self,
        request: WriteStdinRequest<'_>,
    ) -> Result<ExecCommandToolOutput, UnifiedExecError> {
        self.write_stdin_with_observation_mode(request, WriteStdinObservation::UntilOutput, None)
            .await
    }

    async fn write_stdin_with_observation_mode(
        &self,
        request: WriteStdinRequest<'_>,
        observation: WriteStdinObservation,
        mutation: Option<&mut StdinMutation<'_>>,
    ) -> Result<ExecCommandToolOutput, UnifiedExecError> {
        let handler_started_at = Instant::now();
        let process_id = request.process_id;
        let finalization_bound = nested_poll_bound(request.nested_deadline);
        let result = async {
            let process = {
                let store = self.process_store.lock().await;
                if observation != WriteStdinObservation::BackgroundCompletion
                    && let Some(response) = Self::finished_stdin_response(&store, &request)
                {
                    return response;
                }
                store
                    .processes
                    .get(&request.process_id)
                    .map(|entry| Arc::clone(&entry.process))
                    .ok_or(UnifiedExecError::UnknownProcessId {
                        process_id: request.process_id,
                    })?
            };
            let started_at = Instant::now();
            let mut hard_deadline = finalization_bound;
            let result = self
                .write_stdin_inner(request, &process, observation, mutation, &mut hard_deadline)
                .await;
            if observation == WriteStdinObservation::BackgroundCompletion || result.is_ok() {
                // The inner poll has already finalized successful output.
                // A background drain also hands back errors without suspending
                // after taking ownership of their output.
                result
            } else {
                finish_exited_process_result(
                    Some(&process),
                    result,
                    Instant::now().saturating_duration_since(started_at),
                    hard_deadline,
                )
                .await
            }
        }
        .await;
        tracing::info!(target: "codex_core::unified_exec::process_manager", {
            event.name = "codex.exec.handler_completed",
            operation = "write_stdin", process_id,
            handler_elapsed_ms = u64::try_from(handler_started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
            success = result.is_ok(),
        }, "handler elapsed includes interaction admission and result finalization");
        result
    }

    async fn write_stdin_inner(
        &self,
        request: WriteStdinRequest<'_>,
        locked_process: &Arc<UnifiedExecProcess>,
        observation: WriteStdinObservation,
        mutation: Option<&mut StdinMutation<'_>>,
        observation_deadline: &mut Option<Instant>,
    ) -> Result<ExecCommandToolOutput, UnifiedExecError> {
        let process_id = request.process_id;

        // The background candidate scan cannot reserve the interaction.
        // Recheck without joining the queue, before updating last_used; a
        // user poll admitted since the scan owns this process for this drain.
        let background_interaction = if observation == WriteStdinObservation::BackgroundCompletion {
            Some(locked_process.interaction_lock().try_lock_owned().map_err(|_| {
                UnifiedExecError::process_failed("background completion skipped a busy process".into())
            })?)
        } else {
            None
        };

        // Capture stable controls before spending the interaction-queue budget.
        // Timeout handback must not reacquire store or artifact readiness locks.
        let prepared_handles = match self
            .prepare_process_handles(process_id, locked_process)
            .await
        {
            Ok(handles) => handles,
            Err(error) => {
                if observation == WriteStdinObservation::BackgroundCompletion {
                    return Err(error);
                }
                let store = self.process_store.lock().await;
                return Self::finished_stdin_response(&store, &request).unwrap_or(Err(error));
            }
        };

        // Register polls before joining the FIFO lock queue. A writer first
        // joins that queue, then wakes registered polls; no notification can be
        // lost between acquiring the lock and starting output collection.
        let interaction_requested = locked_process.interaction_requested();
        let input_operation = !request.input.is_empty() || request.close_stdin;
        let mut handoff = (!input_operation).then(|| {
            let mut notified = Box::pin(Arc::clone(&interaction_requested).notified_owned());
            notified.as_mut().enable();
            notified
        });
        let queue_started_at = Instant::now();
        // Queueing shares the requested yield window even for direct calls.
        // An empty admitted poll may still use its existing idle minimum; we
        // cannot inspect its output until it owns the interaction.
        let max_yield = if input_operation {
            MAX_YIELD_TIME_MS
        } else {
            self.max_write_stdin_yield_time_ms
        };
        let observation_bound = output_observation_bound(*observation_deadline);
        let requested_admission_ms = request.yield_time_ms.max(MIN_YIELD_TIME_MS).min(max_yield);
        let admission_deadline = queue_started_at + Duration::from_millis(requested_admission_ms);
        let admission_deadline =
            observation_bound.map_or(admission_deadline, |bound| admission_deadline.min(bound));
        let cancellation = mutation.as_ref().map(|mutation| mutation.cancellation);
        let lock = locked_process.interaction_lock().lock_owned();
        tokio::pin!(lock);
        let guard = async {
            if !input_operation {
                lock.await
            } else {
                match futures::poll!(&mut lock) {
                    std::task::Poll::Ready(guard) => guard,
                    std::task::Poll::Pending => {
                        interaction_requested.notify_waiters();
                        lock.await
                    }
                }
            }
        };
        let guard = if background_interaction.is_some() {
            background_interaction
        } else if input_operation {
            poll_stdin_before(Some(admission_deadline), cancellation, guard).await
        } else {
            tokio::select! {
                biased;
                result = tokio::time::timeout_at(admission_deadline, guard) => result.ok(),
                _ = crate::unified_exec::wait_for_turn_handoff(request.turn_handoff) => None,
            }
        };
        let not_admitted = || {
            Self::unadmitted_interaction_result(
                &prepared_handles,
                &request,
                queue_started_at.elapsed(),
            )
        };
        let Some(_interaction_guard) = guard else {
            tracing::debug!(target: "codex_core::unified_exec::process_manager",
                process_id,
                interaction_queue_wait_ms = queue_started_at.elapsed().as_millis(),
                "unified exec interaction not admitted within the owner budget"
            );
            return Ok(not_admitted());
        };
        tracing::debug!(target: "codex_core::unified_exec::process_manager",
            process_id,
            interaction_queue_wait_ms = queue_started_at.elapsed().as_millis(),
            "unified exec interaction lock acquired"
        );

        // A preceding poll may have retired this process while we queued.
        {
            let store = self.process_store.lock();
            let store = if input_operation {
                let Some(store) = poll_stdin_before(Some(admission_deadline), cancellation, store).await else {
                    return Ok(not_admitted());
                };
                store
            } else {
                let Ok(store) = tokio::time::timeout_at(admission_deadline, store).await else {
                    return Ok(not_admitted());
                };
                store
            };
            if observation == WriteStdinObservation::BackgroundCompletion {
                if !store.processes.get(&process_id).is_some_and(|entry| {
                    Arc::ptr_eq(&entry.process, locked_process)
                        && Self::background_completion_ready(entry)
                }) {
                    return Err(UnifiedExecError::UnknownProcessId { process_id });
                }
            } else if let Some(response) = Self::finished_stdin_response(&store, &request) {
                return response;
            }
        }
        if request.acknowledge_only && prepared_handles.tty {
            return Err(UnifiedExecError::StdinModeRefused {
                message: "acknowledge_only requires piped stdin, not a terminal; input was not delivered",
            });
        }
        if request.close_stdin && prepared_handles.tty {
            return Err(UnifiedExecError::StdinModeRefused {
                message: "terminal input cannot be half-closed; use pipe_stdin=true with tty=false, not Ctrl-D",
            });
        }
        if !request.input.is_empty() && locked_process.has_exited() {
            return Err(UnifiedExecError::StdinProcessExited { process_id });
        }
        if !request.input.is_empty() && locked_process.termination_was_requested() {
            return Err(UnifiedExecError::StdinModeRefused {
                message: "process shutdown requested; input was not delivered",
            });
        }

        let mut status_after_write = None;
        let mut input_error = None;
        let yield_time_ms = {
            // Empty polls use configurable background timeout bounds. Non-empty
            // writes keep a fixed max cap so interactive stdin remains responsive.
            // Only undelivered output justifies a sub-five-second empty poll.
            // The interaction guard serializes this check with acknowledgement.
            let new_output = if input_operation {
                false
            } else {
                let output = match tokio::time::timeout_at(admission_deadline, prepared_handles.output_buffer.lock()).await {
                    Ok(output) => output,
                    Err(_) => return Ok(not_admitted()),
                };
                output.has_uncollected_output()
                    || output
                        .pending_output()
                        .is_some_and(HeadTailBuffer::has_uncollected_output)
            };
            let minimum = if !input_operation && !new_output {
                crate::unified_exec::MIN_EMPTY_YIELD_TIME_MS
            } else {
                MIN_YIELD_TIME_MS
            };
            request.yield_time_ms.max(minimum).min(max_yield)
        };
        // The yield timeout bounds the write and process-reaction window.
        // Failure cleanup confirms termination under its separate deadline.
        let start = Instant::now();
        // Whatever the caller asked for, observation ends inside the nested
        // budget that queueing has already drawn down. The minimum yield
        // durations above bound the request, never the enclosing deadline.
        let deadline = queue_started_at + Duration::from_millis(yield_time_ms);
        let deadline = observation_bound.map_or(deadline, |bound| deadline.min(bound));
        let effective_timeout_ms =
            u64::try_from(deadline.saturating_duration_since(start).as_millis())
                .unwrap_or(u64::MAX);
        let mut wait = WriteStdinWait(ToolLifecycleTimerWait {
            wait_kind: "write_stdin_yield".to_string(),
            requested_timeout_ms: Some(request.yield_time_ms),
            effective_timeout_ms: Some(effective_timeout_ms),
            deadline_at_ms: active_tool_dispatch_timing()
                .and_then(|timing| timing.deadline_after_ms(effective_timeout_ms)),
            wake_reason: ToolLifecycleWakeReason::Cancelled,
            sequence: 0,
        });

        if input_operation {
            let process = &prepared_handles.process;
            let interrupt = !prepared_handles.tty && request.input == INTERRUPT;
            // Prevent first dispatch after cancellation, but keep the existing bounded
            // delivery path once an operation has been polled.
            let mut started = false;
            let write = poll_stdin_before(Some(deadline), None, async {
                if cancellation.is_some_and(CancellationToken::is_cancelled) {
                    return None;
                }
                started = true;
                Some(if request.close_stdin {
                    process.close_stdin().await
                } else if interrupt {
                    process.interrupt().await
                } else {
                    process.write(request.input.as_bytes()).await
                })
            })
            .await
            .flatten();
            if !started {
                return Ok(not_admitted());
            }
            if let Some(mutation) = mutation {
                mutation.started = true;
            }
            if request.close_stdin {
                write.ok_or_else(|| UnifiedExecError::CloseStdin {
                    message: "close requested but pipe drain exceeded the yield deadline; the process remains available".into(),
                })??;
            } else if interrupt {
                write.ok_or_else(|| UnifiedExecError::process_failed(
                    "interrupt delivery was not confirmed before the yield deadline; the signal was not retried and the session remains available".to_string(),
                ))??;
            } else {
                let write = match write {
                    Some(write) => write,
                    // Only terminal input interprets embedded ETX. The lone
                    // pipe interrupt was handled above; every other pipe write
                    // is data. A timed-out send has not acquired admission.
                    None if !prepared_handles.tty || !request.input.contains(INTERRUPT) => {
                        return Err(UnifiedExecError::StdinQueueTimeout);
                    }
                    None => {
                        // The abandoned write contained Ctrl-C. Keep custody on the
                        // existing termination path rather than automatically resending it.
                        return Err(self
                            .fail_process_with_message(
                                process_id,
                                process,
                                "stdin delivery was not confirmed before the yield deadline; do not resend automatically".to_string(),
                                FailureOutputContext::for_stdin(&prepared_handles, &request),
                                prepared_handles.terminal_tasks.as_ref(),
                                failure_handback_bound(request.nested_deadline),
                            )
                            .await);
                    }
                };
                match write {
                    Ok(()) => {}
                    Err(err) => {
                        let bound = failure_handback_bound(request.nested_deadline);
                        let status = tokio::time::timeout_at(bound, self.refresh_process_state(process_id, process)).await.ok();
                        if matches!(status, Some(ProcessStatus::Exited(_))) {
                            input_error = Some(match err {
                                UnifiedExecError::StdinClosed => "Input was not delivered because stdin closed. The process exit does not acknowledge this interaction.".to_string(),
                                error @ UnifiedExecError::StdinInputTooLarge { .. } => {
                                    format!("{error}. The process exit does not acknowledge this interaction.")
                                }
                                error => format!("Input delivery was not acknowledged: {error}. Delivery is uncertain; do not resend automatically. The process exit is independent."),
                            });
                            status_after_write = status;
                        } else {
                            return Err(err);
                        }
                    }
                }
            }
        }

        let failure_metadata = FailureOutputContext::for_stdin(&prepared_handles, &request);
        let PreparedProcessHandles {
            process,
            output_buffer,
            output_notify,
            output_closed,
            output_closed_notify,
            cancellation_token,
            pause_state,
            call_id,
            hook_command,
            hook_cwd,
            process_id,
            search_scope,
            search_exit_one_is_no_match,
            tty,
            validation_launch,
            terminal_tasks,
            ..
        } = prepared_handles;

        // The write still used the full bounded delivery deadline. Do not
        // wait for a response after delivery when the caller will send EOF.
        let (deadline, collection_bound) = if request.acknowledge_only {
            let now = Instant::now();
            (now, Some(now))
        } else {
            (deadline, observation_bound)
        };
        let collected = Self::collect_output_until_deadline_with_quiet_yield(
            &output_buffer,
            &output_notify,
            &output_closed,
            &output_closed_notify,
            &cancellation_token,
            pause_state,
            deadline,
            collection_bound,
            *observation_deadline,
            // Only a successful TTY write may use the interactive quiet
            // policy. Piped writes and validation progress keep their waits.
            ((tty && input_error.is_none()
                || !input_operation && observation == WriteStdinObservation::UntilOutput)
                && !request.acknowledge_only
                && !validation_launch
                && process.validation().is_none())
            .then_some(INITIAL_OUTPUT_QUIET_PERIOD),
            Duration::ZERO,
            &mut handoff,
            request.turn_handoff,
        )
        .await;
        wait.0.wake_reason = collected.wake_reason;
        let deadline = collected.finalization_deadline;
        *observation_deadline = Some(deadline);
        let output_ranges = collected.ranges;
        let collector_complete = collected.collector_complete;
        let stream_ranges = collected.stream_ranges;
        let observed = collected.observed;
        let collected = collected.bytes;
        let wall_time = Instant::now().saturating_duration_since(start);


        let chunk_id = generate_chunk_id();
        if let Some(message) = process.failure_message() {
            return Err(self
                .fail_process_with_message(
                    process_id,
                    &process,
                    message,
                    failure_metadata,
                    terminal_tasks.as_ref(),
                    failure_handback_bound(request.nested_deadline),
                )
                .await);
        }

        // The interaction owns the original call id. A concurrently retired
        // process can still provide a final observation, never a live handle.
        let status = if let Some(status) = status_after_write {
            status
        } else {
            self.refresh_process_state(process_id, &process).await
        };
        let (process_id, exit_code, process_exited) = match status.observed_exit() {
            Some((code, exited)) => (Some(process_id), code, exited),
            None if process.has_exited() => (None, process.exit_code(), true),
            None => return Err(UnifiedExecError::UnknownProcessId { process_id }),
        };
        let text = String::from_utf8_lossy(&collected).into_owned();
        let original_token_count = approx_token_count(&text);

        let response = ExecCommandToolOutput {
            stream_chunks: None,
            process_output: if process_exited && process_id.is_none() {
                tokio::time::timeout_at(deadline, process.snapshot_tool_output(tty)).await.ok()
            } else {
                None
            },
            error: None,
            sandbox_denied: false,
            environment_receipt: process.environment_receipt(),
            validation: process.validation(),
            event_call_id: call_id,
            chunk_id,
            wall_time,
            raw_output: collected,
            output_ranges,
            collector_complete,
            stream_ranges,
            truncation_policy: request.truncation_policy,
            max_output_tokens: request.max_output_tokens,
            quiet_on_success: false,
            process_id,
            session_capabilities: process_id.map(|_| process.session_capabilities(tty)),
            exit_code,
            process_exited,
            search_no_match: search_exit_one_is_no_match && exit_code == Some(1),
            original_token_count: Some(original_token_count),
            search_scope,
            hook_command: Some(hook_command),
            tool_cwd: hook_cwd,
            raw_output_artifact: tokio::time::timeout_at(
                deadline - OUTPUT_FINALIZATION_RESERVE / 2,
                process.raw_output_artifact(),
            )
            .await
            .ok()
            .flatten()
            .or_else(|| process.try_raw_output_artifact()),
            repair_notice: None,
            validation_receipt_id: None,
            criterion_evidence: None,
            pending_deferred_completions: Vec::new(),
        };

        // Retire and cache the command's own verdict first. A rejected
        // interaction belongs only to the caller that attempted it.
        let mut response = self.finish_and_acknowledge(
            &process, &output_buffer, tty, response, observed, start.elapsed(), deadline,
        ).await?;
        if let Some(error) = input_error {
            response.error = Some(error);
            response.validation_receipt_id = None;
            response.criterion_evidence = None;
        }
        Ok(response)
    }

}

#[derive(Debug)]
pub(crate) struct WriteStdinRequest<'a> {
    pub process_id: u32,
    pub input: &'a str,
    pub close_stdin: bool,
    pub acknowledge_only: bool,
    pub yield_time_ms: u64,
    pub max_output_tokens: Option<usize>,
    pub truncation_policy: TruncationPolicy,
    /// Instant a code-mode wrapper timeout fires for the enclosing nested call.
    ///
    /// Lock queueing and output observation are both charged against it, so the
    /// poll can return a yielded process handle before the wrapper drops the
    /// call. `None` for a direct model call, which the wrapper does not bound.
    pub nested_deadline: Option<std::time::Instant>,
    /// Only nested observers belong to a cell that may outlive this turn.
    pub turn_handoff: Option<&'a CancellationToken>,
}

pub(in crate::unified_exec) async fn wait_for_turn_handoff(handoff: Option<&CancellationToken>) {
    match handoff {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::unified_exec) enum WriteStdinObservation {
    Poll,
    UntilOutput,
    BackgroundCompletion,
}
