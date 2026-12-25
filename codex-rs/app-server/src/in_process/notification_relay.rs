//! Owns the ordered notification lane of an embedded client.

use std::collections::HashMap;

use super::IN_PROCESS_CONNECTION_ID;
use super::InProcessServerEvent;
use super::delivery::NotificationDelivery;
use super::delivery::forward_server_notification;
use super::negotiated_output::NegotiatedOutput;
use crate::outgoing_message::OutgoingEnvelope;
use crate::outgoing_message::OutgoingMessage;
use crate::transport::route_outgoing_envelope;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

// Transcript backpressure belongs to this single ordered owner. Responses,
// interrupts and client replies continue through the independent runtime loop.
pub(super) fn spawn_notification_relay(
    event_tx: mpsc::Sender<InProcessServerEvent>,
    mut notification_rx: mpsc::Receiver<OutgoingEnvelope>,
    delivery_failure: CancellationToken,
    outbound: NegotiatedOutput,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let _delivery_owner = delivery_failure.clone().drop_guard();
        let (tx, mut rx) = mpsc::channel(1);
        let mut connections = HashMap::from([(
            IN_PROCESS_CONNECTION_ID,
            // This owner drains the single-slot writer immediately below.
            // Do not select deferred physical-stdio delivery: it can enqueue
            // after try_recv, stranding the last event without another wakeup.
            outbound.connection_state(tx, &delivery_failure),
        )]);
        let mut delivery_tasks = tokio::task::JoinSet::new();
        let mut skipped = 0;
        loop {
            let envelope = tokio::select! {
                _ = delivery_failure.cancelled() => break,
                envelope = notification_rx.recv() => match envelope { Some(envelope) => envelope, None => break },
            };
            route_outgoing_envelope(&mut connections, envelope, &mut delivery_tasks).await;
            // Filtering can intentionally omit a notification.
            let Ok(queued) = rx.try_recv() else { continue };
            let delivery = if let OutgoingMessage::AppServerNotification(notification) =
                queued.message
            {
                tokio::select! {
                    _ = delivery_failure.cancelled() => NotificationDelivery::Closed,
                    delivered = forward_server_notification(&event_tx, &mut skipped, notification) => delivered,
                }
            } else {
                NotificationDelivery::Delivered
            };
            if delivery == NotificationDelivery::Closed {
                delivery_failure.cancel();
                break;
            }
            if delivery == NotificationDelivery::Delivered
                && let Some(ack) = queued.write_complete_tx
            {
                let _ = ack.send(std::time::Instant::now());
            }
        }
    })
}
