//! Coordinate socket reads, command admission, heartbeat and retirement in one task.

mod socket;

use super::INVALID_PARAMS_ERROR_CODE;
use super::METHOD_NOT_FOUND_ERROR_CODE;
use super::REMOTE_APP_SERVER_MAX_WEBSOCKET_MESSAGE_SIZE;
use super::RemoteClientCommand;
use super::RemoteResponseSender;
use super::events::BudgetedRemoteEvent;
use super::events::PendingRemoteEvents;
use super::events::RemoteEventBudget;
use super::events::app_server_event_from_notification;
use super::events::deliver_disconnect;
use super::events::forward_remote_event;
use super::jsonrpc_notification_from_client_notification;
use socket::RemoteRead;
use socket::RemoteWebSocket;
use socket::RemoteWrite;
use socket::RemoteWriteMessage;
use socket::queue_remote_frame;
use socket::queue_remote_write;
use socket::spawn_writer;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::io::Error as IoError;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::time::Duration;

use crate::AppServerEvent;
use codex_app_server_protocol_types::JSONRPCError;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::JSONRPCMessage;
use codex_app_server_protocol_types::JSONRPCResponse;
use codex_app_server_protocol_types::OverloadReason;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ServerRequest;
use codex_app_server_protocol_types::overloaded_error;
use futures::StreamExt;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tracing::warn;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const HEARTBEAT_PONG_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Default)]
struct PendingRemoteRequests {
    // Keep dispatched IDs reserved through caller cancellation: a late reply
    // must not be routed to a newer request with the same ID.
    responses: HashMap<RequestId, RemoteResponseSender>,
    possible_waiters: BTreeSet<RequestId>,
}

impl PendingRemoteRequests {
    fn contains_key(&self, id: &RequestId) -> bool {
        self.responses.contains_key(id)
    }

    fn len(&self) -> usize {
        self.responses.len()
    }

    fn insert(&mut self, id: RequestId, sender: RemoteResponseSender) {
        self.possible_waiters.insert(id.clone());
        self.responses.insert(id, sender);
    }

    fn remove(&mut self, id: &RequestId) -> Option<RemoteResponseSender> {
        self.possible_waiters.remove(id);
        self.responses.remove(id)
    }

    fn has_waiter(&mut self) -> bool {
        // Once a receiver closes it cannot reopen. Remove each canceled ID
        // from the liveness index at most once, without releasing its tombstone.
        while let Some(id) = self.possible_waiters.last() {
            if self
                .responses
                .get(id)
                .is_some_and(|sender| !sender.is_closed())
            {
                return true;
            }
            self.possible_waiters.pop_last();
        }
        false
    }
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
        let mut closing = false;
        let mut peer_acknowledged_close = false;
        let mut shutdown_completed_tx = None;
        let mut staged_command = None;
        let mut control_requests = std::collections::HashSet::<RequestId>::new();
        let mut pending_requests = PendingRemoteRequests::default();
        let mut pending_delivery = PendingRemoteEvents { events: VecDeque::new(), budget: event_budget };
        let mut skipped_events = 0usize;
        let mut worker_exit_error: Option<(ErrorKind, String)> = None;
        let mut heartbeat_deadline = tokio::time::Instant::now() + HEARTBEAT_INTERVAL;
        let mut heartbeat_sequence = 0_u64;
        let mut pending_ping: Option<Vec<u8>> = None;
        let mut pending_ping_write: Option<oneshot::Receiver<IoResult<()>>> = None;
        loop {
            let awaiting_reply = if pending_delivery.is_empty() {
                None
            } else {
                Some(pending_requests.has_waiter())
            };
            let can_read = awaiting_reply.unwrap_or(true);
            if !can_read || closing {
                // Local event backpressure is not transport failure. A pong
                // cannot be observed while this coordinator pauses reads.
                pending_ping = None;
                pending_ping_write = None;
                heartbeat_deadline = tokio::time::Instant::now() + HEARTBEAT_INTERVAL;
            }
            tokio::select! {
                _ = event_tx.closed() => break,
                _ = worker_shutdown.cancelled() => {
                    worker_exit_error = Some((ErrorKind::TimedOut, "remote app-server shutdown forced after graceful close deadline".into()));
                    break;
                }
                _ = tokio::time::sleep_until(heartbeat_deadline),
                    if can_read && !closing && pending_ping_write.is_none() => {
                    if pending_ping.is_some() {
                        worker_exit_error = Some((ErrorKind::TimedOut, format!(
                            "remote app server at `{endpoint}` did not acknowledge its transport heartbeat; connection retired"
                        )));
                        break;
                    }
                    // Do not treat a busy local writer queue as a dead peer.
                    if writer_tx.capacity() == 0 {
                        heartbeat_deadline = tokio::time::Instant::now() + HEARTBEAT_INTERVAL;
                        continue;
                    }
                    heartbeat_sequence = heartbeat_sequence.wrapping_add(1);
                    let payload = heartbeat_sequence.to_be_bytes().to_vec();
                    let (response_tx, response_rx) = oneshot::channel();
                    if let Err(error) = queue_remote_frame(
                        &writer_tx,
                        RemoteWriteMessage::Ping(payload.clone()),
                        Some(response_tx),
                    ) {
                        worker_exit_error = Some((error.kind(), error.to_string()));
                        break;
                    }
                    pending_ping = Some(payload);
                    pending_ping_write = Some(response_rx);
                }
                receipt = async {
                    match pending_ping_write.as_mut() {
                        Some(receipt) => receipt.await,
                        None => std::future::pending().await,
                    }
                }, if pending_ping_write.is_some() => {
                    pending_ping_write = None;
                    match receipt {
                        Ok(Ok(())) => {
                            // Queueing is not a write receipt. Bound only the
                            // remote acknowledgement wait after actual send.
                            heartbeat_deadline = tokio::time::Instant::now() + HEARTBEAT_PONG_TIMEOUT;
                        }
                        result => {
                            let error = match result {
                                Ok(Err(error)) => error,
                                _ => IoError::new(ErrorKind::BrokenPipe, "remote heartbeat writer closed"),
                            };
                            worker_exit_error = Some((error.kind(), error.to_string()));
                            break;
                        }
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
                permit = event_tx.reserve(), if !pending_delivery.is_empty() || skipped_events > 0 => {
                    let Ok(permit) = permit else { break; };
                    if let Some(event) = pending_delivery.pop_front() {
                        permit.send(event);
                    } else {
                        permit.send(BudgetedRemoteEvent::metadata(AppServerEvent::Lagged { skipped: std::mem::take(&mut skipped_events) }));
                    }
                }
                // Wait for writer ownership only as a select branch, never
                // inside command processing where it would suspend reads.
                _ = writer_tx.reserve(), if !closing && writer_tx.capacity() == 0 => {}
                command = async {
                    if let Some(command) = staged_command.take() { Some(command) } else { command_rx.recv().await }
                }, if !closing && (staged_command.is_none() || writer_tx.capacity() > 0) => {
                    let Some(command) = command else {
                        closing = true;
                        if let Err(error) = queue_remote_write(&writer_tx, None, None) {
                            worker_exit_error = Some((error.kind(), error.to_string()));
                            break;
                        }
                        continue;
                    };
                    if command.is_abandoned_request() {
                        continue;
                    }
                    if writer_tx.capacity() == 0 {
                        // Dequeue one bounded command so local duplicate/overload
                        // rejection is independent of unrelated socket congestion.
                        match command {
                            RemoteClientCommand::Request { request, response_tx } if pending_requests.contains_key(&request.id) => {
                                let _ = response_tx.send(Err(IoError::new(ErrorKind::InvalidInput, format!("duplicate remote app-server request id `{}`", request.id))));
                            }
                            RemoteClientCommand::Request { ref request, .. } if
                                if codex_app_server_protocol_types::client_request_is_control(&request.method) {
                                    control_requests.len() >= 8
                                } else { pending_requests.len().saturating_sub(control_requests.len()) >= channel_capacity }
                            => {
                                let RemoteClientCommand::Request { response_tx, .. } = command else { unreachable!() };
                                let _ = response_tx.send(Ok(Err(overloaded_error(OverloadReason::InFlightTaskCapacity, "remote app-server in-flight request capacity reached"))));
                            }
                            command => staged_command = Some(command),
                        }
                        continue;
                    }
                    match command {
                        RemoteClientCommand::Request { request, response_tx } => {
                            let request_id = request.id.clone();
                            if pending_requests.contains_key(&request_id) {
                                let _ = response_tx.send(Err(IoError::new(
                                    ErrorKind::InvalidInput,
                                    format!("duplicate remote app-server request id `{request_id}`"),
                                )));
                                continue;
                            }
                            let control = codex_app_server_protocol_types::client_request_is_control(&request.method);
                            if if control { control_requests.len() >= 8 } else {
                                pending_requests.len().saturating_sub(control_requests.len()) >= channel_capacity
                            } {
                                let _ = response_tx.send(Ok(Err(overloaded_error(
                                    OverloadReason::InFlightTaskCapacity,
                                    "remote app-server in-flight request capacity reached",
                                ))));
                                continue;
                            }
                            pending_requests.insert(request_id.clone(), response_tx);
                            if control { control_requests.insert(request_id.clone()); }
                            if let Err(err) = queue_remote_write(
                                &writer_tx,
                                Some(JSONRPCMessage::Request(*request)),
                                None,
                            )
                            {
                                let err_message = err.to_string();
                                let message = format!(
                                    "remote app server at `{endpoint}` write failed: {err_message}"
                                );
                                if let Some(response_tx) = pending_requests.remove(&request_id) {
                                    let _ = response_tx.send(Err(err));
                                }
                                worker_exit_error = Some((ErrorKind::BrokenPipe, message));
                                break;
                            }
                        }
                        RemoteClientCommand::Notify { notification, response_tx } => {
                            let result = queue_remote_write(
                                &writer_tx,
                                Some(JSONRPCMessage::Notification(
                                    jsonrpc_notification_from_client_notification(notification),
                                )),
                                Some(response_tx),
                            );
                            if let Err(err) = &result {
                                worker_exit_error = Some((err.kind(), err.to_string()));
                            }
                            if worker_exit_error.is_some() {
                                break;
                            }
                        }
                        RemoteClientCommand::ResolveServerRequest {
                            request_id,
                            result,
                            response_tx,
                        } => {
                            let result = queue_remote_write(
                                &writer_tx,
                                Some(JSONRPCMessage::Response(JSONRPCResponse {
                                    id: request_id,
                                    result,
                                })),
                                Some(response_tx),
                            );
                            if let Err(err) = &result {
                                worker_exit_error = Some((err.kind(), err.to_string()));
                            }
                            if worker_exit_error.is_some() {
                                break;
                            }
                        }
                        RemoteClientCommand::RejectServerRequest {
                            request_id,
                            error,
                            response_tx,
                        } => {
                            let result = queue_remote_write(
                                &writer_tx,
                                Some(JSONRPCMessage::Error(JSONRPCError {
                                    error,
                                    id: request_id,
                                })),
                                Some(response_tx),
                            );
                            if let Err(err) = &result {
                                worker_exit_error = Some((err.kind(), err.to_string()));
                            }
                            if worker_exit_error.is_some() {
                                break;
                            }
                        }
                        RemoteClientCommand::Shutdown { completed_tx } => {
                            closing = true;
                            shutdown_completed_tx = Some(completed_tx);
                            if let Err(error) = queue_remote_frame(&writer_tx, RemoteWriteMessage::ShutdownClose, None) {
                                worker_exit_error = Some((error.kind(), error.to_string()));
                                break;
                            }
                        }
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
                        let acknowledged = matches!(frame, Message::Pong(payload)
                            if pending_ping.as_deref() == Some(payload.as_ref()));
                        if acknowledged {
                            pending_ping = None;
                            pending_ping_write = None;
                            heartbeat_deadline = tokio::time::Instant::now() + HEARTBEAT_INTERVAL;
                        }
                    }
                    match message {
                        Some(Ok(Message::Text(text))) => {
                            // With a live RPC waiter, decode one message at a time under
                            // the WebSocket's predecode frame/message limits. Replies do
                            // not depend on event credit held by a blocked consumer.
                            let awaiting_reply = awaiting_reply
                                .unwrap_or_else(|| pending_requests.has_waiter());
                            let wire_credit = if awaiting_reply {
                                None
                            } else {
                                match pending_delivery.budget.try_acquire_wire(text.len()) {
                                    Ok(credit) => Some(credit),
                                    Err(error) => { worker_exit_error = Some((error.kind(), error.to_string())); break; }
                                }
                            };
                            let acquire_event_credit = || {
                                wire_credit.map_or_else(
                                    || pending_delivery.budget.try_acquire_wire(text.len()),
                                    Ok,
                                )
                            };
                            match serde_json::from_str::<JSONRPCMessage>(&text) {
                                Ok(JSONRPCMessage::Response(response)) => {
                                    control_requests.remove(&response.id);
                                    if let Some(response_tx) = pending_requests.remove(&response.id) {
                                        let _ = response_tx.send(Ok(Ok(response.result)));
                                    }
                                }
                                Ok(JSONRPCMessage::Error(error)) => {
                                    control_requests.remove(&error.id);
                                    if let Some(response_tx) = pending_requests.remove(&error.id) {
                                        let _ = response_tx.send(Ok(Err(error.error)));
                                    }
                                }
                                Ok(JSONRPCMessage::Notification(notification)) => {
                                    let wire_credit = match acquire_event_credit() {
                                        Ok(credit) => credit,
                                        Err(error) => { worker_exit_error = Some((error.kind(), error.to_string())); break; }
                                    };
                                    let event = match app_server_event_from_notification(notification) {
                                        Ok(event) => event,
                                        Err(err) => {
                                            worker_exit_error = Some((err.kind(), err.to_string()));
                                            break;
                                        }
                                    };
                                    if let Some(event) = event
                                        && let Err(err) = forward_remote_event(
                                            &event_tx,
                                            &mut pending_delivery,
                                            &mut skipped_events,
                                            event,
                                            wire_credit,
                                        ) {
                                            warn!(target: super::REMOTE_LOG_TARGET, %err, "failed to deliver remote app-server event");
                                            worker_exit_error = Some((err.kind(), err.to_string()));
                                            break;
                                    }
                                }
                                Ok(JSONRPCMessage::Request(request)) => {
                                    let wire_credit = match acquire_event_credit() {
                                        Ok(credit) => credit,
                                        Err(error) => { worker_exit_error = Some((error.kind(), error.to_string())); break; }
                                    };
                                    let request_id = request.id.clone();
                                    let method = request.method.clone();
                                    match ServerRequest::try_from(request) {
                                        Ok(request) => {
                                            match forward_remote_event(
                                                &event_tx,
                                                &mut pending_delivery,
                                                &mut skipped_events,
                                                AppServerEvent::ServerRequest(request),
                                                wire_credit,
                                            ) {
                                                Ok(Some(request)) => {
                                                    let request_id = request.id().clone();
                                                    if let Err(err) = queue_remote_write(
                                                        &writer_tx,
                                                        Some(JSONRPCMessage::Error(JSONRPCError {
                                                            error: overloaded_error(
                                                                OverloadReason::RemoteAppServerEventQueue,
                                                                "remote app-server event queue is full",
                                                            ),
                                                            id: request_id,
                                                        })),
                                                        None,
                                                    )
                                                    {
                                                        let message = format!(
                                                            "remote app server at `{endpoint}` failed to reject a saturated server request: {err}"
                                                        );
                                                        worker_exit_error =
                                                            Some((ErrorKind::BrokenPipe, message));
                                                        break;
                                                    }
                                                }
                                                Ok(None) => {}
                                                Err(err) => {
                                                    warn!(target: super::REMOTE_LOG_TARGET, %err, "failed to deliver remote app-server server request");
                                                    worker_exit_error = Some((err.kind(), err.to_string()));
                                                    break;
                                                }
                                            }
                                        }
                                        Err(err) => {
                                            warn!(target: super::REMOTE_LOG_TARGET, %err, method, "rejecting unsupported or malformed remote app-server request");
                                            if let Err(reject_err) = queue_remote_write(
                                                &writer_tx,
                                                Some(JSONRPCMessage::Error(JSONRPCError {
                                                    error: JSONRPCErrorError {
                                                        code: if ServerRequest::is_known_method(&method) { INVALID_PARAMS_ERROR_CODE } else { METHOD_NOT_FOUND_ERROR_CODE },
                                                        message: if ServerRequest::is_known_method(&method) {
                                                            format!("invalid parameters for remote app-server request `{method}`: {err}")
                                                        } else { format!("unsupported remote app-server request `{method}`") },
                                                        data: None,
                                                    },
                                                    id: request_id,
                                                })),
                                                None,
                                            )
                                            {
                                                let err_message = reject_err.to_string();
                                                let message = format!(
                                                    "remote app server at `{endpoint}` write failed: {err_message}"
                                                );
                                                worker_exit_error =
                                                    Some((ErrorKind::BrokenPipe, message));
                                                break;
                                            }
                                        }
                                    }
                                }
                                Err(err) => {
                                    let message = format!(
                                        "remote app server at `{endpoint}` sent invalid JSON-RPC: {err}"
                                    );
                                    worker_exit_error =
                                        Some((ErrorKind::InvalidData, message));
                                    break;
                                }
                            }
                        }
                        Some(Ok(Message::Close(frame))) => {
                            let reason = frame
                                .as_ref()
                                .map(|frame| frame.reason.to_string())
                                .filter(|reason| !reason.is_empty())
                                .unwrap_or_else(|| "connection closed".to_string());
                            let message = format!(
                                "remote app server at `{endpoint}` disconnected: {reason}"
                            );
                            worker_exit_error = Some((
                                ErrorKind::ConnectionAborted,
                                message,
                            ));
                            break;
                        }
                        Some(Ok(Message::Binary(_)))
                        | Some(Ok(Message::Ping(_)))
                        | Some(Ok(Message::Pong(_)))
                        | Some(Ok(Message::Frame(_))) => {}
                        Some(Err(err)) => {
                            let message = format!(
                                "remote app server at `{endpoint}` transport failed: {err}"
                            );
                            worker_exit_error = Some((ErrorKind::InvalidData, message));
                            break;
                        }
                        None => {
                            let message = format!(
                                "remote app server at `{endpoint}` closed the connection"
                            );
                            worker_exit_error = Some((ErrorKind::UnexpectedEof, message));
                            break;
                        }
                    }
                }
            }
        }

        // Retire RPCs and the transport before waiting for the final event's
        // consumer. Rendering a disconnect must never gate request failure.
        command_rx.close();
        drop(command_rx);
        // A staged shutdown can also own the receipt that releases event_rx.
        drop(staged_command);
        drop(writer_tx);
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
        let PendingRemoteRequests { responses, possible_waiters } = pending_requests;
        drop(possible_waiters);
        for response_tx in responses.into_values() {
            let _ = response_tx.send(Err(IoError::new(err_kind, err_message.clone())));
        }
        if let Some(completed_tx) = shutdown_completed_tx {
            // Let the shutdown owner release its event receiver before
            // terminal event delivery; the joined worker carries the result.
            let _ = completed_tx.send(());
        }
        if let Some(message) = disconnect_message {
            let _ = deliver_disconnect(
                &event_tx,
                &mut pending_delivery,
                &mut skipped_events,
                message,
            )
            .await;
        }
        worker_result
    })
}
