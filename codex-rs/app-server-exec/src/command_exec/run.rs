//! Supervise a spawned command through native exit, output settlement and the terminal reply.

mod delivery;

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_app_server_protocol_types::CommandExecOutputStream;
use codex_app_server_protocol_types::CommandExecResponse;
use codex_app_server_rpc::error_code::internal_error;
use codex_core::exec::ExecExpirationOutcome;
use codex_core::exec::IO_DRAIN_TIMEOUT_MS;
use codex_protocol::exec_output::bytes_to_string_smart_with_truncation;
use codex_utils_pty::SpawnedProcess;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use self::delivery::SpawnProcessOutputParams;
use self::delivery::UndeliveredOutput;
use self::delivery::spawn_output_delivery_relay;
use self::delivery::spawn_process_output;
use super::CommandControl;
use super::CommandControlRequest;
use super::RunCommandParams;
use crate::native_process::EXEC_TIMEOUT_EXIT_CODE;
use crate::native_process::NativeExitObservation;
use crate::native_process::handle_process_resize;
use crate::native_process::observe_process_exit;
use crate::native_process::recover_unobserved_process_exit;
use crate::native_process::request_terminate_off_runtime;
use crate::stdin::spawn_stdin_writer;

pub(super) async fn run_command(params: RunCommandParams) {
    let RunCommandParams {
        outgoing,
        request_id,
        process_id,
        spawned,
        control_rx,
        write_rx,
        stream_stdin,
        stream_stdout_stderr,
        expiration,
        output_bytes_cap,
        connection_cancellation,
    } = params;
    let mut control_rx = control_rx;
    let mut control_open = true;
    let expiration = expiration
        .with_cancellation(connection_cancellation.clone())
        .wait_with_outcome();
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
    tokio::pin!(native_exit, recovery);
    let mut observation_lost = false;
    let mut expiration_outcome = None;
    let mut termination_deadline = None;
    let mut termination_reported = false;
    let mut termination_error = None;
    let mut termination_delivery: Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>> = None;
    let (stdio_timeout_tx, stdio_timeout_rx) = watch::channel(false);
    let stdin_writer_handle = spawn_stdin_writer(
        Arc::clone(&session),
        write_rx,
        stream_stdin,
        "stdin streaming is not enabled for this command/exec",
    );

    let (delivery_relay, delivery_handle, mut output_settled) = if stream_stdout_stderr {
        let (relay, handle, settled) = spawn_output_delivery_relay(
            Arc::clone(&outgoing),
            request_id.connection_id,
            connection_cancellation,
        );
        (Some(relay), Some(handle), Some(settled))
    } else {
        (None, None, None)
    };

    let abandon_capture = CancellationToken::new();
    let stdout_handle = spawn_process_output(SpawnProcessOutputParams {
        process_id: process_id.clone(),
        output_rx: stdout_rx,
        stdio_timeout_rx: stdio_timeout_rx.clone(),
        abandon_capture: abandon_capture.clone(),
        delivery_relay: delivery_relay.clone(),
        stream: CommandExecOutputStream::Stdout,
        stream_output: stream_stdout_stderr,
        output_bytes_cap,
    });
    let stderr_handle = spawn_process_output(SpawnProcessOutputParams {
        process_id: process_id.clone(),
        output_rx: stderr_rx,
        stdio_timeout_rx,
        abandon_capture: abandon_capture.clone(),
        delivery_relay: delivery_relay.clone(),
        stream: CommandExecOutputStream::Stderr,
        stream_output: stream_stdout_stderr,
        output_bytes_cap,
    });

    let exit_code = loop {
        tokio::select! {
            biased;
            exit = &mut native_exit, if !observation_lost => {
                match exit {
                    NativeExitObservation::Exited(code) => break Some(code),
                    NativeExitObservation::Lost => {
                        observation_lost = true;
                        termination_deadline = Some(tokio::time::Instant::now());
                    }
                }
            }
            exit = &mut recovery, if observation_lost && termination_reported => break exit,
            _ = async { if let Some(delivery) = termination_delivery.as_mut() { delivery.await; } },
                if termination_delivery.is_some() => {
                termination_delivery = None;
            }
            outcome = &mut expiration, if expiration_outcome.is_none() && !observation_lost => {
                if let Some(code) = session.exit_code() { break Some(code); }
                expiration_outcome = Some(outcome);
                termination_error = request_terminate_off_runtime(&session).await.err().map(|error| error.to_string());
                termination_deadline = Some(tokio::time::Instant::now() + codex_app_server_rpc::outgoing_message::RESOURCE_DELIVERY_TIMEOUT);
            }
            _ = async {
                if let Some(deadline) = termination_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if termination_deadline.is_some() => {
                // A failed kill remains retryable in ProcessHandle. Report an
                // honest unknown outcome, but keep this run, process ID, native
                // waiter and admission owned until exit is actually observed.
                let retry_error = if observation_lost {
                    // Recovery now owns automatic termination requests.
                    termination_deadline = None;
                    None
                } else {
                    let error = request_terminate_off_runtime(&session)
                        .await
                        .err()
                        .map(|error| error.to_string());
                    termination_deadline =
                        Some(tokio::time::Instant::now() + Duration::from_secs(1));
                    error
                };
                if termination_reported { continue; }
                let reason = if observation_lost {
                    "native command exit observation was lost"
                } else {
                    "command expiration requested termination, but process exit is not confirmed"
                };
                let mut error = internal_error(format!(
                    "{reason}; cleanup remains pending; do not repeat the command"
                ));
                error.data = Some(serde_json::json!({
                    "kind": "process_exit_unconfirmed", "cleanupPending": true,
                    "terminationError": retry_error.or_else(|| termination_error.take()),
                }));
                // Even on a single outgoing lane, the local relay can still
                // enqueue more deltas. Settle it before admitting the terminal
                // error. On split lanes it also waits for route publication.
                if let Some(relay) = &delivery_relay {
                    relay.seal();
                }
                abandon_capture.cancel();
                let settled = output_settled.take();
                let outgoing = Arc::clone(&outgoing);
                let request_id = request_id.clone();
                termination_delivery = Some(Box::pin(async move {
                    if let Some(settled) = settled
                        && settled.await.is_err()
                    {
                        outgoing.fail_connection_delivery(request_id.connection_id).await;
                    }
                    outgoing.send_error(request_id, error).await;
                }));
                termination_reported = true;
            }
            control = control_rx.recv(), if control_open => {
                match control {
                    Some(CommandControlRequest { control, response_tx }) => {
                        let result = match control {
                            CommandControl::Resize { size } => {
                                handle_process_resize(&session, size).await
                            }
                            CommandControl::Terminate => request_terminate_off_runtime(&session)
                                .await
                                .map_err(|error| internal_error(error.to_string())),
                        };
                        if let Some(response_tx) = response_tx {
                            let _ = response_tx.send(result);
                        }
                    },
                    None => {
                        control_open = false;
                        if !observation_lost {
                            let _ = request_terminate_off_runtime(&session).await;
                        }
                    }
                }
            }
        }
    };
    // Retain the identifier for delivery, but reject controls immediately.
    drop(control_rx);
    if let Some(relay) = delivery_relay.as_ref() { relay.begin_settlement(); }
    stdin_writer_handle.abort();
    let _ = stdin_writer_handle.await;

    let timeout_handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(IO_DRAIN_TIMEOUT_MS)).await;
        let _ = stdio_timeout_tx.send(true);
    });

    let stdout = stdout_handle.await;
    let stderr = stderr_handle.await;
    let native_capture = session.output_capture();
    let stdout_capture =
        stdout.as_ref().ok().map(
            |output| codex_app_server_protocol_types::ProcessOutputCaptureState {
                reached_eof: output.reached_eof && native_capture.stdout_complete(),
                cap_reached: output.cap_reached,
                drain_timed_out: output.drain_timed_out,
            },
        );
    let stderr_capture =
        stderr.as_ref().ok().map(
            |output| codex_app_server_protocol_types::ProcessOutputCaptureState {
                reached_eof: output.reached_eof && native_capture.stderr_complete(),
                cap_reached: output.cap_reached,
                drain_timed_out: output.drain_timed_out,
            },
        );
    timeout_handle.abort();
    drop(delivery_relay);
    let undelivered = if let Some(delivery_handle) = delivery_handle {
        let result = delivery_handle.await;
        if result.is_err() && outgoing.has_separate_notification_lane() {
            // A lost relay can no longer prove publication of its admissions.
            outgoing.fail_connection_delivery(request_id.connection_id).await;
        }
        result
    } else {
        Ok(UndeliveredOutput::default())
    };
    let undelivered = match undelivered.and_then(|mut output| {
        // Relay failures precede chunks rejected by relay admission. Decode the
        // entire suffix once, including split UTF-8 codepoints.
        output.append_tail(UndeliveredOutput {
            stdout: stdout?.bytes,
            stderr: stderr?.bytes,
            ..UndeliveredOutput::default()
        });
        Ok(output)
    }) {
        Ok(output) => output,
        Err(err) => {
            if termination_reported {
                if let Some(delivery) = termination_delivery.take() { delivery.await; }
            } else {
                outgoing.send_error(request_id, internal_error(format!("command output capture failed: {err}"))).await;
            }
            return;
        }
    };

    if (!observation_lost && expiration_outcome.is_none())
        || (observation_lost && session.termination_is_confirmed())
    {
        session.finish();
    }
    if termination_reported {
        if let Some(delivery) = termination_delivery { delivery.await; }
        return;
    }
    let Some(exit_code) = exit_code else {
        return;
    };
    let exit_code = if matches!(expiration_outcome, Some(ExecExpirationOutcome::TimedOut)) {
        EXEC_TIMEOUT_EXIT_CODE
    } else {
        exit_code
    };
    let stdout_truncated = stdout_capture
        .as_ref()
        .is_some_and(|capture| capture.cap_reached || !capture.reached_eof);
    let stderr_truncated = stderr_capture
        .as_ref()
        .is_some_and(|capture| capture.cap_reached || !capture.reached_eof);
    outgoing
        .send_response(
            request_id,
            CommandExecResponse {
                exit_code,
                stdout_base64: (stream_stdout_stderr && !undelivered.stdout.is_empty())
                    .then(|| STANDARD.encode(&undelivered.stdout)),
                stderr_base64: (stream_stdout_stderr && !undelivered.stderr.is_empty())
                    .then(|| STANDARD.encode(&undelivered.stderr)),
                stdout_capture,
                stderr_capture,
                stdout: bytes_to_string_smart_with_truncation(&undelivered.stdout, stdout_truncated),
                stderr: bytes_to_string_smart_with_truncation(&undelivered.stderr, stderr_truncated),
            },
        )
        .await;
}
