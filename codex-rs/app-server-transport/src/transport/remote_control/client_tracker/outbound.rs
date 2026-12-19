use super::ClientTracker;
use crate::transport::remote_control::protocol::ClientId;
use crate::transport::remote_control::protocol::PongStatus;
use crate::transport::remote_control::protocol::ServerEvent;
use crate::transport::remote_control::protocol::StreamId;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::QueuedOutgoingMessage;
use crate::transport::remote_control::QueuedServerEnvelope;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;

const UNKNOWN_PONG_REPLAY_TTL: Duration = Duration::from_secs(30);
/// One stream starts with one slot and grows only on ACKs. Keep the ordinary
/// window for bulk traffic. A busy phone also gets a bounded small-message
/// burst so interleaved updates don't hold RPC replies behind an RTT per eight
/// messages. Even at full speed one stream uses at most a quarter of the lane.
const REMOTE_CONTROL_STREAM_REPLAY_WINDOW: usize = 8;
const SMALL_MESSAGE_WINDOW: usize = super::super::CHANNEL_CAPACITY / 4;
const SMALL_MESSAGE_REPLAY_COST: u32 = 64 * 1024;

#[derive(Clone)]
pub(super) struct OutboundLane {
    sender: mpsc::Sender<QueuedServerEnvelope>,
    slots: Arc<tokio::sync::Semaphore>,
    bytes: Arc<tokio::sync::Semaphore>,
}

impl OutboundLane {
    pub(super) fn new(sender: mpsc::Sender<QueuedServerEnvelope>, bytes: usize) -> Self {
        Self {
            slots: Arc::new(tokio::sync::Semaphore::new(sender.max_capacity())),
            bytes: Arc::new(tokio::sync::Semaphore::new(bytes)),
            sender,
        }
    }

    async fn acquire_credit(
        &self, stream: tokio::sync::OwnedSemaphorePermit, cost: u32,
    ) -> Option<Arc<super::super::ReplayCredit>> {
        let bytes = Arc::clone(&self.bytes).acquire_many_owned(cost).await.ok()?;
        let global = Arc::clone(&self.slots).acquire_owned().await.ok()?;
        Some(Self::replay_credit(stream, global, bytes))
    }

    fn try_burst_credit(
        &self,
        stream: tokio::sync::OwnedSemaphorePermit,
        cost: u32,
    ) -> Option<Arc<super::super::ReplayCredit>> {
        if cost > SMALL_MESSAGE_REPLAY_COST {
            return None;
        }
        // Borrow only idle capacity. Reserve-and-split atomically checks the
        // headroom across streams; never queue behind a regular credit waiter.
        let bytes = Arc::clone(&self.bytes).try_acquire_many_owned(cost).ok()?;
        let headroom = self.sender.max_capacity() / 2;
        let mut spare = Arc::clone(&self.slots)
            .try_acquire_many_owned(u32::try_from(headroom + 1).ok()?)
            .ok()?;
        Some(Self::replay_credit(stream, spare.split(1)?, bytes))
    }

    fn replay_credit(
        stream: tokio::sync::OwnedSemaphorePermit,
        global: tokio::sync::OwnedSemaphorePermit,
        bytes: tokio::sync::OwnedSemaphorePermit,
    ) -> Arc<super::super::ReplayCredit> {
        Arc::new(super::super::ReplayCredit {
            _stream: Some(stream),
            _global: global,
            _bytes: bytes,
            attempted_frames: std::sync::atomic::AtomicUsize::new(0),
        })
    }
}

impl ClientTracker {
    pub(super) fn send_unknown(&mut self, client_id: ClientId, stream_id: StreamId) {
        // Unknown heartbeats are best effort. Waiting here would prevent the
        // reader from handling ACKs that free outbound capacity.
        let Some(cost) = super::super::status_replay_byte_cost(&client_id, &stream_id) else { return };
        let Ok(unknown) = Arc::clone(&self.unknown_replay).try_acquire_owned() else { return };
        let Ok(slot) = Arc::clone(&self.data_lane.slots).try_acquire_owned() else { return };
        let Ok(bytes) = Arc::clone(&self.data_lane.bytes).try_acquire_many_owned(cost) else { return };
        let expired = self.shutdown_token.child_token();
        if self.data_lane.sender.try_send(QueuedServerEnvelope {
            event: ServerEvent::Pong {
                status: PongStatus::Unknown,
            },
            prepared: None,
            message_observation_id: None,
            client_id,
            stream_id,
            write_complete_tx: None,
            delivery_failure: Some(expired.clone()),
            replay_credit: OutboundLane::replay_credit(unknown, slot, bytes),
        }).is_ok() {
            let retired = self.replay_retired_tx.clone();
            self.unknown_expiry = Some(tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                tokio::time::sleep(UNKNOWN_PONG_REPLAY_TTL).await;
                expired.cancel();
                retired.send_modify(|()| {});
            })));
        }
    }

    pub(super) async fn run_client_outbound(
        client_id: ClientId,
        stream_id: StreamId,
        connection_id: ConnectionId,
        (data_lane, status_lane): (OutboundLane, OutboundLane),
        mut writer_rx: mpsc::Receiver<QueuedOutgoingMessage>,
        mut status_rx: watch::Receiver<PongStatus>,
        (disconnect_token, replay_retired_tx): (CancellationToken, watch::Sender<()>),
    ) -> (ClientId, StreamId, ConnectionId) {
        // Preserve a bounded replay window per stream. A data envelope
        // waiting for global capacity must not prevent polling the status slot.
        let data = async {
            let stream_slot = Arc::new(tokio::sync::Semaphore::new(1));
            let burst_slot = Arc::new(tokio::sync::Semaphore::new(0));
            let mut window = 1;
            loop {
                // While the stream lives only an ACK returns a permit, so having
                // had to wait for one is the evidence that widens the window.
                let awaited_ack = stream_slot.available_permits() == 0
                    && burst_slot.available_permits() == 0;
                let (permit, burst) = tokio::select! {
                    biased;
                    permit = Arc::clone(&stream_slot).acquire_owned() => (permit, false),
                    permit = Arc::clone(&burst_slot).acquire_owned(),
                        if window > REMOTE_CONTROL_STREAM_REPLAY_WINDOW => (permit, true),
                };
                let Ok(permit) = permit else { break };
                if awaited_ack && window < SMALL_MESSAGE_WINDOW {
                    if window < REMOTE_CONTROL_STREAM_REPLAY_WINDOW {
                        stream_slot.add_permits(1);
                    } else {
                        burst_slot.add_permits(1);
                    }
                    window += 1;
                }
                let Some(mut queued_message) = writer_rx.recv().await else { break };
                if queued_message.encoded_json.is_none()
                    && queued_message.prepare_stdio_json(16 * 1024).is_err()
                {
                    break;
                }
                let Some(encoded) = queued_message.encoded_json.take() else { break };
                let bytes = encoded.streamed_len.unwrap_or(encoded.bytes.len());
                let prepared = super::super::segment::PreparedServerMessage {
                    len: bytes,
                    bytes: encoded.streamed_len.is_none().then_some(encoded.bytes),
                };
                // Upstream staging retains its separate delivery credit until
                // this transfer to replay custody is complete.
                let _delivery_credit = encoded.delivery_credit;
                let message_observation_id = queued_message.remote_observation_id;
                if let Some(observation) = super::super::delivery_observation::DeliveryObservation::new(&client_id, &stream_id, 0, None) {
                    let mut facts = super::super::delivery_observation::response_observation(&queued_message.message);
                    facts["connection_id"] = connection_id.0.into();
                    facts["message_observation_id"] = serde_json::json!(message_observation_id);
                    facts["bytes"] = serde_json::json!(bytes);
                    observation.record("mobile_response_dequeued", facts);
                }
                let Some(cost) = super::super::replay_byte_cost(bytes, &client_id, &stream_id) else {
                    disconnect_token.cancel();
                    break;
                };
                // Never skip the head of the FIFO. A large message or a busy
                // shared lane falls back to the ordinary ACK-gated window.
                let credit = if burst {
                    match data_lane.try_burst_credit(permit, cost) {
                        Some(credit) => Some(credit),
                        None => {
                            let Ok(regular) = Arc::clone(&stream_slot).acquire_owned().await else { break };
                            data_lane.acquire_credit(regular, cost).await
                        }
                    }
                } else {
                    data_lane.acquire_credit(permit, cost).await
                };
                let Some(replay_credit) = credit else { break };
                if data_lane.sender.send(QueuedServerEnvelope {
                    event: ServerEvent::ServerMessage { message: Box::new(queued_message.message) },
                    prepared: Some(prepared),
                    message_observation_id,
                    client_id: client_id.clone(),
                    stream_id: stream_id.clone(),
                    write_complete_tx: queued_message.write_complete_tx,
                    delivery_failure: Some(disconnect_token.clone()),
                    replay_credit,
                }).await.is_err() {
                    break;
                }
            }
        };
        let status = async {
            let stream_slot = Arc::new(tokio::sync::Semaphore::new(1));
            while let Ok(permit) = Arc::clone(&stream_slot).acquire_owned().await {
                if status_rx.changed().await.is_err() { break; }
                let status = status_rx.borrow_and_update().clone();
                let Some(cost) = super::super::status_replay_byte_cost(&client_id, &stream_id) else { continue };
                let Some(replay_credit) = status_lane.acquire_credit(permit, cost).await else { break };
                if status_lane.sender.send(QueuedServerEnvelope {
                    event: ServerEvent::Pong { status },
                    prepared: None,
                    message_observation_id: None,
                    client_id: client_id.clone(),
                    stream_id: stream_id.clone(),
                    write_complete_tx: None,
                    delivery_failure: Some(disconnect_token.clone()),
                    replay_credit,
                }).await.is_err() {
                    break;
                }
            }
        };
        tokio::select! {
            biased;
            _ = disconnect_token.cancelled() => {}
            _ = status => {}
            _ = data => {}
        }
        // The app-server and encoder may cancel the token directly without
        // going through close_client. Wake replay cleanup in that case too.
        replay_retired_tx.send_replace(());
        (client_id, stream_id, connection_id)
    }
}
