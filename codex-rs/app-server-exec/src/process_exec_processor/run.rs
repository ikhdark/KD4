//! Supervise a spawned process and order its output and exit notifications behind the spawn reply.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_app_server_protocol_types::ProcessExitUnconfirmedNotification;
use codex_app_server_protocol_types::ProcessExitedNotification;
use codex_app_server_protocol_types::ProcessOutputDeltaNotification;
use codex_app_server_protocol_types::ProcessOutputStream;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_rpc::error_code::internal_error;
use codex_app_server_rpc::outgoing_message::ConnectionId;
use codex_app_server_rpc::outgoing_message::OutgoingEnvelope;
use codex_app_server_rpc::outgoing_message::OutgoingMessage;
use codex_app_server_rpc::outgoing_message::OutgoingMessageSender;
use codex_app_server_rpc::outgoing_message::RESOURCE_DELIVERY_TIMEOUT;
use codex_core::exec::ExecExpirationOutcome;
use codex_core::exec::IO_DRAIN_TIMEOUT_MS;
use codex_protocol::exec_output::bytes_to_string_smart_with_truncation;
use codex_utils_pty::SpawnedProcess;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::ProcessControl;
use super::ProcessControlRequest;
use super::RunProcessParams;
use crate::native_process::EXEC_TIMEOUT_EXIT_CODE;
use crate::native_process::NativeExitObservation;
use crate::native_process::handle_process_resize;
use crate::native_process::observe_process_exit;
use crate::native_process::recover_unobserved_process_exit;
use crate::native_process::request_terminate_off_runtime;
use crate::output::OUTPUT_CHUNK_SIZE_HINT;
use crate::output::OutputByteCap;
use crate::stdin::spawn_stdin_writer;

struct SpawnProcessOutputParams {
    connection_id: ConnectionId,
    process_handle: String,
    output_rx: mpsc::Receiver<Vec<u8>>,
    stdio_timeout_rx: watch::Receiver<bool>,
    outgoing: Arc<OutgoingMessageSender>,
    stream: ProcessOutputStream,
    stream_output: bool,
    output_bytes_cap: Option<usize>,
    connection_cancellation: CancellationToken,
    response_ready: CancellationToken,
}

#[derive(Default)]
struct ProcessOutputCapture {
    text: String,
    cap_reached: bool,
    base64: Option<String>,
    drain_timed_out: bool,
    reached_eof: bool,
}

pub(super) async fn run_process(params: RunProcessParams) {
    let RunProcessParams {
        outgoing,
        request_id,
        process_handle,
        spawned,
        control_rx,
        write_rx,
        stream_stdin,
        stream_stdout_stderr,
        expiration,
        output_bytes_cap,
        connection_cancellation,
        terminal_cleanup,
        response_publication,
    } = params;
    let response_ready = CancellationToken::new();
    let response_barrier = async {
        let Ok(Some(fence)) = response_publication.await else {
            return false;
        };
        if matches!(
            tokio::time::timeout(RESOURCE_DELIVERY_TIMEOUT, fence.wait()).await,
            Ok(true)
        ) {
            return true;
        }
        tracing::warn!(
            target: "codex_app_server_exec::process_exec_processor",
            connection_id = ?request_id.connection_id,
            "process/spawn response did not reach the requester route");
        outgoing.fail_connection_delivery(request_id.connection_id).await;
        false
    };
    tokio::pin!(response_barrier);
    let mut response_processed = false;
    let mut control_rx = control_rx;
    let mut control_open = true;
    let mut connection_cancelled = false;
    let expiration = expiration.wait_with_outcome();
    tokio::pin!(expiration);
    let SpawnedProcess {
        session,
        stdout_rx,
        stderr_rx,
        exit_rx,
    } = spawned;
    let session = Arc::new(session);
    let native_exit = observe_process_exit(&session, exit_rx);
    let recovery = recover_unobserved_process_exit(&session);
    let unknown_exit_delivery = async {
        tokio::select! {
            biased;
            _ = connection_cancellation.cancelled() => return,
            _ = response_ready.cancelled() => {}
        }
        publish_process_exit_unconfirmed(
            &outgoing,
            request_id.connection_id,
            &process_handle,
            &connection_cancellation,
            /*cleanup_pending*/ true,
        )
        .await;
    };
    tokio::pin!(native_exit, recovery, unknown_exit_delivery);
    let mut observation_lost = false;
    let mut unknown_exit_reported = false;
    let mut expiration_outcome = None;
    let mut termination_retry = None;
    let (stdio_timeout_tx, stdio_timeout_rx) = watch::channel(false);
    let stdin_writer_handle = spawn_stdin_writer(
        Arc::clone(&session),
        write_rx,
        stream_stdin,
        "stdin streaming is not enabled for this process",
    );

    let stdout_handle = collect_spawn_process_output(SpawnProcessOutputParams {
        connection_id: request_id.connection_id,
        process_handle: process_handle.clone(),
        output_rx: stdout_rx,
        stdio_timeout_rx: stdio_timeout_rx.clone(),
        outgoing: Arc::clone(&outgoing),
        stream: ProcessOutputStream::Stdout,
        stream_output: stream_stdout_stderr,
        output_bytes_cap,
        connection_cancellation: connection_cancellation.clone(),
        response_ready: response_ready.clone(),
    });
    let stderr_handle = collect_spawn_process_output(SpawnProcessOutputParams {
        connection_id: request_id.connection_id,
        process_handle: process_handle.clone(),
        output_rx: stderr_rx,
        stdio_timeout_rx,
        outgoing: Arc::clone(&outgoing),
        stream: ProcessOutputStream::Stderr,
        stream_output: stream_stdout_stderr,
        output_bytes_cap,
        connection_cancellation: connection_cancellation.clone(),
        response_ready: response_ready.clone(),
    });

    let exit_code = loop {
        tokio::select! {
            biased;
            exit = &mut native_exit, if !observation_lost => {
                match exit {
                    NativeExitObservation::Exited(code) => break Some(code),
                    NativeExitObservation::Lost => {
                        observation_lost = true;
                        termination_retry = None;
                    }
                }
            }
            () = &mut unknown_exit_delivery, if observation_lost && !unknown_exit_reported => {
                unknown_exit_reported = true;
            }
            exit = &mut recovery, if observation_lost => break exit,
            outcome = &mut expiration, if expiration_outcome.is_none() && !observation_lost => {
                if let Some(code) = session.exit_code() { break Some(code); }
                expiration_outcome = Some(outcome);
                termination_retry = Some(tokio::time::Instant::now() + Duration::from_secs(1));
                if let Err(error) = request_terminate_off_runtime(&session).await {
                    tracing::warn!(
                        target: "codex_app_server_exec::process_exec_processor",
                        %process_handle, %error, cleanup_pending = true,
                        "expired process termination failed; native exit remains unconfirmed");
                }
            }
            _ = async {
                if let Some(deadline) = termination_retry {
                    tokio::time::sleep_until(deadline).await;
                } else { std::future::pending::<()>().await; }
            }, if termination_retry.is_some() => {
                if let Err(error) = request_terminate_off_runtime(&session).await {
                    tracing::warn!(
                        target: "codex_app_server_exec::process_exec_processor",
                        %process_handle, %error, cleanup_pending = true,
                        "automatic process termination failed; native exit remains unconfirmed and cleanup will retry");
                }
                termination_retry = Some(tokio::time::Instant::now() + Duration::from_secs(1));
            }
            delivered = &mut response_barrier, if !response_processed => {
                response_processed = true;
                if delivered {
                    response_ready.cancel();
                } else {
                    connection_cancellation.cancel();
                }
            }
            _ = connection_cancellation.cancelled(), if !connection_cancelled && !observation_lost => {
                connection_cancelled = true;
                termination_retry = Some(tokio::time::Instant::now() + Duration::from_secs(1));
                if let Err(error) = request_terminate_off_runtime(&session).await {
                    tracing::warn!(
                        target: "codex_app_server_exec::process_exec_processor",
                        process_handle = %process_handle,
                        %error,
                        "failed to terminate process after connection cancellation"
                    );
                }
            }
            control = control_rx.recv(), if control_open => {
                match control {
                    Some(ProcessControlRequest { control, response_tx }) => {
                        let result = match control {
                            ProcessControl::Resize { size } => {
                                handle_process_resize(&session, size).await
                            }
                            ProcessControl::Kill => request_terminate_off_runtime(&session)
                                .await
                                .map_err(|error| internal_error(error.to_string())),
                        };
                        if let Some(response_tx) = response_tx
                            && response_tx.send(result).is_err()
                        {
                            tracing::debug!(
                                target: "codex_app_server_exec::process_exec_processor",
                                process_handle = %process_handle,
                                "process control response receiver dropped"
                            );
                        }
                    },
                    None => {
                        control_open = false;
                        if !observation_lost {
                            termination_retry =
                                Some(tokio::time::Instant::now() + Duration::from_secs(1));
                            let _ = request_terminate_off_runtime(&session).await;
                        }
                    }
                }
            }
        }
    };
    drop(control_rx);
    stdin_writer_handle.abort();
    let _ = stdin_writer_handle.await;

    // Give stdout/stderr readers a bounded grace period to drain after process exit.
    let timeout_handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(IO_DRAIN_TIMEOUT_MS)).await;
        let _ = stdio_timeout_tx.send(true);
    });

    let stdout = stdout_handle.await.unwrap_or_default();
    let stderr = stderr_handle.await.unwrap_or_default();
    timeout_handle.abort();

    // Supervision and capped pipe draining must not wait for response delivery.
    // Only notification publication is ordered behind the spawn response.
    if !response_processed {
        let delivered = tokio::select! {
            delivered = &mut response_barrier => delivered,
            _ = connection_cancellation.cancelled() => false,
        };
        if delivered {
            response_ready.cancel();
        } else {
            connection_cancellation.cancel();
        }
    }

    if observation_lost && !unknown_exit_reported {
        unknown_exit_delivery.await;
    }

    // Keep the client handle reserved until the terminal is accepted or its
    // connection explicitly fails; a successor must not overtake this result.
    if let Some(exit_code) = exit_code {
        let exit_code = if matches!(expiration_outcome, Some(ExecExpirationOutcome::TimedOut)) {
            EXEC_TIMEOUT_EXIT_CODE
        } else {
            exit_code
        };
        let native_capture = session.output_capture();
        let notification = ServerNotification::ProcessExited(ProcessExitedNotification {
            process_handle: process_handle.clone(),
            exit_code,
            stdout_base64: stdout.base64,
            stderr_base64: stderr.base64,
            stdout_capture: Some(codex_app_server_protocol_types::ProcessOutputCaptureState {
                reached_eof: stdout.reached_eof && native_capture.stdout_complete(),
                cap_reached: stdout.cap_reached,
                drain_timed_out: stdout.drain_timed_out,
            }),
            stderr_capture: Some(codex_app_server_protocol_types::ProcessOutputCaptureState {
                reached_eof: stderr.reached_eof && native_capture.stderr_complete(),
                cap_reached: stderr.cap_reached,
                drain_timed_out: stderr.drain_timed_out,
            }),
            stdout: stdout.text,
            stdout_cap_reached: stdout.cap_reached,
            stderr: stderr.text,
            stderr_cap_reached: stderr.cap_reached,
        });
        let delivered = outgoing
            .send_server_notification_to_connection_bounded(
                request_id.connection_id,
                notification,
                &connection_cancellation,
            )
            .await;
        if !delivered {
            outgoing.fail_connection_delivery(request_id.connection_id).await;
        }
    } else {
        // The native tree is confirmed empty, but its lost status must never
        // be represented as a fabricated process/exited code.
        publish_process_exit_unconfirmed(
            &outgoing,
            request_id.connection_id,
            &process_handle,
            &connection_cancellation,
            /*cleanup_pending*/ false,
        )
        .await;
    }
    // Root exit and output settlement are observed; release without signalling
    // intentionally surviving descendants on the normal completion path.
    if (!observation_lost
        && expiration_outcome.is_none()
        && !connection_cancellation.is_cancelled())
        || (observation_lost && session.termination_is_confirmed())
    {
        session.finish();
    }
    terminal_cleanup
        .sessions
        .lock()
        .await
        .remove(&terminal_cleanup.process_key);
}

async fn publish_process_exit_unconfirmed(
    outgoing: &OutgoingMessageSender,
    connection_id: ConnectionId,
    process_handle: &str,
    cancellation: &CancellationToken,
    cleanup_pending: bool,
) {
    let delivered = outgoing
        .send_server_notification_to_connection_bounded(
            connection_id,
            ServerNotification::ProcessExitUnconfirmed(ProcessExitUnconfirmedNotification {
                process_handle: process_handle.to_string(),
                cleanup_pending,
            }),
            cancellation,
        )
        .await;
    if !delivered {
        outgoing.fail_connection_delivery(connection_id).await;
    }
}

fn collect_spawn_process_output(
    params: SpawnProcessOutputParams,
) -> tokio::task::JoinHandle<ProcessOutputCapture> {
    let SpawnProcessOutputParams {
        connection_id,
        process_handle,
        mut output_rx,
        mut stdio_timeout_rx,
        outgoing,
        stream,
        mut stream_output,
        output_bytes_cap,
        connection_cancellation,
        response_ready,
    } = params;
    tokio::spawn(async move {
        let mut buffer: Vec<u8> = Vec::new();
        let mut cap = OutputByteCap::new(output_bytes_cap);
        let mut delivered_prefix = 0;
        let streaming_requested = stream_output;
        let mut response_processed = response_ready.is_cancelled();
        let mut pending_cap_signal = false;
        let capacity = outgoing.reserve_server_notification_capacity(&connection_cancellation);
        tokio::pin!(capacity);
        let mut drain_timed_out = false;
        // Every loop exit decides whether the pipe reached EOF.
        let reached_eof;
        loop {
            if *stdio_timeout_rx.borrow() && !output_rx.is_closed() {
                // Stop admission at the deadline, not collection of bytes already
                // admitted. Closing also releases a reader blocked on its send.
                drain_timed_out = true;
                output_rx.close();
                tracing::debug!(
                    target: "codex_app_server_exec::process_exec_processor",
                    ?stream,
                    queued_chunks = output_rx.len(),
                    "process/spawn output drain deadline"
                );
            }
            let mut chunk = tokio::select! {
                permit = &mut capacity, if stream_output && response_processed
                    && (delivered_prefix < buffer.len() || pending_cap_signal) => {
                    if let Some(permit) = permit {
                        let end = (delivered_prefix + OUTPUT_CHUNK_SIZE_HINT).min(buffer.len());
                        permit.send(OutgoingEnvelope::ToConnection {
                            connection_id,
                            message: OutgoingMessage::AppServerNotification(
                                ServerNotification::ProcessOutputDelta(ProcessOutputDeltaNotification {
                                    process_handle: process_handle.clone(),
                                    stream,
                                    delta_base64: STANDARD.encode(&buffer[delivered_prefix..end]),
                                    cap_reached: pending_cap_signal && end == buffer.len(),
                                }),
                            ),
                            write_complete_tx: None,
                        });
                        // Admission and suffix retirement have no intervening await.
                        delivered_prefix = end;
                        if end == buffer.len() {
                            buffer.clear();
                            delivered_prefix = 0;
                            pending_cap_signal = false;
                        } else if delivered_prefix >= buffer.len() - delivered_prefix {
                            buffer.drain(..delivered_prefix);
                            delivered_prefix = 0;
                        }
                        capacity.set(outgoing.reserve_server_notification_capacity(&connection_cancellation));
                    } else {
                        // Cancellation/shutdown/queue closure is terminal. Temporary
                        // saturation only keeps this reservation pending while pipes drain.
                        stream_output = false;
                    }
                    continue;
                },
                // Flush a buffered prompt as soon as the spawn response is
                // routed to the requester, even if the child is now waiting for stdin.
                _ = response_ready.cancelled(), if stream_output && !response_processed => {
                    response_processed = true;
                    continue;
                },
                chunk = output_rx.recv() => match chunk {
                    Some(chunk) => chunk,
                    None => { reached_eof = !drain_timed_out; break; },
                },
                _ = stdio_timeout_rx.wait_for(|&v| v), if !output_rx.is_closed() => {
                    // The next iteration closes admission and drains the finite
                    // queued suffix through the same byte-cap and delivery owner.
                    continue;
                },
            };
            let discard = cap.truncated();
            chunk = crate::output::coalesce_output_batch(chunk, &mut output_rx, discard);
            if discard { continue; }
            let (capped_chunk, cap_reached) = cap.accept(&chunk);
            buffer.extend_from_slice(capped_chunk);
            pending_cap_signal |= cap_reached;
        }
        if delivered_prefix > 0 { buffer.drain(..delivered_prefix); }
        ProcessOutputCapture {
            reached_eof,
            base64: (streaming_requested && !buffer.is_empty()).then(|| STANDARD.encode(&buffer)),
            drain_timed_out,
            text: bytes_to_string_smart_with_truncation(&buffer, cap.truncated() || !reached_eof),
            cap_reached: cap.truncated(),
        }
    })
}
