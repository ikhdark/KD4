use super::LOG_TARGET;
use super::REMOTE_CONTROL_WEBSOCKET_PING_INTERVAL;
use super::REMOTE_CONTROL_WEBSOCKET_PONG_TIMEOUT;
use super::RemoteControlWebsocket;
use super::WebsocketState;
use super::journal_ns;
use super::observe_socket;
use super::socket_failure_facts;
use super::websocket_error_class;
use super::replay::BufferedServerEnvelope;
use super::replay::RemoteWriteCompletion;
use super::replay::WriteCompletion;
use crate::transport::remote_control::protocol::ClientId;
use crate::transport::remote_control::protocol::ServerEnvelope;
use crate::transport::remote_control::protocol::StreamId;
use crate::transport::remote_control::segment::EncodedServerPayload;
use crate::transport::remote_control::segment::REMOTE_CONTROL_SEGMENT_MAX_BYTES;
use crate::transport::remote_control::segment::encode_server_payloads_for_transport;
use codex_websocket_client::WebSocketConnection;
use futures::SinkExt;
use futures::stream::SplitSink;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::io;
use std::io::ErrorKind;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;
use tokio_tungstenite::tungstenite;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::warn;

const REMOTE_CONTROL_REPLAY_BATCH_MESSAGES: usize = 64;
const REMOTE_CONTROL_REPLAY_BATCH_TARGET_BYTES: usize = 64 * 1024;

struct ScheduledServerFrame {
    payload: tungstenite::Utf8Bytes,
    buffered_at: std::time::Instant,
    completion: Option<WriteCompletion>,
    delivery_failure: Option<CancellationToken>,
    replay_credit: Arc<super::super::ReplayCredit>,
    segment_id: Option<usize>,
    observation: Option<super::super::delivery_observation::DeliveryObservation>,
}

// Logical and encoded output custody survives a socket worker's cancellation.
// Existing per-lane count and byte credits bound even a fully staged input queue.
pub(super) struct ServerEventReceiver {
    pub(super) receiver: mpsc::Receiver<super::super::QueuedServerEnvelope>,
    pub(super) status: mpsc::Receiver<super::super::QueuedServerEnvelope>,
    pub(super) queued: VecDeque<super::super::QueuedServerEnvelope>,
    pub(super) encoding: [Option<PendingServerEncoding>; 2],
    pub(super) capacity_recovery_requested: bool,
}

const QUICK_ENCODING: usize = 0;
const BULK_ENCODING: usize = 1;
// Bound each encoder-to-replay channel to one frame. Dropping its receiver
// at transport retirement also wakes any blocked blocking producer.
const ENCODED_FRAME_CHANNEL_CAPACITY: usize = 1;

type EncodedServerFrame = (EncodedServerPayload, usize);

impl ServerEventReceiver {
    pub(super) fn try_recv(&mut self) -> Result<super::super::QueuedServerEnvelope, mpsc::error::TryRecvError> {
        self.status.try_recv().or_else(|_| self.receiver.try_recv())
    }

    async fn wait_for_work(&mut self) -> io::Result<()> {
        let [quick, bulk] = &mut self.encoding;
        let quick_pending = quick.is_some();
        let bulk_pending = bulk.is_some();
        tokio::select! {
            biased;
            () = PendingServerEncoding::receive(quick), if quick_pending => {}
            () = PendingServerEncoding::receive(bulk), if bulk_pending => {}
            status = self.status.recv(), if !self.status.is_closed() || !self.status.is_empty() => {
                if let Some(status) = status { self.queued.push_back(status); }
            }
            event = self.receiver.recv(), if !self.receiver.is_closed() || !self.receiver.is_empty() => {
                if let Some(event) = event { self.queued.push_back(event); }
            }
            else => return Err(io::Error::new(ErrorKind::UnexpectedEof, "server event channel closed")),
        }
        Ok(())
    }

    fn start_encoding(
        &mut self,
        state: &WebsocketState,
        lane: usize,
        socket_generation: Option<uuid::Uuid>,
    ) -> bool {
        if self.encoding[lane].is_some() {
            return false;
        }
        let reserved = self.encoding.iter().flatten()
            .filter(|encoding| !state.next_seq_id_by_stream.contains_key(&encoding.key))
            .count();
        let at_capacity = state.next_seq_id_by_stream.len() >= MAX_TRANSPORT_STREAM_IDENTITIES;
        let temporarily_full = !at_capacity
            && state.next_seq_id_by_stream.len() + reserved >= MAX_TRANSPORT_STREAM_IDENTITIES;
        let mut seen = HashSet::new();
        let index = self.queued.iter().position(|queued| {
            let key = (&queued.client_id, &queued.stream_id);
            if !seen.insert(key) || self.encoding.iter().flatten()
                .any(|encoding| (&encoding.key.0, &encoding.key.1) == key)
            {
                return false;
            }
            let small = queued.prepared.as_ref().map_or(0, |prepared| prepared.len)
                .saturating_add(super::super::segment::server_routing_bytes(key.0, key.1))
                <= REMOTE_CONTROL_SEGMENT_MAX_BYTES;
            // Borrow the current key without cloning it for every deferred item.
            small == (lane == QUICK_ENCODING) && (!temporarily_full
                || state.next_seq_id_by_stream.keys()
                    .any(|(client, stream)| (client, stream) == key))
        });
        let Some(queued) = index.and_then(|index| self.queued.remove(index)) else {
            return false;
        };
        if queued.delivery_failure.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return true;
        }
        let key = (queued.client_id.clone(), queued.stream_id.clone());
        if at_capacity && !state.next_seq_id_by_stream.contains_key(&key) {
            // Only tracked output triggers rollover. Unknown Pongs must
            // never force existing clients to disconnect.
            if !matches!(queued.event, super::super::protocol::ServerEvent::Pong { status: super::super::protocol::PongStatus::Unknown })
                && queued.delivery_failure.is_some()
            {
                self.capacity_recovery_requested = true;
            }
            return true;
        }
        let seq_id = state.next_seq_id_by_stream.get(&key).copied()
            .unwrap_or(state.outbound_buffer.sequence_floor);
        self.encoding[lane] = Some(PendingServerEncoding::start(
            queued, key, seq_id, state.encoding_admission[lane].clone(), socket_generation,
        ));
        true
    }
}
#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum EncodeOutcome {
    Ok,
    EncodeError,
}


pub(super) struct PendingServerEncoding {
    message_observation_id: Option<uuid::Uuid>,
    encoding_attempt_id: Option<uuid::Uuid>,
    key: (ClientId, StreamId),
    seq_id: u64,
    sequence_published: bool,
    completion: Option<oneshot::Sender<std::time::Instant>>,
    delivery_failure: Option<CancellationToken>,
    _task: AbortOnDropHandle<()>,
    frames: mpsc::Receiver<io::Result<EncodedServerFrame>>,
    ready: Option<io::Result<EncodedServerFrame>>,
    replay_credit: Arc<super::super::ReplayCredit>,
}

impl PendingServerEncoding {
    fn start(
        queued: super::super::QueuedServerEnvelope,
        key: (ClientId, StreamId),
        seq_id: u64,
        encoding_admission: Arc<Semaphore>,
        socket_generation: Option<uuid::Uuid>,
    ) -> Self {
        let envelope = ServerEnvelope {
            event: queued.event, client_id: queued.client_id, stream_id: queued.stream_id, seq_id,
        };
        let observation = super::super::delivery_observation::DeliveryObservation::new(
            &envelope.client_id, &envelope.stream_id, seq_id, None,
        ).map(|observation| observation.with_message_id(queued.message_observation_id));
        let encoding_attempt_id = observation.as_ref().map(|_| uuid::Uuid::now_v7());
        if let Some(observation) = &observation {
            let mut facts = match &envelope.event {
                super::super::protocol::ServerEvent::ServerMessage { message } => super::super::delivery_observation::response_observation(message),
                super::super::protocol::ServerEvent::Pong { .. } => serde_json::json!({"message_kind":"transport_control","message_category":"pong"}),
                _ => serde_json::json!({"message_kind":"transport_control"}),
            };
            facts["message_observation_id"] = serde_json::json!(queued.message_observation_id);
            facts["encoding_attempt_id"] = serde_json::json!(encoding_attempt_id);
            facts["socket_generation"] = serde_json::json!(socket_generation);
            observation.record("mobile_transport_encoding", facts);
        }
        let (sender, frames) = mpsc::channel(ENCODED_FRAME_CHANNEL_CAPACITY);
        let prepared = queued.prepared;
        let task = AbortOnDropHandle::new(tokio::spawn(async move {
            let Ok(permit) = encoding_admission.acquire_owned().await else { return };
            let _ = tokio::task::spawn_blocking(move || {
                let started_at = observation.as_ref().map(|_| std::time::Instant::now());
                let mut final_frame = None;
                let result = encode_server_payloads_for_transport(envelope, prepared, |frame, frame_count| {
                    if is_final_encoded_frame(&frame, frame_count) {
                        final_frame = Some((frame, frame_count));
                        Ok(())
                    } else {
                        sender.blocking_send(Ok((frame, frame_count))).map_err(|_|
                            io::Error::new(ErrorKind::BrokenPipe, "remote-control encoder output closed"))
                    }
                });
                let returned_at = started_at.map(|_| std::time::Instant::now());
                drop(permit);
                if let (Some(observation), Some(started_at), Some(returned_at)) = (observation, started_at, returned_at) {
                    observation.record("mobile_transport_encode_started", serde_json::json!({
                        "encoding_attempt_id": encoding_attempt_id,
                        "socket_generation": socket_generation,
                        "encode_started_ns": journal_ns(started_at),
                    }));
                    observation.record("mobile_transport_encode_returned", serde_json::json!({
                        "encoding_attempt_id": encoding_attempt_id,
                        "socket_generation": socket_generation,
                        "encode_returned_ns": journal_ns(returned_at),
                        "outcome": if result.is_ok() { EncodeOutcome::Ok } else { EncodeOutcome::EncodeError },
                    }));
                }
                let terminal = result.and_then(|()| final_frame.ok_or_else(Self::closed_error));
                let _ = sender.blocking_send(terminal);
            }).await;
        }));
        Self {
            message_observation_id: queued.message_observation_id,
            encoding_attempt_id,
            key,
            seq_id,
            sequence_published: false,
            completion: queued.write_complete_tx,
            delivery_failure: queued.delivery_failure,
            _task: task,
            frames,
            ready: None,
            replay_credit: queued.replay_credit,
        }
    }

    fn closed_error() -> io::Error {
        io::Error::new(ErrorKind::BrokenPipe, "remote-control encoder stopped before the final frame")
    }

    async fn receive(encoding: &mut Option<Self>) {
        if let Some(encoding) = encoding
            && encoding.ready.is_none()
        {
            let delivery_failure = &encoding.delivery_failure;
            let cancelled = async {
                if let Some(token) = delivery_failure {
                    token.cancelled().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                biased;
                () = cancelled => {}
                frame = encoding.frames.recv() => {
                    // Preserve a ready item in shared custody before taking
                    // the replay lock or yielding to another worker.
                    encoding.ready = Some(frame.unwrap_or_else(|| Err(Self::closed_error())));
                }
            }
        }
    }

    fn try_receive(&mut self) -> bool {
        if self.delivery_failure.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return true;
        }
        if self.ready.is_none() {
            self.ready = match self.frames.try_recv() {
                Ok(frame) => Some(frame),
                Err(mpsc::error::TryRecvError::Empty) => None,
                Err(mpsc::error::TryRecvError::Disconnected) => Some(Err(Self::closed_error())),
            };
        }
        self.ready.is_some()
    }

    // Returns whether the encoder has completed or this virtual stream retired.
    fn publish(&mut self, state: &mut WebsocketState, pending: &mut ServerWriterQueue) -> bool {
        if self.delivery_failure.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return true;
        }
        let Some(encoded) = self.ready.take() else { return false };
        let (frame, frame_count) = match encoded {
            Ok(encoded) => encoded,
            Err(error) => {
                warn!(target: LOG_TARGET, client_id = %self.key.0.0, stream_id = %self.key.1.0, %error,
                    "retiring remote client after outbound encoding failure");
                if let Some(failure) = &self.delivery_failure { failure.cancel(); }
                return true;
            }
        };
        let final_frame = is_final_encoded_frame(&frame, frame_count);
        let completion = if final_frame {
            self.completion.take().map(|sender|
                Arc::new(RemoteWriteCompletion::new(sender, self.delivery_failure.clone())))
        } else { None };
        if !self.sequence_published {
            state.next_seq_id_by_stream.insert(self.key.clone(), self.seq_id.saturating_add(1));
            self.sequence_published = true;
        }
        let buffered = BufferedServerEnvelope::from_payload(frame, completion, self.delivery_failure.clone(),
            Arc::clone(&self.replay_credit), self.message_observation_id);
        if let Some(observation) = &buffered.observation {
            observation.record("mobile_transport_buffered", serde_json::json!({
                "frame_count": frame_count, "encoding_attempt_id": self.encoding_attempt_id,
            }));
        }
        pending.push(&buffered);
        state.outbound_buffer.insert_encoded(buffered);
        final_frame
    }
}

fn is_final_encoded_frame(frame: &EncodedServerPayload, frame_count: usize) -> bool {
    frame.segment_id.is_none_or(|segment_id| segment_id + 1 == frame_count)
}

// Sequence tombstones protect reconnect and explicit same-ID reinitialization.
// Do not evict individual tombstones. Roll the generation on new tracked demand.
const MAX_TRANSPORT_STREAM_IDENTITIES: usize = 4096;

#[derive(Default)]
struct ServerWriterQueue {
    streams: HashMap<(ClientId, StreamId), VecDeque<ScheduledServerFrame>>,
    ready: VecDeque<(ClientId, StreamId)>,
}

impl ServerWriterQueue {
    fn is_empty(&self) -> bool { self.ready.is_empty() }

    fn push(&mut self, frame: &BufferedServerEnvelope) {
        let key = (frame.client_id.clone(), frame.stream_id.clone());
        let stream = self.streams.entry(key.clone()).or_default();
        if stream.is_empty() { self.ready.push_back(key); }
        stream.push_back(ScheduledServerFrame {
            payload: frame.payload.clone(),
            buffered_at: frame.buffered_at,
            completion: frame.completion.clone(),
            delivery_failure: frame.delivery_failure.clone(),
            replay_credit: Arc::clone(&frame.replay_credit),
            segment_id: frame.segment_id,
            observation: frame.observation.clone(),
        });
    }

    fn pop(&mut self) -> Option<ScheduledServerFrame> {
        let key = self.ready.pop_front()?;
        let stream = self.streams.get_mut(&key)?;
        let frame = stream.pop_front();
        if stream.is_empty() { self.streams.remove(&key); }
        else { self.ready.push_back(key); }
        frame
    }


}

// A blocked individual sink operation cannot be interleaved safely. Retire the
// connection at the same liveness bound rather than cancel/restart a partial frame.
async fn writer_operation(
    shutdown: &CancellationToken,
    operation: impl std::future::Future<Output = Result<(), tungstenite::Error>>,
) -> io::Result<()> {
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => Ok(()),
        result = tokio::time::timeout(REMOTE_CONTROL_WEBSOCKET_PONG_TIMEOUT, operation) => {
            result.map_err(|_| io::Error::new(ErrorKind::TimedOut, "remote control websocket write stalled"))?
                .map_err(io::Error::other)
        }
    }
}

struct FedFrameObservation {
    delivery: super::super::delivery_observation::DeliveryObservation,
    buffered_at: std::time::Instant,
    feed_started: std::time::Instant,
    feed_done: std::time::Instant,
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum IncompleteFlush {
    SinkError,
    TimedOut,
    CancelledDuringFlush,
    CancelledBeforeFlushPoll,
    WriterFutureDropped,
}

// One attempt per existing non-empty observed batch, not an extra queue.
// A scope drop without a classified result is not proof of a successful flush
// or a particular cancellation cause.
struct FlushAttemptObservation<'a> {
    frames: &'a [FedFrameObservation],
    id: uuid::Uuid,
    socket_generation: Option<uuid::Uuid>,
    started_at: Option<std::time::Instant>,
    returned: Option<(std::time::Instant, Option<&'static str>)>,
    reported: bool,
}

impl FlushAttemptObservation<'_> {
    fn finish(mut self, result: &io::Result<()>) {
        self.reported = true;
        match (self.started_at, self.returned) {
            (Some(started_at), Some((returned_at, None))) => {
                let nanos_between = |start: std::time::Instant, end: std::time::Instant| {
                    u64::try_from(end.checked_duration_since(start)?.as_nanos()).ok()
                };
                for frame in self.frames {
                    frame.delivery.record("mobile_transport_flushed", serde_json::json!({
                        "boundary": "relay_socket_flush_not_phone_receipt",
                        "socket_generation": self.socket_generation,
                        "flush_attempt_id": self.id,
                        "flush_started_ns": journal_ns(started_at),
                        "flush_completed_ns": journal_ns(returned_at),
                        "buffer_to_feed_ns": nanos_between(frame.buffered_at, frame.feed_started),
                        "feed_wait_ns": nanos_between(frame.feed_started, frame.feed_done),
                        "feed_to_flush_ns": nanos_between(frame.feed_done, started_at),
                        "flush_wait_ns": nanos_between(started_at, returned_at),
                        "buffer_age_ns": nanos_between(frame.buffered_at, returned_at),
                    }));
                }
            }
            (_, Some((returned_at, error_class))) => {
                self.record_not_flushed(IncompleteFlush::SinkError, returned_at, error_class);
            }
            (_, None) => {
                // writer_operation returns Ok without polling to completion on
                // cancellation; the other way to end without a sink result is timeout.
                let outcome = if result.is_err() {
                    IncompleteFlush::TimedOut
                } else if self.started_at.is_some() {
                    IncompleteFlush::CancelledDuringFlush
                } else {
                    IncompleteFlush::CancelledBeforeFlushPoll
                };
                self.record_not_flushed(outcome, std::time::Instant::now(), None);
            }
        }
    }

    fn record_not_flushed(
        &self,
        outcome: IncompleteFlush,
        ended_at: std::time::Instant,
        error_class: Option<&'static str>,
    ) {
        let started_ns = self.started_at.and_then(journal_ns);
        let ended_ns = journal_ns(ended_at);
        for frame in self.frames {
            frame.delivery.record("mobile_transport_flush_not_completed", serde_json::json!({
                "socket_generation": self.socket_generation,
                "flush_attempt_id": self.id,
                "flush_started_ns": started_ns,
                "flush_ended_ns": ended_ns,
                "outcome": outcome,
                "websocket_error_class": error_class,
            }));
        }
    }
}

impl Drop for FlushAttemptObservation<'_> {
    fn drop(&mut self) {
        if !self.reported {
            self.record_not_flushed(IncompleteFlush::WriterFutureDropped, std::time::Instant::now(), None);
        }
    }
}

impl RemoteControlWebsocket {
    pub(super) async fn run_server_writer(
        state: Arc<Mutex<WebsocketState>>,
        server_event_rx: Arc<Mutex<ServerEventReceiver>>,
        used_rx: watch::Receiver<usize>,
        websocket_writer: SplitSink<
            WebSocketConnection,
            tungstenite::Message,
        >,
        shutdown_token: CancellationToken,
        socket_generation: Option<uuid::Uuid>,
    ) {
        let result = Self::run_server_writer_inner(
            state,
            server_event_rx,
            used_rx,
            websocket_writer,
            shutdown_token,
            socket_generation,
        )
        .await;
        if let Err(err) = result {
            observe_socket(socket_generation, "mobile_socket_writer_failed", socket_failure_facts(&err));
            warn!(target: LOG_TARGET, io_error_kind = ?err.kind(), "remote control websocket writer disconnected, err: {err}");
        } else {
            warn!(target: LOG_TARGET, "remote control websocket writer was stopped");
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "remote-control server event receiver is shared across reconnects"
    )]
    async fn run_server_writer_inner(
        state: Arc<Mutex<WebsocketState>>,
        server_event_rx: Arc<Mutex<ServerEventReceiver>>,
        mut used_rx: watch::Receiver<usize>,
        mut websocket_writer: impl futures::Sink<tungstenite::Message, Error = tungstenite::Error>
        + Unpin,
        shutdown_token: CancellationToken,
        socket_generation: Option<uuid::Uuid>,
    ) -> io::Result<()> {
        let mut pending = ServerWriterQueue::default();
        let mut retired_rx = {
            let mut state = state.lock().await;
            let retired_rx = state.outbound_buffer.retired_tx.subscribe();
            state.outbound_buffer.reap_retired();
            for envelopes in state.outbound_buffer.buffer_by_stream.values() {
                for envelope in envelopes {
                    pending.push(envelope);
                }
            }
            retired_rx
        };
        // Heartbeats exist before replay, and every bounded batch returns here.
        let mut ping_interval = tokio::time::interval_at(
            tokio::time::Instant::now() + REMOTE_CONTROL_WEBSOCKET_PING_INTERVAL,
            REMOTE_CONTROL_WEBSOCKET_PING_INTERVAL,
        );
        ping_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut server_event_rx = server_event_rx.lock().await;
        loop {
            if retired_rx.has_changed().unwrap_or(false) {
                let _ = retired_rx.borrow_and_update();
                state.lock().await.outbound_buffer.reap_retired();
            }
            let mut bulk_advanced = false;
            // Existing replay credits bound staged and active work. Never wait
            // to fill a send batch, and stage a bulk frame at most once before
            // yielding to the sink so chunk production can overlap writes.
            for _ in 0..REMOTE_CONTROL_REPLAY_BATCH_MESSAGES {
                let mut progressed = false;
                if let Ok(envelope) = server_event_rx.try_recv() {
                    server_event_rx.queued.push_back(envelope);
                    progressed = true;
                }
                let quick_ready = server_event_rx.encoding[QUICK_ENCODING].as_mut()
                    .is_some_and(PendingServerEncoding::try_receive);
                let bulk_ready = !bulk_advanced
                    && server_event_rx.encoding[BULK_ENCODING].as_mut()
                        .is_some_and(PendingServerEncoding::try_receive);
                if quick_ready || bulk_ready || !server_event_rx.queued.is_empty() {
                    let mut state = state.lock().await;
                    for (lane, ready) in [(QUICK_ENCODING, quick_ready), (BULK_ENCODING, bulk_ready)] {
                        if ready {
                            let finished = server_event_rx.encoding[lane].as_mut()
                                .is_some_and(|encoding| encoding.publish(&mut state, &mut pending));
                            if finished { server_event_rx.encoding[lane] = None; }
                            bulk_advanced |= lane == BULK_ENCODING;
                            progressed = true;
                        }
                        progressed |= server_event_rx.start_encoding(&state, lane, socket_generation);
                    }
                }
                if server_event_rx.capacity_recovery_requested
                    || !progressed || shutdown_token.is_cancelled()
                {
                    break;
                }
            }

            if server_event_rx.capacity_recovery_requested {
                return Err(io::Error::new(ErrorKind::WouldBlock, "remote control stream identity capacity reached"));
            }
            tokio::select! {
                biased;
                _ = shutdown_token.cancelled() => return Ok(()),
                _ = ping_interval.tick() => {
                    writer_operation(&shutdown_token, websocket_writer.send(tungstenite::Message::Ping(Vec::new().into()))).await?;
                    continue;
                }
                changed = retired_rx.changed() => {
                    changed.map_err(|_| io::Error::new(ErrorKind::UnexpectedEof, "replay retirement channel closed"))?;
                    state.lock().await.outbound_buffer.reap_retired();
                    continue;
                }
                _ = std::future::ready(()), if !pending.is_empty() => {}
                changed = used_rx.changed() => {
                    changed.map_err(|_| io::Error::new(ErrorKind::UnexpectedEof, "outbound buffer usage channel closed"))?;
                    continue;
                }
                result = server_event_rx.wait_for_work() => {
                    result?;
                    continue;
                }
            }

            let mut batch_messages = 0;
            let mut batch_bytes = 0;
            let mut completions = Vec::new();
            let mut flushed_observations = Vec::new();
            let mut heartbeat_due = false;
            while batch_messages < REMOTE_CONTROL_REPLAY_BATCH_MESSAGES
                && batch_bytes < REMOTE_CONTROL_REPLAY_BATCH_TARGET_BYTES
            {
                // A frame-count budget alone is not a time budget on a slow
                // sink. Observe the heartbeat between individual committed feeds.
                tokio::select! {
                    biased;
                    _ = shutdown_token.cancelled() => return Ok(()),
                    _ = ping_interval.tick() => { heartbeat_due = true; break; }
                    _ = std::future::ready(()) => {}
                }
                let Some(frame) = pending.pop() else { break };
                if frame.delivery_failure.as_ref().is_some_and(CancellationToken::is_cancelled) { continue; }
                batch_messages += 1;
                batch_bytes += frame.payload.len();
                let feed_started = frame.observation.as_ref().map(|_| std::time::Instant::now());
                writer_operation(&shutdown_token, async {
                    if let Some(completion) = &frame.completion {
                        completion.mark_feed_attempted();
                    }
                    frame.replay_credit.mark_feed_attempted(frame.segment_id);
                    websocket_writer
                        .feed(tungstenite::Message::Text(frame.payload))
                        .await
                })
                .await?;
                if shutdown_token.is_cancelled() { return Ok(()); }
                if let (Some(delivery), Some(feed_started)) = (frame.observation, feed_started) {
                    flushed_observations.push(FedFrameObservation {
                        delivery,
                        buffered_at: frame.buffered_at,
                        feed_started,
                        feed_done: std::time::Instant::now(),
                    });
                }
                if let Some(completion) = frame.completion {
                    completions.push(completion);
                }
            }
            let mut flush_attempt = (!flushed_observations.is_empty()).then(|| FlushAttemptObservation {
                frames: &flushed_observations,
                id: uuid::Uuid::now_v7(),
                socket_generation,
                started_at: None,
                returned: None,
                reported: false,
            });
            let flush_result = writer_operation(&shutdown_token, async {
                if let Some(attempt) = &mut flush_attempt {
                    attempt.started_at = Some(std::time::Instant::now());
                }
                let result = websocket_writer.flush().await;
                if let Some(attempt) = &mut flush_attempt {
                    attempt.returned = Some((
                        std::time::Instant::now(),
                        result.as_ref().err().map(websocket_error_class),
                    ));
                }
                result
            }).await;
            let flushed_at = std::time::Instant::now();
            // Preserve the existing cancellation check before any journal
            // writes. An actual flush return can still be observed in this race.
            let cancelled = flush_result.is_ok() && shutdown_token.is_cancelled();
            if let Some(attempt) = flush_attempt {
                attempt.finish(&flush_result);
            }
            flush_result?;
            if cancelled { return Ok(()); }
            for completion in completions {
                completion.complete_flushed(flushed_at);
            }
            if heartbeat_due {
                writer_operation(&shutdown_token, websocket_writer.send(tungstenite::Message::Ping(Vec::new().into()))).await?;
            }
        }
    }
}
