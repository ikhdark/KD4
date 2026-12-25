//! Owns delivering server events to an embedded client that may lag.

use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ServerRequest;
use codex_app_server_protocol_types::server_notification_requires_delivery;
use tokio::sync::mpsc;
use tracing::warn;

use super::InProcessServerEvent;

pub(super) enum ServerRequestDeliveryError {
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
    event_tx: &mpsc::Sender<InProcessServerEvent>,
    skipped_events: &mut usize,
    notification: ServerNotification,
) -> NotificationDelivery {
    let requires_delivery = server_notification_requires_delivery(&notification);
    if requires_delivery {
        if *skipped_events > 0 {
            if event_tx
                .send(InProcessServerEvent::Lagged { skipped: *skipped_events })
                .await
                .is_err()
            {
                return NotificationDelivery::Closed;
            }
            *skipped_events = 0;
        }
        return if event_tx
            .send(InProcessServerEvent::ServerNotification(notification))
            .await
            .is_ok()
        {
            NotificationDelivery::Delivered
        } else {
            NotificationDelivery::Closed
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
        match event_tx.try_send(InProcessServerEvent::Lagged { skipped: *skipped_events }) {
            Ok(()) => *skipped_events = 0,
            Err(mpsc::error::TrySendError::Full(_)) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => return NotificationDelivery::Closed,
        }
    }
    permit.send(InProcessServerEvent::ServerNotification(notification));
    NotificationDelivery::Delivered
}

pub(super) fn forward_server_request(
    event_tx: &mpsc::Sender<InProcessServerEvent>,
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
        match event_tx.try_send(InProcessServerEvent::Lagged {
            skipped: *skipped_events,
        }) {
            Ok(()) => *skipped_events = 0,
            Err(mpsc::error::TrySendError::Full(_)) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return Err(ServerRequestDeliveryError::Closed(Box::new(request)));
            }
        }
    }

    permit.send(InProcessServerEvent::ServerRequest(request));
    Ok(())
}
