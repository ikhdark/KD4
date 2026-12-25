//! Owns stopping an embedded server in an order that loses no committed work.

use std::io::Error as IoError;
use std::io::Result as IoResult;

use super::SHUTDOWN_TIMEOUT;
use super::TRACE_TARGET;
use super::runtime::EmbeddedRuntime;
use super::runtime::RuntimeTasks;
use crate::error_code::internal_error;
use tokio::sync::oneshot;
use tracing::warn;

pub(super) const IN_PROCESS_SHUTTING_DOWN: &str = "in-process app-server runtime is shutting down";

/// Waits for the shutdown result, when the client asked for the shutdown.
pub(super) type ShutdownAck = Option<oneshot::Sender<IoResult<()>>>;

impl EmbeddedRuntime {
    pub(super) async fn finish(self, shutdown_ack: ShutdownAck) -> IoResult<()> {
        let Self {
            client_rx,
            writer_rx,
            event_tx: _event_tx,
            skipped_events: _,
            processor_tx,
            processor_shutdown,
            outgoing_message_sender,
            delivery_failure,
            pending,
            channel_capacity: _,
            tasks:
                RuntimeTasks {
                    notification: mut notification_handle,
                    notification_result,
                    outbound: mut outbound_handle,
                    outbound_result,
                    processor: mut processor_handle,
                    processor_result,
                    requirements: mut requirements_handle,
                },
        } = self;
        // Stop not-yet-started commands before settling their callers. An
        // already-entered handler keeps its owner through committed cleanup.
        processor_shutdown.cancel();
        delivery_failure.cancel();
        let cleanup_deadline = tokio::time::Instant::now() + SHUTDOWN_TIMEOUT;
        let notification_result = finish_in_process_task(
            "notification",
            &mut notification_handle,
            notification_result,
            cleanup_deadline,
        )
        .await;
        // Settle requests queued while lossless event delivery was blocked.
        drop(client_rx);
        drop(writer_rx);
        drop(processor_tx);
        outgoing_message_sender
            .cancel_all_requests(Some(internal_error(
                IN_PROCESS_SHUTTING_DOWN,
            )))
            .await;
        // Drop the runtime's last sender before awaiting the router task so
        // `outgoing_rx.recv()` can observe channel closure and exit cleanly.
        drop(outgoing_message_sender);
        pending.fail_all_for_shutdown();

        let processor_result = finish_in_process_task(
            "processor",
            &mut processor_handle,
            processor_result,
            cleanup_deadline,
        )
        .await
        .and_then(|result| result);
        let outbound_result = finish_in_process_task(
            "outbound",
            &mut outbound_handle,
            outbound_result,
            cleanup_deadline,
        )
        .await;
        let requirements_result = finish_in_process_task(
            "requirements",
            &mut requirements_handle,
            None,
            cleanup_deadline,
        )
        .await;
        for (owner, result) in [
            ("notification", &notification_result),
            ("processor", &processor_result),
            ("outbound", &outbound_result),
            ("requirements", &requirements_result),
        ] {
            if let Err(error) = result {
                warn!(target: TRACE_TARGET, owner, %error, "in-process worker shutdown failed");
            }
        }
        // Cleanup all peers before returning the first failure.
        let shutdown_result = notification_result
            .and(processor_result)
            .and(outbound_result)
            .and(requirements_result);

        if let Some(done_tx) = shutdown_ack {
            let _ = done_tx.send(
                shutdown_result
                    .as_ref()
                    .map(|_| ())
                    .map_err(|error| IoError::new(error.kind(), error.to_string())),
            );
        }
        shutdown_result
    }
}

pub(super) async fn finish_in_process_task<T>(
    name: &str,
    handle: &mut tokio::task::JoinHandle<T>,
    completed: Option<std::result::Result<T, tokio::task::JoinError>>,
    deadline: tokio::time::Instant,
) -> IoResult<T> {
    let joined = match completed {
        Some(result) => result,
        None => match tokio::time::timeout_at(deadline, &mut *handle).await {
            Ok(result) => result,
            Err(_) => {
                // The enclosing retained shutdown task keeps joining actual
                // descendants. Never abort a processor between commit and its
                // required background/core persistence cleanup.
                warn!(
                    target: TRACE_TARGET,
                    name,
                    "in-process shutdown observation expired; owner continues draining"
                );
                handle.await
            }
        },
    };
    joined.map_err(|error| IoError::other(format!("in-process {name} task failed: {error}")))
}
