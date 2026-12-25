//! Owns sending input to a process without resending uncertain bytes.

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::process_manager::completion::ProcessStatus;
use crate::unified_exec::process_manager::deadlines::failure_handback_bound;
use crate::unified_exec::process_manager::failure::FailureOutputContext;

use super::PreparedProcessHandles;
use super::WriteStdinRequest;
use super::poll_stdin_before;

const PIPE_DRAIN_TIMED_OUT: &str =
    "close requested but pipe drain exceeded the yield deadline; the process remains available";
const INTERRUPT_UNCONFIRMED: &str =
    "interrupt delivery was not confirmed before the yield deadline; the signal was not retried and the session remains available";
const STDIN_UNCONFIRMED: &str =
    "stdin delivery was not confirmed before the yield deadline; do not resend automatically";
const STDIN_CLOSED: &str =
    "Input was not delivered because stdin closed. The process exit does not acknowledge this interaction.";

const INTERRUPT: &str = "\u{3}";

pub(super) struct StdinMutation<'a> {
    pub(super) cancellation: &'a CancellationToken,
    pub(super) started: bool,
}

/// What a dispatched operation left for the receipt. The default is a plain
/// acknowledged delivery.
#[derive(Default)]
pub(super) struct DeliveredInput {
    /// The exit already observed while settling a failed write.
    pub(super) status_after_write: Option<ProcessStatus>,
    pub(super) input_error: Option<String>,
}

impl UnifiedExecProcessManager {
    /// `None` when the backend was never polled, so nothing was sent.
    pub(super) async fn deliver_input(
        &self,
        request: &WriteStdinRequest<'_>,
        prepared_handles: &PreparedProcessHandles,
        deadline: Instant,
        mutation: Option<&mut StdinMutation<'_>>,
    ) -> Result<Option<DeliveredInput>, UnifiedExecError> {
        let process_id = request.process_id;
        let cancellation = mutation.as_ref().map(|mutation| mutation.cancellation);
        let mut status_after_write = None;
        let mut input_error = None;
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
            return Ok(None);
        }
        if let Some(mutation) = mutation {
            mutation.started = true;
        }
        if request.close_stdin {
            write.ok_or_else(|| UnifiedExecError::CloseStdin {
                message: PIPE_DRAIN_TIMED_OUT.into(),
            })??;
        } else if interrupt {
            write.ok_or_else(|| UnifiedExecError::process_failed(
                INTERRUPT_UNCONFIRMED.to_string(),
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
                            STDIN_UNCONFIRMED.to_string(),
                            FailureOutputContext::for_stdin(prepared_handles, request),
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
                            UnifiedExecError::StdinClosed => STDIN_CLOSED.to_string(),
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
        Ok(Some(DeliveredInput { status_after_write, input_error }))
    }
}
