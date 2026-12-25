use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandOutputDeltaEvent;
use codex_protocol::protocol::ExecOutputStream;
use crate::exec::EXEC_OUTPUT_DELTA_CAP_NOTICE;
use crate::exec::OutputDeltaDecision;
use crate::exec::OutputDeltaLimiter;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use super::super::UnifiedExecContext;
use super::super::UnifiedExecError;
use crate::unified_exec::utf8_chunks::split_valid_utf8_prefix_with_max;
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

                        process_chunk(
                            &mut pending,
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

#[allow(clippy::too_many_arguments)]
async fn drain_queued_output(
    receiver: &mut tokio::sync::broadcast::Receiver<ProcessOutputChunk>,
    pending: &mut PendingOutput,
    call_id: &str,
    session_ref: &Arc<Session>,
    turn_ref: &Arc<TurnContext>,
    emitted_deltas: &OutputDeltaLimiter,
) {
    use tokio::sync::broadcast::error::TryRecvError;

    loop {
        match receiver.try_recv() {
            Ok(chunk) => {
                process_chunk(
                    pending,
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
    call_id: &str,
    session_ref: &Arc<Session>,
    turn_ref: &Arc<TurnContext>,
    emitted_deltas: &OutputDeltaLimiter,
    chunk: ProcessOutputChunk,
) {
    let stream = chunk.stream;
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
}

pub(crate) const TRAILING_OUTPUT_GRACE: Duration = Duration::from_millis(100);

pub(in crate::unified_exec) fn lagged_output_marker(skipped: u64) -> Vec<u8> {
    format!("\n[output unavailable: streaming receiver lagged by {skipped} chunk(s)]\n")
        .into_bytes()
}
