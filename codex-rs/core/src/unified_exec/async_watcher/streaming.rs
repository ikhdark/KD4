//! Relaying the output of a unified exec process as live deltas until it has drained.

use crate::exec::OutputDeltas;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use super::super::UnifiedExecContext;
use super::super::UnifiedExecError;
use super::super::process::ProcessOutputChunk;
use super::super::process::UnifiedExecProcess;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio::time::Sleep;
use tokio_util::sync::CancellationToken;

const TRAILING_OUTPUT_QUIET: Duration = Duration::from_millis(20);

fn trailing_output_deadline(now: Instant, hard_deadline: Instant) -> Instant {
    (now + TRAILING_OUTPUT_QUIET).min(hard_deadline)
}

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

/// Relay process output as ExecCommandOutputDelta events on UTF-8 boundaries.
// Preserve the shared unified-exec error shape at this process boundary.
#[allow(clippy::result_large_err)]
pub(crate) fn start_streaming_output(
    process: &Arc<UnifiedExecProcess>,
    context: &UnifiedExecContext,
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

        let mut deltas = OutputDeltas::new(&session_ref, &turn_ref, &call_id);

        let mut grace_sleep: Option<Pin<Box<Sleep>>> = None;
        let mut finishing = false;
        let mut trailing_deadline = None;
        let output_closed_notification = output_closed_notify.notified();
        tokio::pin!(output_closed_notification);
        output_closed_notification.as_mut().enable();
        let output_already_closed = output_closed.load(Ordering::Acquire);

        if output_already_closed {
            drain_queued_output(&mut receiver, &mut deltas);
        } else {
            loop {
                tokio::select! {
                        biased;

                        _ = &mut output_closed_notification => {
                            drain_queued_output(&mut receiver, &mut deltas);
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
                        drain_queued_output(&mut receiver, &mut deltas);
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
                                deltas.mark_gap(&lagged_output_marker(skipped));
                                continue;
                            },
                            Err(RecvError::Closed) => {
                                break;
                            }
                        };

                        deltas.push(chunk.stream, &chunk.bytes);
                    }
                }
            }
        }
        deltas.flush();
    });
    Ok(())
}

fn drain_queued_output(
    receiver: &mut tokio::sync::broadcast::Receiver<ProcessOutputChunk>,
    deltas: &mut OutputDeltas<'_>,
) {
    use tokio::sync::broadcast::error::TryRecvError;

    loop {
        match receiver.try_recv() {
            Ok(chunk) => deltas.push(chunk.stream, &chunk.bytes),
            Err(TryRecvError::Lagged(skipped)) => deltas.mark_gap(&lagged_output_marker(skipped)),
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
        }
    }
}
pub(crate) const TRAILING_OUTPUT_GRACE: Duration = Duration::from_millis(100);

pub(in crate::unified_exec) fn lagged_output_marker(skipped: u64) -> Vec<u8> {
    format!("\n[output unavailable: streaming receiver lagged by {skipped} chunk(s)]\n")
        .into_bytes()
}
