//! Coordinate socket reads, command admission, heartbeat and retirement in one task.

mod command_admission;
mod heartbeat;
mod inbound;
mod pending_requests;
mod socket;
mod writer;

use super::REMOTE_APP_SERVER_MAX_WEBSOCKET_MESSAGE_SIZE;
use super::RemoteClientCommand;
use super::events::BudgetedRemoteEvent;
use super::events::PendingRemoteEvents;
use super::events::RemoteEventBudget;
use super::events::deliver_disconnect;
use socket::RemoteRead;
use socket::RemoteWebSocket;
use crate::remote::worker::writer::RemoteWrite;
use crate::remote::worker::writer::spawn_writer;
use std::collections::VecDeque;
use std::io::Error as IoError;
use std::io::ErrorKind;
use std::io::Result as IoResult;

use crate::AppServerEvent;
use futures::StreamExt;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use command_admission::CommandAdmission;
use heartbeat::Heartbeat;
use inbound::route_inbound_frame;
use pending_requests::PendingRemoteRequests;

/// Why the worker retired the connection.
type WorkerExit = (ErrorKind, String);

/// The send side of the connection.
struct RemotePeer {
    endpoint: String,
    writer_tx: mpsc::Sender<RemoteWrite>,
}

/// Events the consumer has no room for yet.
struct UndeliveredEvents {
    pending_delivery: PendingRemoteEvents,
    skipped_events: usize,
}

pub(super) fn spawn_remote_worker<S>(
    stream: WebSocketStream<S>,
    channel_capacity: usize,
    endpoint: String,
    event_budget: RemoteEventBudget,
    event_tx: mpsc::Sender<BudgetedRemoteEvent>,
    mut command_rx: mpsc::Receiver<RemoteClientCommand>,
    worker_shutdown: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<IoResult<()>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let (sink, mut stream) = RemoteWebSocket {
            socket: stream,
            local_close_started: false,
        }
        .split();
        let (writer_tx, writer_rx) = mpsc::channel::<RemoteWrite>(channel_capacity);
        let mut writer_handle = spawn_writer(sink, writer_rx, endpoint.clone());
        let mut writer_finished = false;
        let mut peer_acknowledged_close = false;
        let peer = RemotePeer { endpoint, writer_tx };
        let mut admission = CommandAdmission::default();
        let mut pending_requests = PendingRemoteRequests::default();
        let mut undelivered = UndeliveredEvents {
            pending_delivery: PendingRemoteEvents { events: VecDeque::new(), budget: event_budget },
            skipped_events: 0,
        };
        let mut worker_exit_error: Option<WorkerExit> = None;
        let mut heartbeat = Heartbeat::start();
        loop {
            let awaiting_reply = if undelivered.pending_delivery.is_empty() {
                None
            } else {
                Some(pending_requests.has_waiter())
            };
            let can_read = awaiting_reply.unwrap_or(true);
            heartbeat.pause(admission.closing, can_read);
            tokio::select! {
                _ = event_tx.closed() => break,
                _ = worker_shutdown.cancelled() => {
                    worker_exit_error = Some((ErrorKind::TimedOut, "remote app-server shutdown forced after graceful close deadline".into()));
                    break;
                }
                _ = tokio::time::sleep_until(heartbeat.deadline),
                    if can_read && !admission.closing && !heartbeat.write_pending() => {
                    if let Err(exit) = heartbeat.probe(&peer) {
                        worker_exit_error = Some(exit);
                        break;
                    }
                }
                receipt = heartbeat.write_receipt(), if heartbeat.write_pending() => {
                    if let Err(exit) = heartbeat.ping_written(receipt) {
                        worker_exit_error = Some(exit);
                        break;
                    }
                }
                result = &mut writer_handle => {
                    writer_finished = true;
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => worker_exit_error = Some((error.kind(), error.to_string())),
                        Err(error) => worker_exit_error = Some((ErrorKind::BrokenPipe, format!("remote app-server writer failed: {error}"))),
                    }
                    break;
                }
                permit = event_tx.reserve(), if !undelivered.pending_delivery.is_empty() || undelivered.skipped_events > 0 => {
                    let Ok(permit) = permit else { break; };
                    if let Some(event) = undelivered.pending_delivery.pop_front() {
                        permit.send(event);
                    } else {
                        permit.send(BudgetedRemoteEvent::metadata(AppServerEvent::Lagged { skipped: std::mem::take(&mut undelivered.skipped_events) }));
                    }
                }
                // Wait for writer ownership only as a select branch, never
                // inside command processing where it would suspend reads.
                _ = peer.writer_tx.reserve(), if !admission.closing && peer.writer_tx.capacity() == 0 => {}
                command = async {
                    if let Some(command) = admission.staged_command.take() { Some(command) } else { command_rx.recv().await }
                }, if !admission.closing && (admission.staged_command.is_none() || peer.writer_tx.capacity() > 0) => {
                    if let Err(exit) = admission.admit(command, channel_capacity, &peer, &mut pending_requests) {
                        worker_exit_error = Some(exit);
                        break;
                    }
                }
                // Retained lossless events pause reads for backpressure, except while a
                // caller awaits an RPC: its response shares this socket, and a consumer
                // blocked on that response cannot drain the event queue.
                message = stream.next(), if can_read && !peer_acknowledged_close => {
                    let message = match message {
                        Some(RemoteRead::Frame(frame)) => Some(frame),
                        Some(RemoteRead::LocalCloseAcknowledged) => {
                            // The writer still owns the result of flushing the
                            // Close. Don't read EOF in place of its result.
                            peer_acknowledged_close = true;
                            continue;
                        }
                        None => None,
                    };
                    if let Some(Ok(frame)) = &message {
                        heartbeat.acknowledge(frame);
                    }
                    if let Err(exit) = route_inbound_frame(
                        message, awaiting_reply, &peer, &mut pending_requests, &event_tx, &mut undelivered,
                    ) {
                        worker_exit_error = Some(exit);
                        break;
                    }
                }
            }
        }

        // Retire RPCs and the transport before waiting for the final event's
        // consumer. Rendering a disconnect must never gate request failure.
        command_rx.close();
        drop(command_rx);
        // A staged shutdown can also own the receipt that releases event_rx.
        drop(admission.staged_command);
        drop(peer.writer_tx);
        if !writer_finished {
            writer_handle.abort();
            let _ = writer_handle.await;
        }
        drop(stream);
        let disconnect_message = worker_exit_error.as_ref().map(|(_, message)| {
            // Bound only the queued diagnostic to the size of one supported frame,
            // leaving RPC and worker errors intact.
            let max_bytes = REMOTE_APP_SERVER_MAX_WEBSOCKET_MESSAGE_SIZE;
            message[..message.floor_char_boundary(max_bytes)].to_owned()
        });
        let (err_kind, err_message) = worker_exit_error.unwrap_or_else(|| {
            (
                ErrorKind::BrokenPipe,
                "remote app-server worker channel is closed".to_string(),
            )
        });
        let worker_result = disconnect_message.as_ref().map_or(Ok(()), |_| Err(IoError::new(err_kind, err_message.clone())));
        let PendingRemoteRequests { responses, control_requests, possible_waiters } = pending_requests;
        drop((control_requests, possible_waiters));
        for response_tx in responses.into_values() {
            let _ = response_tx.send(Err(IoError::new(err_kind, err_message.clone())));
        }
        if let Some(completed_tx) = admission.shutdown_completed_tx {
            // Let the shutdown owner release its event receiver before
            // terminal event delivery; the joined worker carries the result.
            let _ = completed_tx.send(());
        }
        if let Some(message) = disconnect_message {
            let _ = deliver_disconnect(
                &event_tx,
                &mut undelivered.pending_delivery,
                &mut undelivered.skipped_events,
                message,
            )
            .await;
        }
        worker_result
    })
}
