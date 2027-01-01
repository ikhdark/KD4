//! Owns delivering server events to an embedded client that may lag.

use std::ops::ControlFlow;

use codex_app_server_protocol_types::OverloadReason;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ServerRequest;
use codex_app_server_protocol_types::overloaded_error;
use codex_app_server_protocol_types::server_notification_requires_delivery;
use tokio::sync::mpsc;
use tracing::warn;

use super::IN_PROCESS_CONNECTION_ID;
use super::InProcessServerEvent;
use super::queued_event::QueuedEvent;
use super::runtime::EmbeddedRuntime;
use crate::error_code::internal_error;
use crate::outgoing_message::OutgoingMessage;
use crate::outgoing_message::QueuedOutgoingMessage;

enum ServerRequestDeliveryError {
    Full(Box<ServerRequest>),
    Closed(Box<ServerRequest>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NotificationDelivery {
    Delivered,
    Dropped,
    Closed,
}

pub(super) async fn forward_server_notification(
    event_tx: &mpsc::Sender<QueuedEvent>,
    skipped_events: &mut usize,
    notification: ServerNotification,
) -> NotificationDelivery {
    let requires_delivery = server_notification_requires_delivery(&notification);
    if requires_delivery {
        if *skipped_events > 0 {
            if event_tx
                .send(QueuedEvent::new(InProcessServerEvent::Lagged { skipped: *skipped_events }))
                .await
                .is_err()
            {
                return NotificationDelivery::Closed;
            }
            *skipped_events = 0;
        }
        return match event_tx.reserve().await {
            Ok(permit) => {
                permit.send(QueuedEvent::new(InProcessServerEvent::ServerNotification(notification)));
                NotificationDelivery::Delivered
            }
            Err(_) => NotificationDelivery::Closed,
        };
    }

    // Reserve the actual event first. An advisory marker must not permanently
    // consume the only slot after one transient drop.
    let permit = match event_tx.try_reserve() {
        Ok(permit) => permit,
        Err(mpsc::error::TrySendError::Full(_)) => {
            if *skipped_events == 0 {
                warn!(target: super::TRACE_TARGET, "dropping in-process server notifications (queue full)");
            }
            *skipped_events = skipped_events.saturating_add(1);
            return NotificationDelivery::Dropped;
        }
        Err(mpsc::error::TrySendError::Closed(_)) => return NotificationDelivery::Closed,
    };
    if *skipped_events > 0 {
        match event_tx.try_send(QueuedEvent::new(InProcessServerEvent::Lagged { skipped: *skipped_events })) {
            Ok(()) => *skipped_events = 0,
            Err(mpsc::error::TrySendError::Full(_)) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => return NotificationDelivery::Closed,
        }
    }
    permit.send(QueuedEvent::new(InProcessServerEvent::ServerNotification(notification)));
    NotificationDelivery::Delivered
}

fn forward_server_request(
    event_tx: &mpsc::Sender<QueuedEvent>,
    skipped_events: &mut usize,
    request: ServerRequest,
) -> std::result::Result<(), ServerRequestDeliveryError> {
    // Reserve the actionable request's slot before attempting advisory lag
    // delivery. Capacity one is supported: keep the lag count for a later
    // event rather than letting the marker manufacture a request rejection.
    let permit = match event_tx.try_reserve() {
        Ok(permit) => permit,
        Err(mpsc::error::TrySendError::Full(_)) => {
            *skipped_events = skipped_events.saturating_add(1);
            return Err(ServerRequestDeliveryError::Full(Box::new(request)));
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            return Err(ServerRequestDeliveryError::Closed(Box::new(request)));
        }
    };
    if *skipped_events > 0 {
        match event_tx.try_send(QueuedEvent::new(InProcessServerEvent::Lagged {
            skipped: *skipped_events,
        })) {
            Ok(()) => *skipped_events = 0,
            Err(mpsc::error::TrySendError::Full(_)) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return Err(ServerRequestDeliveryError::Closed(Box::new(request)));
            }
        }
    }

    permit.send(QueuedEvent::new(InProcessServerEvent::ServerRequest(request)));
    Ok(())
}

impl EmbeddedRuntime {
    /// Breaks when the client no longer takes events.
    pub(super) async fn deliver_to_client(
        &mut self,
        queued_message: QueuedOutgoingMessage,
    ) -> ControlFlow<()> {
        let outgoing_message = queued_message.message;
        let mut delivered = true;
        match outgoing_message {
            OutgoingMessage::Response(response) => {
                if let Some(response_tx) = self.pending.settle(&response.id) {
                    // Matching the request route settles publication even
                    // when the caller dropped its waiter after dispatch.
                    let _ = response_tx.send(response.result.into_value().map_err(|error| {
                        internal_error(format!("failed to decode response: {error}"))
                    }));
                } else {
                    delivered = false;
                    warn!(
                        target: super::TRACE_TARGET,
                        request_id = ?response.id,
                        "dropping unmatched in-process response"
                    );
                }
            }
            OutgoingMessage::Error(error) => {
                if let Some(response_tx) = self.pending.settle(&error.id) {
                    let _ = response_tx.send(Err(error.error));
                } else {
                    warn!(
                        target: super::TRACE_TARGET,
                        request_id = ?error.id,
                        "dropping unmatched in-process error response"
                    );
                }
            }
            OutgoingMessage::Request(request) => {
                if let Err(delivery_error) =
                    forward_server_request(&self.event_tx, &mut self.skipped_events, request)
                {
                    let (error, request) = match delivery_error {
                        ServerRequestDeliveryError::Full(request) => (
                            overloaded_error(
                                OverloadReason::InProcessServerRequestQueue,
                                "in-process server request queue is full",
                            ),
                            request,
                        ),
                        ServerRequestDeliveryError::Closed(request) => (
                            internal_error(
                                "in-process server request consumer is closed",
                            ),
                            request,
                        ),
                    };
                    let request_id = request.id().clone();
                    self.outgoing_message_sender
                        .notify_client_error(
                            IN_PROCESS_CONNECTION_ID,
                            request_id,
                            error,
                        )
                        .await;
                }
            }
            OutgoingMessage::AppServerNotification(notification) => {
                let delivery = tokio::select! {
                    _ = self.delivery_failure.cancelled() => NotificationDelivery::Closed,
                    delivered = forward_server_notification(
                        &self.event_tx,
                        &mut self.skipped_events,
                        notification,
                    ) => delivered,
                };
                if delivery == NotificationDelivery::Closed {
                    return ControlFlow::Break(());
                }
                delivered = delivery == NotificationDelivery::Delivered;
            }
        }
        if delivered && let Some(write_complete_tx) = queued_message.write_complete_tx {
            let _ = write_complete_tx.send(std::time::Instant::now());
        }
        ControlFlow::Continue(())
    }
}
