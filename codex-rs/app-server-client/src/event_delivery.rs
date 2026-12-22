//! Nonblocking channel admission shared by both client transports.
//! Retention limits, credit, skipped counts and rejection remain transport-owned.

use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::server_notification_requires_delivery;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DeliveryPolicy {
    Required,
    Request,
    Update,
}

impl DeliveryPolicy {
    pub(super) fn notification(notification: &ServerNotification) -> Self {
        if server_notification_requires_delivery(notification) {
            Self::Required
        } else {
            Self::Update
        }
    }
}

pub(super) enum Delivery<T> {
    Sent,
    Retain(T),
    Skipped(T),
    Closed(T),
}

pub(super) fn try_deliver<T>(
    tx: &mpsc::Sender<T>,
    event: T,
    policy: DeliveryPolicy,
    pending_empty: bool,
    skipped: &mut usize,
    lagged: impl FnOnce(usize) -> T,
) -> Delivery<T> {
    if tx.is_closed() {
        return Delivery::Closed(event);
    }
    // Required events cannot overtake a retained event or outstanding marker.
    // In-process workers pause reads while retaining; remote RPCs must still drain.
    if !pending_empty {
        return match policy {
            DeliveryPolicy::Required => Delivery::Retain(event),
            DeliveryPolicy::Request | DeliveryPolicy::Update => Delivery::Skipped(event),
        };
    }
    let mut retain_if_full = policy == DeliveryPolicy::Required;
    if *skipped > 0 {
        match policy {
            DeliveryPolicy::Required => return Delivery::Retain(event),
            DeliveryPolicy::Update => {
                // The advisory marker must not displace the only usable update.
                let permit = match tx.try_reserve() {
                    Ok(permit) => permit,
                    Err(TrySendError::Full(_)) => return Delivery::Skipped(event),
                    Err(TrySendError::Closed(_)) => return Delivery::Closed(event),
                };
                match tx.try_send(lagged(*skipped)) {
                    Ok(()) => *skipped = 0,
                    Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Closed(_)) => return Delivery::Closed(event),
                }
                permit.send(event);
                return Delivery::Sent;
            }
            DeliveryPolicy::Request => match tx.try_send(lagged(*skipped)) {
                Ok(()) => {
                    *skipped = 0;
                    // Retain the adjacent request if its marker took the last slot.
                    retain_if_full = true;
                }
                Err(TrySendError::Full(_)) => return Delivery::Skipped(event),
                Err(TrySendError::Closed(_)) => return Delivery::Closed(event),
            },
        }
    }
    match tx.try_send(event) {
        Ok(()) => Delivery::Sent,
        Err(TrySendError::Full(event)) if retain_if_full => Delivery::Retain(event),
        Err(TrySendError::Full(event)) => Delivery::Skipped(event),
        Err(TrySendError::Closed(event)) => Delivery::Closed(event),
    }
}
