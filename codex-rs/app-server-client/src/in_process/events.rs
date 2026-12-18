//! In-process event delivery, backpressure and render receipts.

use codex_app_server::in_process::InProcessServerEvent;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ServerRequest;
use codex_app_server_protocol_types::server_notification_requires_delivery;
use tokio::sync::mpsc;
use tracing::warn;

fn event_requires_delivery(event: &InProcessServerEvent) -> bool {
    // These transcript and terminal events must remain lossless. Dropping
    // streamed assistant text or the authoritative completed item can leave
    // the TUI with permanently corrupted markdown, while dropping completion
    // notifications can leave surfaces waiting forever.
    match event {
        InProcessServerEvent::ServerNotification(notification) => {
            server_notification_requires_delivery(notification)
        }
        _ => false,
    }
}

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
    if event_tx.is_closed() {
        if let InProcessServerEvent::ServerRequest(request) = event.event {
            reject_server_request(request);
        }
        return ForwardEventResult::DisableStream;
    }
    if event_requires_delivery(&event.event) {
        // Avoid another worker select pass when no retained event or lag marker
        // needs to precede this one. A full channel still keeps delivery lossless.
        let event = if pending_delivery.is_empty() && *skipped_events == 0 {
            match event_tx.try_send(event) {
                Ok(()) => return ForwardEventResult::Continue,
                Err(mpsc::error::TrySendError::Full(event)) => event,
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    return ForwardEventResult::DisableStream;
                }
            }
        } else {
            event
        };
        if *skipped_events > 0 {
            pending_delivery.push_back(QueuedClientEvent::new(InProcessServerEvent::Lagged {
                skipped: *skipped_events,
            }));
            *skipped_events = 0;
        }
        pending_delivery.push_back(event);
        return ForwardEventResult::Continue;
    }
    if !matches!(&event.event, InProcessServerEvent::ServerRequest(_)) {
        // A lag marker is advisory. Reserve the usable best-effort event first
        // so the marker cannot displace it when there is only one free slot.
        let permit = match event_tx.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(_)) => {
                if *skipped_events == 0 {
                    warn!(target: env!("CARGO_CRATE_NAME"), "dropping in-process app-server event because consumer queue is full");
                }
                *skipped_events = skipped_events.saturating_add(skipped_event_count(&event.event));
                return ForwardEventResult::Continue;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return ForwardEventResult::DisableStream,
        };
        if *skipped_events > 0 {
            match event_tx.try_send(QueuedClientEvent::new(InProcessServerEvent::Lagged {
                skipped: *skipped_events,
            })) {
                Ok(()) => *skipped_events = 0,
                Err(mpsc::error::TrySendError::Full(_)) => {}
                Err(mpsc::error::TrySendError::Closed(_)) => return ForwardEventResult::DisableStream,
            }
        }
        permit.send(event);
        return ForwardEventResult::Continue;
    }

    let mut sent_lagged = false;
    if *skipped_events > 0 {
        match event_tx.try_send(QueuedClientEvent::new(InProcessServerEvent::Lagged {
            skipped: *skipped_events,
        })) {
            Ok(()) => {
                *skipped_events = 0;
                sent_lagged = true;
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                *skipped_events = skipped_events.saturating_add(skipped_event_count(&event.event));
                if let InProcessServerEvent::ServerRequest(request) = event.event {
                    reject_server_request(request);
                }
                return ForwardEventResult::Continue;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                if let InProcessServerEvent::ServerRequest(request) = event.event {
                    reject_server_request(request);
                }
                return ForwardEventResult::DisableStream;
            }
        }
    }

    match event_tx.try_send(event) {
        Ok(()) => ForwardEventResult::Continue,
        Err(mpsc::error::TrySendError::Full(event)) => {
            if sent_lagged && matches!(&event.event, InProcessServerEvent::ServerRequest(_)) {
                // The advisory marker consumed capacity this request could have
                // used. Retain just its adjacent request, in order, rather than
                // manufacturing overload. The worker pauses reads while retained.
                pending_delivery.push_back(event);
                return ForwardEventResult::Continue;
            }
            *skipped_events = skipped_events.saturating_add(skipped_event_count(&event.event));
            warn!(target: env!("CARGO_CRATE_NAME"), "dropping in-process app-server event because consumer queue is full");
            if let InProcessServerEvent::ServerRequest(request) = event.event {
                reject_server_request(request);
            }
            ForwardEventResult::Continue
        }
        Err(mpsc::error::TrySendError::Closed(event)) => {
            if let InProcessServerEvent::ServerRequest(request) = event.event {
                reject_server_request(request);
            }
            ForwardEventResult::DisableStream
        }
    }
}
