use super::WebsocketState;
use crate::transport::remote_control::protocol::ClientId;
use crate::transport::remote_control::protocol::StreamId;
use crate::transport::remote_control::segment::EncodedServerPayload;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio_tungstenite::tungstenite;
use tokio_util::sync::CancellationToken;

pub(super) struct BufferedServerEnvelope {
    pub(super) client_id: ClientId,
    pub(super) stream_id: StreamId,
    seq_id: u64,
    pub(super) segment_id: Option<usize>,
    pub(super) payload: tungstenite::Utf8Bytes,
    pub(super) buffered_at: std::time::Instant,
    pub(super) completion: Option<WriteCompletion>,
    pub(super) delivery_failure: Option<CancellationToken>,
    pub(super) replay_credit: Arc<super::super::ReplayCredit>,
    pub(super) observation: Option<super::super::delivery_observation::DeliveryObservation>,
}

impl BufferedServerEnvelope {


    pub(super) fn from_payload(encoded: EncodedServerPayload, completion: Option<WriteCompletion>, delivery_failure: Option<CancellationToken>, replay_credit: Arc<super::super::ReplayCredit>, message_id: Option<uuid::Uuid>) -> Self {
        let observation = super::super::delivery_observation::DeliveryObservation::new(&encoded.client_id, &encoded.stream_id, encoded.seq_id, encoded.segment_id)
            .map(|observation| observation.with_message_id(message_id));
        Self {
            client_id: encoded.client_id,
            stream_id: encoded.stream_id,
            seq_id: encoded.seq_id,
            segment_id: encoded.segment_id,
            payload: encoded.payload.into(),
            buffered_at: std::time::Instant::now(),
            completion,
            delivery_failure,
            replay_credit,
            observation,
        }
    }
}

// Only the last frame owns the receipt. Replay and the current physical writer
// may both hold it; an unacknowledged frame keeps it across physical reconnects.
pub(super) type WriteCompletion = Arc<RemoteWriteCompletion>;

pub(super) struct RemoteWriteCompletion {
    state: std::sync::Mutex<RemoteWriteCompletionState>,
    delivery_failure: Option<CancellationToken>,
}

struct RemoteWriteCompletionState {
    sender: Option<oneshot::Sender<std::time::Instant>>,
    feed_attempted: bool,
    acknowledged_at: Option<std::time::Instant>,
}

impl RemoteWriteCompletion {
    pub(super) fn new(
        sender: oneshot::Sender<std::time::Instant>,
        delivery_failure: Option<CancellationToken>,
    ) -> Self {
        Self {
            state: std::sync::Mutex::new(RemoteWriteCompletionState {
                sender: Some(sender),
                feed_attempted: false,
                acknowledged_at: None,
            }),
            delivery_failure,
        }
    }

    pub(super) fn mark_feed_attempted(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .feed_attempted = true;
    }

    fn record_relay_ack(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.feed_attempted && state.sender.is_some() {
            // ACK can arrive before a local flush finishes, including while a
            // feed operation makes progress. Enqueue alone is not a receipt.
            state.acknowledged_at = Some(std::time::Instant::now());
        }
    }

    pub(super) fn complete_flushed(&self, flushed_at: std::time::Instant) {
        if self
            .delivery_failure
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return;
        }
        let sender = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sender
            .take();
        if let Some(sender) = sender {
            let _ = sender.send(flushed_at);
        }
    }
}

impl Drop for RemoteWriteCompletion {
    fn drop(&mut self) {
        // If ACK removed replay custody and the writer exited without
        // completing its flush, relay acknowledgment still proves delivery
        // to the transport boundary, not receipt or rendering on the phone.
        let state = self
            .state
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self
            .delivery_failure
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
            && let Some(acknowledged_at) = state.acknowledged_at
            && let Some(sender) = state.sender.take()
        {
            let _ = sender.send(acknowledged_at);
        }
    }
}

// Stages only diagnostic data; replay custody and completion stay with the ACK
// transition. The reader emits in removal order before handling another delivery.
pub(super) struct AckObservation {
    delivery: super::super::delivery_observation::DeliveryObservation,
    receive_boundary: Option<(uuid::Uuid, u128, u128)>,
}

impl AckObservation {
    pub(super) fn record_all(observations: Vec<Self>) {
        for Self { delivery, receive_boundary } in observations {
            let mut facts = serde_json::json!({"boundary":"relay_ack_not_phone_rendering"});
            if let Some((generation, received_ns, accepted_ns)) = receive_boundary {
                facts["socket_generation"] = serde_json::json!(generation);
                facts["ack_reader_received_ns"] = serde_json::json!(u64::try_from(received_ns).ok());
                facts["ack_reader_to_buffer_ns"] =
                    serde_json::json!(u64::try_from(accepted_ns.saturating_sub(received_ns)).ok());
            }
            delivery.record("mobile_transport_acknowledged", facts);
        }
    }
}

pub(super) struct BoundedOutboundBuffer {
    pub(super) buffer_by_stream: HashMap<(ClientId, StreamId), VecDeque<BufferedServerEnvelope>>,
    pub(super) used_tx: watch::Sender<usize>,
    // New routes after capacity rollover must not reuse an ACK sequence
    // from a retired generation, even if the relay reuses their route IDs.
    pub(super) sequence_floor: u64,
    // Coalesce cancellations independently from normal frame/ACK changes.
    pub(super) retired_tx: watch::Sender<()>,
}

impl BoundedOutboundBuffer {
    pub(super) fn new() -> (Self, watch::Receiver<usize>) {
        let (used_tx, used_rx) = watch::channel(0);
        let buffer = Self {
            buffer_by_stream: HashMap::new(),
            used_tx,
            sequence_floor: 1,
            retired_tx: watch::channel(()).0,
        };
        (buffer, used_rx)
    }


    pub(super) fn reap_retired(&mut self) {
        let mut removed = 0;
        self.buffer_by_stream.retain(|_, frames| {
            frames.retain(|frame| {
                // Same route IDs can already name a replacement. Filter the
                // per-frame generation token, not the logical route key.
                if frame.delivery_failure.as_ref().is_some_and(CancellationToken::is_cancelled) {
                    removed += 1;
                    false
                } else { true }
            });
            !frames.is_empty()
        });
        if removed != 0 { self.used_tx.send_modify(|used| *used -= removed); }
    }

    pub(super) fn insert_encoded(&mut self, server_envelope: BufferedServerEnvelope) {
        self.buffer_by_stream
            .entry((
                server_envelope.client_id.clone(),
                server_envelope.stream_id.clone(),
            ))
            .or_default()
            .push_back(server_envelope);
        self.used_tx.send_modify(|used| *used += 1);
    }

    fn ack(
        &mut self,
        client_id: &ClientId,
        stream_id: &StreamId,
        acked_seq_id: u64,
        acked_segment_id: Option<usize>,
        receive_boundary: Option<(uuid::Uuid, u128, u128)>,
        observations: &mut Vec<AckObservation>,
    ) -> bool {
        let key = (client_id.clone(), stream_id.clone());
        let Some(buffer) = self.buffer_by_stream.get_mut(&key) else {
            return false;
        };
        let acked_cursor = (acked_seq_id, acked_segment_id.unwrap_or(usize::MAX));
        // The single writer stages and attempts frames in each stream in order.
        // A cumulative ACK cannot consume a staged frame that the local
        // writer has not attempted yet (including across physical reconnects).
        let mut removed = 0;
        while buffer.front().is_some_and(|envelope| {
            (envelope.seq_id, envelope.segment_id.unwrap_or_default()) <= acked_cursor
                && envelope.replay_credit.feed_attempted(envelope.segment_id)
        }) {
            if let Some(envelope) = buffer.pop_front() {
                if let Some(completion) = &envelope.completion {
                    completion.record_relay_ack();
                }
                if let Some(delivery) = envelope.observation {
                    observations.push(AckObservation { delivery, receive_boundary });
                }
            }
            removed += 1;
        }
        if removed != 0 {
            self.used_tx.send_modify(|used| *used -= removed);
        }
        if buffer.is_empty() {
            self.buffer_by_stream.remove(&key);
        }
        removed != 0
    }
}

impl WebsocketState {
    pub(super) fn record_ack(
        &mut self,
        client_id: &ClientId,
        stream_id: &StreamId,
        seq_id: u64,
        segment_id: Option<usize>,
        received: Option<(uuid::Uuid, u128)>,
        observations: &mut Vec<AckObservation>,
    ) {
        let boundary = received.map(|(generation, received_ns)|
            (generation, received_ns, codex_protocol::timing::process_monotonic_ns()));
        if self.outbound_buffer.ack(client_id, stream_id, seq_id, segment_id, boundary, observations) {
            // Confirmed consumption is activity; merely generating or buffering
            // output is not proof that this virtual subscriber is alive.
            self.last_ack_activity_by_stream.insert(
                (client_id.clone(), stream_id.clone()), tokio::time::Instant::now(),
            );
        }
    }
}
