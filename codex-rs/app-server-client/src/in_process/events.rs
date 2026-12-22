//! In-process event delivery, backpressure and render receipts.

use crate::event_delivery::Delivery;
use crate::event_delivery::DeliveryPolicy;
use crate::event_delivery::try_deliver;
use codex_app_server::in_process::InProcessServerEvent;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ServerRequest;
use tokio::sync::mpsc;
use tracing::warn;

fn skipped_event_count(event: &InProcessServerEvent) -> usize {
    match event {
        InProcessServerEvent::Lagged { skipped } => *skipped,
        _ => 1,
    }
}

/// Outcome of attempting to forward a single event to the consumer channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ForwardEventResult {
    /// The event was delivered, retained, or intentionally dropped; the stream is healthy.
    Continue,
    /// The consumer channel is closed; the caller should stop producing events.
    DisableStream,
}

pub(super) struct QueuedClientEvent {
    pub(super) event: InProcessServerEvent,
    pub(super) receipt: Option<Box<codex_protocol::timing::observations::ClientRenderReceipt>>,
}

impl QueuedClientEvent {
    pub(super) fn new(event: InProcessServerEvent) -> Self {
        let receipt = if let InProcessServerEvent::ServerNotification(
            ServerNotification::AgentMessageDelta(delta)) = &event {
            codex_protocol::timing::observations::ClientRenderReceipt::received(
                &delta.thread_id, &delta.turn_id, &delta.item_id, "native_notification_occurrence").map(Box::new)
        } else if let InProcessServerEvent::ServerNotification(ServerNotification::ItemCompleted(item)) = &event {
            if matches!(&item.item, codex_app_server_protocol_types::ThreadItem::AgentMessage { .. }) {
                codex_protocol::timing::observations::ClientRenderReceipt::received(
                    &item.thread_id, &item.turn_id, item.item.id(), "native_canonical_notification_occurrence").map(Box::new)
            } else { None }
        } else { None };
        Self { event, receipt }
    }
}

/// Forwards a single in-process event to the consumer, respecting the
/// lossless/best-effort split.
///
/// Lossless events use available channel capacity immediately. Otherwise they
/// and preceding lag markers are retained until the consumer drains capacity,
/// with upstream reads paused and delivery selected alongside commands.
/// Best-effort events use `try_send` and increment `skipped_events` on failure.
///
/// If a dropped event is a `ServerRequest`, `reject_server_request` is called
/// so the server does not wait for a response that will never come.
pub(super) fn forward_in_process_event<F>(
    event_tx: &mpsc::Sender<QueuedClientEvent>,
    pending_delivery: &mut std::collections::VecDeque<QueuedClientEvent>,
    skipped_events: &mut usize,
    event: InProcessServerEvent,
    mut reject_server_request: F,
) -> ForwardEventResult
where
    F: FnMut(ServerRequest),
{
    let event = QueuedClientEvent::new(event);
    let policy = match &event.event {
        InProcessServerEvent::ServerNotification(notification) => DeliveryPolicy::notification(notification),
        InProcessServerEvent::ServerRequest(_) => DeliveryPolicy::Request,
        InProcessServerEvent::Lagged { .. } => DeliveryPolicy::Update,
    };
    let lagged = |skipped| QueuedClientEvent::new(InProcessServerEvent::Lagged { skipped });
    match try_deliver(event_tx, event, policy, pending_delivery.is_empty(), skipped_events, lagged) {
        Delivery::Sent => {}
        Delivery::Retain(event) => {
            if *skipped_events > 0 {
                pending_delivery.push_back(lagged(std::mem::take(skipped_events)));
            }
            pending_delivery.push_back(event);
        }
        Delivery::Skipped(event) => {
            if *skipped_events == 0 {
                warn!(target: env!("CARGO_CRATE_NAME"), "dropping in-process app-server event because consumer queue is full");
            }
            *skipped_events = skipped_events.saturating_add(skipped_event_count(&event.event));
            if let InProcessServerEvent::ServerRequest(request) = event.event {
                reject_server_request(request);
            }
        }
        Delivery::Closed(event) => {
            if let InProcessServerEvent::ServerRequest(request) = event.event {
                reject_server_request(request);
            }
            return ForwardEventResult::DisableStream;
        }
    }
    ForwardEventResult::Continue
}
