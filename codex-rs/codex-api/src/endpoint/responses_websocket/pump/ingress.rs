//! Owns the byte-bounded queue between the socket task and the response reader.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

#[derive(Clone)]
pub(in crate::endpoint::responses_websocket) struct StagedWsMessage {
    pub(in crate::endpoint::responses_websocket) message: Message,
    pub(super) payload_bytes: usize,
    pub(in crate::endpoint::responses_websocket) received_at: Instant,
    pub(in crate::endpoint::responses_websocket) write_id: usize,
}

#[derive(Clone)]
pub(super) struct WsIngressSender {
    tx: mpsc::Sender<StagedWsMessage>,
    queued_bytes: Arc<AtomicUsize>,
    capacity_released: Arc<Notify>,
    max_queued_bytes: usize,
}

pub(super) struct WsIngressReceiver {
    rx: mpsc::Receiver<StagedWsMessage>,
    queued_bytes: Arc<AtomicUsize>,
    capacity_released: Arc<Notify>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum WsIngressSendError {
    Full,
    Closed,
}

pub(super) fn ws_ingress_channel(
    capacity: usize,
    max_queued_bytes: usize,
) -> (WsIngressSender, WsIngressReceiver) {
    let (tx, rx) = mpsc::channel(capacity);
    let queued_bytes = Arc::new(AtomicUsize::new(0));
    let capacity_released = Arc::new(Notify::new());
    (
        WsIngressSender {
            tx,
            queued_bytes: Arc::clone(&queued_bytes),
            capacity_released: Arc::clone(&capacity_released),
            max_queued_bytes,
        },
        WsIngressReceiver {
            rx,
            queued_bytes,
            capacity_released,
        },
    )
}

impl WsIngressSender {
    pub(super) async fn send(&self, staged: &StagedWsMessage) -> Result<(), WsIngressSendError> {
        let payload_bytes = staged.payload_bytes;
        if payload_bytes > self.max_queued_bytes {
            return Err(WsIngressSendError::Full);
        }
        let permit = self
            .tx
            .reserve()
            .await
            .map_err(|_| WsIngressSendError::Closed)?;
        loop {
            // Register before checking the budget to avoid a lost wakeup.
            let released = self.capacity_released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if self
                .queued_bytes
                .try_update(Ordering::AcqRel, Ordering::Acquire, |queued| {
                    queued
                        .checked_add(payload_bytes)
                        .filter(|next| *next <= self.max_queued_bytes)
                })
                .is_ok()
            {
                // No await after charging the budget: cancellation cannot leak it.
                permit.send(staged.clone());
                return Ok(());
            }
            tokio::select! {
                _ = self.tx.closed() => return Err(WsIngressSendError::Closed),
                _ = released => {}
            }
        }
    }
}

impl WsIngressReceiver {
    pub(super) async fn recv(&mut self) -> Option<StagedWsMessage> {
        let staged = self.rx.recv().await?;
        self.release_capacity(staged.payload_bytes);
        Some(staged)
    }

    pub(super) fn try_recv(&mut self) -> Option<StagedWsMessage> {
        let staged = self.rx.try_recv().ok()?;
        self.release_capacity(staged.payload_bytes);
        Some(staged)
    }

    fn release_capacity(&self, payload_bytes: usize) {
        self.queued_bytes.fetch_sub(payload_bytes, Ordering::AcqRel);
        self.capacity_released.notify_waiters();
    }
}
