use super::LOG_TARGET;
use super::REMOTE_CONTROL_WEBSOCKET_PONG_TIMEOUT;
use super::RemoteControlWebsocket;
use super::WebsocketState;
use super::observe_socket;
use super::socket_failure_facts;
use super::decode::InboundDecode;
use super::decode::InboundDecodeInput;
use super::decode::InboundEnvelope;
use super::decode::InboundReceipt;
use super::decode::count_client_message;
use super::decode::decode_client_envelope;
use super::decode::decode_client_message;
use super::ingress::run_client_ingress;
use super::replay::AckObservation;
use crate::transport::CONTROL_INGRESS_RESERVE;
use crate::transport::MAX_CONTROL_REQUEST_BYTES;
use crate::transport::remote_control::protocol::ClientEnvelope;
use crate::transport::remote_control::protocol::ClientEvent;
use crate::transport::remote_control::protocol::ClientId;
use crate::transport::remote_control::protocol::ClientStreamChange;
use crate::transport::remote_control::protocol::StreamId;
use crate::transport::remote_control::segment::ClientSegmentObservation;
use crate::transport::remote_control::segment::REMOTE_CONTROL_SEGMENT_MAX_BYTES;
use crate::transport::remote_control::segment::REMOTE_CONTROL_SEGMENT_TOO_LARGE;
use crate::transport::remote_control::segment::client_routing_fits;
use crate::transport::remote_control::client_tracker::ClientTracker;
use crate::transport::remote_control::client_tracker::REMOTE_CONTROL_IDLE_SWEEP_INTERVAL;
use codex_websocket_client::WebSocketConnection;
use futures::StreamExt;
use futures::stream::SplitStream;
use std::collections::VecDeque;
use std::io;
use std::io::ErrorKind;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::MissedTickBehavior;
use tokio_tungstenite::tungstenite;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::warn;

const INGRESS_WORKER_STOPPED: &str = "remote control ingress worker stopped";
const REASSEMBLED_MESSAGE_INVALID: &str = "dropping invalid reassembled remote-control message";
const REPLACEMENT_NOT_INITIALIZE: &str =
    "remote control replacement was not a valid initialize; resubscribing";

/// Large direct envelopes and reassemblies share one transport-owned decoder.
const INBOUND_DECODE_OFFLOAD_BYTES: usize = 64 * 1024;
const INBOUND_DECODE_QUIESCE_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
enum SegmentRestartReason {
    ExpiredSegmentPrefix,
    SegmentPrefixUnavailable,
    SameStreamMessageBeforeSegmentSuffix,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum DecodeControl {
    Ping,
    Pong,
}

struct ClientDeliveryMetadata {
    cursor: Option<String>,
    ack: Option<(ClientId, StreamId, u64, Option<usize>)>,
}

impl From<&ClientEnvelope> for ClientDeliveryMetadata {
    fn from(envelope: &ClientEnvelope) -> Self {
        let ack = match (&envelope.event, envelope.seq_id, &envelope.stream_id) {
            (ClientEvent::Ack { segment_id }, Some(seq_id), Some(stream_id)) => Some((
                envelope.client_id.clone(),
                stream_id.clone(),
                seq_id,
                *segment_id,
            )),
            _ => None,
        };
        Self {
            cursor: envelope.cursor.clone(),
            ack,
        }
    }
}

struct PendingClientDelivery {
    delivery: ClientDeliveryMetadata,
    completed_id: Option<u64>,
    ordinal: usize,
    completion: oneshot::Receiver<Result<bool, super::super::client_tracker::Stopped>>,
    bytes: usize,
    control: bool,
    committed: oneshot::Sender<()>,
}

impl PendingClientDelivery {
    fn commit(
        self,
        state: &mut WebsocketState,
        delivered_to_stream: bool,
        observations: &mut Vec<AckObservation>,
    ) {
        let _ = delivered_to_stream;
        state.record_client_message_delivery(self.delivery, self.completed_id, self.ordinal, observations);
        // Same-stream replacement must not reset dedupe before the prior
        // admitted operation has published its receive frontier.
        let _ = self.committed.send(());
    }
}

impl WebsocketState {
    fn observe_client_message(
        &mut self,
        client_envelope: ClientEnvelope,
        wire_size_bytes: usize,
    ) -> ClientSegmentObservation {
        if matches!(&client_envelope.event, ClientEvent::ClientMessageChunk { .. })
            && wire_size_bytes > REMOTE_CONTROL_SEGMENT_MAX_BYTES
        {
            warn!(target: LOG_TARGET,
                client_id = client_envelope.client_id.0.as_str(),
                "refusing an upload with an oversized segmented remote-control client envelope"
            );
            // Without this segment the upload can never complete.
            return self.client_segment_reassembler.refuse(client_envelope, REMOTE_CONTROL_SEGMENT_TOO_LARGE);
        }

        self.client_segment_reassembler.observe(client_envelope)
    }

    fn record_client_message_delivery(
        &mut self,
        delivery: ClientDeliveryMetadata,
        completed_id: Option<u64>,
        ordinal: usize,
        observations: &mut Vec<AckObservation>,
    ) {
        if let Some(cursor) = delivery.cursor {
            self.subscribe_cursor = Some(cursor);
            self.client_segment_reassembler.replay.commit(ordinal);
        }
        if let Some(id) = completed_id {
            self.client_segment_reassembler.commit_completed(id);
        }
        if let Some((client_id, stream_id, seq_id, segment_id)) = delivery.ack {
            self.record_ack(&client_id, &stream_id, seq_id, segment_id, None, observations);
        }
    }
}

impl RemoteControlWebsocket {
    pub(super) async fn run_websocket_reader(
        client_tracker: Arc<Mutex<ClientTracker>>,
        state: Arc<Mutex<WebsocketState>>,
        websocket_reader: SplitStream<WebSocketConnection>,
        shutdown_token: CancellationToken,
        socket_generation: Option<uuid::Uuid>,
    ) {
        let decode_owner = Arc::clone(&state.lock().await.inbound_decode);
        let result = Self::run_websocket_reader_inner(
            client_tracker,
            state,
            websocket_reader,
            shutdown_token,
            socket_generation,
        )
        .await;
        // Quiesce a naturally finishing parse within the shutdown grace.
        // A stalled blocking worker stays transport-owned across reconnect.
        let _ = tokio::time::timeout(INBOUND_DECODE_QUIESCE_GRACE, async {
            let mut lease = decode_owner.lease().await;
            if let Some(job) = lease.job.as_mut() {
                job.quiesce().await;
            }
        }).await;
        if let Err(err) = result {
            observe_socket(socket_generation, "mobile_socket_reader_failed", socket_failure_facts(&err));
            warn!(target: LOG_TARGET, io_error_kind = ?err.kind(), "remote control websocket reader disconnected, err: {err}");
        } else {
            warn!(target: LOG_TARGET, "remote control websocket reader was stopped");
        }
    }

    async fn run_websocket_reader_inner(
        client_tracker: Arc<Mutex<ClientTracker>>,
        state: Arc<Mutex<WebsocketState>>,
        mut websocket_reader: impl futures::Stream<Item = Result<tungstenite::Message, tungstenite::Error>>
        + Unpin,
        shutdown_token: CancellationToken,
        socket_generation: Option<uuid::Uuid>,
    ) -> io::Result<()> {
        let (ingress_tx, ingress_rx) = mpsc::channel(crate::transport::INGRESS_CAPACITY);
        let (ready_tx, ready_rx) = oneshot::channel();
        let mut ingress_worker = AbortOnDropHandle::new(tokio::spawn(run_client_ingress(
            client_tracker, state.clone(), ingress_rx, ready_tx, shutdown_token.clone(),
        )));
        tokio::select! {
            biased;
            _ = shutdown_token.cancelled() => return Ok(()),
            result = ready_rx => result.map_err(|_| io::Error::new(ErrorKind::BrokenPipe, INGRESS_WORKER_STOPPED))?,
        }
        let decode_owner = {
            let mut state = state.lock().await;
            state.client_segment_reassembler.start_socket();
            Arc::clone(&state.inbound_decode)
        };
        let mut decode: Option<InboundDecode> = None;
        let mut lookahead = InboundLookahead::default();
        let mut pending = VecDeque::<PendingClientDelivery>::new();
        let mut next_delivery_ordinal = 0usize;
        let mut pending_bytes = 0usize;
        let mut control_count = 0usize;
        let mut control_bytes = 0usize;
        let mut assembly_sweep = tokio::time::interval(REMOTE_CONTROL_IDLE_SWEEP_INTERVAL);
        assembly_sweep.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let pong_deadline = tokio::time::sleep(REMOTE_CONTROL_WEBSOCKET_PONG_TIMEOUT);
        tokio::pin!(pong_deadline);
        loop {
            let decode_pending = decode.is_some();
            #[expect(
                clippy::expect_used,
                reason = "The select guards protect their respective branch inputs"
            )]
            let incoming = tokio::select! {
                biased;
                _ = shutdown_token.cancelled() => return Ok(()),
                _ = &mut ingress_worker => {
                    if shutdown_token.is_cancelled() { return Ok(()); }
                    return Err(io::Error::new(ErrorKind::BrokenPipe, INGRESS_WORKER_STOPPED));
                }
                _ = &mut pong_deadline => return Err(io::Error::new(ErrorKind::TimedOut, "remote control websocket pong timeout")),
                _ = assembly_sweep.tick() => {
                    let mut state = state.lock().await;
                    if state.client_segment_reassembler.has_expired_assembly() {
                        state.client_segment_reassembler.restart_incomplete();
                        observe_socket(socket_generation, "mobile_segment_restart_required",
                            serde_json::json!({"reason":SegmentRestartReason::ExpiredSegmentPrefix}));
                        return Err(io::Error::new(ErrorKind::ConnectionAborted, "remote control segment assembly expired; resubscribing"));
                    }
                    continue;
                }
                result = async { (&mut pending.front_mut().expect("nonempty frontier").completion).await }, if !pending.is_empty() => {
                    if shutdown_token.is_cancelled() { return Ok(()); }
                    let delivered = result.map_err(|_| io::Error::new(ErrorKind::BrokenPipe, INGRESS_WORKER_STOPPED))?
                        .map_err(|_| io::Error::new(ErrorKind::BrokenPipe, "remote control ingress admission failed"))?;
                    let delivery = pending.pop_front().expect("completed frontier");
                    pending_bytes -= delivery.bytes;
                    if delivery.control {
                        control_count -= 1;
                        control_bytes -= delivery.bytes;
                    }
                    let mut observations = Vec::new();
                    delivery.commit(&mut *state.lock().await, delivered, &mut observations);
                    AckObservation::record_all(observations);
                    continue;
                }
                completed = async { (&mut decode.as_mut().expect("decode in flight").result).await }, if decode_pending => {
                    decode = None;
                    InboundFrame::Envelope(Box::new(completed?))
                }
                incoming = async {
                    if !decode_pending && let Some(frame) = lookahead.pop() {
                        return InboundPoll::Queued(frame);
                    }
                    InboundPoll::Socket(websocket_reader.next().await)
                } => {
                    match incoming {
                        InboundPoll::Queued(frame) => frame,
                        InboundPoll::Socket(frame) => {
                            let frame = frame
                                .ok_or_else(|| io::Error::new(ErrorKind::UnexpectedEof, "websocket stream ended"))?
                                .map_err(websocket_read_error)?;
                            let received = socket_generation.map(|generation|
                                (generation, codex_protocol::timing::process_monotonic_ns()));
                            let pending_decode_attempt = decode.as_ref().and_then(|job| job.attempt_id.get().copied());
                            match frame {
                                    tungstenite::Message::Text(text) => {
                                        if text.len() > super::super::segment::REMOTE_CONTROL_REASSEMBLED_MAX_BYTES {
                                            return Err(io::Error::new(ErrorKind::InvalidData, "remote control text message exceeds ingress size limit"));
                                        }
                                        InboundFrame::Text(text, received)
                                    }
                                    tungstenite::Message::Pong(_) => {
                                        pong_deadline.as_mut().reset(tokio::time::Instant::now() + REMOTE_CONTROL_WEBSOCKET_PONG_TIMEOUT);
                                        observe_pending_decode_control(socket_generation, pending_decode_attempt, DecodeControl::Pong);
                                        continue;
                                    }
                                    tungstenite::Message::Ping(_) => {
                                        observe_pending_decode_control(socket_generation, pending_decode_attempt, DecodeControl::Ping);
                                        continue;
                                    }
                                    tungstenite::Message::Frame(_) => continue,
                                    tungstenite::Message::Binary(_) => {
                                        warn!(target: LOG_TARGET, "dropping unsupported binary remote-control websocket message");
                                        continue;
                                    }
                                    tungstenite::Message::Close(frame) => {
                                        observe_socket(socket_generation, "mobile_socket_peer_close",
                                            serde_json::json!({
                                                "close_code":frame.map(|frame| u16::from(frame.code)),
                                                "received_ns": received.map(|(_, ns)| ns),
                                                "pending_decode_attempt": pending_decode_attempt,
                                            }));
                                        return Err(io::Error::new(ErrorKind::ConnectionAborted, "websocket disconnected"));
                                    }
                            }
                        }
                    }
                }
            };
            let InboundEnvelope { envelope, bytes: wire_size_bytes, received, completed, message_bytes } = match incoming {
                InboundFrame::AckCursor(cursor) => {
                    let mut state = state.lock().await;
                    record_ack_cursor(&mut state, &mut pending, cursor);
                    continue;
                }
                InboundFrame::Text(text, received) if decode_pending => {
                    let bytes = text.len();
                    let frame = if bytes <= INBOUND_DECODE_OFFLOAD_BYTES {
                        let parsed = decode_client_envelope(&text);
                        if let Ok(envelope) = &parsed
                            && matches!(&envelope.event, ClientEvent::Ack { .. })
                            && client_routing_fits(&envelope.client_id, envelope.stream_id.as_ref())
                        {
                            let delivery = ClientDeliveryMetadata::from(envelope);
                            if let Some((client_id, stream_id, seq_id, segment_id)) = delivery.ack {
                                // ACK replay credit is independent of delivery order, but
                                // its cursor stays in the ordered reader stream.
                                let mut observations = Vec::new();
                                state.lock().await.record_ack(&client_id, &stream_id, seq_id, segment_id, received, &mut observations);
                                AckObservation::record_all(observations);
                                if let Some(cursor) = delivery.cursor {
                                    lookahead.push_ack_cursor(cursor)?;
                                }
                                continue;
                            }
                        }
                        InboundFrame::Envelope(Box::new(InboundEnvelope { envelope: parsed, bytes, received, completed: None, message_bytes: None }))
                    } else {
                        InboundFrame::Text(text, received)
                    };
                    lookahead.push(frame, bytes)?;
                    continue;
                }
                InboundFrame::Text(text, received) if text.len() > INBOUND_DECODE_OFFLOAD_BYTES => {
                    decode = Some(InboundDecode::start(
                        Arc::clone(&decode_owner), InboundDecodeInput::Direct(text),
                        received, socket_generation,
                    ));
                    continue;
                }
                InboundFrame::Text(text, received) => InboundEnvelope {
                    envelope: decode_client_envelope(&text),
                    message_bytes: None,
                    bytes: text.len(),
                    received,
                    completed: None,
                },
                InboundFrame::Envelope(envelope) => *envelope,
            };
            let client_envelope = match envelope {
                Ok(envelope) => envelope,
                Err(error) => {
                    if let Some(completed) = completed {
                        state.lock().await.client_segment_reassembler.commit_completed(completed.id);
                        warn!(target: LOG_TARGET, %error, "{REASSEMBLED_MESSAGE_INVALID}");
                        if completed.replaces_incomplete {
                            state.lock().await.client_segment_reassembler.restart_incomplete();
                            return Err(io::Error::new(ErrorKind::ConnectionAborted, REPLACEMENT_NOT_INITIALIZE));
                        }
                    } else {
                        warn!(target: LOG_TARGET, %error, "failed to deserialize remote-control client event");
                    }
                    continue;
                }
            };
            if completed.is_none()
                && !client_routing_fits(&client_envelope.client_id, client_envelope.stream_id.as_ref())
            {
                warn!(target: LOG_TARGET, "dropping remote-control envelope with oversized routing identifiers");
                if let Some(cursor) = client_envelope.cursor {
                    record_ack_cursor(&mut *state.lock().await, &mut pending, cursor);
                }
                continue;
            }
            let (client_envelope, bytes, completed) = if completed.is_some() {
                (client_envelope, wire_size_bytes, completed)
            } else {
                let bytes = match &client_envelope.event {
                    ClientEvent::ClientMessageChunk { message_size_bytes, .. } => *message_size_bytes,
                    _ => wire_size_bytes,
                };
                let observation = state.lock().await.observe_client_message(client_envelope, wire_size_bytes);
                let mut completion = None;
                let envelope = match observation {
                    ClientSegmentObservation::Forward(envelope) => *envelope,
                    ClientSegmentObservation::Reassembled(envelope, completed) if completed.raw.len() > INBOUND_DECODE_OFFLOAD_BYTES => {
                        decode = Some(InboundDecode::start(
                            Arc::clone(&decode_owner),
                            InboundDecodeInput::Reassembled { envelope, completed },
                            received, socket_generation,
                        ));
                        continue;
                    }
                    ClientSegmentObservation::Reassembled(envelope, completed) => {
                        let event = match decode_client_message(&completed.raw) {
                            Ok(event) => event,
                            Err(error) => {
                                warn!(target: LOG_TARGET, %error, "{REASSEMBLED_MESSAGE_INVALID}");
                                state.lock().await.client_segment_reassembler.commit_completed(completed.id);
                                if completed.replaces_incomplete {
                                    state.lock().await.client_segment_reassembler.restart_incomplete();
                                    return Err(io::Error::new(ErrorKind::ConnectionAborted, REPLACEMENT_NOT_INITIALIZE));
                                }
                                continue;
                            }
                        };
                        completion = Some(completed);
                        ClientEnvelope { event, ..*envelope }
                    }
                    ClientSegmentObservation::RestartRequired(envelope) => {
                        state.lock().await.client_segment_reassembler.restart_incomplete();
                        observe_socket(socket_generation, "mobile_segment_restart_required",
                            serde_json::json!({"reason":SegmentRestartReason::SegmentPrefixUnavailable, "seq_id":envelope.seq_id}));
                        return Err(io::Error::new(ErrorKind::ConnectionAborted, "remote control segment prefix unavailable; resubscribing"));
                    }
                    ClientSegmentObservation::Reject(envelope) => {
                        warn!(target: LOG_TARGET, seq_id = envelope.seq_id, "retiring overloaded remote control upload");
                        ClientEnvelope { event: ClientEvent::ReassemblyRejected, ..*envelope }
                    }
                    ClientSegmentObservation::Discarded(cursor) => {
                        if let Some(cursor) = cursor {
                            record_ack_cursor(&mut *state.lock().await, &mut pending, cursor);
                        }
                        continue;
                    }
                    ClientSegmentObservation::Pending | ClientSegmentObservation::Dropped => continue,
                };
                let bytes = if matches!(&envelope.event, ClientEvent::ReassemblyRejected | ClientEvent::InvalidMessage { .. }) { wire_size_bytes } else { bytes };
                (envelope, bytes, completion)
            };
            let change = client_envelope.event.stream_change();
            let initialize = change == Some(ClientStreamChange::Initialize);
            let closing_route = change == Some(ClientStreamChange::Close);
            let initialize_cursor = if initialize {
                match completed.as_ref() {
                    Some(completed) => completed.initialize_cursor.clone(),
                    None => client_envelope.cursor.as_deref().map(Arc::from),
                }
            } else {
                None
            };
            if !initialize && completed.as_ref().is_some_and(|completed| completed.replaces_incomplete) {
                let mut state = state.lock().await;
                if let Some(completed) = &completed {
                    state.client_segment_reassembler.commit_completed(completed.id);
                }
                state.client_segment_reassembler.restart_incomplete();
                return Err(io::Error::new(ErrorKind::ConnectionAborted, "remote control segmented RPC overtook an incomplete stream message; resubscribing"));
            }
            let mut delivery = ClientDeliveryMetadata::from(&client_envelope);
            {
                let mut state = state.lock().await;
                if (matches!(&client_envelope.event, ClientEvent::ClientMessage { .. } | ClientEvent::InvalidMessage { .. }) || closing_route)
                    && let Some(cursor) = client_envelope.cursor.as_deref()
                    && !state.client_segment_reassembler.replay.observe(
                        cursor, next_delivery_ordinal, pending.back().map_or(0, |delivery| delivery.ordinal), initialize,
                    )?
                {
                    if let Some(completed) = &completed
                        && !pending.iter().any(|delivery| delivery.completed_id == Some(completed.id))
                    {
                        state.client_segment_reassembler.commit_completed(completed.id);
                    }
                    if let Some(cursor) = delivery.cursor {
                        record_ack_cursor(&mut state, &mut pending, cursor);
                    }
                    continue;
                }
                if closing_route
                    && let Some(stream) = client_envelope.stream_id.as_ref()
                {
                    let client = &client_envelope.client_id;
                    state.invalidate_client_message_stream(client, stream);
                }
                if !initialize
                    && matches!(&client_envelope.event, ClientEvent::ClientMessage { .. })
                    && state.client_segment_reassembler.stream_has_incomplete(
                        &client_envelope.client_id, client_envelope.stream_id.as_ref())
                {
                    // Do not let a larger same-stream sequence reach tracker
                    // dedupe first and suppress the older operation on replay.
                    state.client_segment_reassembler.restart_incomplete();
                    observe_socket(socket_generation, "mobile_segment_restart_required",
                        serde_json::json!({"reason":SegmentRestartReason::SameStreamMessageBeforeSegmentSuffix, "seq_id":client_envelope.seq_id}));
                    return Err(io::Error::new(ErrorKind::ConnectionAborted, "remote control RPC overtook incomplete stream message; resubscribing"));
                }
                if initialize && let Some(stream_id) = client_envelope.stream_id.as_ref()
                {
                    // Retire old prefixes, but not completed operations still
                    // awaiting cursor commitment.
                    state.client_segment_reassembler.invalidate_incomplete_stream(&client_envelope.client_id, stream_id);
                }
                if let Some((client_id, stream_id, seq_id, segment_id)) = delivery.ack.take() {
                    let mut observations = Vec::new();
                    state.record_ack(&client_id, &stream_id, seq_id, segment_id, received, &mut observations);
                    if let Some(cursor) = delivery.cursor {
                        record_ack_cursor(&mut state, &mut pending, cursor);
                    }
                    drop(state);
                    AckObservation::record_all(observations);
                    continue;
                }
                if state.client_segment_reassembler.has_incomplete() {
                    // A later envelope on any stream cannot move the global
                    // cursor beyond a prefix that may need to be replayed.
                    delivery.cursor = None;
                }
            }
            // Bound both queued operations and their declared/reassembled byte cost.
            // Overflow is explicit failure; no unadmitted message commits its cursor.
            // The blocking decoder already counted large messages exactly.
            let message_bytes = message_bytes.or_else(|| count_client_message(&client_envelope));
            let control = bytes <= MAX_CONTROL_REQUEST_BYTES && matches!(&client_envelope.event,
                ClientEvent::ClientMessage { message } if crate::transport::ingress_message_is_control(message, message_bytes))
                || matches!(&client_envelope.event, ClientEvent::ReassemblyRejected | ClientEvent::InvalidMessage { .. });
            let exhausted = if control {
                control_count >= CONTROL_INGRESS_RESERVE
                    || bytes > (CONTROL_INGRESS_RESERVE * MAX_CONTROL_REQUEST_BYTES)
                        .saturating_sub(control_bytes)
            } else {
                pending.len() - control_count >= super::super::CHANNEL_CAPACITY
                    || bytes > super::super::segment::REMOTE_CONTROL_REASSEMBLED_MAX_BYTES.saturating_sub(pending_bytes - control_bytes)
            };
            if exhausted {
                return Err(io::Error::new(ErrorKind::WouldBlock, "remote control ingress forwarding queue exhausted"));
            }
            let (completion_tx, completion) = oneshot::channel();
            let (committed, commit_rx) = oneshot::channel();
            ingress_tx.try_send((client_envelope, initialize_cursor, message_bytes, completion_tx, commit_rx))
                .map_err(|_| io::Error::new(ErrorKind::WouldBlock, "remote control ingress forwarding unavailable"))?;
            pending_bytes += bytes;
            if control {
                control_count += 1;
                control_bytes += bytes;
            }
            let ordinal = next_delivery_ordinal;
            next_delivery_ordinal += 1;
            let completed_id = completed.as_ref().map(|completed| completed.id);
            pending.push_back(PendingClientDelivery { delivery, completed_id, ordinal, completion, bytes, control, committed });
        }
    }
}

enum InboundFrame {
    Text(tungstenite::Utf8Bytes, InboundReceipt),
    Envelope(Box<InboundEnvelope>),
    AckCursor(String),
}

enum InboundPoll {
    Queued(InboundFrame),
    Socket(Option<Result<tungstenite::Message, tungstenite::Error>>),
}

#[derive(Default)]
struct InboundLookahead {
    frames: VecDeque<(InboundFrame, usize)>,
    bytes: usize,
}

impl InboundLookahead {
    fn push(&mut self, frame: InboundFrame, bytes: usize) -> io::Result<()> {
        if self.frames.len() >= crate::transport::INGRESS_CAPACITY
            || bytes > super::super::segment::REMOTE_CONTROL_REASSEMBLED_MAX_BYTES.saturating_sub(self.bytes)
        {
            // Keep servicing control traffic up to the bounded read-ahead
            // frontier. If data exceeds it, reconnect before its cursor.
            return Err(io::Error::new(ErrorKind::WouldBlock, "remote control decode lookahead exhausted"));
        }
        self.frames.push_back((frame, bytes));
        self.bytes += bytes;
        Ok(())
    }

    fn push_ack_cursor(&mut self, cursor: String) -> io::Result<()> {
        if matches!(self.frames.back(), Some((InboundFrame::AckCursor(_), _)))
            && let Some((_, bytes)) = self.frames.pop_back()
        {
            self.bytes -= bytes;
        }
        let bytes = cursor.len();
        self.push(InboundFrame::AckCursor(cursor), bytes)
    }

    fn pop(&mut self) -> Option<InboundFrame> {
        let (frame, bytes) = self.frames.pop_front()?;
        self.bytes -= bytes;
        Some(frame)
    }
}

fn record_ack_cursor(
    state: &mut WebsocketState,
    pending: &mut VecDeque<PendingClientDelivery>,
    cursor: String,
) {
    if state.client_segment_reassembler.has_incomplete() {
        return;
    }
    if let Some(previous) = pending.back_mut() {
        previous.delivery.cursor = Some(cursor);
    } else {
        state.subscribe_cursor = Some(cursor);
        state.client_segment_reassembler.replay.commit(usize::MAX);
    }
}

fn websocket_read_error(error: tungstenite::Error) -> io::Error {
    let kind = match &error {
        tungstenite::Error::Io(error) => error.kind(),
        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => ErrorKind::ConnectionAborted,
        _ => ErrorKind::InvalidData,
    };
    io::Error::new(kind, error)
}

fn observe_pending_decode_control(
    socket_generation: Option<uuid::Uuid>,
    decode_attempt: Option<uuid::Uuid>,
    frame: DecodeControl,
) {
    if let Some(decode_attempt) = decode_attempt {
        observe_socket(socket_generation, "mobile_reassembled_decode_control", serde_json::json!({
            "frame": frame, "received_ns": codex_protocol::timing::process_monotonic_ns(),
            "pending_decode_attempt": decode_attempt,
        }));
    }
}
