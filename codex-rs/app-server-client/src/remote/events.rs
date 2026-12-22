//! Shared event credit and ordered delivery during initialization, streaming and disconnect.

use super::REMOTE_APP_SERVER_MAX_WEBSOCKET_MESSAGE_SIZE;
use std::collections::VecDeque;
use std::io::Error as IoError;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::sync::Arc;

use crate::AppServerEvent;
use crate::event_delivery::Delivery;
use crate::event_delivery::DeliveryPolicy;
use crate::event_delivery::try_deliver;
use codex_app_server_protocol_types::JSONRPCNotification;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ServerRequest;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;

const MAX_PENDING_REMOTE_EVENTS: usize = 1024;
const MAX_PENDING_REMOTE_EVENT_BYTES: usize = 16 << 20;

pub(super) struct BudgetedRemoteEvent {
    pub(super) event: AppServerEvent,
    pub(super) _credit: Option<OwnedSemaphorePermit>,
}

impl BudgetedRemoteEvent {
    pub(super) fn metadata(event: AppServerEvent) -> Self { Self { event, _credit: None } }
}

#[derive(Clone)]
pub(super) struct RemoteEventBudget {
    normal: Arc<Semaphore>,
    oversized: Arc<Semaphore>,
}

impl Default for RemoteEventBudget {
    fn default() -> Self {
        Self {
            normal: Arc::new(Semaphore::new(MAX_PENDING_REMOTE_EVENT_BYTES)),
            oversized: Arc::new(Semaphore::new(1)),
        }
    }
}

impl RemoteEventBudget {
    fn wire_permits(&self, bytes: usize) -> IoResult<(&Arc<Semaphore>, u32)> {
        if bytes > REMOTE_APP_SERVER_MAX_WEBSOCKET_MESSAGE_SIZE {
            return Err(IoError::new(
                ErrorKind::InvalidData,
                "remote app-server event exceeds the supported WebSocket message size",
            ));
        }

        // Keep the decoded-size accounting policy for ordinary events. Only a
        // frame that cannot fit in an empty normal budget can use the reserve,
        // and it holds the entire reserve until its event reaches the consumer.
        let charge = remote_event_wire_charge(bytes)?;
        if charge as usize <= MAX_PENDING_REMOTE_EVENT_BYTES {
            Ok((&self.normal, charge))
        } else {
            Ok((&self.oversized, 1))
        }
    }

    pub(super) fn try_acquire_wire(&self, bytes: usize) -> IoResult<OwnedSemaphorePermit> {
        let (budget, permits) = self.wire_permits(bytes)?;
        Arc::clone(budget)
            .try_acquire_many_owned(permits)
            .map_err(|_| {
                // Waiting for the consumer can deadlock an RPC on this socket.
                // Retire the connection instead of silently losing a required event.
                IoError::new(
                    ErrorKind::OutOfMemory,
                    "remote app-server event byte quota exhausted; connection retired",
                )
            })
    }
}

#[derive(Default)]
pub(super) struct PendingRemoteEvents {
    pub(super) events: VecDeque<BudgetedRemoteEvent>,
    pub(super) budget: RemoteEventBudget,
}

impl PendingRemoteEvents {
    pub(super) fn is_empty(&self) -> bool { self.events.is_empty() }
    pub(super) fn pop_front(&mut self) -> Option<BudgetedRemoteEvent> { self.events.pop_front() }

    pub(super) fn push_back(&mut self, event: BudgetedRemoteEvent) -> IoResult<()> {
        if self.events.len() >= MAX_PENDING_REMOTE_EVENTS {
            return Err(IoError::new(ErrorKind::OutOfMemory, "remote app-server event retention count exceeded; connection retired"));
        }
        self.events.push_back(event);
        Ok(())
    }
}

fn remote_event_wire_charge(bytes: usize) -> IoResult<u32> {
    let charge = bytes.saturating_mul(8).saturating_add(std::mem::size_of::<AppServerEvent>());
    u32::try_from(charge).map_err(IoError::other)
}

pub(super) fn app_server_event_from_notification(
    notification: JSONRPCNotification,
) -> IoResult<Option<AppServerEvent>> {
    if !ServerNotification::is_known_method(&notification.method) {
        return Ok(None);
    }
    let method = notification.method.clone();
    ServerNotification::try_from(notification)
        .map(|notification| Some(AppServerEvent::ServerNotification(notification)))
        .map_err(|_| {
            IoError::new(
                ErrorKind::InvalidData,
                format!("invalid payload for known app-server notification `{method}`"),
            )
        })
}

pub(super) fn forward_remote_event(
    event_tx: &mpsc::Sender<BudgetedRemoteEvent>,
    pending_delivery: &mut PendingRemoteEvents,
    skipped_events: &mut usize,
    event: AppServerEvent,
    credit: OwnedSemaphorePermit,
) -> IoResult<Option<ServerRequest>> {
    let policy = match &event {
        AppServerEvent::ServerNotification(notification) => DeliveryPolicy::notification(notification),
        AppServerEvent::Disconnected { .. } => DeliveryPolicy::Required,
        AppServerEvent::ServerRequest(_) => DeliveryPolicy::Request,
        AppServerEvent::Lagged { .. } => DeliveryPolicy::Update,
    };
    let event = BudgetedRemoteEvent { event, _credit: Some(credit) };
    let lagged = |skipped| BudgetedRemoteEvent::metadata(AppServerEvent::Lagged { skipped });
    match try_deliver(event_tx, event, policy, pending_delivery.is_empty(), skipped_events, lagged) {
        Delivery::Sent => Ok(None),
        Delivery::Retain(event) => {
            if *skipped_events > 0 {
                pending_delivery.push_back(lagged(std::mem::take(skipped_events)))?;
            }
            pending_delivery.push_back(event)?;
            Ok(None)
        }
        Delivery::Skipped(event) => {
            *skipped_events = skipped_events.saturating_add(1);
            Ok(match event.event {
                AppServerEvent::ServerRequest(request) => Some(request),
                _ => None,
            })
        }
        Delivery::Closed(_) => Err(IoError::new(
            ErrorKind::BrokenPipe,
            "remote app-server event consumer channel is closed",
        )),
    }
}

pub(super) async fn deliver_disconnect(
    event_tx: &mpsc::Sender<BudgetedRemoteEvent>,
    pending_delivery: &mut PendingRemoteEvents,
    skipped_events: &mut usize,
    message: String,
) -> IoResult<()> {
    // This terminal path runs only after RPCs and the socket are retired. Drain
    // the bounded queue before sending disconnect, even when it was saturated.
    while let Some(event) = pending_delivery.pop_front() {
        event_tx.send(event).await.map_err(|_| {
            IoError::new(
                ErrorKind::BrokenPipe,
                "remote app-server event consumer channel is closed",
            )
        })?;
    }
    if *skipped_events > 0 {
        event_tx
            .send(BudgetedRemoteEvent::metadata(AppServerEvent::Lagged {
                skipped: *skipped_events,
            }))
            .await
            .map_err(|_| IoError::new(ErrorKind::BrokenPipe, "event consumer closed"))?;
        *skipped_events = 0;
    }
    // Moving an event to the channel does not release its byte credit. Wait
    // for the consumer to release enough credit, or stop if it has gone away.
    let (budget, permits) = pending_delivery.budget.wire_permits(message.len())?;
    let credit = tokio::select! {
        _ = event_tx.closed() => return Err(IoError::new(ErrorKind::BrokenPipe, "event consumer closed")),
        credit = Arc::clone(budget).acquire_many_owned(permits) => credit.map_err(IoError::other)?,
    };
    event_tx
        .send(BudgetedRemoteEvent {
            event: AppServerEvent::Disconnected { message },
            _credit: Some(credit),
        })
        .await
        .map_err(|_| IoError::new(ErrorKind::BrokenPipe, "event consumer closed"))?;
    Ok(())
}
