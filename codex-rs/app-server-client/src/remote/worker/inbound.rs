//! Owns routing one inbound frame to a waiting request or the event stream.

use std::io::ErrorKind;

use codex_app_server_protocol_types::JSONRPCError;
use codex_app_server_protocol_types::JSONRPCMessage;
use codex_app_server_protocol_types::OverloadReason;
use codex_app_server_protocol_types::ServerRequest;
use codex_app_server_protocol_types::overloaded_error;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Error as TungsteniteError;
use tokio_tungstenite::tungstenite::Message;
use tracing::warn;

use super::RemotePeer;
use super::UndeliveredEvents;
use super::WorkerExit;
use super::pending_requests::PendingRemoteRequests;
use super::writer::queue_remote_write;
use crate::AppServerEvent;
use crate::remote::envelopes::app_server_event_from_notification;
use crate::remote::envelopes::invalid_server_request;
use crate::remote::events::BudgetedRemoteEvent;
use crate::remote::events::forward_remote_event;

/// `awaiting_reply` is known only when retained events made the reader ask.
pub(super) fn route_inbound_frame(
    message: Option<Result<Message, TungsteniteError>>,
    awaiting_reply: Option<bool>,
    peer: &RemotePeer,
    pending_requests: &mut PendingRemoteRequests,
    event_tx: &mpsc::Sender<BudgetedRemoteEvent>,
    undelivered: &mut UndeliveredEvents,
) -> Result<(), WorkerExit> {
    let RemotePeer { endpoint, writer_tx } = peer;
    let UndeliveredEvents { pending_delivery, skipped_events } = undelivered;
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
                    Err(error) => return Err((error.kind(), error.to_string())),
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
                    if let Some(response_tx) = pending_requests.remove(&response.id) {
                        let _ = response_tx.send(Ok(Ok(response.result)));
                    }
                }
                Ok(JSONRPCMessage::Error(error)) => {
                    if let Some(response_tx) = pending_requests.remove(&error.id) {
                        let _ = response_tx.send(Ok(Err(error.error)));
                    }
                }
                Ok(JSONRPCMessage::Notification(notification)) => {
                    let wire_credit = match acquire_event_credit() {
                        Ok(credit) => credit,
                        Err(error) => return Err((error.kind(), error.to_string())),
                    };
                    let event = match app_server_event_from_notification(notification) {
                        Ok(event) => event,
                        Err(err) => {
                            return Err((err.kind(), err.to_string()));
                        }
                    };
                    if let Some(event) = event
                        && let Err(err) = forward_remote_event(
                            event_tx,
                            pending_delivery,
                            skipped_events,
                            event,
                            wire_credit,
                        ) {
                            warn!(target: crate::remote::REMOTE_LOG_TARGET, %err, "failed to deliver remote app-server event");
                            return Err((err.kind(), err.to_string()));
                    }
                }
                Ok(JSONRPCMessage::Request(request)) => {
                    let wire_credit = match acquire_event_credit() {
                        Ok(credit) => credit,
                        Err(error) => return Err((error.kind(), error.to_string())),
                    };
                    let request_id = request.id.clone();
                    let method = request.method.clone();
                    match ServerRequest::try_from(request) {
                        Ok(request) => {
                            match forward_remote_event(
                                event_tx,
                                pending_delivery,
                                skipped_events,
                                AppServerEvent::ServerRequest(request),
                                wire_credit,
                            ) {
                                Ok(Some(request)) => {
                                    let request_id = request.id().clone();
                                    if let Err(err) = queue_remote_write(
                                        writer_tx,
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
                                        return Err((ErrorKind::BrokenPipe, message));
                                    }
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    warn!(target: crate::remote::REMOTE_LOG_TARGET, %err, "failed to deliver remote app-server server request");
                                    return Err((err.kind(), err.to_string()));
                                }
                            }
                        }
                        Err(err) => {
                            warn!(target: crate::remote::REMOTE_LOG_TARGET, %err, method, "rejecting unsupported or malformed remote app-server request");
                            if let Err(reject_err) = queue_remote_write(
                                writer_tx,
                                Some(JSONRPCMessage::Error(JSONRPCError {
                                    error: invalid_server_request(&method, &err),
                                    id: request_id,
                                })),
                                None,
                            )
                            {
                                let err_message = reject_err.to_string();
                                let message = format!(
                                    "remote app server at `{endpoint}` write failed: {err_message}"
                                );
                                return Err((ErrorKind::BrokenPipe, message));
                            }
                        }
                    }
                }
                Err(err) => {
                    let message = format!(
                        "remote app server at `{endpoint}` sent invalid JSON-RPC: {err}"
                    );
                    return Err((ErrorKind::InvalidData, message));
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
            return Err((
                ErrorKind::ConnectionAborted,
                message,
            ));
        }
        Some(Ok(Message::Binary(_)))
        | Some(Ok(Message::Ping(_)))
        | Some(Ok(Message::Pong(_)))
        | Some(Ok(Message::Frame(_))) => {}
        Some(Err(err)) => {
            let message = format!(
                "remote app server at `{endpoint}` transport failed: {err}"
            );
            return Err((ErrorKind::InvalidData, message));
        }
        None => {
            let message = format!(
                "remote app server at `{endpoint}` closed the connection"
            );
            return Err((ErrorKind::UnexpectedEof, message));
        }
    }
    Ok(())
}
