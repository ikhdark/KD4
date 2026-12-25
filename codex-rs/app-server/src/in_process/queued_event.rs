//! Owns one event on its way to the embedded client, with the receipt that observes the wait.

use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ThreadItem;
use codex_protocol::timing::observations::ClientRenderReceipt;

use super::InProcessServerEvent;

pub(super) struct QueuedEvent {
    event: InProcessServerEvent,
    receipt: Option<Box<ClientRenderReceipt>>,
}

impl QueuedEvent {
    /// Call only with a reserved slot: the receipt records that the client's queue has the event.
    pub(super) fn new(event: InProcessServerEvent) -> Self {
        let receipt = match &event {
            InProcessServerEvent::ServerNotification(ServerNotification::AgentMessageDelta(delta)) => {
                ClientRenderReceipt::received(
                    &delta.thread_id,
                    &delta.turn_id,
                    &delta.item_id,
                    "native_notification_occurrence",
                )
            }
            InProcessServerEvent::ServerNotification(ServerNotification::ItemCompleted(item))
                if matches!(&item.item, ThreadItem::AgentMessage { .. }) =>
            {
                ClientRenderReceipt::received(
                    &item.thread_id,
                    &item.turn_id,
                    item.item.id(),
                    "native_canonical_notification_occurrence",
                )
            }
            _ => None,
        };
        Self { event, receipt: receipt.map(Box::new) }
    }

    pub(super) fn dequeue(self) -> InProcessServerEvent {
        if let Some(receipt) = self.receipt {
            receipt.dequeued();
        }
        self.event
    }
}
