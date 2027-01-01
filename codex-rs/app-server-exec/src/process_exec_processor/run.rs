//! Supervise a spawned process and order its output and exit notifications behind the spawn reply.

use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_app_server_protocol_types::ProcessExitUnconfirmedNotification;
use codex_app_server_protocol_types::ProcessExitedNotification;
use codex_app_server_protocol_types::ProcessOutputDeltaNotification;
use codex_app_server_protocol_types::ProcessOutputStream;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_rpc::outgoing_message::ConnectionId;
use codex_app_server_rpc::outgoing_message::OutgoingEnvelope;
use codex_app_server_rpc::outgoing_message::OutgoingMessage;
use codex_app_server_rpc::outgoing_message::OutgoingMessageSender;
use crate::publication::published;
use codex_protocol::exec_output::bytes_to_string_smart_with_truncation;
use codex_utils_pty::SpawnedProcess;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::RunProcessParams;
use crate::native_process::Supervision;
use crate::native_process::observe_process_exit;
use crate::native_process::recover_unobserved_process_exit;
use crate::native_process::request_terminate_off_runtime;
use crate::output::{Capture, OutputSpool};
use crate::output::OutputByteCap;
use crate::output::drain_stdio;
use crate::stdin::spawn_stdin_writer;

struct SpawnProcessOutputParams {
    connection_id: ConnectionId,
    process_handle: String,
    output_rx: mpsc::Receiver<Vec<u8>>,
    stdio_timeout_rx: watch::Receiver<bool>,
    outgoing: Arc<OutgoingMessageSender>,
    stream: ProcessOutputStream,
    stream_output: bool,
    output_bytes_cap: crate::output::OutputLimit,
    connection_cancellation: CancellationToken,
    response_ready: CancellationToken,
}

#[derive(Default)]
struct ProcessOutputCapture {
    text: String,
    suffix: Option<Vec<u8>>,
    capture: Capture,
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
        if published(&outgoing, request_id.connection_id, Some(fence)).await {
            return true;
        }
        tracing::warn!(
            target: "codex_app_server_exec::process_exec_processor",
            connection_id = ?request_id.connection_id,
            "process/spawn response did not reach the requester route");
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
    let mut supervision = Supervision::default();
    let mut unknown_exit_reported = false;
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
            exit = &mut native_exit, if !supervision.observation_lost => {
                if let Some(code) = supervision.observe(exit) { break Some(code); }
            }
            () = &mut unknown_exit_delivery, if supervision.observation_lost && !unknown_exit_reported => {
                unknown_exit_reported = true;
            }
            exit = &mut recovery, if supervision.observation_lost => break exit,
            outcome = &mut expiration, if supervision.can_expire() => {
                if let Some(code) = supervision.expire(&session, outcome) { break Some(code); }
                supervision.schedule_retry();
                if let Err(error) = request_terminate_off_runtime(&session).await {
                    tracing::warn!(
                        target: "codex_app_server_exec::process_exec_processor",
                        %process_handle, %error, cleanup_pending = true,
                        "expired process termination failed; native exit remains unconfirmed");
                }
            }
            _ = supervision.deadline() => {
                if let Err(error) = supervision.retry(&session).await {
                    tracing::warn!(
                        target: "codex_app_server_exec::process_exec_processor",
                        %process_handle, %error, cleanup_pending = true,
                        "automatic process termination failed; native exit remains unconfirmed and cleanup will retry");
                }
            }
            delivered = &mut response_barrier, if !response_processed => {
                response_processed = true;
                if delivered {
                    response_ready.cancel();
                } else {
                    connection_cancellation.cancel();
                }
            }
            _ = connection_cancellation.cancelled(), if !connection_cancelled && !supervision.observation_lost => {
                connection_cancelled = true;
                supervision.schedule_retry();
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
                    Some(request) => {
                        if !request.execute(&session).await {
                            tracing::debug!(
                                target: "codex_app_server_exec::process_exec_processor",
                                process_handle = %process_handle,
                                "process control response receiver dropped"
                            );
                        }
                    },
                    None => {
                        control_open = false;
                        if !supervision.observation_lost {
                            supervision.schedule_retry();
                            let _ = request_terminate_off_runtime(&session).await;
                        }
                    }
                }
            }
        }
    };
    drop(control_rx);
    let (stdout, stderr) = drain_stdio(
        stdin_writer_handle,
        stdio_timeout_tx,
        stdout_handle,
        stderr_handle,
    )
    .await;
    let stdout = stdout.unwrap_or_default();
    let stderr = stderr.unwrap_or_default();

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

    if supervision.observation_lost && !unknown_exit_reported {
        unknown_exit_delivery.await;
    }

    // Keep the client handle reserved until the terminal is accepted or its
    // connection explicitly fails; a successor must not overtake this result.
    if let Some(exit_code) = exit_code {
        let exit_code = supervision.reported_exit_code(exit_code);
        let native_capture = session.output_capture();
        let notification = ServerNotification::ProcessExited(ProcessExitedNotification {
            process_handle: process_handle.clone(),
            exit_code,
            stdout_base64: stdout.suffix.filter(|bytes| !bytes.is_empty()).map(|bytes| STANDARD.encode(bytes)),
            stderr_base64: stderr.suffix.filter(|bytes| !bytes.is_empty()).map(|bytes| STANDARD.encode(bytes)),
            stdout_capture: Some(stdout.capture.state(native_capture.stdout_complete())),
            stderr_capture: Some(stderr.capture.state(native_capture.stderr_complete())),
            stdout: stdout.text,
            stdout_cap_reached: stdout.capture.cap_reached,
            stderr: stderr.text,
            stderr_cap_reached: stderr.capture.cap_reached,
        });
        let fence = outgoing.send_server_notification_with_publication_fence(
            request_id.connection_id, notification, &connection_cancellation,
        ).await;
        // Preserve surviving descendants once the exit is admitted. The
        // reservation, not native tree custody, waits for route publication.
        supervision.finish(&session, connection_cancellation.is_cancelled());
        published(&outgoing, request_id.connection_id, fence).await;
    } else {
        // The native tree is confirmed empty, but its lost status must never
        // be represented as a fabricated process/exited code.
        'streams: for (stream, capture) in [
            (ProcessOutputStream::Stdout, stdout),
            (ProcessOutputStream::Stderr, stderr),
        ] {
            if let Some(bytes) = capture.suffix {
                // As on the ordinary streaming path, bound every envelope
                // and deliver a pending cap signal even without a byte tail.
                let mut spool = OutputSpool::default();
                spool.append(&bytes, capture.capture.cap_reached);
                while spool.pending() {
                    let (chunk, cap_reached) = spool.next();
                    let delta = ServerNotification::ProcessOutputDelta(ProcessOutputDeltaNotification {
                        process_handle: process_handle.clone(),
                        stream,
                        delta_base64: STANDARD.encode(chunk),
                        cap_reached,
                    });
                    if !outgoing.send_server_notification_to_connection_bounded(
                        request_id.connection_id, delta, &connection_cancellation,
                    ).await {
                        outgoing.fail_connection_delivery(request_id.connection_id).await;
                        break 'streams;
                    }
                    spool.admitted();
                }
            }
        }
        publish_process_exit_unconfirmed(
            &outgoing,
            request_id.connection_id,
            &process_handle,
            &connection_cancellation,
            /*cleanup_pending*/ false,
        )
        .await;
        supervision.finish(&session, connection_cancellation.is_cancelled());
    }
    terminal_cleanup.release().await;
}

async fn publish_process_exit_unconfirmed(
    outgoing: &OutgoingMessageSender,
    connection_id: ConnectionId,
    process_handle: &str,
    cancellation: &CancellationToken,
    cleanup_pending: bool,
) {
    let notification = ServerNotification::ProcessExitUnconfirmed(ProcessExitUnconfirmedNotification {
        process_handle: process_handle.to_string(),
        cleanup_pending,
    });
    if cleanup_pending {
        // This is not terminal. The later terminal fence also covers this admission.
        if !outgoing.send_server_notification_to_connection_bounded(
            connection_id, notification, cancellation,
        ).await {
            outgoing.fail_connection_delivery(connection_id).await;
        }
    } else {
        let fence = outgoing.send_server_notification_with_publication_fence(
            connection_id, notification, cancellation,
        ).await;
        published(outgoing, connection_id, fence).await;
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
        let mut spool = OutputSpool::default();
        let mut cap = OutputByteCap::new(output_bytes_cap);
        let streaming_requested = stream_output;
        let mut response_processed = response_ready.is_cancelled();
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
                    && spool.pending() => {
                    if let Some(permit) = permit {
                        let (chunk, cap_reached) = spool.next();
                        permit.send(OutgoingEnvelope::ToConnection {
                            connection_id,
                            message: OutgoingMessage::AppServerNotification(
                                ServerNotification::ProcessOutputDelta(ProcessOutputDeltaNotification {
                                    process_handle: process_handle.clone(),
                                    stream,
                                    delta_base64: STANDARD.encode(chunk),
                                    cap_reached,
                                }),
                            ),
                            write_complete_tx: None,
                        });
                        // Admission and suffix retirement have no intervening await.
                        cap.delivered(spool.admitted());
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
            spool.append(capped_chunk, cap_reached);
        }
        let streaming_pending = streaming_requested && spool.pending();
        let buffer = spool.into_suffix();
        ProcessOutputCapture {
            capture: Capture { reached_eof, cap_reached: cap.truncated(), drain_timed_out },
            text: bytes_to_string_smart_with_truncation(&buffer, cap.truncated() || !reached_eof),
            suffix: streaming_pending.then_some(buffer),
        }
    })
}
