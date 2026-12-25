//! Polling or writing to one retained process.

mod admission;
mod background_completions;
mod delivery;
mod observation_window;
mod polling;

use admission::Admission;
use delivery::DeliveredInput;
use delivery::StdinMutation;
use observation_window::ObservationWindow;
use observation_window::open_observation_window;

use codex_utils_output_truncation::approx_token_count;
use codex_utils_path_uri::PathUri;
use crate::tools::context::BoundSearch;
use crate::tools::context::ExecCommandToolOutput;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::generate_chunk_id;
use crate::unified_exec::process::OutputBuffer;
use crate::unified_exec::process::UnifiedExecProcess;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use super::FailureOutputContext;
use super::INITIAL_OUTPUT_QUIET_PERIOD;
use super::OUTPUT_FINALIZATION_RESERVE;
use super::failure_handback_bound;
use super::finish_exited_process_result;
use super::nested_poll_bound;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use codex_utils_output_truncation::TruncationPolicy;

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
        let input_operation = !request.input.is_empty() || request.close_stdin;
        let cancellation = mutation.as_ref().map(|mutation| mutation.cancellation);
        // Holds the interaction until the receipt is settled and acknowledged.
        let mut admitted = match self
            .admit_interaction(&request, locked_process, observation, cancellation, *observation_deadline)
            .await?
        {
            Admission::Admitted(admitted) => *admitted,
            Admission::Answered(response) => return Ok(*response),
        };
        let Some(ObservationWindow { start, deadline, mut wait }) =
            open_observation_window(&request, &admitted, input_operation).await
        else {
            return Ok(admitted.not_dispatched(&request));
        };
        let DeliveredInput { status_after_write, input_error } = if input_operation {
            match self.deliver_input(&request, &admitted.handles, deadline, mutation).await? {
                Some(delivered) => delivered,
                None => return Ok(admitted.not_dispatched(&request)),
            }
        } else {
            DeliveredInput::default()
        };

        let failure_metadata = FailureOutputContext::for_stdin(&admitted.handles, &request);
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
        } = admitted.handles;

        // The write still used the full bounded delivery deadline. Do not
        // wait for a response after delivery when the caller will send EOF.
        let (deadline, collection_bound) = if request.acknowledge_only {
            let now = Instant::now();
            (now, Some(now))
        } else {
            (deadline, admitted.observation_bound)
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
            &mut admitted.handoff,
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
